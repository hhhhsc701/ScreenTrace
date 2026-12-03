use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::{
    AllocAnyThread,
    rc::{Retained, autoreleasepool},
};
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGEventSource, CGEventSourceStateID, CGEventType, CGImage,
    CGRectMakeWithDictionaryRepresentation, CGRequestScreenCaptureAccess,
    CGSessionCopyCurrentDictionary, CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowAlpha,
    kCGWindowBounds, kCGWindowLayer, kCGWindowName, kCGWindowNumber, kCGWindowOwnerPID,
    kCGWindowSharingState,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCStreamErrorCode, SCStreamErrorDomain,
};
use objc2_vision::{
    VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
};

use super::{CaptureState, Foreground, Permit, Recognition};
use crate::activity::{IDLE_LIMIT_SECONDS, TextStatus};

pub fn in_pool<T>(work: impl FnOnce() -> T) -> T {
    autoreleasepool(|_| work())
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

type WindowInfo = CFDictionary<CFString, CFType>;

fn front_window(pid: i32) -> Option<(Window, Option<String>)> {
    let windows = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    // The window list is documented as an array of CFDictionary values.
    let windows: CFRetained<CFArray<WindowInfo>> = unsafe { CFRetained::cast_unchecked(windows) };
    select_window(&windows, pid)
}

fn select_window(windows: &CFArray<WindowInfo>, pid: i32) -> Option<(Window, Option<String>)> {
    // Core Graphics lists the windows from front to back.
    windows.iter().find_map(|window| {
        let integer = |key: &CFString| {
            window
                .get(key)
                .and_then(|value| value.downcast_ref::<CFNumber>()?.as_i64())
        };
        // These are process-lifetime CFString constants exported by Core Graphics.
        if unsafe { integer(kCGWindowOwnerPID) } != Some(i64::from(pid))
            || unsafe { integer(kCGWindowLayer) } != Some(0)
        {
            return None;
        }
        let id = u32::try_from(unsafe { integer(kCGWindowNumber) }?).ok()?;
        let readable = unsafe { integer(kCGWindowSharingState) } != Some(0);
        let alpha = window
            .get(unsafe { kCGWindowAlpha })
            .and_then(|value| value.downcast_ref::<CFNumber>()?.as_f64())
            .unwrap_or(1.0);
        let bounds = window.get(unsafe { kCGWindowBounds })?;
        let bounds = bounds.downcast_ref::<CFDictionary>()?;
        let mut rect = CGRect::ZERO;
        // The window server supplies a rectangle dictionary for kCGWindowBounds.
        if !unsafe { CGRectMakeWithDictionaryRepresentation(Some(bounds), &mut rect) } {
            return None;
        }
        let title = window
            .get(unsafe { kCGWindowName })
            .and_then(|title| title.downcast_ref::<CFString>().map(ToString::to_string))
            .filter(|title| !title.trim().is_empty());
        is_content_window(rect.size, alpha, title.is_some())
            .then_some((Window { pid, id, readable }, title))
    })
}

fn is_content_window(size: CGSize, alpha: f64, has_title: bool) -> bool {
    let short_side = size.width.min(size.height);
    let long_side = size.width.max(size.height);
    // Full-screen apps can put untitled toolbar strips ahead of the document window.
    alpha > 0.0
        && short_side >= 32.0
        && (has_title || (long_side >= 128.0 && long_side <= 10.0 * short_side))
}

// CGImage is immutable. The callback retains it before transferring ownership to the OCR thread.
struct Image(CFRetained<CGImage>);
unsafe impl Send for Image {}

struct Frame {
    image: Result<Image, TextStatus>,
    title: Option<String>,
}

fn capture_failure(error: Option<&NSError>) -> TextStatus {
    if error.is_some_and(|error| {
        error.code() == SCStreamErrorCode::UserDeclined.0
            // ScreenCaptureKit exports this constant for the lifetime of the process.
            && &*error.domain() == unsafe { SCStreamErrorDomain }
    }) {
        TextStatus::PermissionRequired
    } else {
        TextStatus::WindowUnavailable
    }
}

pub fn recognize(foreground: &Foreground<Window>, allowed: &Permit) -> Recognition {
    let Some(window) = foreground.handle.filter(|window| window.readable) else {
        return Recognition::status(TextStatus::WindowUnavailable);
    };
    if !allowed() || inactive().is_some() {
        return Recognition::status(TextStatus::WindowUnavailable);
    }
    let Frame { image, title } = screenshot(window, allowed.clone());
    let image = match image {
        Ok(image) => image,
        Err(status) => {
            return Recognition {
                title,
                ..Recognition::status(status)
            };
        }
    };
    if !allowed() || inactive().is_some() || !still_front(window) {
        return Recognition::status(TextStatus::WindowUnavailable);
    }
    match text(&image.0) {
        Some(text) => Recognition::text(text, title),
        None => Recognition {
            title,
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

fn screenshot(window: Window, allowed: Permit) -> Frame {
    let (sender, receive) = mpsc::sync_channel(1);
    // ScreenCaptureKit checks consent when listing windows and capturing them.
    let content = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            autoreleasepool(|_| {
                // ScreenCaptureKit owns the content and error for the duration of this block.
                let Some(content) = (unsafe { content.as_ref() }) else {
                    let _ = sender.try_send(Frame {
                        image: Err(capture_failure(unsafe { error.as_ref() })),
                        title: None,
                    });
                    return;
                };
                let Some(selected) = (unsafe { content.windows() }).iter().find(|entry| unsafe {
                    entry.windowID() == window.id
                        && entry
                            .owningApplication()
                            .is_none_or(|app| app.processID() == window.pid)
                }) else {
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
                    let scale =
                        (2200.0 / frame.size.width.max(frame.size.height).max(1.0)).min(2.0);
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
                let captured = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
                    autoreleasepool(|_| {
                        let image = NonNull::new(image)
                            .map(|image| {
                                // Retain the callback's image before transferring it to the OCR thread.
                                Image(unsafe { CFRetained::retain(image) })
                            })
                            .ok_or_else(|| capture_failure(unsafe { error.as_ref() }));
                        let _ = sender.try_send(Frame {
                            image,
                            title: title.clone(),
                        });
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
        },
    );
    // The system copies this callback for asynchronous execution.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(true, true, &content)
    };
    drop(content);
    receive
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or(Frame {
            image: Err(TextStatus::WindowUnavailable),
            title: None,
        })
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
    use objc2_core_foundation::CGPoint;
    use objc2_core_graphics::CGRectCreateDictionaryRepresentation;
    use objc2_foundation::NSData;

    #[test]
    fn only_screen_capture_denial_reports_missing_permission() {
        let domain = unsafe { SCStreamErrorDomain };
        let make_error = |domain: &NSString, code: SCStreamErrorCode| {
            // A valid error domain and no user info are sufficient for these test errors.
            unsafe { NSError::errorWithDomain_code_userInfo(domain, code.0, None) }
        };
        let separate_domain = NSString::from_str(&domain.to_string());
        let denied = make_error(&separate_domain, SCStreamErrorCode::UserDeclined);
        let no_window = make_error(domain, SCStreamErrorCode::NoWindowList);
        let unrelated = make_error(
            &NSString::from_str("io.screentrace.test"),
            SCStreamErrorCode::UserDeclined,
        );

        let denied_domain = denied.domain();
        assert_eq!(&*denied_domain, domain);
        assert!(!std::ptr::eq(&*denied_domain, domain));
        assert_eq!(
            capture_failure(Some(&denied)),
            TextStatus::PermissionRequired
        );
        assert_eq!(
            capture_failure(Some(&no_window)),
            TextStatus::WindowUnavailable
        );
        assert_eq!(
            capture_failure(Some(&unrelated)),
            TextStatus::WindowUnavailable
        );
        assert_eq!(capture_failure(None), TextStatus::WindowUnavailable);
    }

    fn window_info(
        id: i32,
        size: CGSize,
        alpha: f64,
        title: &str,
        sharing: i32,
    ) -> CFRetained<WindowInfo> {
        let bounds = CGRectCreateDictionaryRepresentation(CGRect::new(CGPoint::ZERO, size));
        // Match the keys and types in a Core Graphics window description.
        let keys = unsafe {
            [
                kCGWindowOwnerPID,
                kCGWindowLayer,
                kCGWindowNumber,
                kCGWindowBounds,
                kCGWindowAlpha,
                kCGWindowName,
                kCGWindowSharingState,
            ]
        };
        WindowInfo::from_slices(
            &keys,
            &[
                CFNumber::new_i32(123).as_ref(),
                CFNumber::new_i32(0).as_ref(),
                CFNumber::new_i32(id).as_ref(),
                bounds.as_ref(),
                CFNumber::new_f64(alpha).as_ref(),
                CFString::from_str(title).as_ref(),
                CFNumber::new_i32(sharing).as_ref(),
            ],
        )
    }

    #[test]
    fn selects_content_behind_full_screen_toolbars() {
        let chrome_menu = window_info(93, CGSize::new(2560.0, 47.0), 1.0, "", 1);
        let chrome_tabs = window_info(95, CGSize::new(2560.0, 115.0), 1.0, "", 1);
        let transparent_overlay = window_info(556, CGSize::new(1710.0, 1073.0), 0.0, "", 1);
        let main = window_info(92, CGSize::new(2560.0, 1440.0), 1.0, "Work report", 1);
        let windows =
            CFArray::from_objects(&[&*chrome_menu, &*chrome_tabs, &*transparent_overlay, &*main]);
        let (selected, title) = select_window(&windows, 123).unwrap();
        assert_eq!(selected.id, 92);
        assert!(selected.readable);
        assert_eq!(title.as_deref(), Some("Work report"));
        assert!(select_window(&windows, 456).is_none());
    }

    #[test]
    fn keeps_compact_protected_window_in_front() {
        let dialog = window_info(8, CGSize::new(104.0, 106.0), 1.0, "Protected dialog", 0);
        let main = window_info(9, CGSize::new(1000.0, 700.0), 1.0, "Work report", 1);
        let windows = CFArray::from_objects(&[&*dialog, &*main]);
        let (selected, _) = select_window(&windows, 123).unwrap();
        assert_eq!(selected.id, 8);
        assert!(!selected.readable);
    }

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
