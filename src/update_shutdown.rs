use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::thread::{self, JoinHandle};

use anyhow::Result;
use cpui::AppHandle;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::core::HSTRING;

pub struct Listener {
    event: OwnedHandle,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub fn start(app: AppHandle) -> Result<Self> {
        let name = HSTRING::from(format!(
            r"Local\ScreenTrace.UpdateShutdown.{}",
            std::process::id()
        ));
        let event = unsafe { CreateEventW(None, false, false, &name) }?;
        // CreateEventW gives ownership of this handle to the caller.
        let event = unsafe { OwnedHandle::from_raw_handle(event.0) };
        let wait_event = event.try_clone()?;
        let thread = thread::Builder::new()
            .name("screentrace-update-shutdown".to_owned())
            .spawn(move || {
                if unsafe { WaitForSingleObject(HANDLE(wait_event.as_raw_handle()), INFINITE) }
                    == WAIT_OBJECT_0
                {
                    app.quit();
                }
            })?;
        Ok(Self {
            event,
            thread: Some(thread),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // Release the waiter when the app exits through the tray or another route.
        if unsafe { SetEvent(HANDLE(self.event.as_raw_handle())) }.is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}
