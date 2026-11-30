use std::cell::RefCell;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::{OcrEngine, OcrResult};
use windows::Storage::Streams::DataWriter;
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows_future::AsyncOperationCompletedHandler;

use super::super::Permit;
use super::super::ocr_layout::{
    Bounds, Language as SupportedLanguage, Line, language_rank, merge_lines,
};
use super::Pixels;

thread_local! {
    static WORKER: RefCell<Option<Ocr>> = const { RefCell::new(None) };
}

pub(super) fn has_package_identity() -> bool {
    let mut size = 0;
    // A null output buffer queries the required size for the current process.
    unsafe { GetCurrentPackageFullName(&mut size, None) == ERROR_INSUFFICIENT_BUFFER }
}

pub(super) fn with_worker<T>(work: impl FnOnce(&mut Ocr) -> Result<T>) -> Result<T> {
    WORKER.with_borrow_mut(|cached| {
        if cached.is_none() {
            *cached = Some(Ocr::new()?);
        }
        work(cached.as_mut().expect("the OCR worker is initialized"))
    })
}

pub(super) struct Ocr {
    pub maximum: usize,
    chinese: Option<(String, OcrEngine)>,
    english: Option<(String, OcrEngine)>,
    _apartment: Apartment,
}

impl Ocr {
    fn new() -> Result<Self> {
        let apartment = Apartment::new()?;
        let maximum = OcrEngine::MaxImageDimension()? as usize;
        ensure!(maximum > 0, "Windows OCR 画面尺寸不可用");
        Ok(Self {
            maximum,
            chinese: None,
            english: None,
            _apartment: apartment,
        })
    }

    pub(super) fn refresh_languages(&mut self) -> Result<bool> {
        let available = OcrEngine::AvailableRecognizerLanguages()?;
        let mut chinese: Option<Candidate> = None;
        let mut english: Option<Candidate> = None;
        for index in 0..available.Size()? {
            let language = available.GetAt(index)?;
            let tag = language.LanguageTag()?.to_string();
            if let Some((kind, rank)) = language_rank(&tag) {
                let candidate = match kind {
                    SupportedLanguage::SimplifiedChinese => &mut chinese,
                    SupportedLanguage::English => &mut english,
                };
                if candidate.as_ref().is_none_or(|current| rank < current.rank) {
                    *candidate = Some(Candidate {
                        tag,
                        language,
                        rank,
                    });
                }
            }
        }
        let installed = chinese.is_some() || english.is_some();
        update_engine(&mut self.chinese, chinese);
        update_engine(&mut self.english, english);
        ensure!(
            !installed || self.chinese.is_some() || self.english.is_some(),
            "无法启动已安装的 Windows OCR 识别器"
        );
        Ok(installed)
    }

    pub(super) fn recognize(&self, pixels: Pixels, allowed: &Permit) -> Result<String> {
        let buffer = DataWriter::new()?;
        buffer.WriteBytes(&pixels.gray)?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
            &buffer.DetachBuffer()?,
            BitmapPixelFormat::Gray8,
            pixels.width as i32,
            pixels.height as i32,
        )?;
        drop(pixels);
        let deadline = Instant::now() + Duration::from_secs(20);
        let recognize = |(_, engine): &(String, OcrEngine)| {
            recognize_lines(engine, &bitmap, allowed, deadline).ok()
        };
        let chinese = self.chinese.as_ref().and_then(recognize);
        let english = self.english.as_ref().and_then(recognize);
        let lines = match (chinese, english) {
            (Some(chinese), Some(english)) => merge_lines(chinese, english),
            (Some(lines), None) | (None, Some(lines)) => lines,
            (None, None) => bail!("Windows OCR 识别失败"),
        };
        Ok(lines
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

struct Candidate {
    tag: String,
    language: Language,
    rank: u8,
}

fn update_engine(slot: &mut Option<(String, OcrEngine)>, candidate: Option<Candidate>) {
    let Some(candidate) = candidate else {
        *slot = None;
        return;
    };
    if slot
        .as_ref()
        .is_some_and(|(tag, _)| tag.eq_ignore_ascii_case(&candidate.tag))
    {
        return;
    }
    *slot = OcrEngine::TryCreateFromLanguage(&candidate.language)
        .ok()
        .map(|engine| (candidate.tag, engine));
}

fn recognize_lines(
    engine: &OcrEngine,
    bitmap: &SoftwareBitmap,
    allowed: &Permit,
    deadline: Instant,
) -> Result<Vec<Line>> {
    ensure!(
        allowed() && Instant::now() < deadline,
        "采集已暂停或识别超时"
    );
    let operation = engine.RecognizeAsync(bitmap)?;
    let (sender, receiver) = mpsc::sync_channel(1);
    operation.SetCompleted(&AsyncOperationCompletedHandler::<OcrResult>::new(
        move |_, _| {
            let _ = sender.try_send(());
            Ok(())
        },
    ))?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || !allowed() {
            let _ = operation.Cancel();
            bail!("采集已暂停或识别超时");
        }
        match receiver.recv_timeout(remaining.min(Duration::from_millis(250))) {
            Ok(()) => return lines(operation.GetResults()?),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Windows OCR 未返回识别结果"),
        }
    }
}

fn lines(result: OcrResult) -> Result<Vec<Line>> {
    let output = result.Lines()?;
    let mut lines = Vec::new();
    for index in 0..output.Size()? {
        let line = output.GetAt(index)?;
        let text = line.Text()?.to_string();
        if text.trim().is_empty() {
            continue;
        }
        let words = line.Words()?;
        let mut bounds: Option<Bounds> = None;
        for index in 0..words.Size()? {
            let rect = words.GetAt(index)?.BoundingRect()?;
            let rect = Bounds {
                left: rect.X,
                top: rect.Y,
                right: rect.X + rect.Width,
                bottom: rect.Y + rect.Height,
            };
            bounds = Some(bounds.map_or(rect, |previous| Bounds {
                left: previous.left.min(rect.left),
                top: previous.top.min(rect.top),
                right: previous.right.max(rect.right),
                bottom: previous.bottom.max(rect.bottom),
            }));
        }
        lines.push(Line { text, bounds });
    }
    Ok(lines)
}

struct Apartment;

impl Apartment {
    fn new() -> Result<Self> {
        // This thread owns the WinRT objects until it releases them on exit.
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // The apartment is initialized and released on the same thread.
        unsafe {
            RoUninitialize();
        }
    }
}
