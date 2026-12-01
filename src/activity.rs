use std::collections::HashSet;
use std::num::NonZeroU32;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const OCR_LIMIT: usize = 16_000;
pub const IDLE_LIMIT_SECONDS: u64 = 300;

pub const fn default_sample_interval_seconds() -> NonZeroU32 {
    NonZeroU32::new(30).unwrap()
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityKey {
    pub device_id: Uuid,
    pub activity_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextStatus {
    Ready,
    NoText,
    PermissionRequired,
    WindowUnavailable,
    OcrFailed,
}

impl TextStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "已识别文字",
            Self::NoText => "未检测到文字",
            Self::PermissionRequired => "等待屏幕录制权限",
            Self::WindowUnavailable => "窗口画面不可读取",
            Self::OcrFailed => "文字识别失败",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Activity {
    pub key: ActivityKey,
    pub time_utc: DateTime<Utc>,
    pub app_id: String,
    pub app_name: String,
    pub window_title: Option<String>,
    pub ocr_text: Option<String>,
    pub text_status: TextStatus,
}

impl Activity {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.key.device_id.is_nil() && !self.key.activity_id.is_nil(),
            "活动标识为空"
        );
        ensure!(
            (1..=9999).contains(&self.time_utc.year()),
            "活动日期超出范围"
        );
        ensure!(
            self.time_utc
                .timestamp_subsec_nanos()
                .is_multiple_of(1_000_000),
            "活动时间需要精确到毫秒"
        );
        ensure!(
            !self.app_id.trim().is_empty() && self.app_id.chars().count() <= 512,
            "应用标识无效"
        );
        ensure!(
            !self.app_name.trim().is_empty() && self.app_name.chars().count() <= 512,
            "应用名称无效"
        );
        ensure!(
            self.window_title
                .as_deref()
                .is_none_or(|title| title.chars().count() <= 2048),
            "窗口标题过长"
        );
        ensure!(
            self.ocr_text
                .as_deref()
                .is_none_or(|text| text.chars().count() <= OCR_LIMIT),
            "识别文字过长"
        );
        ensure!(
            (self.text_status == TextStatus::Ready)
                == self
                    .ocr_text
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty()),
            "识别状态与文字不一致"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Dates {
    pub first: NaiveDate,
    pub last: NaiveDate,
}

impl Dates {
    pub fn day(date: NaiveDate) -> Self {
        Self {
            first: date,
            last: date,
        }
    }

    pub fn bounds(self, zone: Tz) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
        ensure!(self.first <= self.last, "结束日期需要晚于或等于开始日期");
        let day_after = self.last.succ_opt().context("结束日期超出范围")?;
        Ok((
            local_time(zone, self.first.and_time(NaiveTime::MIN))?,
            local_time(zone, day_after.and_time(NaiveTime::MIN))?,
        ))
    }
}

// A local midnight or scheduled time can fall in a gap during a clock change.
pub fn local_time(zone: Tz, mut wall_clock: NaiveDateTime) -> Result<DateTime<Utc>> {
    for _ in 0..=1440 {
        if let Some(time) = zone.from_local_datetime(&wall_clock).earliest() {
            return Ok(time.with_timezone(&Utc));
        }
        wall_clock = wall_clock
            .checked_add_signed(Duration::minutes(1))
            .context("日期超出范围")?;
    }
    anyhow::bail!("无法解析本地时间")
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Provider {
    pub base_url: String,
    pub model: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AutoSchedule {
    pub enabled_from: NaiveDate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Settings {
    pub timezone: Tz,
    pub recording: bool,
    #[serde(default = "default_sample_interval_seconds")]
    pub sample_interval_seconds: NonZeroU32,
    pub exclusions: HashSet<String>,
    pub provider: Option<Provider>,
    pub daily_time: NaiveTime,
    pub auto: Option<AutoSchedule>,
}

impl Default for Settings {
    fn default() -> Self {
        let timezone = iana_time_zone::get_timezone()
            .ok()
            .and_then(|zone| zone.parse().ok())
            .unwrap_or(chrono_tz::UTC);
        Self {
            timezone,
            recording: false,
            sample_interval_seconds: default_sample_interval_seconds(),
            exclusions: HashSet::new(),
            provider: None,
            daily_time: NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
            auto: None,
        }
    }
}

pub fn clipped(text: &str, limit: usize) -> String {
    text.trim().chars().take(limit).collect()
}

pub fn utc_now() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(Utc::now().timestamp_millis())
        .expect("system time fits in milliseconds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inclusive_dates_respect_local_midnight_and_dst() {
        let dates = Dates::day(NaiveDate::from_ymd_opt(2026, 3, 8).unwrap());
        let (start, end) = dates.bounds(chrono_tz::America::New_York).unwrap();
        assert_eq!(end - start, Duration::hours(23));
        let (start, end) = dates.bounds(chrono_tz::Asia::Shanghai).unwrap();
        assert_eq!(start.to_rfc3339(), "2026-03-07T16:00:00+00:00");
        assert_eq!(end.to_rfc3339(), "2026-03-08T16:00:00+00:00");
    }
}
