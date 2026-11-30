CREATE TABLE devices (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL
);
CREATE TABLE configuration (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    device_id TEXT NOT NULL REFERENCES devices(id),
    body TEXT NOT NULL
);
CREATE TABLE activity (
    id TEXT NOT NULL,
    device_id TEXT NOT NULL REFERENCES devices(id),
    at_ms INTEGER NOT NULL,
    local_day TEXT NOT NULL,
    app_id TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (device_id, id)
);
CREATE INDEX activity_time ON activity (at_ms, device_id, id);
CREATE INDEX activity_device_day ON activity (device_id, local_day);
CREATE TABLE archives (
    cache_key TEXT PRIMARY KEY NOT NULL,
    body TEXT NOT NULL
);
CREATE TABLE archive_sources (
    cache_key TEXT NOT NULL REFERENCES archives(cache_key) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    activity_id TEXT NOT NULL,
    PRIMARY KEY (cache_key, device_id, activity_id),
    FOREIGN KEY (device_id, activity_id) REFERENCES activity(device_id, id)
);
CREATE INDEX archive_activity ON archive_sources (device_id, activity_id);
CREATE TABLE reports (
    id TEXT PRIMARY KEY NOT NULL,
    range_key TEXT UNIQUE NOT NULL,
    generated_ms INTEGER NOT NULL,
    body TEXT NOT NULL
);
CREATE TABLE report_sources (
    report_id TEXT NOT NULL REFERENCES reports(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    activity_id TEXT NOT NULL,
    PRIMARY KEY (report_id, device_id, activity_id),
    FOREIGN KEY (device_id, activity_id) REFERENCES activity(device_id, id)
);
CREATE INDEX report_activity ON report_sources (device_id, activity_id);
CREATE TRIGGER remove_derived_before_activity_delete BEFORE DELETE ON activity BEGIN
    DELETE FROM reports WHERE id IN (SELECT report_id FROM report_sources WHERE device_id = OLD.device_id AND activity_id = OLD.id);
    DELETE FROM archives WHERE cache_key IN (SELECT cache_key FROM archive_sources WHERE device_id = OLD.device_id AND activity_id = OLD.id);
END;
CREATE TABLE auto_runs (
    day TEXT PRIMARY KEY NOT NULL,
    complete INTEGER NOT NULL,
    failures INTEGER NOT NULL,
    retry_ms INTEGER NOT NULL
);
