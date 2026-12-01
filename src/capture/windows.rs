use std::path::Path;
use std::time::{Duration, Instant};

use ::windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use ::windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use ::windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND};
use ::windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use ::windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use ::windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use ::windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use ::windows::Win32::System::SystemInformation::GetTickCount64;
use ::windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use ::windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use ::windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use ::windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use ::windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowDisplayAffinity, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};
use ::windows::core::{Interface, PWSTR, factory};
use anyhow::{Context, Result, ensure};

use super::ocr_layout::fit_dimensions;
use super::{CaptureState, Foreground, Permit, Recognition};
use crate::activity::{IDLE_LIMIT_SECONDS, TextStatus};

mod borderless;
mod ocr;

pub use borderless::BorderlessRequest;

pub fn in_pool<T>(work: impl FnOnce() -> T) -> T {
    work()
}

pub fn inactive() -> Option<CaptureState> {
    if !on_user_desktop() {
        return Some(CaptureState::Locked);
    }
    let mut input = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // The structure and tick count use the same wrapping 32-bit time base.
    let idle = unsafe {
        if !GetLastInputInfo(&mut input).as_bool() {
            return Some(CaptureState::Idle);
        }
        (GetTickCount64() as u32).wrapping_sub(input.dwTime)
    };
    (u64::from(idle) >= IDLE_LIMIT_SECONDS * 1000).then_some(CaptureState::Idle)
}

fn on_user_desktop() -> bool {
    // Locked, elevated secure and disconnected sessions cannot expose a usable input desktop.
    unsafe {
        let Ok(desktop) = OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS) else {
            return false;
        };
        let mut name = [0u16; 128];
        let result = GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            std::mem::size_of_val(&name) as u32,
            None,
        );
        let _ = CloseDesktop(desktop);
        result.is_ok()
            && String::from_utf16_lossy(
                &name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())],
            )
            .eq_ignore_ascii_case("Default")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    hwnd: HWND,
    pid: u32,
}

fn active_window() -> Option<Window> {
    // HWND is checked before querying process data or opening any graphics resources.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (pid != 0 && pid != std::process::id()).then_some(Window { hwnd, pid })
    }
}

pub fn foreground() -> Option<Foreground<Window>> {
    let window = active_window()?;
    let mut buffer = [0u16; 2049];
    // The window owner is captured above. The APIs write at most the supplied slice length.
    let title_size = unsafe { GetWindowTextW(window.hwnd, &mut buffer) }.max(0) as usize;
    let title = (title_size != 0).then(|| String::from_utf16_lossy(&buffer[..title_size]));
    let (app_id, app_name) = if let Some(name) = process_name(window.pid) {
        let id = format!("win:{}", name.to_lowercase());
        let display = Path::new(&name).file_stem()?.to_string_lossy().into_owned();
        (id, display)
    } else {
        let size = unsafe { GetClassNameW(window.hwnd, &mut buffer) }.max(0) as usize;
        let name = String::from_utf16_lossy(&buffer[..size]);
        if name.is_empty() {
            return None;
        }
        (format!("win-class:{}", name.to_lowercase()), name)
    };
    Some(Foreground {
        handle: Some(window),
        app_id,
        app_name,
        title,
    })
}

fn process_name(pid: u32) -> Option<String> {
    // A limited process handle is used only to read the current executable basename.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = vec![0u16; 32_768];
        let mut size = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        result.ok()?;
        let path = String::from_utf16_lossy(&buffer[..size as usize]);
        Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
}

pub fn recognize(foreground: &Foreground<Window>, allowed: &Permit) -> Recognition {
    let Some(window) = foreground.handle else {
        return Recognition::status(TextStatus::WindowUnavailable);
    };
    if !allowed() || inactive().is_some() || active_window() != Some(window) {
        return Recognition::status(TextStatus::WindowUnavailable);
    }
    if !ocr::has_package_identity() {
        return Recognition {
            state: CaptureState::OcrPackageRequired,
            ..Recognition::status(TextStatus::OcrFailed)
        };
    }
    ocr::with_worker(|ocr| {
        if !ocr.refresh_languages()? {
            return Ok(Recognition {
                state: CaptureState::OcrLanguageRequired,
                ..Recognition::status(TextStatus::OcrFailed)
            });
        }
        let Ok(frame) = capture(window, allowed, ocr.maximum) else {
            return Ok(Recognition::status(TextStatus::WindowUnavailable));
        };
        if !allowed() || inactive().is_some() || active_window() != Some(window) {
            return Ok(Recognition::status(TextStatus::WindowUnavailable));
        }
        Ok(Recognition::text(ocr.recognize(frame, allowed)?, None))
    })
    .unwrap_or_else(|_| Recognition::status(TextStatus::OcrFailed))
}

struct Session {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

struct Pixels {
    width: usize,
    height: usize,
    gray: Vec<u8>,
}

fn capture(window: Window, allowed: &Permit, maximum: usize) -> Result<Pixels> {
    ensure!(GraphicsCaptureSession::IsSupported()?, "图形采集不可用");
    let factory = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // Capture is limited to the selected top-level window.
    let item: GraphicsCaptureItem = unsafe {
        let mut affinity = 0;
        if GetWindowDisplayAffinity(window.hwnd, &mut affinity).is_ok() && affinity != 0 {
            anyhow::bail!("窗口禁止采集");
        }
        factory.CreateForWindow(window.hwnd)?
    };
    let mut device = None;
    let mut context = None;
    // Device and immediate context are both owned by this capture thread.
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device: ID3D11Device = device.context("无法创建设备")?;
    let context: ID3D11DeviceContext = context.context("无法创建图形上下文")?;
    let dxgi: IDXGIDevice = device.cast()?;
    let runtime_device: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()? };
    let dimensions = item.Size()?;
    ensure!(
        dimensions.Width > 0
            && dimensions.Height > 0
            && dimensions.Width <= 8192
            && dimensions.Height <= 8192,
        "窗口尺寸不可用"
    );
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &runtime_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        dimensions,
    )?;
    let session = pool.CreateCaptureSession(&item)?;
    let active = Session { pool, session };
    active.session.SetIsCursorCaptureEnabled(false)?;
    if borderless::is_allowed() {
        // If the API is unavailable, the session can still capture with the default border.
        let _ = active.session.SetIsBorderRequired(false);
    }
    ensure!(
        allowed() && inactive().is_none() && active_window() == Some(window),
        "前台窗口已切换"
    );
    active.session.StartCapture()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        ensure!(allowed() && Instant::now() < deadline, "窗口未提供可用画面");
        if let Ok(frame) = active.pool.TryGetNextFrame() {
            return copy_pixels(&device, &context, &frame, maximum);
        }
        std::thread::sleep(Duration::from_millis(12));
    }
}

fn copy_pixels(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    frame: &Direct3D11CaptureFrame,
    maximum: usize,
) -> Result<Pixels> {
    let interop: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    let dimensions = frame.ContentSize()?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // The frame owns a BGRA texture. CPU access is limited to a staging copy that is released here.
    unsafe {
        let source: ID3D11Texture2D = interop.GetInterface()?;
        source.GetDesc(&mut desc);
        let width = (dimensions.Width.max(0) as usize).min(desc.Width as usize);
        let height = (dimensions.Height.max(0) as usize).min(desc.Height as usize);
        ensure!(
            width > 0 && height > 0 && width <= 8192 && height <= 8192,
            "窗口画面尺寸无效"
        );
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.context("无法创建采集缓冲区")?;
        let (output_width, output_height) = fit_dimensions(width, height, maximum);
        let mut gray = Vec::with_capacity(output_width * output_height);
        context.CopyResource(&staging, &source);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let row_pitch = mapped.RowPitch as usize;
        if mapped.pData.is_null() || row_pitch < width * 4 {
            context.Unmap(&staging, 0);
            anyhow::bail!("窗口画面缓冲区无效");
        }
        for row in 0..output_height {
            let source_row = row * height / output_height;
            let pixels = std::slice::from_raw_parts(
                mapped.pData.cast::<u8>().add(row_pitch * source_row),
                width * 4,
            );
            for column in 0..output_width {
                let offset = column * width / output_width * 4;
                let [b, g, r] = [pixels[offset], pixels[offset + 1], pixels[offset + 2]];
                gray.push(
                    ((77 * u16::from(r) + 150 * u16::from(g) + 29 * u16::from(b)) >> 8) as u8,
                );
            }
        }
        context.Unmap(&staging, 0);
        Ok(Pixels {
            width: output_width,
            height: output_height,
            gray,
        })
    }
}
