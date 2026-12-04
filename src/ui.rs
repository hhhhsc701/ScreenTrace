use std::collections::HashSet;
use std::io::Cursor;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

use anyhow::{Result, anyhow, ensure};
use chrono::{Datelike, NaiveDate, Utc};
use cpui::{App, AppHandle, Date, FileDialog, Locale, Options, Ui, Window};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use uuid::Uuid;

use crate::activity::{Activity, ActivityKey, Dates, Device, clipped};
#[cfg(target_os = "windows")]
use crate::capture::BorderlessRequest;
use crate::capture::CaptureState;
use crate::reports::{
    Category, EMPTY_REPORT, REPORT_GENERATING, Report, ReportEntryChange, ReportRange,
};
use crate::store::PAGE_SIZE;
use crate::worker::{self, Actions, Command, Configuration, Preview, Snapshot, Update, WakeSlot};

const FILE_DIALOG: &str = "screen-trace-file";
const DELETE_DIALOG: &str = "screen-trace-delete";
const EDIT_REPORT_ENTRY_DIALOG: &str = "screen-trace-edit-report-entry";
const DELETE_REPORT_ENTRY_DIALOG: &str = "screen-trace-delete-report-entry";
#[cfg(target_os = "windows")]
const WINDOWS_ICON: &[u8] = include_bytes!("../packaging/msix/Assets/Square44x44Logo.png");

cpui::actions! {
    enum WindowAction {
        Close = "close-window",
    }
}

pub fn run() -> Result<()> {
    let (actions, updates, wake, worker) = worker::start()?;
    cpui::run(
        window_options(),
        Desktop::new(actions, updates, wake, worker),
    )
    .map_err(|error| anyhow!("{error}"))
}

fn window_options() -> Options {
    let options = Options::new("ScreenTrace")
        .size(1120, 760)
        .min_size(864, 570)
        .locale(Locale::for_language("zh-CN").unwrap_or_else(Locale::system))
        .keymap(cpui::Keymap::new().bind("mod-w", WindowAction::Close));
    #[cfg(target_os = "windows")]
    if let Ok(icon) = cpui::Bitmap::from_png(WINDOWS_ICON) {
        return options.icon(icon);
    }
    options
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Tab {
    Timeline,
    Reports,
    Settings,
}

#[derive(Default)]
struct Filter {
    dates: Option<(Date, Date)>,
    devices: HashSet<Uuid>,
}

impl Filter {
    fn request(&self) -> Option<(Dates, Vec<Uuid>)> {
        let (start, end) = self.dates?;
        Some((
            Dates {
                first: to_naive(start),
                last: to_naive(end),
            },
            self.devices.iter().copied().collect(),
        ))
    }
}

enum FileAction {
    Import,
    Export(Dates),
    Report(Uuid),
}

struct ReportEntryEditor {
    report: Report,
    index: usize,
    project: String,
    text: String,
    error: Option<String>,
}

struct Desktop {
    actions: Actions,
    updates: mpsc::Receiver<Update>,
    wake: WakeSlot,
    worker: Option<JoinHandle<()>>,
    #[cfg(target_os = "windows")]
    update_shutdown: Option<crate::update_shutdown::Listener>,
    tray: Option<Tray>,
    snapshot: Option<Snapshot>,
    tab: Tab,
    state: CaptureState,
    timeline: Filter,
    page: usize,
    request: u64,
    rows: Vec<Activity>,
    more: bool,
    detail: Option<Activity>,
    summary: Filter,
    preview: Option<Preview>,
    review: usize,
    omitted: HashSet<ActivityKey>,
    reports: Vec<Report>,
    selected_report: Option<Uuid>,
    report_editor: Option<ReportEntryEditor>,
    delete_report_entry: Option<(Report, usize)>,
    saving_report_entry: bool,
    generating: Option<ReportRange>,
    retry: bool,
    configuration: Configuration,
    sample_interval_input: String,
    exclusion: String,
    message: Option<(String, bool)>,
    #[cfg(target_os = "windows")]
    borderless_request: Option<BorderlessRequest>,
    fatal: Option<String>,
    dialog: Option<FileAction>,
    delete: Option<(Option<Dates>, Vec<Uuid>)>,
}

impl Desktop {
    fn new(
        actions: Actions,
        updates: mpsc::Receiver<Update>,
        wake: WakeSlot,
        worker: JoinHandle<()>,
    ) -> Self {
        Self {
            actions,
            updates,
            wake,
            worker: Some(worker),
            #[cfg(target_os = "windows")]
            update_shutdown: None,
            tray: None,
            snapshot: None,
            tab: Tab::Timeline,
            state: CaptureState::Paused,
            timeline: Filter::default(),
            page: 0,
            request: 0,
            rows: Vec::new(),
            more: false,
            detail: None,
            summary: Filter::default(),
            preview: None,
            review: 0,
            omitted: HashSet::new(),
            reports: Vec::new(),
            selected_report: None,
            report_editor: None,
            delete_report_entry: None,
            saving_report_entry: false,
            generating: None,
            retry: false,
            configuration: Configuration {
                base_url: String::new(),
                model: String::new(),
                api_key: String::new(),
                daily_time: "18:00".to_owned(),
                auto: false,
            },
            sample_interval_input: String::new(),
            exclusion: String::new(),
            message: None,
            #[cfg(target_os = "windows")]
            borderless_request: None,
            fatal: None,
            dialog: None,
            delete: None,
        }
    }

    fn shutdown(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.actions.send(Command::Shutdown);
            let _ = worker.join();
        }
    }

    fn drain(&mut self) {
        let mut refresh = false;
        while let Ok(update) = self.updates.try_recv() {
            match update {
                Update::View(snapshot) => {
                    if self.snapshot.is_none() {
                        let today = today(&snapshot);
                        self.timeline.dates = Some((today, today));
                        self.summary.dates = Some((today, today));
                        self.timeline.devices.insert(snapshot.device.id);
                        self.summary.devices.insert(snapshot.device.id);
                        self.sample_interval_input =
                            snapshot.settings.sample_interval_seconds.to_string();
                        refresh = true;
                    }
                    self.timeline
                        .devices
                        .retain(|id| snapshot.devices.iter().any(|device| device.id == *id));
                    self.summary
                        .devices
                        .retain(|id| snapshot.devices.iter().any(|device| device.id == *id));
                    if self.snapshot.as_ref().is_none_or(|old| {
                        old.settings.provider != snapshot.settings.provider
                            || old.settings.daily_time != snapshot.settings.daily_time
                            || old.settings.auto != snapshot.settings.auto
                    }) {
                        self.configuration.base_url = snapshot
                            .settings
                            .provider
                            .as_ref()
                            .map(|provider| provider.base_url.clone())
                            .unwrap_or_default();
                        self.configuration.model = snapshot
                            .settings
                            .provider
                            .as_ref()
                            .map(|provider| provider.model.clone())
                            .unwrap_or_default();
                        self.configuration.daily_time =
                            snapshot.settings.daily_time.format("%H:%M").to_string();
                        self.configuration.auto = snapshot.settings.auto.is_some();
                    }
                    self.snapshot = Some(snapshot);
                }
                Update::Capture(state) => self.state = state,
                Update::Recorded => refresh |= self.page == 0,
                Update::Timeline { request, mut rows } if request == self.request => {
                    self.more = rows.len() > PAGE_SIZE;
                    rows.truncate(PAGE_SIZE);
                    self.rows = rows;
                }
                Update::Timeline { .. } => {}
                Update::Detail(detail) => self.detail = detail,
                Update::Preview(preview) => {
                    self.preview = preview;
                    self.omitted.clear();
                    self.review = 0;
                }
                Update::ReportList { reports, select } => {
                    self.reports = reports;
                    self.selected_report = select
                        .or(self
                            .selected_report
                            .filter(|id| self.reports.iter().any(|report| report.id == *id)))
                        .or_else(|| self.reports.first().map(|report| report.id));
                    if select.is_some() {
                        self.preview = None;
                        self.detail = None;
                    }
                }
                Update::ReportEntryChanged(result) => {
                    self.saving_report_entry = false;
                    match result {
                        Ok(report) => {
                            if let Some(current) = self
                                .reports
                                .iter_mut()
                                .find(|current| current.id == report.id)
                            {
                                *current = report;
                            }
                            self.report_editor = None;
                        }
                        Err(error) => {
                            if let Some(editor) = &mut self.report_editor {
                                editor.error = Some(error);
                            } else {
                                self.message = Some((error, true));
                            }
                        }
                    }
                }
                Update::ReportJob { running, retry } => {
                    self.generating = running;
                    self.retry = retry;
                }
                Update::Notice(message) => self.message = Some((message, false)),
                Update::Error(error) => self.message = Some((error, true)),
                Update::Fatal(error) => self.fatal = Some(error),
            }
        }
        if refresh {
            self.refresh();
        }
        #[cfg(target_os = "windows")]
        if let Some(result) = self
            .borderless_request
            .as_ref()
            .and_then(BorderlessRequest::result)
        {
            self.borderless_request = None;
            self.message = Some(match result {
                Ok(()) => ("Windows 已授权无边框截图".to_owned(), false),
                Err(error) => (format!("{error:#}"), true),
            });
        }
        if let Some(tray) = &self.tray {
            let recording = self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.settings.recording);
            tray.start
                .set_enabled(self.snapshot.is_some() && !recording);
            tray.pause.set_enabled(recording);
            let _ = tray
                .icon
                .set_tooltip(Some(format!("ScreenTrace · {}", self.state.label())));
        }
    }

    fn refresh(&mut self) {
        self.request = self.request.wrapping_add(1);
        if let Some((dates, devices)) = self.timeline.request() {
            self.actions.send(Command::Timeline {
                request: self.request,
                dates,
                devices,
                offset: self.page * PAGE_SIZE,
            });
        } else {
            self.rows.clear();
            self.more = false;
        }
    }

    fn open_file(&mut self, ui: &mut Ui<'_>, action: FileAction, dialog: FileDialog) {
        self.dialog = Some(action);
        ui.show_file_dialog(FILE_DIALOG, dialog);
    }

    fn file_result(&mut self, ui: &Ui<'_>) {
        if let Some(paths) = ui.file_dialog_result(FILE_DIALOG)
            && let Some(action) = self.dialog.take()
            && let Some(path) = paths.first().cloned()
        {
            self.actions.send(match action {
                FileAction::Import => Command::ImportActivities(path),
                FileAction::Export(dates) => Command::ExportActivities { dates, path },
                FileAction::Report(report) => Command::ExportMarkdown { report, path },
            });
        }
    }

    fn navigation(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot) {
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(16)
            .children(|ui| {
                ui.row().items_center().gap(26).children(|ui| {
                    ui.heading("ScreenTrace");
                    ui.row().items_center().gap(4).children(|ui| {
                        for (tab, label) in [
                            (Tab::Timeline, "活动"),
                            (Tab::Reports, "总结"),
                            (Tab::Settings, "设置"),
                        ] {
                            let button = ui.button(label).small();
                            let clicked = if self.tab == tab {
                                button.outline().clicked()
                            } else {
                                button.ghost().clicked()
                            };
                            if clicked {
                                self.tab = tab;
                                self.detail = None;
                            }
                        }
                    });
                });
                ui.row().items_center().gap(10).children(|ui| {
                    let capture_label =
                        if snapshot.settings.recording && self.state == CaptureState::Paused {
                            "准备采集"
                        } else {
                            self.state.label()
                        };
                    #[cfg(target_os = "macos")]
                    match self.state {
                        CaptureState::Active(crate::activity::TextStatus::PermissionRequired)
                            if snapshot.settings.recording =>
                        {
                            if ui.button("打开屏幕录制设置").small().outline().clicked() {
                                self.open_screen_recording_settings();
                            }
                        }
                        _ => {
                            ui.badge(capture_label);
                        }
                    }
                    #[cfg(target_os = "windows")]
                    ui.badge(capture_label);
                    let button = if snapshot.settings.recording {
                        "暂停"
                    } else {
                        "开始记录"
                    };
                    if ui.button(button).small().outline().clicked() {
                        self.actions
                            .send(Command::SetRecording(!snapshot.settings.recording));
                    }
                });
            });
    }

    fn timeline(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot) {
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .gap(12)
            .children(|ui| {
                ui.title("活动时间线");
                ui.row().items_center().gap(8).children(|ui| {
                    if ui.button("导入活动").outline().clicked() {
                        self.open_file(
                            ui,
                            FileAction::Import,
                            FileDialog::open_file()
                                .title("导入另一台设备的活动")
                                .filter("ScreenTrace JSONL", &["jsonl"]),
                        );
                    }
                    if let Some((dates, _)) = self.timeline.request()
                        && ui.button("导出本机活动").outline().clicked()
                    {
                        self.open_file(
                            ui,
                            FileAction::Export(dates),
                            FileDialog::save_file()
                                .title("导出本机活动")
                                .filter("ScreenTrace JSONL", &["jsonl"])
                                .file_name(format!(
                                    "screentrace-{}-{}.jsonl",
                                    dates.first, dates.last
                                )),
                        );
                    }
                });
            });
        if filter_controls(ui, &mut self.timeline, snapshot) {
            self.page = 0;
            self.detail = None;
            self.refresh();
        }
        ui.row().w_fill().h_fill().gap(14).children(|ui| {
            ui.column().fill().gap(8).children(|ui| {
                if self.rows.is_empty() {
                    ui.empty("此范围没有活动")
                        .description("开始记录，或从另一台设备导入活动。");
                } else {
                    ui.list(self.rows.len())
                        .h_fill()
                        .row_height(42)
                        .show(|ui, index| {
                            let entry = &self.rows[index];
                            let time = entry
                                .time_utc
                                .with_timezone(&snapshot.settings.timezone)
                                .format("%m-%d %H:%M:%S");
                            ui.row()
                                .w_fill()
                                .h(40)
                                .items_center()
                                .gap(10)
                                .children(|ui| {
                                    ui.text(time).muted().w(93);
                                    ui.text(device_name(snapshot, entry.key.device_id))
                                        .muted()
                                        .truncate()
                                        .w(80);
                                    ui.text(&entry.app_name).truncate().w(108);
                                    ui.text(entry.window_title.as_deref().unwrap_or("—"))
                                        .truncate()
                                        .w_fill();
                                    if ui.button("查看").small().ghost().clicked() {
                                        self.actions.send(Command::Detail(entry.key));
                                    }
                                });
                        });
                }
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    if ui
                        .button("上一页")
                        .small()
                        .disabled(self.page == 0)
                        .clicked()
                    {
                        self.page -= 1;
                        self.refresh();
                    }
                    ui.text(format!("第 {} 页", self.page + 1)).muted();
                    if ui.button("下一页").small().disabled(!self.more).clicked() {
                        self.page += 1;
                        self.refresh();
                    }
                });
            });
            if self.detail.is_some() {
                ui.column()
                    .w(320)
                    .h_fill()
                    .p(12)
                    .gap(8)
                    .bordered()
                    .rounded_md()
                    .children(|ui| {
                        self.details(ui, snapshot);
                    });
            }
        });
        if let Some((dates, devices)) = self.timeline.request() {
            ui.row().gap(8).children(|ui| {
                let disabled = devices.is_empty();
                if ui
                    .button("删除选中日期的活动")
                    .small()
                    .ghost()
                    .disabled(disabled)
                    .clicked()
                {
                    self.delete = Some((Some(dates), devices.clone()));
                    ui.open_dialog(DELETE_DIALOG);
                }
                if ui
                    .button("清空所选设备的活动")
                    .small()
                    .ghost()
                    .disabled(disabled)
                    .clicked()
                {
                    self.delete = Some((None, devices));
                    ui.open_dialog(DELETE_DIALOG);
                }
            });
        }
    }

    fn details(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot) {
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.heading("活动详情");
                if ui.button("关闭").small().ghost().clicked() {
                    self.detail = None;
                }
            });
        if let Some(entry) = &self.detail {
            ui.text(format!(
                "{} · {}",
                device_name(snapshot, entry.key.device_id),
                entry
                    .time_utc
                    .with_timezone(&snapshot.settings.timezone)
                    .format("%Y-%m-%d %H:%M:%S")
            ))
            .muted();
            ui.text(&entry.app_name);
            if let Some(title) = &entry.window_title {
                ui.text(title).w_fill();
            }
            ui.badge(entry.text_status.label());
            if let Some(text) = &entry.ocr_text {
                ui.scroll().fill().children(|ui| {
                    ui.text(text).w_fill().selectable();
                });
            }
        }
    }

    fn summaries(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot) {
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.title("工作总结");
                if self.generating.is_some() {
                    ui.text("正在生成…").muted();
                }
                if self.retry
                    && ui
                        .button("重试上次生成")
                        .outline()
                        .disabled(self.generating.is_some())
                        .clicked()
                {
                    self.actions.send(Command::Retry);
                }
            });
        if filter_controls(ui, &mut self.summary, snapshot) {
            self.preview = None;
        }
        if let Some((dates, devices)) = self.summary.request()
            && ui
                .button("预览发送内容")
                .primary()
                .disabled(devices.is_empty() || self.generating.is_some())
                .clicked()
        {
            self.actions.send(Command::Prepare { dates, devices });
        }
        if let Some(preview) = self.preview.clone() {
            self.preview(ui, snapshot, &preview);
            return;
        }
        ui.row().w_fill().h_fill().gap(16).children(|ui| {
            ui.column().w(250).h_fill().gap(6).children(|ui| {
                ui.heading("已存档");
                if self.reports.is_empty() {
                    ui.text("选择日期后可预览活动并生成总结。").muted().w_fill();
                }
                ui.list(self.reports.len())
                    .h_fill()
                    .row_height(44)
                    .show(|ui, index| {
                        let report = &self.reports[index];
                        let label = format!("{} · {} 台设备", report.title(), report.devices.len());
                        let entry = ui.button(label).w_fill();
                        let chosen = if self.selected_report == Some(report.id) {
                            entry.outline().clicked()
                        } else {
                            entry.ghost().clicked()
                        };
                        if chosen {
                            self.selected_report = Some(report.id);
                            self.detail = None;
                        }
                    });
            });
            if let Some(report) = self
                .reports
                .iter()
                .find(|report| Some(report.id) == self.selected_report)
                .cloned()
            {
                ui.column()
                    .fill()
                    .gap(9)
                    .children(|ui| self.report(ui, snapshot, &report));
            }
            if self.detail.is_some() {
                ui.column()
                    .w(288)
                    .h_fill()
                    .p(12)
                    .gap(8)
                    .bordered()
                    .rounded_md()
                    .children(|ui| {
                        self.details(ui, snapshot);
                    });
            }
        });
    }

    fn preview(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot, preview: &Preview) {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            let selected = preview.evidence.len().saturating_sub(self.omitted.len());
            ui.heading(format!("发送预览 · 已选择 {selected} 条"));
            if ui.button("返回总结").small().ghost().clicked() {
                self.preview = None;
            }
            if ui
                .button("生成总结")
                .primary()
                .disabled(
                    selected == 0
                        || self.generating.is_some()
                        || preview.endpoint.is_empty()
                        || !snapshot.has_key,
                )
                .clicked()
            {
                self.actions.send(Command::Generate {
                    preview: preview.id,
                    omitted: self.omitted.clone(),
                });
            }
        });
        if preview.endpoint.is_empty() || !snapshot.has_key {
            ui.text("在设置中保存接口地址、模型和 API 密钥后即可生成。")
                .muted();
        } else {
            ui.text(format!("发送到 {}", preview.endpoint)).muted();
        }
        if preview.evidence.is_empty() {
            ui.empty("所选范围没有可用活动");
            return;
        }
        ui.row().w_fill().h_fill().gap(14).children(|ui| {
            ui.list(preview.evidence.len())
                .w(350)
                .h_fill()
                .row_height(42)
                .show(|ui, index| {
                    let entry = &preview.evidence[index];
                    ui.row()
                        .w_fill()
                        .h(40)
                        .items_center()
                        .gap(6)
                        .children(|ui| {
                            let mut included = !self.omitted.contains(&entry.key);
                            let before = included;
                            ui.checkbox(&mut included, "发送");
                            if included != before {
                                if included {
                                    self.omitted.remove(&entry.key);
                                } else {
                                    self.omitted.insert(entry.key);
                                }
                            }
                            let time = entry
                                .fields
                                .time_utc
                                .with_timezone(&snapshot.settings.timezone)
                                .format("%m-%d %H:%M");
                            ui.text(time).muted().w(80);
                            ui.text(&entry.fields.app_name).truncate().w_fill();
                            if ui.button("查看").small().ghost().clicked() {
                                self.review = index;
                            }
                        });
                });
            if let Some(entry) = preview.evidence.get(self.review) {
                ui.scroll()
                    .fill()
                    .p(14)
                    .gap(8)
                    .bordered()
                    .rounded_md()
                    .children(|ui| {
                        ui.heading(&entry.fields.app_name);
                        ui.text(entry.fields.time_utc.format("%Y-%m-%d %H:%M:%S UTC"))
                            .muted();
                        ui.text(entry.fields.window_title.as_deref().unwrap_or("无窗口标题"))
                            .w_fill()
                            .selectable();
                        ui.separator();
                        ui.text(entry.fields.excerpt.as_deref().unwrap_or("无屏幕文字"))
                            .w_fill()
                            .selectable();
                    });
            }
        });
    }

    fn report(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot, report: &Report) {
        let regenerating = self
            .generating
            .as_ref()
            .is_some_and(|range| range.matches(report));
        let changes_disabled = self.saving_report_entry || regenerating;
        ui.heading(report.title());
        ui.text(format!(
            "记录截止至 {} · {}",
            report
                .cutoff
                .with_timezone(&snapshot.settings.timezone)
                .format("%Y-%m-%d %H:%M"),
            report
                .devices
                .iter()
                .map(|id| device_name(snapshot, *id))
                .collect::<Vec<_>>()
                .join("、")
        ))
        .muted()
        .w_fill();
        if regenerating {
            ui.text(REPORT_GENERATING).muted().w_fill();
        }
        ui.row().gap(6).children(|ui| {
            if ui
                .button("复制 Markdown")
                .small()
                .outline()
                .disabled(self.saving_report_entry)
                .clicked()
            {
                ui.copy_text(report.markdown());
            }
            if ui
                .button("导出 Markdown")
                .small()
                .outline()
                .disabled(self.saving_report_entry)
                .clicked()
            {
                self.open_file(
                    ui,
                    FileAction::Report(report.id),
                    FileDialog::save_file()
                        .filter("Markdown", &["md"])
                        .file_name(format!("{}.md", report.title())),
                );
            }
        });
        ui.scroll().fill().gap(10).children(|ui| {
            if report.facts.is_empty() {
                ui.text(EMPTY_REPORT).muted();
            }
            for category in Category::ALL {
                let mut facts = report
                    .facts
                    .iter()
                    .enumerate()
                    .filter(|(_, fact)| fact.category == category)
                    .peekable();
                if facts.peek().is_none() {
                    continue;
                }
                ui.heading(category.label());
                for (index, fact) in facts {
                    ui.column()
                        .w_fill()
                        .p(10)
                        .gap(6)
                        .bordered()
                        .rounded_md()
                        .children(|ui| {
                            ui.row().w_fill().items_center().gap(6).children(|ui| {
                                ui.text(&fact.project).font_semibold().truncate().w_fill();
                                if ui
                                    .button("编辑")
                                    .small()
                                    .ghost()
                                    .disabled(changes_disabled)
                                    .clicked()
                                {
                                    self.report_editor = Some(ReportEntryEditor {
                                        report: report.clone(),
                                        index,
                                        project: fact.project.clone(),
                                        text: fact.text.clone(),
                                        error: None,
                                    });
                                    ui.open_dialog(EDIT_REPORT_ENTRY_DIALOG);
                                }
                                if ui
                                    .button("删除")
                                    .small()
                                    .ghost()
                                    .disabled(changes_disabled)
                                    .clicked()
                                {
                                    self.delete_report_entry = Some((report.clone(), index));
                                    ui.open_dialog(DELETE_REPORT_ENTRY_DIALOG);
                                }
                            });
                            ui.text(&fact.text).w_fill().selectable();
                            ui.scroll().flex_row().w_fill().h(28).gap(4).children(|ui| {
                                for (index, key) in fact.sources.iter().enumerate() {
                                    if ui
                                        .button(format!("来源 {}", index + 1))
                                        .small()
                                        .ghost()
                                        .clicked()
                                    {
                                        self.actions.send(Command::Detail(*key));
                                    }
                                }
                            });
                        });
                }
            }
        });
    }

    fn report_entry_dialogs(&mut self, ui: &mut Ui<'_>) {
        if let Some(editor) = &mut self.report_editor {
            let current = self
                .reports
                .iter()
                .any(|report| report.id == editor.report.id && report.facts == editor.report.facts);
            let regenerating = self
                .generating
                .as_ref()
                .is_some_and(|range| range.matches(&editor.report));
            let saving = self.saving_report_entry;
            let save = ui
                .dialog(EDIT_REPORT_ENTRY_DIALOG)
                .title("编辑总结条目")
                .children(|ui| {
                    ui.column().w_fill().gap(8).children(|ui| {
                        ui.column().w_fill().gap(6).disabled(saving).children(|ui| {
                            ui.text("项目名称");
                            ui.text_input(&mut editor.project).autofocus();
                            ui.text("正文");
                            ui.textarea(&mut editor.text).multiline(6);
                        });
                        if !current && !saving {
                            ui.text("这份总结已更新，请重新打开条目。").muted().w_fill();
                        } else if regenerating {
                            ui.text(REPORT_GENERATING).muted().w_fill();
                        } else if let Some(error) = &editor.error {
                            ui.text(error).w_fill().selectable();
                        }
                    });
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button("取消").outline().disabled(saving).clicked() {
                            ui.close_dialog(EDIT_REPORT_ENTRY_DIALOG);
                        }
                        ui.button(if saving { "保存中…" } else { "保存" })
                            .primary()
                            .disabled(
                                saving
                                    || !current
                                    || regenerating
                                    || editor.project.trim().is_empty()
                                    || editor.text.trim().is_empty(),
                            )
                            .clicked()
                    })
                })
                .unwrap_or(false);
            if save {
                self.saving_report_entry = true;
                editor.error = None;
                self.actions.send(Command::ChangeReportEntry {
                    report: editor.report.clone(),
                    index: editor.index,
                    change: ReportEntryChange::Edit {
                        project: editor.project.clone(),
                        text: editor.text.clone(),
                    },
                });
            }
            if !ui.is_dialog_open(EDIT_REPORT_ENTRY_DIALOG) {
                self.report_editor = None;
            }
        } else if ui.is_dialog_open(EDIT_REPORT_ENTRY_DIALOG) {
            ui.close_dialog(EDIT_REPORT_ENTRY_DIALOG);
        }

        if let Some((report, index)) = &self.delete_report_entry {
            if self
                .generating
                .as_ref()
                .is_some_and(|range| range.matches(report))
            {
                ui.close_dialog(DELETE_REPORT_ENTRY_DIALOG);
                self.delete_report_entry = None;
                return;
            }
            let description = clipped(&report.facts[*index].text, 120);
            if ui
                .alert_dialog(DELETE_REPORT_ENTRY_DIALOG, "删除这条总结内容？")
                .description(description)
                .cancel("取消")
                .confirm("删除")
                .danger()
                .confirmed()
                && let Some((report, index)) = self.delete_report_entry.take()
            {
                self.saving_report_entry = true;
                self.actions.send(Command::ChangeReportEntry {
                    report,
                    index,
                    change: ReportEntryChange::Delete,
                });
            }
            if !ui.is_dialog_open(DELETE_REPORT_ENTRY_DIALOG) {
                self.delete_report_entry = None;
            }
        }
    }

    fn settings(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot) {
        ui.title("设置");
        ui.scroll().fill().gap(12).children(|ui| {
            ui.heading("AI 接口");
            ui.text("兼容接口地址");
            let previous = self.configuration.base_url.clone();
            ui.text_input(&mut self.configuration.base_url).placeholder("https://api.example.com/v1").w(480);
            if self.configuration.base_url != previous { self.configuration.auto = false; }
            ui.text("模型名");
            ui.text_input(&mut self.configuration.model).w(480);
            ui.text("API 密钥");
            ui.row().gap(8).items_center().children(|ui| {
                let placeholder = if snapshot.has_key { "留空使用系统中已保存的密钥" } else { "输入 API 密钥" };
                ui.text_input(&mut self.configuration.api_key).password().placeholder(placeholder).w(390);
                if ui.button("清除密钥").small().ghost().disabled(!snapshot.has_key).clicked() {
                    self.configuration.api_key.clear();
                    self.actions.send(Command::ClearCredential);
                }
            });
            ui.separator();
            ui.heading("定时日报");
            ui.row().items_center().gap(8).children(|ui| {
                ui.text("生成时间");
                ui.text_input(&mut self.configuration.daily_time).placeholder("18:00").w(86);
                ui.text(snapshot.settings.timezone).muted();
            });
            ui.checkbox(&mut self.configuration.auto, "允许定时日报发送本机活动");
            ui.text("发送的字段包括活动时间、应用名、窗口标题和每条最多 600 字符的屏幕文字。应用排除规则也适用于发送。" ).muted().w_fill();
            if ui.button("保存设置").primary().clicked() {
                self.actions.send(Command::Configure(Configuration {
                    base_url: self.configuration.base_url.clone(), model: self.configuration.model.clone(),
                    api_key: std::mem::take(&mut self.configuration.api_key), daily_time: self.configuration.daily_time.clone(), auto: self.configuration.auto,
                }));
            }
            ui.separator();
            self.capture_settings(ui, snapshot);
        });
    }

    fn capture_settings(&mut self, ui: &mut Ui<'_>, snapshot: &Snapshot) {
        ui.heading("采集与应用排除");
        ui.row().items_center().gap(8).children(|ui| {
            ui.text("采集间隔（秒）");
            ui.text_input(&mut self.sample_interval_input).w(110);
            if ui.button("保存采集间隔").outline().clicked() {
                match self.sample_interval_input.trim().parse() {
                    Ok(seconds) => self.actions.send(Command::SetSampleInterval(seconds)),
                    Err(_) => {
                        self.message = Some(("采集间隔请输入大于 0 的整数秒".to_owned(), true))
                    }
                }
            }
        });
        #[cfg(target_os = "macos")]
        ui.row().items_center().gap(8).children(|ui| {
            if ui.button("请求屏幕录制权限").outline().clicked() {
                let granted = crate::capture::request_permission();
                self.message = Some((
                    if granted {
                        "macOS 已允许录屏。切到要记录的窗口后查看新记录"
                    } else {
                        "请在系统设置中为应用程序文件夹里的 ScreenTrace 授权，然后退出并重新打开应用"
                    }
                    .to_owned(),
                    false,
                ));
            }
            if ui.button("打开系统设置").ghost().clicked() {
                self.open_screen_recording_settings();
            }
        });
        #[cfg(target_os = "windows")]
        {
            ui.text("Windows 授权后，ScreenTrace 截图时可隐藏系统黄色边框。")
                .muted()
                .w_fill();
            ui.row().items_center().gap(8).children(|ui| {
                let pending = self.borderless_request.is_some();
                let label = if pending {
                    "等待 Windows 授权"
                } else {
                    "授权无边框截图"
                };
                if ui.button(label).outline().disabled(pending).clicked() {
                    let wake = self.wake.clone();
                    match BorderlessRequest::start(move || {
                        if let Some(handle) = &*wake.lock().unwrap() {
                            handle.wake();
                        }
                    }) {
                        Ok(request) => self.borderless_request = Some(request),
                        Err(error) => self.message = Some((format!("{error:#}"), true)),
                    }
                }
                if ui.button("打开 Windows 截图边框设置").ghost().clicked()
                    && let Err(error) = std::process::Command::new("explorer.exe")
                        .arg("ms-settings:privacy-graphicscapturewithoutborder")
                        .spawn()
                {
                    self.message = Some((format!("无法打开 Windows 截图边框设置：{error}"), true));
                }
            });
            ui.text("Windows OCR 使用系统已安装的光学字符识别语言功能。可在语言选项中添加简体中文和英语的 OCR 功能。").muted().w_fill();
            if ui.button("打开 Windows 语言设置").outline().clicked()
                && let Err(error) = std::process::Command::new("explorer.exe")
                    .arg("ms-settings:regionlanguage")
                    .spawn()
            {
                self.message = Some((format!("无法打开 Windows 语言设置：{error}"), true));
            }
        }
        ui.text("勾选要排除的应用，或按标识添加。").muted();
        for (id, name) in &snapshot.applications {
            self.exclusion_row(ui, id, name, snapshot.settings.exclusions.contains(id));
        }
        let mut unknown: Vec<_> = snapshot
            .settings
            .exclusions
            .iter()
            .filter(|id| !snapshot.applications.iter().any(|(known, _)| known == *id))
            .collect();
        unknown.sort_unstable();
        for id in unknown {
            self.exclusion_row(ui, id, id, true);
        }
        ui.row().items_center().gap(8).children(|ui| {
            ui.text_input(&mut self.exclusion)
                .placeholder(if cfg!(target_os = "macos") {
                    "mac:com.apple.Safari"
                } else {
                    "win:chrome.exe"
                })
                .w(300);
            if ui
                .button("添加排除")
                .outline()
                .disabled(self.exclusion.trim().is_empty())
                .clicked()
            {
                self.actions.send(Command::SetExclusion(
                    std::mem::take(&mut self.exclusion),
                    true,
                ));
            }
        });
    }

    #[cfg(target_os = "macos")]
    fn open_screen_recording_settings(&mut self) {
        if let Err(error) = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
            .spawn()
        {
            self.message = Some((format!("无法打开屏幕录制设置：{error}"), true));
        }
    }

    fn exclusion_row(&self, ui: &mut Ui<'_>, id: &str, name: &str, enabled: bool) {
        ui.key(id, |ui| {
            let mut checked = enabled;
            ui.checkbox(
                &mut checked,
                if name == id {
                    id.to_owned()
                } else {
                    format!("{name} · {id}")
                },
            );
            if checked != enabled {
                self.actions
                    .send(Command::SetExclusion(id.to_owned(), checked));
            }
        });
    }
}

impl App for Desktop {
    fn started(&mut self, handle: AppHandle) {
        *self.wake.lock().unwrap() = Some(handle.clone());
        #[cfg(target_os = "windows")]
        match crate::update_shutdown::Listener::start(handle.clone()) {
            Ok(listener) => self.update_shutdown = Some(listener),
            Err(error) => eprintln!("无法监听安装程序的退出请求：{error:#}"),
        }
        match Tray::new(self.actions.clone(), handle) {
            Ok(tray) => self.tray = Some(tray),
            Err(error) => self.message = Some((format!("无法打开系统托盘：{error}"), true)),
        }
        self.drain();
    }

    fn woken(&mut self) {
        self.drain();
    }

    fn exiting(&mut self) {
        self.shutdown();
    }

    fn keep_running_after_last_window(&self) -> bool {
        self.tray.is_some() && self.fatal.is_none()
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.action(WindowAction::Close) {
            ui.close_window();
            return;
        }
        self.file_result(ui);
        ui.column().fill().p(22).gap(12).children(|ui| {
            if let Some(error) = &self.fatal {
                ui.heading("无法启动 ScreenTrace");
                ui.text(error).w_fill().selectable();
                return;
            }
            let Some(snapshot) = self.snapshot.clone() else {
                ui.text("正在打开本机活动数据库…").muted();
                return;
            };
            self.navigation(ui, &snapshot);
            ui.separator();
            match self.tab {
                Tab::Timeline => self.timeline(ui, &snapshot),
                Tab::Reports => self.summaries(ui, &snapshot),
                Tab::Settings => self.settings(ui, &snapshot),
            }
            if let Some((message, error)) = self.message.clone() {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .children(|ui| {
                        if error {
                            ui.badge("需要处理").danger();
                        }
                        ui.text(clipped(&message, 900)).w_fill().selectable();
                        if ui.button("关闭提示").small().ghost().clicked() {
                            self.message = None;
                        }
                    });
            }
        });
        if ui
            .alert_dialog(DELETE_DIALOG, "删除所选活动？")
            .description("引用这些活动的 AI 归档和总结也会删除。")
            .cancel("取消")
            .confirm("删除")
            .danger()
            .confirmed()
            && let Some((dates, devices)) = self.delete.take()
        {
            self.page = 0;
            self.actions.send(Command::Delete { dates, devices });
        }
        self.report_entry_dialogs(ui);
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn filter_controls(ui: &mut Ui<'_>, filter: &mut Filter, snapshot: &Snapshot) -> bool {
    let previous_dates = filter.dates;
    let mut changed = false;
    ui.row().w_fill().items_center().gap(8).children(|ui| {
        ui.text("日期范围").muted();
        ui.date_range_picker(&mut filter.dates)
            .placeholder("选择起止日期");
        if ui.button("今天").small().ghost().clicked() {
            let today = today(snapshot);
            filter.dates = Some((today, today));
        }
    });
    ui.scroll()
        .flex_row()
        .w_fill()
        .h(32)
        .gap(10)
        .children(|ui| {
            ui.text("设备").muted();
            for device in &snapshot.devices {
                ui.key(device.id, |ui| {
                    let before = filter.devices.contains(&device.id);
                    let mut selected = before;
                    ui.checkbox(&mut selected, device_label(&snapshot.device, device));
                    if before != selected {
                        if selected {
                            filter.devices.insert(device.id);
                        } else {
                            filter.devices.remove(&device.id);
                        }
                        changed = true;
                    }
                });
            }
        });
    changed || filter.dates != previous_dates
}

fn today(snapshot: &Snapshot) -> Date {
    let day = Utc::now()
        .with_timezone(&snapshot.settings.timezone)
        .date_naive();
    Date::new(day.year(), day.month() as u8, day.day() as u8).unwrap_or_else(Date::today)
}

fn to_naive(date: Date) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), u32::from(date.month()), u32::from(date.day()))
        .expect("CPUI dates are valid")
}

fn device_name(snapshot: &Snapshot, id: Uuid) -> &str {
    snapshot
        .devices
        .iter()
        .find(|device| device.id == id)
        .map(|device| device.name.as_str())
        .unwrap_or("未知设备")
}

fn device_label(local: &Device, device: &Device) -> String {
    if local.id == device.id {
        format!("本机 · {}", device.name)
    } else {
        format!("{} · {}", device.name, &device.id.simple().to_string()[..6])
    }
}

struct Tray {
    icon: TrayIcon,
    start: MenuItem,
    pause: MenuItem,
}

impl Tray {
    fn new(actions: Actions, handle: AppHandle) -> Result<Self> {
        let menu = Menu::new();
        let open = MenuItem::new("打开 ScreenTrace", true, None);
        let start = MenuItem::new("开始或恢复记录", false, None);
        let pause = MenuItem::new("暂停记录", false, None);
        let quit = MenuItem::new("退出", true, None);
        menu.append_items(&[&open, &start, &pause, &quit])?;
        let (open_id, start_id, pause_id, quit_id) = (
            open.id().clone(),
            start.id().clone(),
            pause.id().clone(),
            quit.id().clone(),
        );
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            if event.id() == &open_id {
                handle.open_window(Window::MAIN, window_options());
            }
            if event.id() == &start_id {
                actions.send(Command::SetRecording(true));
            }
            if event.id() == &pause_id {
                actions.send(Command::SetRecording(false));
            }
            if event.id() == &quit_id {
                handle.quit();
            }
        })));
        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("ScreenTrace");
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(tray_icon()?);
        #[cfg(target_os = "windows")]
        let builder = builder.with_icon(tray_icon()?);
        let icon = builder.build()?;
        Ok(Self { icon, start, pause })
    }
}

fn tray_icon() -> Result<Icon> {
    #[cfg(target_os = "macos")]
    let bytes = include_bytes!("../packaging/ScreenTrace-tray-template.png").as_slice();
    #[cfg(target_os = "windows")]
    let bytes = WINDOWS_ICON;

    let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info()?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| anyhow!("托盘图标尺寸无效"))?;
    let mut rgba = vec![0; size];
    let frame = reader.next_frame(&mut rgba)?;
    ensure!(
        frame.color_type == png::ColorType::Rgba && frame.bit_depth == png::BitDepth::Eight,
        "托盘图标需要使用 8 位 RGBA PNG"
    );
    rgba.truncate(frame.buffer_size());
    Ok(Icon::from_rgba_with_scale(
        rgba,
        frame.width,
        frame.height,
        2.0,
    )?)
}
