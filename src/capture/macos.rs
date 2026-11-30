use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::{
    AllocAnyThread,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    CGEventSource, CGEventSourceStateID, CGEventType, CGImage, CGPreflightScreenCaptureAccess,
    CGRequestScreenCaptureAccess, CGSessionCopyCurrentDictionary, CGWindowListCopyWindowInfo,
    CGWindowListOption, kCGWindowLayer, kCGWindowName, kCGWindowNumber, kCGWindowOwnerPID,
    kCGWindowSharingState,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
};
use objc2_vision::{
    VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
};

use super::{CaptureState, Foreground, Permit, Recognition};
use crate::activity::{IDLE_LIMIT_SECONDS, TextStatus};

pub fn in_pool<T>(work: impl FnOnce() -> T) -> T {
    autoreleasepool(|_| work())
}

pub fn has_permission() -> bool {
    CGPreflightScreenCaptureAccess()
}

pub fn request_permission() -> bool {
    CGRequestScreenCaptureAccess()
}

pub fn inactive() -> Option<CaptureState> {
    let Some(session) = CGSessionCopyCurrentDictionary() else {
        return Some(CaptureState::Locked);
    };
    // Core Graphics session dictionaries have CFString keys and Core Foundation values.
    let session: CFRetained<CFDictionary<CFString, CFType>> =
        unsafe { CFRetained::cast_unchecked(session) };
    let flag = |name: &str| {
        session.get(&CFString::from_str(name)).and_then(|value| {
            value
                .downcast_ref::<CFBoolean>()
                .map(CFBoolean::as_bool)
                .or_else(|| {
                    value
                        .downcast_ref::<CFNumber>()
                        .and_then(CFNumber::as_i64)
                        .map(|value| value != 0)
                })
        })
    };
    if flag("CGSSessionScreenIsLocked") == Some(true)
        || flag("kCGSSessionOnConsoleKey") == Some(false)
        || flag("kCGSessionLoginDoneKey") == Some(false)
    {
        return Some(CaptureState::Locked);
    }
    let idle = CGEventSource::seconds_since_last_event_type(
        CGEventSourceStateID::CombinedSessionState,
        CGEventType(u32::MAX),
    );
    (idle >= IDLE_LIMIT_SECONDS as f64).then_some(CaptureState::Idle)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    pid: i32,
    id: u32,
    readable: bool,
}

pub fn foreground() -> Option<Foreground<Window>> {
    let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
    let pid = app.processIdentifier();
    let bundle = app.bundleIdentifier().map(|name| name.to_string());
    if pid == std::process::id() as i32
        || bundle.as_deref().is_some_and(|name| {
            matches!(
                name,
                "com.apple.loginwindow" | "com.apple.ScreenSaver.Engine"
            )
        })
    {
        return None;
    }
    let app_name = app
        .localizedName()
        .map(|name| name.to_string())
        .or_else(|| bundle.clone())
        .filter(|name| !name.trim().is_empty())?;
    let app_id = format!("mac:{}", bundle.as_deref().unwrap_or(&app_name));
    let window = front_window(pid);
    Some(Foreground {
        handle: window.as_ref().map(|(handle, _)| *handle),
        app_id,
        app_name,
        title: window.and_then(|(_, title)| title),
    })
}

fn front_window(pid: i32) -> Option<(Window, Option<String>)> {
    let windows = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    // The window list is documented as an array of CFDictionary values.
    let windows: CFRetained<objc2_core_foundation::CFArray<CFDictionary<CFString, CFType>>> =
        unsafe { CFRetained::cast_unchecked(windows) };
    for window in windows.iter() {
        let number = |key: &CFString| {
            window
                .get(key)
                .and_then(|value| value.downcast_ref::<CFNumber>().and_then(CFNumber::as_i64))
        };
        // These are process-lifetime CFString constants exported by Core Graphics.
        if unsafe { number(kCGWindowOwnerPID) } != Some(i64::from(pid))
            || unsafe { number(kCGWindowLayer) } != Some(0)
        {
            continue;
        }
        let id = u32::try_from(unsafe { number(kCGWindowNumber) }?).ok()?;
        let readable = unsafe { number(kCGWindowSharingState) } != Some(0);
        let title = window
            .get(unsafe { kCGWindowName })
            .and_then(|title| title.downcast_ref::<CFString>().map(ToString::to_string));
        return Some((Window { pid, id, readable }, title));
    }
    None
}

// CGImage is immutable. The callback retains it before transferring ownership to the OCR thread.
struct Image(CFRetained<CGImage>);
unsafe impl Send for Image {}

struct Frame {
    image: Option<Image>,
    title: Option<String>,
}

pub fn recognize(foreground: &Foreground<Window>, allowed: &Permit) -> Recognition {
    if !has_permission() {
        return Recognition::status(TextStatus::PermissionRequired);
    }
    let Some(window) = foreground.handle.filter(|window| window.readable) else {
        return Recognition::status(TextStatus::WindowUnavailable);
    };
    if !allowed() || inactive().is_some() {
        return Recognition::status(TextStatus::WindowUnavailable);
    }
    let Some(frame) = screenshot(window, allowed.clone()) else {
        return Recognition::status(TextStatus::WindowUnavailable);
    };
    if !allowed() || inactive().is_some() || !still_front(window) {
        return Recognition::status(TextStatus::WindowUnavailable);
    }
    let Some(image) = frame.image else {
        return Recognition {
            title: frame.title,
            text: None,
            state: CaptureState::Active(TextStatus::WindowUnavailable),
        };
    };
    match text(&image.0) {
        Some(text) => Recognition::text(text, frame.title),
        None => Recognition {
            title: frame.title,
            text: None,
            state: CaptureState::Active(TextStatus::OcrFailed),
        },
    }
}

fn still_front(window: Window) -> bool {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .is_some_and(|app| app.processIdentifier() == window.pid)
        && front_window(window.pid).is_some_and(|(front, _)| front == window)
}

fn screenshot(window: Window, allowed: Permit) -> Option<Frame> {
    let (sender, receive) = mpsc::sync_channel(1);
    let content = RcBlock::new(move |content: *mut SCShareableContent, _: *mut NSError| {
        autoreleasepool(|_| {
            // ScreenCaptureKit owns the content for the duration of this block.
            let Some(content) = (unsafe { content.as_ref() }) else {
                return;
            };
            let Some(selected) = (unsafe { content.windows() })
                .iter()
                .find(|entry| unsafe { entry.windowID() } == window.id)
            else {
                return;
            };
            if !allowed() || inactive().is_some() || !still_front(window) {
                return;
            }
            // The selected window was matched to the CGWindowID and foreground PID above.
            let (filter, config, title) = unsafe {
                let filter = SCContentFilter::initWithDesktopIndependentWindow(
                    SCContentFilter::alloc(),
                    &selected,
                );
                let config = SCStreamConfiguration::new();
                let frame = selected.frame();
                let scale = (2200.0 / frame.size.width.max(frame.size.height).max(1.0)).min(2.0);
                config.setWidth((frame.size.width * scale).max(1.0) as usize);
                config.setHeight((frame.size.height * scale).max(1.0) as usize);
                config.setShowsCursor(false);
                (
                    filter,
                    config,
                    selected.title().map(|title| title.to_string()),
                )
            };
            let sender = sender.clone();
            let captured = RcBlock::new(move |image: *mut CGImage, _: *mut NSError| {
                let image = NonNull::new(image).map(|image| {
                    // The image pointer is valid for this callback, and retain covers the transfer.
                    Image(unsafe { CFRetained::retain(image) })
                });
                let _ = sender.try_send(Frame {
                    image,
                    title: title.clone(),
                });
            });
            // macOS 14 or newer is the deployment target. The API copies the blocks it retains.
            unsafe {
                SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                    &filter,
                    &config,
                    Some(&captured),
                )
            };
        });
    });
    // The system copies this callback for asynchronous execution.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true, true, &content)
    };
    drop(content);
    receive.recv_timeout(Duration::from_secs(5)).ok()
}

fn text(image: &CGImage) -> Option<String> {
    // The image remains retained until the synchronous Vision request returns.
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            image,
            &NSDictionary::new(),
        )
    };
    recognize_text(&handler).ok()
}

fn recognize_text(handler: &VNImageRequestHandler) -> Result<String, Retained<NSError>> {
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setRecognitionLanguages(&NSArray::from_slice(&[
        &*NSString::from_str("zh-Hans"),
        &*NSString::from_str("en-US"),
    ]));
    handler.performRequests_error(&NSArray::from_slice(&[&*request as &VNRequest]))?;
    Ok(request
        .results()
        .map(|observations| {
            observations
                .iter()
                .filter_map(|line| {
                    line.topCandidates(1)
                        .firstObject()
                        .map(|text| text.string().to_string())
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::NSData;

    struct ExampleText;

    impl cpui::App for ExampleText {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            ui.column().p(24).gap(12).children(|ui| {
                ui.text("ScreenTrace Work Report 2026").text_size(38);
                ui.text("中文工作日报").text_size(38);
            });
        }
    }

    #[test]
    fn vision_reads_chinese_and_english_from_memory() {
        in_pool(|| {
            let mut surface = cpui::Offscreen::new(700.0, 190.0, 1.0).unwrap();
            cpui::Context::new(cpui::Theme::light()).frame(&mut surface, &mut ExampleText);
            let snapshot = surface.snapshot();
            let gray: Vec<u8> = snapshot
                .pixels
                .iter()
                .map(|pixel| (pixel & 0xff) as u8)
                .collect();
            let mut data = Vec::new();
            let mut encoder = png::Encoder::new(&mut data, snapshot.width, snapshot.height);
            encoder.set_color(png::ColorType::Grayscale);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&gray)
                .unwrap();
            let handler = VNImageRequestHandler::initWithData_options(
                VNImageRequestHandler::alloc(),
                &NSData::with_bytes(&data),
                &NSDictionary::new(),
            );
            let recognized = recognize_text(&handler).unwrap_or_else(|error| {
                panic!(
                    "Vision code {}: {}",
                    error.code(),
                    error.localizedDescription()
                )
            });
            let normalized = recognized.replace(' ', "");
            assert!(normalized.contains("WorkReport2026"), "{recognized}");
            assert!(normalized.contains("中文工作日报"), "{recognized}");
        });
    }
}
