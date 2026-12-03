use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::activity::{Activity, ActivityKey, Dates, Device, Settings};
use crate::reports::{Archive, Report, ReportEntryChange};

pub const PAGE_SIZE: usize = 250;
const EXCHANGE_VERSION: u32 = 1;
const MAX_LINE_BYTES: u64 = 192 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExchangeHeader {
    format: String,
    version: u32,
    device: Device,
}

pub struct Store {
    db: Connection,
    pub device: Device,
    pub settings: Settings,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("无法创建本机数据目录")?;
        }
        let connection = Connection::open(path).context("无法打开本机活动数据库")?;
        Self::initialize(connection)
    }

    fn initialize(mut db: Connection) -> Result<Self> {
        db.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;",
        )?;
        let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(version <= 1, "该数据库由更新版本创建");
        if version == 0 {
            let migration = db.transaction()?;
            migration.execute_batch(include_str!("schema.sql"))?;
            let device = Device {
                id: Uuid::new_v4(),
                name: if cfg!(target_os = "macos") {
                    "Mac"
                } else {
                    "Windows"
                }
                .to_owned(),
            };
            migration.execute(
                "INSERT INTO devices (id, name) VALUES (?1, ?2)",
                params![device.id.to_string(), device.name],
            )?;
            migration.execute(
                "INSERT INTO configuration (id, device_id, body) VALUES (1, ?1, ?2)",
                params![device.id.to_string(), encode(&Settings::default())?],
            )?;
            migration.pragma_update(None, "user_version", 1)?;
            migration.commit()?;
        }
        let (id, name, body): (String, String, String) = db.query_row(
            "SELECT d.id, d.name, c.body FROM configuration c JOIN devices d ON d.id = c.device_id WHERE c.id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(Self {
            db,
            device: Device {
                id: id.parse()?,
                name,
            },
            settings: decode(&body)?,
        })
    }

    pub fn set_settings(&mut self, settings: Settings) -> Result<()> {
        self.db.execute(
            "UPDATE configuration SET body = ?1 WHERE id = 1",
            [encode(&settings)?],
        )?;
        self.settings = settings;
        Ok(())
    }

    pub fn record(&self, activity: &Activity) -> Result<()> {
        ensure!(
            activity.key.device_id == self.device.id,
            "活动来源与当前设备不一致"
        );
        insert_activity(&self.db, activity, self.settings.timezone)?;
        Ok(())
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let mut statement = self
            .db
            .prepare("SELECT id, name FROM devices ORDER BY id <> ?1, name, id")?;
        statement
            .query_map([self.device.id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get(1)?))
            })?
            .map(|row| {
                let (id, name) = row?;
                Ok(Device {
                    id: id.parse()?,
                    name,
                })
            })
            .collect()
    }

    pub fn applications(&self) -> Result<Vec<(String, String)>> {
        let mut statement = self.db.prepare("SELECT app_id, max(json_extract(body, '$.app_name')) FROM activity GROUP BY app_id ORDER BY 2")?;
        Ok(statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn activity(&self, key: ActivityKey) -> Result<Option<Activity>> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM activity WHERE device_id = ?1 AND id = ?2",
                params![key.device_id.to_string(), key.activity_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        body.map(|body| decode(&body)).transpose()
    }

    pub fn page(&self, dates: Dates, devices: &[Uuid], offset: usize) -> Result<Vec<Activity>> {
        let (start, end) = dates.bounds(self.settings.timezone)?;
        let mut statement = self.db.prepare(
            "SELECT body FROM activity WHERE at_ms >= ?1 AND at_ms < ?2 AND device_id IN (SELECT value FROM json_each(?3))
             ORDER BY at_ms DESC, device_id, id LIMIT ?4 OFFSET ?5",
        )?;
        statement
            .query_map(
                params![
                    start.timestamp_millis(),
                    end.timestamp_millis(),
                    encode(devices)?,
                    (PAGE_SIZE + 1) as i64,
                    i64::try_from(offset)?
                ],
                |row| row.get::<_, String>(0),
            )?
            .map(|row| decode(&row?))
            .collect()
    }

    pub fn report_activities(
        &self,
        dates: Dates,
        devices: &[Uuid],
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<Activity>> {
        let (start, end) = dates.bounds(self.settings.timezone)?;
        let mut statement = self.db.prepare(
            "SELECT body FROM activity WHERE at_ms >= ?1 AND at_ms < ?2 AND device_id IN (SELECT value FROM json_each(?3))
              AND app_id NOT IN (SELECT value FROM json_each(?4)) ORDER BY at_ms, device_id, id",
        )?;
        statement
            .query_map(
                params![
                    start.timestamp_millis(),
                    end.min(cutoff).timestamp_millis(),
                    encode(devices)?,
                    encode(&self.settings.exclusions)?
                ],
                |row| row.get::<_, String>(0),
            )?
            .map(|row| decode(&row?))
            .collect()
    }

    pub fn delete(&mut self, dates: Option<Dates>, devices: &[Uuid]) -> Result<usize> {
        let range = dates
            .map(|dates| dates.bounds(self.settings.timezone))
            .transpose()?;
        let transaction = self.db.transaction()?;
        let changed = transaction.execute(
            "DELETE FROM activity WHERE device_id IN (SELECT value FROM json_each(?1)) AND (?2 IS NULL OR (at_ms >= ?2 AND at_ms < ?3))",
            params![encode(devices)?, range.map(|r| r.0.timestamp_millis()), range.map(|r| r.1.timestamp_millis())],
        )?;
        if range.is_none() {
            transaction.execute(
                "DELETE FROM devices WHERE id <> ?1 AND id IN (SELECT value FROM json_each(?2))",
                params![self.device.id.to_string(), encode(devices)?],
            )?;
        }
        transaction.commit()?;
        Ok(changed)
    }

    pub fn export(&self, dates: Dates, destination: &Path) -> Result<usize> {
        let (start, end) = dates.bounds(self.settings.timezone)?;
        let parent = destination.parent().context("请选择导出目录")?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        let mut writer = BufWriter::new(temp.as_file_mut());
        write_line(
            &mut writer,
            &ExchangeHeader {
                format: "screentrace".to_owned(),
                version: EXCHANGE_VERSION,
                device: self.device.clone(),
            },
        )?;
        let mut statement = self.db.prepare("SELECT body FROM activity WHERE device_id = ?1 AND at_ms >= ?2 AND at_ms < ?3 ORDER BY at_ms, id")?;
        let mut rows = statement.query(params![
            self.device.id.to_string(),
            start.timestamp_millis(),
            end.timestamp_millis()
        ])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            writeln!(writer, "{}", row.get::<_, String>(0)?)?;
            count += 1;
        }
        writer.flush()?;
        drop(writer);
        temp.persist(destination).context("无法保存活动文件")?;
        Ok(count)
    }

    pub fn import(&mut self, source: &Path) -> Result<usize> {
        let mut reader = BufReader::new(File::open(source)?);
        let mut line = Vec::new();
        ensure!(read_line(&mut reader, &mut line)?, "活动文件为空");
        let header: ExchangeHeader =
            serde_json::from_slice(&line).context("活动文件缺少有效的文件头")?;
        ensure!(
            header.format == "screentrace" && header.version == EXCHANGE_VERSION,
            "活动文件版本不受支持"
        );
        ensure!(
            !header.device.id.is_nil()
                && !header.device.name.trim().is_empty()
                && header.device.name.chars().count() <= 128,
            "来源设备无效"
        );
        ensure!(
            header.device.id != self.device.id,
            "这份活动文件来自当前设备"
        );
        let transaction = self.db.transaction()?;
        transaction.execute(
            "INSERT INTO devices (id, name) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![header.device.id.to_string(), header.device.name],
        )?;
        let mut count = 0;
        let mut number = 1;
        while read_line(&mut reader, &mut line)? {
            number += 1;
            let activity: Activity = serde_json::from_slice(&line)
                .with_context(|| format!("第 {number} 行的活动格式无效"))?;
            ensure!(
                activity.key.device_id == header.device.id,
                "第 {number} 行的来源设备与文件头不一致"
            );
            count += insert_activity(&transaction, &activity, self.settings.timezone)
                .with_context(|| format!("第 {number} 行无法导入"))?;
        }
        transaction.commit()?;
        Ok(count)
    }

    pub fn archive(&self, key: &str) -> Result<Option<Archive>> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM archives WHERE cache_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        body.map(|body| decode(&body)).transpose()
    }

    pub fn reports(&self) -> Result<Vec<Report>> {
        let mut statement = self
            .db
            .prepare("SELECT body FROM reports ORDER BY generated_ms DESC, id")?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| decode(&row?))
            .collect()
    }

    pub fn change_report_entry(
        &mut self,
        original: &Report,
        index: usize,
        change: ReportEntryChange,
    ) -> Result<Report> {
        let transaction = self.db.transaction()?;
        let id = original.id.to_string();
        let body: String = transaction
            .query_row("SELECT body FROM reports WHERE id = ?1", [&id], |row| {
                row.get(0)
            })
            .optional()?
            .context("这份总结已被更新或删除")?;
        let mut report: Report = decode(&body)?;
        ensure!(
            report.facts == original.facts,
            "总结内容已更新，请重新选择条目"
        );
        let entry = report.facts.get_mut(index).context("找不到所选条目")?;
        match change {
            ReportEntryChange::Edit { project, text } => {
                let project = project.trim();
                let text = text.trim();
                ensure!(
                    !project.is_empty() && !text.is_empty(),
                    "请填写项目名称和正文"
                );
                entry.project = project.to_owned();
                entry.text = text.to_owned();
            }
            ReportEntryChange::Delete => {
                report.facts.remove(index);
            }
        }
        transaction.execute(
            "UPDATE reports SET body = ?1 WHERE id = ?2",
            params![encode(&report)?, id],
        )?;
        transaction.commit()?;
        Ok(report)
    }

    pub fn save_report(
        &mut self,
        report: &Report,
        archives: &[Archive],
        auto_day: Option<NaiveDate>,
    ) -> Result<()> {
        let transaction = self.db.transaction()?;
        for archive in archives {
            transaction.execute(
                "INSERT INTO archives (cache_key, body) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                params![archive.cache_key, encode(archive)?],
            )?;
            for source in &archive.sources {
                transaction.execute("INSERT OR IGNORE INTO archive_sources (cache_key, device_id, activity_id) VALUES (?1, ?2, ?3)", params![archive.cache_key, source.device_id.to_string(), source.activity_id.to_string()])?;
            }
        }
        let range_key = encode(&(report.dates, &report.devices))?;
        transaction.execute("DELETE FROM reports WHERE range_key = ?1", [&range_key])?;
        let id = report.id.to_string();
        transaction.execute(
            "INSERT INTO reports (id, range_key, generated_ms, body) VALUES (?1, ?2, ?3, ?4)",
            params![
                id,
                range_key,
                report.generated_at.timestamp_millis(),
                encode(report)?
            ],
        )?;
        for source in &report.sources {
            transaction.execute("INSERT INTO report_sources (report_id, device_id, activity_id) VALUES (?1, ?2, ?3)", params![id, source.device_id.to_string(), source.activity_id.to_string()])?;
        }
        if let Some(day) = auto_day {
            transaction.execute("INSERT OR REPLACE INTO auto_runs (day, complete, failures, retry_ms) VALUES (?1, 1, 0, 0)", [day.to_string()])?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn due_day(
        &self,
        first: NaiveDate,
        last: NaiveDate,
        now: DateTime<Utc>,
    ) -> Result<Option<NaiveDate>> {
        let day: Option<String> = self.db.query_row(
            "SELECT a.local_day FROM activity a WHERE a.device_id = ?1 AND a.local_day BETWEEN ?2 AND ?3
             AND a.app_id NOT IN (SELECT value FROM json_each(?4)) AND NOT EXISTS (
                SELECT 1 FROM auto_runs r WHERE r.day = a.local_day AND (r.complete = 1 OR r.failures >= 3 OR r.retry_ms > ?5)
             ) ORDER BY a.local_day LIMIT 1",
            params![self.device.id.to_string(), first.to_string(), last.to_string(), encode(&self.settings.exclusions)?, now.timestamp_millis()],
            |row| row.get(0),
        ).optional()?;
        day.map(|day| day.parse().context("日报日期无效"))
            .transpose()
    }

    pub fn auto_failed(&self, date: NaiveDate, retry_after: DateTime<Utc>) -> Result<()> {
        self.db.execute(
            "INSERT INTO auto_runs (day, complete, failures, retry_ms) VALUES (?1, 0, 1, ?2)
             ON CONFLICT(day) DO UPDATE SET failures = auto_runs.failures + 1, retry_ms = excluded.retry_ms",
            params![date.to_string(), retry_after.timestamp_millis()],
        )?;
        Ok(())
    }

    pub fn retry_auto(&self, date: NaiveDate) -> Result<()> {
        self.db.execute(
            "DELETE FROM auto_runs WHERE day = ?1 AND complete = 0",
            [date.to_string()],
        )?;
        Ok(())
    }
}

fn insert_activity(db: &Connection, activity: &Activity, zone: Tz) -> Result<usize> {
    activity.validate()?;
    let id = activity.key.activity_id.to_string();
    let device = activity.key.device_id.to_string();
    let added = db.execute(
        "INSERT INTO activity (id, device_id, at_ms, local_day, app_id, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
        params![id, device, activity.time_utc.timestamp_millis(), activity.time_utc.with_timezone(&zone).date_naive().to_string(), activity.app_id, encode(activity)?],
    )?;
    if added == 0 {
        let body: String = db.query_row(
            "SELECT body FROM activity WHERE id = ?1 AND device_id = ?2",
            params![id, device],
            |row| row.get(0),
        )?;
        ensure!(
            decode::<Activity>(&body)? == *activity,
            "同一活动标识对应不同内容"
        );
    }
    Ok(added)
}

fn read_line(reader: &mut impl BufRead, output: &mut Vec<u8>) -> Result<bool> {
    output.clear();
    let bytes = reader.take(MAX_LINE_BYTES + 1).read_until(b'\n', output)?;
    ensure!(bytes <= MAX_LINE_BYTES as usize, "活动文件中有一行过长");
    Ok(bytes != 0)
}

fn write_line(writer: &mut impl Write, row: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *writer, row)?;
    writer.write_all(b"\n")?;
    Ok(())
}

fn encode(value: &(impl Serialize + ?Sized)) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn decode<T: DeserializeOwned>(body: &str) -> Result<T> {
    Ok(serde_json::from_str(body)?)
}

#[cfg(test)]
pub(crate) fn in_memory() -> Store {
    Store::initialize(Connection::open_in_memory().unwrap()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::TextStatus;
    use crate::reports::{Category, EMPTY_REPORT, Fact};

    fn activity(device: &Device, time: &str) -> Activity {
        Activity {
            key: ActivityKey {
                device_id: device.id,
                activity_id: Uuid::new_v4(),
            },
            time_utc: time.parse().unwrap(),
            app_id: "editor".to_owned(),
            app_name: "编辑器".to_owned(),
            window_title: None,
            ocr_text: Some("工作计划".to_owned()),
            text_status: TextStatus::Ready,
        }
    }

    #[test]
    fn older_databases_default_to_30_seconds_and_save_custom_intervals() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("activity.sqlite3");
        let store = Store::open(&path).unwrap();
        store.db.execute(
            "UPDATE configuration SET body = json_remove(body, '$.sample_interval_seconds') WHERE id = 1",
            [],
        ).unwrap();
        drop(store);

        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.settings.sample_interval_seconds.get(), 30);
        let mut settings = store.settings.clone();
        settings.sample_interval_seconds = "12".parse().unwrap();
        store.set_settings(settings).unwrap();
        drop(store);

        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.settings.sample_interval_seconds.get(), 12);
    }

    #[test]
    fn imports_preserve_source_deduplicate_and_roll_back_on_bad_lines() {
        let mut source = in_memory();
        let mut destination = in_memory();
        let mut settings = source.settings.clone();
        settings.timezone = chrono_tz::Asia::Shanghai;
        source.set_settings(settings).unwrap();
        let date = Dates::day("2026-11-30".parse().unwrap());
        let first = activity(&source.device, "2026-11-29T16:00:00Z");
        let next_day = activity(&source.device, "2026-11-30T16:00:00Z");
        source.record(&first).unwrap();
        source.record(&next_day).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("records.jsonl");
        assert_eq!(source.export(date, &path).unwrap(), 1);
        assert_eq!(destination.import(&path).unwrap(), 1);
        assert_eq!(destination.import(&path).unwrap(), 0);
        assert_eq!(destination.activity(first.key).unwrap(), Some(first));
        assert!(destination.activity(next_day.key).unwrap().is_none());

        assert_eq!(
            source
                .export(Dates::day("2026-12-01".parse().unwrap()), &path)
                .unwrap(),
            1
        );
        let mut file = File::options().append(true).open(&path).unwrap();
        writeln!(file, "invalid json").unwrap();
        assert!(destination.import(&path).is_err());
        assert!(destination.activity(next_day.key).unwrap().is_none());
    }

    #[test]
    fn deletion_removes_reports_and_archives_that_used_the_record() {
        let mut store = in_memory();
        let record = activity(&store.device, "2026-11-30T16:00:00Z");
        store.record(&record).unwrap();
        let archive = Archive {
            cache_key: "archive".to_owned(),
            facts: Vec::new(),
            sources: vec![record.key],
        };
        let date = record
            .time_utc
            .with_timezone(&store.settings.timezone)
            .date_naive();
        let report = Report {
            id: Uuid::new_v4(),
            dates: Dates::day(date),
            devices: vec![store.device.id],
            generated_at: record.time_utc,
            cutoff: record.time_utc,
            facts: Vec::new(),
            sources: vec![record.key],
        };
        store.save_report(&report, &[archive], None).unwrap();
        assert_eq!(store.reports().unwrap().len(), 1);
        assert_eq!(
            store.delete(Some(report.dates), &report.devices).unwrap(),
            1
        );
        assert!(store.archive("archive").unwrap().is_none());
        assert!(store.reports().unwrap().is_empty());
    }

    #[test]
    fn report_entry_changes_persist_and_reject_stale_selections() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("activity.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let record = activity(&store.device, "2026-11-30T16:00:00Z");
        store.record(&record).unwrap();
        let date = record
            .time_utc
            .with_timezone(&store.settings.timezone)
            .date_naive();
        let first = Fact {
            category: Category::Task,
            project: "项目".to_owned(),
            text: "起草计划".to_owned(),
            sources: vec![record.key],
        };
        let second = Fact {
            category: Category::Progress,
            text: "整理计划".to_owned(),
            ..first.clone()
        };
        let report = Report {
            id: Uuid::new_v4(),
            dates: Dates::day(date),
            devices: vec![store.device.id],
            generated_at: record.time_utc,
            cutoff: record.time_utc,
            facts: vec![first.clone(), second],
            sources: vec![record.key],
        };
        store.save_report(&report, &[], None).unwrap();
        assert!(
            store
                .change_report_entry(
                    &report,
                    1,
                    ReportEntryChange::Edit {
                        project: "项目".to_owned(),
                        text: " \n ".to_owned(),
                    }
                )
                .is_err()
        );
        store
            .change_report_entry(
                &report,
                1,
                ReportEntryChange::Edit {
                    project: " 新项目 ".to_owned(),
                    text: " 完成计划\n等待 [确认] ".to_owned(),
                },
            )
            .unwrap();
        drop(store);

        let mut store = Store::open(&path).unwrap();
        let edited = store.reports().unwrap().remove(0);
        assert_eq!(edited.id, report.id);
        assert_eq!(edited.generated_at, report.generated_at);
        assert_eq!(edited.sources, report.sources);
        assert_eq!(edited.facts[0], first);
        assert_eq!(edited.facts[1].category, Category::Progress);
        assert_eq!(edited.facts[1].sources, vec![record.key]);
        assert_eq!(edited.facts[1].text, "完成计划\n等待 [确认]");
        assert!(
            edited
                .markdown()
                .contains("**新项目** · 完成计划<br>等待 \\[确认\\]")
        );
        store
            .change_report_entry(&edited, 0, ReportEntryChange::Delete)
            .unwrap();
        assert!(
            store
                .change_report_entry(&edited, 0, ReportEntryChange::Delete)
                .is_err()
        );

        let remaining = store.reports().unwrap().remove(0);
        assert_eq!(remaining.facts, edited.facts[1..]);
        assert!(!remaining.markdown().contains("起草计划"));
        store
            .change_report_entry(&remaining, 0, ReportEntryChange::Delete)
            .unwrap();
        let empty = store.reports().unwrap().remove(0);
        assert!(empty.facts.is_empty());
        assert!(empty.markdown().contains(EMPTY_REPORT));
        assert_eq!(store.activity(record.key).unwrap().as_ref(), Some(&record));
        assert_eq!(
            store.delete(Some(report.dates), &report.devices).unwrap(),
            1
        );
        assert!(store.reports().unwrap().is_empty());
    }

    #[test]
    fn a_failed_report_replacement_keeps_the_previous_report() {
        let mut store = in_memory();
        let date = "2026-11-30".parse().unwrap();
        let now = "2026-11-30T08:00:00Z".parse().unwrap();
        let mut report = Report {
            id: Uuid::new_v4(),
            dates: Dates::day(date),
            devices: vec![store.device.id],
            generated_at: now,
            cutoff: now,
            facts: Vec::new(),
            sources: Vec::new(),
        };
        store.save_report(&report, &[], None).unwrap();
        let previous = report.id;
        report.id = Uuid::new_v4();
        report.sources.push(ActivityKey {
            device_id: store.device.id,
            activity_id: Uuid::new_v4(),
        });
        assert!(store.save_report(&report, &[], None).is_err());
        assert_eq!(store.reports().unwrap()[0].id, previous);
    }
}
