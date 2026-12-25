//! JSONL audit logging for Arbiter.

use chrono::Utc;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use uuid::Uuid;

pub fn default_audit_path() -> PathBuf {
    if let Ok(xdg_state) = std::env::var("XDG_STATE_HOME") {
        if !xdg_state.is_empty() {
            return PathBuf::from(xdg_state).join("arbiter").join("audit.jsonl");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("arbiter")
        .join("audit.jsonl")
}

#[derive(Debug, Clone)]
pub struct AuditLogger {
    pub path: PathBuf,
}

impl Default for AuditLogger {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AuditLogger {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path: path.unwrap_or_else(default_audit_path),
        }
    }

    fn write_record(&self, mut record: serde_json::Map<String, Value>) -> String {
        let audit_id = Uuid::new_v4().simple().to_string()[..12].to_string();
        record.insert("id".to_string(), Value::String(audit_id.clone()));
        record.insert(
            "timestamp".to_string(),
            Value::String(Utc::now().to_rfc3339()),
        );

        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            if let Ok(line) = serde_json::to_string(&Value::Object(record)) {
                let _ = writeln!(file, "{line}");
            }
        }
        audit_id
    }

    #[allow(clippy::too_many_arguments)]
    pub fn log_decision(
        &self,
        actor: &str,
        pair: &[String],
        action: &str,
        reason: &str,
        edges: Vec<Value>,
        permanent: bool,
        outcome: &str,
    ) -> String {
        let mut map = serde_json::Map::new();
        map.insert("kind".to_string(), json!("decision"));
        map.insert("actor".to_string(), json!(actor));
        map.insert("command".to_string(), json!(pair.join(" ⟷ ")));
        map.insert("pair".to_string(), json!(pair));
        map.insert("action".to_string(), json!(action));
        map.insert("permanent".to_string(), json!(permanent));
        map.insert("reason".to_string(), json!(reason));
        map.insert("edges".to_string(), Value::Array(edges));
        map.insert("exit_code".to_string(), Value::Null);
        map.insert("observed_writes".to_string(), json!([]));
        map.insert("outcome".to_string(), json!(outcome));
        self.write_record(map)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn log_job(
        &self,
        actor: &str,
        command: &str,
        job_id: &str,
        exit_code: i32,
        observed_writes: &[String],
        edges: Vec<Value>,
        outcome: &str,
        reason: &str,
    ) -> String {
        let mut map = serde_json::Map::new();
        map.insert("kind".to_string(), json!("job"));
        map.insert("job_id".to_string(), json!(job_id));
        map.insert("actor".to_string(), json!(actor));
        map.insert("command".to_string(), json!(command));
        map.insert("reason".to_string(), json!(reason));
        map.insert("edges".to_string(), Value::Array(edges));
        map.insert("exit_code".to_string(), json!(exit_code));
        map.insert("observed_writes".to_string(), json!(observed_writes));
        map.insert("outcome".to_string(), json!(outcome));
        self.write_record(map)
    }

    pub fn read_records(&self, limit: usize) -> Vec<Value> {
        if !self.path.is_file() {
            return Vec::new();
        }
        let Ok(content) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut records: Vec<Value> = content
            .lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    serde_json::from_str::<Value>(trimmed).ok()
                }
            })
            .collect();
        if limit > 0 && records.len() > limit {
            records = records.split_off(records.len() - limit);
        }
        records
    }
}
