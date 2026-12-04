use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use uuid::Uuid;

use crate::activity::{
    Activity, ActivityKey, AutoSchedule, Dates, Device, Provider, Settings, local_time, utc_now,
};
use crate::capture::{self, CaptureEvent, CaptureState};
use crate::reports::{
    self, Archive, Cloud, Evidence, REPORT_GENERATING, Report, ReportEntryChange, ReportRange,
    ReportRequest,
};
use crate::store::Store;

pub struct Configuration {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub daily_time: String,
    pub auto: bool,
}

#[derive(Clone)]
pub struct Snapshot {
    pub device: Device,
    pub devices: Vec<Device>,
    pub applications: Vec<(String, String)>,
    pub settings: Settings,
    pub has_key: bool,
}

#[derive(Clone)]
pub struct Preview {
    pub id: Uuid,
    pub dates: Dates,
    pub devices: Vec<Uuid>,
    pub cutoff: DateTime<Utc>,
    pub endpoint: String,
    pub evidence: Arc<Vec<Evidence>>,
}

pub enum Command {
    SetRecording(bool),
    SetSampleInterval(NonZeroU32),
    SetExclusion(String, bool),
    Configure(Configuration),
    Timeline {
        request: u64,
        dates: Dates,
        devices: Vec<Uuid>,
        offset: usize,
    },
    Detail(ActivityKey),
    Prepare {
        dates: Dates,
        devices: Vec<Uuid>,
    },
    Generate {
        preview: Uuid,
        omitted: HashSet<ActivityKey>,
    },
    Retry,
    ClearCredential,
    ExportActivities {
        dates: Dates,
        path: PathBuf,
    },
    ImportActivities(PathBuf),
    ExportMarkdown {
        report: Uuid,
        path: PathBuf,
    },
    ChangeReportEntry {
        report: Report,
        index: usize,
        change: ReportEntryChange,
    },
    Delete {
        dates: Option<Dates>,
        devices: Vec<Uuid>,
    },
    Shutdown,
}

pub enum Update {
    View(Snapshot),
    Capture(CaptureState),
    Recorded,
    Timeline {
        request: u64,
        rows: Vec<Activity>,
    },
    Detail(Option<Activity>),
    Preview(Option<Preview>),
    ReportList {
        reports: Vec<Report>,
        select: Option<Uuid>,
    },
    ReportEntryChanged(Result<Report, String>),
    ReportJob {
        running: Option<ReportRange>,
        retry: bool,
    },
    Notice(String),
    Error(String),
    Fatal(String),
}

enum Message {
    Command(Command),
    Capture(CaptureEvent),
    Generated(Uuid, Result<(Report, Vec<Archive>)>),
}

#[derive(Clone)]
pub struct Actions(mpsc::Sender<Message>);

impl Actions {
    pub fn send(&self, command: Command) {
        let _ = self.0.send(Message::Command(command));
    }
}

pub type WakeSlot = Arc<Mutex<Option<cpui::AppHandle>>>;

struct Updates {
    sender: mpsc::Sender<Update>,
    wake: WakeSlot,
}

impl Updates {
    fn send(&self, update: Update) {
        if self.sender.send(update).is_ok()
            && let Some(handle) = &*self.wake.lock().unwrap()
        {
            handle.wake();
        }
    }
}

pub fn start() -> Result<(Actions, mpsc::Receiver<Update>, WakeSlot, JoinHandle<()>)> {
    let (sender, messages) = mpsc::channel();
    let (updates, receiver) = mpsc::channel();
    let wake = WakeSlot::default();
    let actions = Actions(sender.clone());
    let updates = Updates {
        sender: updates,
        wake: wake.clone(),
    };
    let thread = std::thread::Builder::new()
        .name("screentrace-storage".to_owned())
        .spawn(move || {
            let result = Worker::new(sender, &updates).and_then(|worker| worker.run(messages));
            if let Err(error) = result {
                updates.send(Update::Fatal(format!("{error:#}")));
            }
        })?;
    Ok((actions, receiver, wake, thread))
}

#[derive(Clone)]
enum Origin {
    Manual {
        preview: Uuid,
        omitted: HashSet<ActivityKey>,
    },
    Auto(NaiveDate),
}

struct Running {
    id: Uuid,
    range: ReportRange,
    origin: Origin,
    cancel: Arc<AtomicBool>,
}

struct Worker<'a> {
    store: Store,
    _instance: File,
    sender: mpsc::Sender<Message>,
    updates: &'a Updates,
    capture: capture::Control,
    preview: Option<Preview>,
    running: Option<Running>,
    failed: Option<Origin>,
    has_key: bool,
    known_apps: HashSet<String>,
}

impl<'a> Worker<'a> {
    fn new(sender: mpsc::Sender<Message>, updates: &'a Updates) -> Result<Self> {
        let dirs = directories::ProjectDirs::from("io", "ScreenTrace", "ScreenTrace")
            .context("找不到本机应用数据目录")?;
        let data = dirs.data_local_dir().to_path_buf();
        #[cfg(debug_assertions)]
        let data = std::env::var_os("SCREENTRACE_TEST_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or(data);
        std::fs::create_dir_all(&data).context("无法创建本机数据目录")?;
        let instance = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data.join("instance.lock"))?;
        instance
            .try_lock()
            .context("ScreenTrace 已在运行，或无法锁定本机活动数据库")?;
        let store = Store::open(&data.join("activity.sqlite3"))?;
        let sink = sender.clone();
        let capture = capture::start(store.device.id, move |event| {
            let _ = sink.send(Message::Capture(event));
        })?;
        capture.configure(&store.settings);
        let has_key = store
            .settings
            .provider
            .as_ref()
            .is_some_and(|provider| load_key(provider).is_ok());
        Ok(Self {
            store,
            _instance: instance,
            sender,
            updates,
            capture,
            preview: None,
            running: None,
            failed: None,
            has_key,
            known_apps: HashSet::new(),
        })
    }

    fn run(mut self, messages: mpsc::Receiver<Message>) -> Result<()> {
        self.publish_view()?;
        self.publish_reports(None)?;
        let mut next_check = Instant::now();
        loop {
            if Instant::now() >= next_check {
                let result = self.check_automatic(utc_now());
                self.report_error(result);
                next_check = Instant::now() + Duration::from_secs(5);
            }
            let result =
                match messages.recv_timeout(next_check.saturating_duration_since(Instant::now())) {
                    Ok(Message::Command(Command::Shutdown))
                    | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Ok(Message::Command(command)) => self.command(command),
                    Ok(Message::Capture(event)) => self.ingest(event),
                    Ok(Message::Generated(id, result)) => self.finish(id, result),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                };
            self.report_error(result);
        }
        if let Some(job) = self.running.take() {
            job.cancel.store(true, Ordering::Release);
        }
        self.capture.stop();
        Ok(())
    }

    fn report_error(&self, result: Result<()>) {
        if let Err(error) = result {
            self.updates.send(Update::Error(format!("{error:#}")));
        }
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::SetRecording(enabled) => {
                let mut settings = self.store.settings.clone();
                settings.recording = enabled;
                self.apply_settings(settings)?;
            }
            Command::SetSampleInterval(seconds) => {
                let mut settings = self.store.settings.clone();
                settings.sample_interval_seconds = seconds;
                self.apply_settings(settings)?;
                self.updates
                    .send(Update::Notice(format!("采集间隔已设为 {seconds} 秒")));
            }
            Command::SetExclusion(id, excluded) => {
                let id = id.trim().to_owned();
                ensure!(
                    !id.is_empty() && id.chars().count() <= 512,
                    "请输入应用标识"
                );
                let mut settings = self.store.settings.clone();
                if excluded {
                    settings.exclusions.insert(id);
                } else {
                    settings.exclusions.remove(&id);
                }
                self.apply_settings(settings)?;
            }
            Command::Configure(configuration) => self.configure(configuration)?,
            Command::Timeline {
                request,
                dates,
                devices,
                offset,
            } => {
                let rows = self.store.page(dates, &devices, offset)?;
                self.updates.send(Update::Timeline { request, rows });
            }
            Command::Detail(key) => self.updates.send(Update::Detail(self.store.activity(key)?)),
            Command::Prepare { dates, devices } => self.prepare(dates, devices)?,
            Command::Generate { preview, omitted } => self.manual(preview, omitted)?,
            Command::Retry => match self.failed.clone().context("当前没有需要重试的总结")?
            {
                Origin::Manual { preview, omitted } => self.manual(preview, omitted)?,
                Origin::Auto(date) => {
                    self.store.retry_auto(date)?;
                    self.check_automatic(utc_now())?;
                }
            },
            Command::ClearCredential => self.clear_key()?,
            Command::ExportActivities { dates, path } => {
                let count = self.store.export(dates, &path).context("导出活动失败")?;
                self.updates
                    .send(Update::Notice(format!("已导出 {count} 条本机活动")));
            }
            Command::ImportActivities(path) => {
                let count = self.store.import(&path).context("导入活动失败")?;
                self.publish_view()?;
                self.updates.send(Update::Recorded);
                self.updates
                    .send(Update::Notice(format!("已导入 {count} 条新活动")));
            }
            Command::ExportMarkdown { report, path } => {
                let report = self
                    .store
                    .reports()?
                    .into_iter()
                    .find(|item| item.id == report)
                    .context("这份总结已被更新或删除")?;
                let parent = path.parent().context("请选择导出目录")?;
                let mut temp = tempfile::NamedTempFile::new_in(parent)?;
                temp.write_all(report.markdown().as_bytes())?;
                temp.persist(path).context("无法保存 Markdown 文件")?;
                self.updates
                    .send(Update::Notice("已导出 Markdown".to_owned()));
            }
            Command::ChangeReportEntry {
                report,
                index,
                change,
            } => {
                let notice = match &change {
                    ReportEntryChange::Edit { .. } => "已保存总结条目",
                    ReportEntryChange::Delete => "已删除总结条目",
                };
                let result = self.change_report_entry(&report, index, change);
                let saved = result.is_ok();
                self.updates.send(Update::ReportEntryChanged(
                    result.map_err(|error| format!("{error:#}")),
                ));
                if saved {
                    self.updates.send(Update::Notice(notice.to_owned()));
                }
            }
            Command::Delete { dates, devices } => {
                ensure!(!devices.is_empty(), "请选择要清理的设备");
                self.invalidate_preview();
                let count = self.store.delete(dates, &devices)?;
                self.publish_view()?;
                self.publish_reports(None)?;
                self.updates.send(Update::Detail(None));
                self.updates.send(Update::Recorded);
                self.updates.send(Update::Notice(format!(
                    "已删除 {count} 条活动及相关归档和总结"
                )));
            }
            Command::Shutdown => {}
        }
        Ok(())
    }

    fn change_report_entry(
        &mut self,
        report: &Report,
        index: usize,
        change: ReportEntryChange,
    ) -> Result<Report> {
        ensure!(
            !self
                .running
                .as_ref()
                .is_some_and(|job| job.range.matches(report)),
            "{REPORT_GENERATING}"
        );
        self.store.change_report_entry(report, index, change)
    }

    fn apply_settings(&mut self, settings: Settings) -> Result<()> {
        let provider_changed = settings.provider != self.store.settings.provider;
        if provider_changed || settings.exclusions != self.store.settings.exclusions {
            self.invalidate_preview();
        } else if settings.auto.is_none()
            && self
                .running
                .as_ref()
                .is_some_and(|job| matches!(job.origin, Origin::Auto(_)))
        {
            self.running
                .as_ref()
                .unwrap()
                .cancel
                .store(true, Ordering::Release);
        }
        self.store.set_settings(settings)?;
        self.capture.configure(&self.store.settings);
        self.publish_view()
    }

    fn publish_view(&mut self) -> Result<()> {
        let applications = self.store.applications()?;
        self.known_apps = applications.iter().map(|(id, _)| id.clone()).collect();
        self.updates.send(Update::View(Snapshot {
            device: self.store.device.clone(),
            devices: self.store.devices()?,
            applications,
            settings: self.store.settings.clone(),
            has_key: self.has_key,
        }));
        Ok(())
    }

    fn publish_reports(&self, select: Option<Uuid>) -> Result<()> {
        self.updates.send(Update::ReportList {
            reports: self.store.reports()?,
            select,
        });
        Ok(())
    }

    fn configure(&mut self, input: Configuration) -> Result<()> {
        let mut settings = self.store.settings.clone();
        settings.daily_time = NaiveTime::parse_from_str(input.daily_time.trim(), "%H:%M")
            .context("日报时间请使用 HH:MM，例如 18:00")?;
        let config = if input.base_url.trim().is_empty() && input.model.trim().is_empty() {
            ensure!(input.api_key.trim().is_empty(), "请先填写接口地址和模型名");
            None
        } else {
            Some(reports::provider(&input.base_url, &input.model)?)
        };
        if let Some(provider) = &config
            && !input.api_key.trim().is_empty()
        {
            credential(provider)?
                .set_password(input.api_key.trim())
                .context("无法保存系统凭据")?;
        }
        self.has_key = config.as_ref().is_some_and(|provider| {
            if !input.api_key.trim().is_empty() {
                true
            } else {
                load_key(provider).is_ok()
            }
        });
        if input.auto {
            ensure!(self.has_key, "启用定时日报前请保存 API 密钥");
            if settings.auto.is_none() || settings.provider != config {
                settings.auto = Some(AutoSchedule {
                    enabled_from: utc_now().with_timezone(&settings.timezone).date_naive(),
                });
            }
        } else {
            settings.auto = None;
        }
        settings.provider = config;
        self.apply_settings(settings)?;
        self.updates.send(Update::Notice("设置已保存".to_owned()));
        Ok(())
    }

    fn clear_key(&mut self) -> Result<()> {
        let mut settings = self.store.settings.clone();
        if let Some(config) = &settings.provider {
            match credential(config)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => {}
                Err(error) => return Err(error).context("无法删除系统凭据"),
            }
        }
        self.has_key = false;
        settings.auto = None;
        self.invalidate_preview();
        self.apply_settings(settings)?;
        self.updates
            .send(Update::Notice("API 密钥已删除，定时日报已停用".to_owned()));
        Ok(())
    }

    fn ingest(&mut self, event: CaptureEvent) -> Result<()> {
        if !self.capture.is_current(event.generation) {
            return Ok(());
        }
        self.updates.send(Update::Capture(event.state));
        if let Some(activity) = event.activity
            && self.store.settings.recording
            && !self.store.settings.exclusions.contains(&activity.app_id)
        {
            self.store.record(&activity)?;
            if self.known_apps.insert(activity.app_id.clone()) {
                self.publish_view()?;
            }
            self.updates.send(Update::Recorded);
        }
        Ok(())
    }

    fn invalidate_preview(&mut self) {
        self.preview = None;
        self.failed = None;
        if let Some(job) = &self.running {
            job.cancel.store(true, Ordering::Release);
        }
        self.updates.send(Update::Preview(None));
        self.job_update();
    }

    fn prepare(&mut self, dates: Dates, mut devices: Vec<Uuid>) -> Result<()> {
        devices.sort_unstable();
        devices.dedup();
        ensure!(!devices.is_empty(), "请至少选择一台设备");
        let cutoff = utc_now().min(dates.bounds(self.store.settings.timezone)?.1);
        let rows = self.store.report_activities(dates, &devices, cutoff)?;
        self.failed = None;
        self.job_update();
        let preview = Preview {
            id: Uuid::new_v4(),
            dates,
            devices,
            cutoff,
            endpoint: self
                .store
                .settings
                .provider
                .as_ref()
                .map(|provider| provider.base_url.clone())
                .unwrap_or_default(),
            evidence: Arc::new(reports::evidence(rows, self.store.settings.timezone)),
        };
        self.preview = Some(preview.clone());
        self.updates.send(Update::Preview(Some(preview)));
        Ok(())
    }

    fn manual(&mut self, id: Uuid, omitted: HashSet<ActivityKey>) -> Result<()> {
        ensure!(self.running.is_none(), "正在生成另一份总结");
        let preview = self
            .preview
            .as_ref()
            .filter(|preview| preview.id == id)
            .context("预览已失效，请重新准备")?;
        let evidence: Vec<_> = preview
            .evidence
            .iter()
            .filter(|entry| !omitted.contains(&entry.key))
            .cloned()
            .collect();
        if evidence.is_empty() {
            self.updates
                .send(Update::Notice("所选范围没有可用活动".to_owned()));
            return Ok(());
        }
        self.launch(
            preview.dates,
            preview.devices.clone(),
            preview.cutoff,
            evidence,
            Origin::Manual {
                preview: id,
                omitted,
            },
        )
    }

    fn check_automatic(&mut self, now: DateTime<Utc>) -> Result<()> {
        if self.running.is_some() {
            return Ok(());
        }
        let settings = &self.store.settings;
        let Some((first, last)) = due_dates(settings, now)? else {
            return Ok(());
        };
        let Some(day) = self.store.due_day(first, last, now)? else {
            return Ok(());
        };
        let dates = Dates::day(day);
        let devices = vec![self.store.device.id];
        let cutoff = now.min(dates.bounds(self.store.settings.timezone)?.1);
        let rows = self.store.report_activities(dates, &devices, cutoff)?;
        let evidence = reports::evidence(rows, self.store.settings.timezone);
        if evidence.is_empty() {
            return Ok(());
        }
        let origin = Origin::Auto(day);
        if let Err(error) = self.launch(dates, devices, cutoff, evidence, origin.clone()) {
            self.auto_failure(day, now)?;
            self.failed = Some(origin);
            self.job_update();
            return Err(error);
        }
        Ok(())
    }

    fn launch(
        &mut self,
        dates: Dates,
        devices: Vec<Uuid>,
        cutoff: DateTime<Utc>,
        evidence: Vec<Evidence>,
        origin: Origin,
    ) -> Result<()> {
        let provider = self
            .store
            .settings
            .provider
            .as_ref()
            .context("请先在设置中填写模型接口")?;
        let api_key = load_key(provider)?;
        let client = Cloud::new(provider, api_key)?;
        let days = reports::days(provider, evidence, |key| self.store.archive(key))?;
        let id = Uuid::new_v4();
        let range = ReportRange {
            dates,
            devices: devices.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let done = self.sender.clone();
        let cancelled = cancel.clone();
        std::thread::Builder::new()
            .name("screentrace-report".to_owned())
            .spawn(move || {
                let result = reports::generate(
                    &client,
                    ReportRequest {
                        dates,
                        devices,
                        cutoff,
                        days,
                    },
                    &cancelled,
                );
                let _ = done.send(Message::Generated(id, result));
            })?;
        self.running = Some(Running {
            id,
            range,
            origin,
            cancel,
        });
        self.failed = None;
        self.job_update();
        Ok(())
    }

    fn finish(&mut self, id: Uuid, result: Result<(Report, Vec<Archive>)>) -> Result<()> {
        if self.running.as_ref().is_none_or(|job| job.id != id) {
            return Ok(());
        }
        let running = self.running.take().unwrap();
        if running.cancel.load(Ordering::Acquire) {
            self.job_update();
            return Ok(());
        }
        let auto_day = if let Origin::Auto(day) = running.origin {
            Some(day)
        } else {
            None
        };
        let result = result.and_then(|(report, archives)| {
            self.store.save_report(&report, &archives, auto_day)?;
            Ok(report.id)
        });
        match result {
            Ok(id) => {
                let publication = self.publish_reports(auto_day.is_none().then_some(id));
                self.job_update();
                publication?;
                self.updates.send(Update::Notice("总结已生成".to_owned()));
                Ok(())
            }
            Err(error) => {
                self.failed = Some(running.origin);
                self.job_update();
                if let Some(day) = auto_day {
                    self.auto_failure(day, utc_now())?;
                }
                Err(error).context("总结生成失败")
            }
        }
    }

    fn job_update(&self) {
        self.updates.send(Update::ReportJob {
            running: self.running.as_ref().map(|job| job.range.clone()),
            retry: self.failed.is_some(),
        });
    }

    fn auto_failure(&self, day: NaiveDate, now: DateTime<Utc>) -> Result<()> {
        self.store
            .auto_failed(day, now + chrono::Duration::minutes(15))
    }
}

fn due_dates(settings: &Settings, now: DateTime<Utc>) -> Result<Option<(NaiveDate, NaiveDate)>> {
    let Some(enabled) = settings.auto else {
        return Ok(None);
    };
    let today = now.with_timezone(&settings.timezone).date_naive();
    let due = local_time(settings.timezone, today.and_time(settings.daily_time))?;
    let last = if now >= due {
        today
    } else {
        today.pred_opt().context("日报日期超出范围")?
    };
    Ok((last >= enabled.enabled_from).then_some((enabled.enabled_from, last)))
}

fn credential(config: &Provider) -> Result<keyring::Entry> {
    use sha2::{Digest, Sha256};
    let account = format!("api-{:x}", Sha256::digest(config.base_url.as_bytes()));
    keyring::Entry::new("io.screentrace.desktop", &account).context("无法访问系统凭据")
}

fn load_key(config: &Provider) -> Result<String> {
    credential(config)?
        .get_password()
        .map_err(|error| match error {
            keyring::Error::NoEntry => anyhow::anyhow!("请先在设置中保存 API 密钥"),
            _ => anyhow::anyhow!("无法读取系统凭据"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::TextStatus;
    use crate::reports::{Category, Fact};

    #[test]
    fn report_changes_are_blocked_only_for_the_running_range_and_return_the_saved_report() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("activity.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let dates = Dates::day("2026-11-30".parse().unwrap());
        let now = utc_now();
        let report = Report {
            id: Uuid::new_v4(),
            dates,
            devices: vec![store.device.id],
            cutoff: now,
            generated_at: now,
            facts: vec![Fact {
                category: Category::Task,
                project: "项目".to_owned(),
                text: "原正文".to_owned(),
                sources: Vec::new(),
            }],
            sources: Vec::new(),
        };
        let other_device = Report {
            id: Uuid::new_v4(),
            devices: vec![Uuid::new_v4()],
            ..report.clone()
        };
        let unreadable = Report {
            id: Uuid::new_v4(),
            dates: Dates::day("2026-11-29".parse().unwrap()),
            ..report.clone()
        };
        for report in [&report, &other_device, &unreadable] {
            store.save_report(report, &[], None).unwrap();
        }
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE reports SET body = 'invalid json' WHERE id = ?1",
                [unreadable.id.to_string()],
            )
            .unwrap();
        assert!(store.reports().is_err());

        let (sender, _messages) = mpsc::channel();
        let (updates, receiver) = mpsc::channel();
        let updates = Updates {
            sender: updates,
            wake: WakeSlot::default(),
        };
        let capture = capture::start(store.device.id, |_| {}).unwrap();
        let job_id = Uuid::new_v4();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut worker = Worker {
            store,
            _instance: tempfile::tempfile().unwrap(),
            sender,
            updates: &updates,
            capture,
            preview: None,
            running: Some(Running {
                id: job_id,
                range: ReportRange {
                    dates,
                    devices: report.devices.clone(),
                },
                origin: Origin::Auto(dates.first),
                cancel: cancel.clone(),
            }),
            failed: None,
            has_key: false,
            known_apps: HashSet::new(),
        };
        let change = |report: &Report, change| Command::ChangeReportEntry {
            report: report.clone(),
            index: 0,
            change,
        };
        worker
            .command(change(&report, ReportEntryChange::Delete))
            .unwrap();
        assert!(
            matches!(receiver.try_recv(), Ok(Update::ReportEntryChanged(Err(error))) if error == REPORT_GENERATING)
        );

        worker
            .command(change(
                &other_device,
                ReportEntryChange::Edit {
                    project: "项目".to_owned(),
                    text: "已保存正文".to_owned(),
                },
            ))
            .unwrap();
        let Update::ReportEntryChanged(Ok(saved)) = receiver.try_recv().unwrap() else {
            panic!("编辑成功后应返回已保存的总结");
        };
        assert_eq!(saved.id, other_device.id);
        assert_eq!(saved.facts[0].text, "已保存正文");
        assert!(matches!(receiver.try_recv(), Ok(Update::Notice(_))));
        assert!(
            worker
                .store
                .change_report_entry(&other_device, 0, ReportEntryChange::Delete)
                .is_err()
        );

        cancel.store(true, Ordering::Release);
        worker
            .finish(job_id, Err(anyhow::anyhow!("生成已取消")))
            .unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(Update::ReportJob { running: None, .. })
        ));
        worker
            .command(change(&report, ReportEntryChange::Delete))
            .unwrap();
        assert!(
            matches!(receiver.try_recv(), Ok(Update::ReportEntryChanged(Ok(saved))) if saved.id == report.id && saved.facts.is_empty())
        );
    }

    #[test]
    fn wakes_before_cutoff_pick_missed_dates_and_auto_uses_only_local_records() {
        let mut store = crate::store::in_memory();
        let mut settings = store.settings.clone();
        settings.timezone = chrono_tz::Asia::Shanghai;
        settings.auto = Some(AutoSchedule {
            enabled_from: "2026-11-28".parse().unwrap(),
        });
        store.set_settings(settings).unwrap();
        let sample = |device: Uuid, time: &str| Activity {
            key: ActivityKey {
                device_id: device,
                activity_id: Uuid::new_v4(),
            },
            time_utc: time.parse().unwrap(),
            app_id: "editor".to_owned(),
            app_name: "编辑器".to_owned(),
            window_title: None,
            ocr_text: None,
            text_status: TextStatus::NoText,
        };
        let mut remote = crate::store::in_memory();
        let mut remote_settings = remote.settings.clone();
        remote_settings.timezone = chrono_tz::Asia::Shanghai;
        remote.set_settings(remote_settings).unwrap();
        remote
            .record(&sample(remote.device.id, "2026-11-28T08:30:00Z"))
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("remote.jsonl");
        remote
            .export(Dates::day("2026-11-28".parse().unwrap()), &path)
            .unwrap();
        store.import(&path).unwrap();
        store
            .record(&sample(store.device.id, "2026-11-29T08:30:00Z"))
            .unwrap();
        store
            .record(&sample(store.device.id, "2026-11-30T10:05:00Z"))
            .unwrap();
        let now = "2026-11-30T09:30:00Z".parse().unwrap();
        let (start, end) = due_dates(&store.settings, now).unwrap().unwrap();
        assert_eq!(end.to_string(), "2026-11-29");
        assert_eq!(store.due_day(start, end, now).unwrap(), Some(end));
        let range = Dates {
            first: start,
            last: "2026-11-30".parse().unwrap(),
        };
        assert_eq!(
            store
                .report_activities(range, &[store.device.id, remote.device.id], now)
                .unwrap()
                .len(),
            2
        );
        store
            .auto_failed(end, now + chrono::Duration::minutes(15))
            .unwrap();
        assert_eq!(store.due_day(start, end, now).unwrap(), None);
        store.retry_auto(end).unwrap();
        assert_eq!(store.due_day(start, end, now).unwrap(), Some(end));
    }
}
