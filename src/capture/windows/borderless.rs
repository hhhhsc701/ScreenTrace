use anyhow::{Context, Result, bail, ensure};
use windows::Graphics::Capture::{GraphicsCaptureAccess, GraphicsCaptureAccessKind};
use windows::Security::Authorization::AppCapabilityAccess::{
    AppCapability, AppCapabilityAccessStatus,
};
use windows::core::HSTRING;
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};

pub(super) fn is_allowed() -> bool {
    // Query the current OS permission without prompting from the capture worker.
    let access = AppCapability::Create(&HSTRING::from("graphicsCaptureWithoutBorder"))
        .and_then(|capability| capability.CheckAccess());
    matches!(access, Ok(AppCapabilityAccessStatus::Allowed))
}

pub struct BorderlessRequest(IAsyncOperation<AppCapabilityAccessStatus>);

impl BorderlessRequest {
    pub fn start(wake: impl Fn() + Send + 'static) -> Result<Self> {
        ensure!(
            super::ocr::has_package_identity(),
            "请从开始菜单打开 MSIX 版 ScreenTrace，再授权无边框截图"
        );
        let operation =
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
                .context("无法请求无边框截图权限")?;
        operation.SetCompleted(&AsyncOperationCompletedHandler::new(move |_, _| {
            wake();
            Ok(())
        }))?;
        Ok(Self(operation))
    }

    pub fn result(&self) -> Option<Result<()>> {
        match self.0.Status() {
            Ok(AsyncStatus::Started) => None,
            Ok(_) => Some(self.finish()),
            Err(error) => Some(Err(error.into())),
        }
    }

    fn finish(&self) -> Result<()> {
        match self.0.GetResults().context("无法读取 Windows 授权结果")? {
            AppCapabilityAccessStatus::Allowed => Ok(()),
            AppCapabilityAccessStatus::NotDeclaredByApp => bail!("请安装支持无边框截图的新版 MSIX"),
            _ => bail!("Windows 未授予无边框截图权限，采集时仍会显示系统边框"),
        }
    }
}
