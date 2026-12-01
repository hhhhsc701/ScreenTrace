use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use uuid::Uuid;

use crate::activity::{
    Activity, ActivityKey, OCR_LIMIT, Settings, TextStatus, clipped,
    default_sample_interval_seconds, utc_now,
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "windows", test))]
mod ocr_layout;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "macos")]
use macos as native;
#[cfg(target_os = "windows")]
use windows as native;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureState {
    Paused,
    Idle,
    Locked,
    Skipped,
    #[cfg(target_os = "windows")]
    OcrPackageRequired,
    #[cfg(target_os = "windows")]
    OcrLanguageRequired,
    Active(TextStatus),
}

impl CaptureState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Paused => "记录已暂停",
            Self::Idle => "空闲时暂停采集",
            Self::Locked => "等待桌面解锁",
            Self::Skipped => "等待可记录的窗口",
            #[cfg(target_os = "windows")]
            Self::OcrPackageRequired => "请从开始菜单打开 MSIX 版 ScreenTrace",
            #[cfg(target_os = "windows")]
            Self::OcrLanguageRequired => "请安装 Windows 中文或英文 OCR 语言功能",
            Self::Active(TextStatus::Ready | TextStatus::NoText) => "正在记录",
            Self::Active(status) => status.label(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Foreground<H> {
    pub handle: Option<H>,
    pub app_id: String,
    pub app_name: String,
    pub title: Option<String>,
}

pub struct Recognition {
    pub title: Option<String>,
    pub text: Option<String>,
    pub state: CaptureState,
}

impl Recognition {
    fn status(status: TextStatus) -> Self {
        Self {
            title: None,
            text: None,
            state: CaptureState::Active(status),
        }
    }

    fn text(text: String, title: Option<String>) -> Self {
        let text = clipped(&text, OCR_LIMIT);
        let status = if text.is_empty() {
            TextStatus::NoText
        } else {
            TextStatus::Ready
        };
        Self {
            title,
            text: (!text.is_empty()).then_some(text),
            state: CaptureState::Active(status),
        }
    }
}

#[derive(Clone)]
struct Policy {
    enabled: bool,
    excluded: HashSet<String>,
    sample_interval_seconds: NonZeroU32,
    generation: u64,
    stopped: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: false,
            excluded: HashSet::new(),
            sample_interval_seconds: default_sample_interval_seconds(),
            generation: 0,
            stopped: false,
        }
    }
}

impl Policy {
    fn wait_after(&self, elapsed: Duration) -> Duration {
        Duration::from_secs(self.sample_interval_seconds.get().into()).saturating_sub(elapsed)
    }
}

pub struct CaptureEvent {
    pub generation: u64,
    pub state: CaptureState,
    pub activity: Option<Activity>,
}

pub struct Control(Arc<(Mutex<Policy>, Condvar)>);
type Permit = Arc<dyn Fn() -> bool + Send + Sync>;

impl Control {
    pub fn configure(&self, settings: &Settings) {
        let mut policy = self.0.0.lock().unwrap();
        let scope_changed =
            policy.enabled != settings.recording || policy.excluded != settings.exclusions;
        if scope_changed {
            policy.enabled = settings.recording;
            policy.excluded.clone_from(&settings.exclusions);
            policy.generation = policy.generation.wrapping_add(1);
        }
        if scope_changed || policy.sample_interval_seconds != settings.sample_interval_seconds {
            policy.sample_interval_seconds = settings.sample_interval_seconds;
            self.0.1.notify_one();
        }
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.0.0.lock().unwrap().generation == generation
    }

    pub fn stop(&self) {
        let mut policy = self.0.0.lock().unwrap();
        policy.stopped = true;
        self.0.1.notify_one();
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn start(device_id: Uuid, emit: impl Fn(CaptureEvent) + Send + 'static) -> Result<Control> {
    let state = Arc::new((Mutex::new(Policy::default()), Condvar::new()));
    let config = state.clone();
    std::thread::Builder::new()
        .name("screentrace-capture".to_owned())
        .spawn(move || {
            let (lock, changed) = &*config;
            let mut last_sample_started = Instant::now();
            let mut seen = None;
            loop {
                let mut policy = lock.lock().unwrap();
                while !policy.stopped && seen == Some(policy.generation) {
                    if !policy.enabled {
                        policy = changed.wait(policy).unwrap();
                    } else {
                        let wait = policy.wait_after(last_sample_started.elapsed());
                        if wait.is_zero() {
                            break;
                        }
                        policy = changed.wait_timeout(policy, wait).unwrap().0;
                    }
                }
                if policy.stopped {
                    break;
                }
                let snapshot = policy.clone();
                drop(policy);
                let policy = snapshot;
                seen = Some(policy.generation);
                last_sample_started = Instant::now();
                let live = config.clone();
                let generation = policy.generation;
                let allowed: Permit = Arc::new(move || {
                    let current = live.0.lock().unwrap();
                    current.enabled && !current.stopped && current.generation == generation
                });
                let (status, activity) = if policy.enabled {
                    native::in_pool(|| sample(device_id, &policy, allowed))
                } else {
                    (CaptureState::Paused, None)
                };
                emit(CaptureEvent {
                    generation: policy.generation,
                    state: status,
                    activity,
                });
            }
        })?;
    Ok(Control(state))
}

fn sample(device_id: Uuid, policy: &Policy, allowed: Permit) -> (CaptureState, Option<Activity>) {
    if let Some(state) = native::inactive() {
        return (state, None);
    }
    let Some(window) = native::foreground() else {
        return (CaptureState::Skipped, None);
    };
    if policy.excluded.contains(&window.app_id) || !allowed() {
        return (CaptureState::Skipped, None);
    }
    let time_utc = utc_now();
    let result = native::recognize(&window, &allowed);
    if !allowed() {
        return (CaptureState::Paused, None);
    }
    if let Some(state) = native::inactive() {
        return (state, None);
    }
    let activity = Activity {
        key: ActivityKey {
            device_id,
            activity_id: Uuid::new_v4(),
        },
        time_utc,
        app_id: clipped(&window.app_id, 512),
        app_name: clipped(&window.app_name, 512),
        window_title: result
            .title
            .or(window.title)
            .map(|title| clipped(&title, 2048))
            .filter(|title| !title.is_empty()),
        ocr_text: result.text,
        text_status: match result.state {
            CaptureState::Active(status) => status,
            _ => TextStatus::OcrFailed,
        },
    };
    (result.state, Some(activity))
}

#[cfg(target_os = "macos")]
pub use macos::{has_permission, request_permission};
#[cfg(target_os = "windows")]
pub use windows::BorderlessRequest;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_changes_reschedule_without_invalidating_the_current_sample() {
        let control = Control(Arc::new((Mutex::new(Policy::default()), Condvar::new())));
        let mut settings = Settings {
            recording: true,
            ..Settings::default()
        };
        control.configure(&settings);
        let generation = control.0.0.lock().unwrap().generation;
        let elapsed = Duration::from_secs(20);

        settings.sample_interval_seconds = NonZeroU32::new(10).unwrap();
        control.configure(&settings);
        assert!(control.is_current(generation));
        assert_eq!(
            control.0.0.lock().unwrap().wait_after(elapsed),
            Duration::ZERO
        );

        settings.sample_interval_seconds = NonZeroU32::new(60).unwrap();
        control.configure(&settings);
        assert!(control.is_current(generation));
        assert_eq!(
            control.0.0.lock().unwrap().wait_after(elapsed),
            Duration::from_secs(40)
        );

        settings.recording = false;
        control.configure(&settings);
        assert!(!control.is_current(generation));
    }
}
