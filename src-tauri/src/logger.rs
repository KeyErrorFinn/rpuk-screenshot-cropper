//! A small log for diagnostic reports. Values that could be secrets are never written to it.

use crate::node_compat::now_iso;
use serde_json::{json, Map, Value};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAXIMUM_BYTES: u64 = 2 * 1024 * 1024;
const RECENT_LINES: usize = 500;

pub struct Logger {
    directory: PathBuf,
    writing: Mutex<()>,
}

/// Replaces the value of every key that mentions a token, secret or password.
pub fn redact(value: Value) -> Value {
    match value {
        Value::Array(items) => items.into_iter().map(redact).collect(),
        Value::Object(items) => Value::Object(
            items
                .into_iter()
                .map(|(key, item)| {
                    let name = key.to_lowercase();
                    let secret = ["token", "secret", "password"]
                        .iter()
                        .any(|word| name.contains(word));
                    let item = if secret {
                        "[redacted]".into()
                    } else {
                        redact(item)
                    };
                    (key, item)
                })
                .collect::<Map<_, _>>(),
        ),
        other => other,
    }
}

impl Logger {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            writing: Mutex::new(()),
        }
    }

    pub fn info(&self, event: &str, details: Value) {
        self.append("info", event, details);
    }

    pub fn error(&self, event: &str, details: Value) {
        self.append("error", event, details);
    }

    /// Logging must never get in the way of the work itself, so failures are ignored.
    fn append(&self, level: &str, event: &str, details: Value) {
        let record = json!({ "timestamp": now_iso(), "level": level, "event": event, "details": redact(details) });
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current = self.directory.join("app.log");
        let _ = fs::create_dir_all(&self.directory);
        if fs::metadata(&current).is_ok_and(|metadata| metadata.len() > MAXIMUM_BYTES) {
            let _ = fs::rename(&current, self.directory.join("app.previous.log"));
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(current);
        if let Ok(mut file) = file {
            let _ = file.write_all(format!("{record}\n").as_bytes());
        }
    }

    pub fn recent(&self) -> Vec<Value> {
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let contents: String = ["app.previous.log", "app.log"]
            .iter()
            .filter_map(|name| fs::read_to_string(self.directory.join(name)).ok())
            .collect();
        let lines: Vec<&str> = contents.lines().filter(|line| !line.is_empty()).collect();
        lines[lines.len().saturating_sub(RECENT_LINES)..]
            .iter()
            .map(|line| match serde_json::from_str(line) {
                Ok(record) => redact(record),
                Err(_) => json!({ "timestamp": null, "level": "unknown", "event": "unparseable-log-entry" }),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_removes_nested_tokens_and_passwords() {
        assert_eq!(
            redact(
                json!({ "accessToken": "secret", "nested": [{ "password": "hidden", "value": 2 }] })
            ),
            json!({ "accessToken": "[redacted]", "nested": [{ "password": "[redacted]", "value": 2 }] })
        );
    }

    #[test]
    fn recent_records_contain_no_secrets() {
        let directory = tempfile::tempdir().unwrap();
        let logger = Logger::new(directory.path().join("logs"));
        logger.info(
            "upload.failed",
            json!({ "accessToken": "secret", "filename": "shot.png" }),
        );
        let recent = logger.recent();
        assert_eq!(recent[0]["event"], "upload.failed");
        assert_eq!(
            recent[0]["details"],
            json!({ "accessToken": "[redacted]", "filename": "shot.png" })
        );
        let saved = fs::read_to_string(directory.path().join("logs/app.log")).unwrap();
        assert!(!saved.contains("\"secret\""));
    }

    #[test]
    fn a_full_log_is_set_aside_and_damaged_lines_are_skipped() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("app.log"),
            format!(
                "{}
",
                "x".repeat(MAXIMUM_BYTES as usize)
            ),
        )
        .unwrap();
        let logger = Logger::new(directory.path().into());
        logger.error("later", json!({}));
        let events: Vec<_> = logger
            .recent()
            .iter()
            .map(|record| record["event"].clone())
            .collect();
        assert_eq!(events, ["unparseable-log-entry", "later"]);
        assert!(
            fs::metadata(directory.path().join("app.log"))
                .unwrap()
                .len()
                < 200
        );
    }
}
