//! Bounded, private, redacted audit records for device writes.
//!
//! Every executed command lands one record: timestamp, device, action,
//! outcome and a whitelisted detail. Raw device payloads never enter the log;
//! only our own scalar fields survive redaction. The log is in-memory and
//! capped: oldest records are evicted, so it can never grow unbounded.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use super::controls::{CommandKind, ControlError, Outcome};

/// Maximum records kept; older ones are evicted.
pub const MAX_RECORDS: usize = 256;

/// Detail keys allowed into the log. Anything else (future device fields,
/// bulk payloads) is dropped.
const REDACT_KEYS: &[&str] = &[
    "action",
    "reconciled",
    "play_status_before",
    "play_status_after",
    "seek_ms",
    "position_ms",
    "before",
    "after",
    "is_mute",
    "volume_after",
    "ceiling",
    "over_ceiling",
    "tag",
    "index",
    "screen_on",
    "sent",
    "online",
    "value",
    "note",
    "kind",
    "reason",
    "status",
];

#[derive(Debug, Clone)]
#[allow(dead_code)] // fields read by the bounded/redaction tests and future audit surface
pub struct AuditRecord {
    pub ts_unix: u64,
    pub device: String,
    pub action: String,
    pub outcome: String,
    pub detail: Value,
}

impl AuditRecord {
    /// Build one record from an executed command's outcome.
    pub fn from_outcome(
        device: &str,
        action: CommandKind,
        result: &Result<Outcome, ControlError>,
    ) -> Self {
        let (outcome, detail) = match result {
            Ok(Outcome::Verified { detail }) => ("verified".to_string(), detail.clone()),
            Ok(Outcome::Unverified { detail }) => ("unverified".to_string(), detail.clone()),
            Err(error) => (error.category().to_string(), json_error(error)),
        };
        Self {
            ts_unix: now_unix(),
            device: device.to_string(),
            action: action.to_string(),
            outcome,
            detail: redact(&detail),
        }
    }
}

fn json_error(error: &ControlError) -> Value {
    serde_json::to_value(error).unwrap_or(Value::Null)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Keep whitelisted keys only; truncate long scalar strings.
fn redact(detail: &Value) -> Value {
    match detail {
        Value::Object(map) => {
            let mut kept = Map::new();
            for (key, value) in map {
                if !REDACT_KEYS.contains(&key.as_str()) {
                    continue;
                }
                kept.insert(
                    key.clone(),
                    match value {
                        Value::String(s) if s.chars().count() > 200 => {
                            Value::String(s.chars().take(200).collect())
                        }
                        other => other.clone(),
                    },
                );
            }
            Value::Object(kept)
        }
        _ => Value::Null,
    }
}

/// Shared, bounded record store. Clone shares the same log.
#[derive(Default)]
pub struct AuditLog {
    records: Arc<StdMutex<VecDeque<AuditRecord>>>,
}

impl Clone for AuditLog {
    fn clone(&self) -> Self {
        Self {
            records: Arc::clone(&self.records),
        }
    }
}

impl AuditLog {
    pub fn new() -> Self {
        Self {
            records: Arc::new(StdMutex::new(VecDeque::new())),
        }
    }

    /// Record one entry; evicts the oldest beyond the bound.
    pub fn record(&self, record: AuditRecord) {
        let mut records = self.records.lock().expect("audit mutex uncontended");
        records.push_back(record);
        while records.len() > MAX_RECORDS {
            records.pop_front();
        }
    }

    /// Records newest first.
    #[allow(dead_code)] // consumed by Device::audit_records and tests
    pub fn recent(&self) -> Vec<AuditRecord> {
        self.records
            .lock()
            .expect("audit mutex uncontended")
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    #[allow(dead_code)] // consumed by tests until audit reporting lands
    pub fn len(&self) -> usize {
        self.records.lock().expect("audit mutex uncontended").len()
    }

    #[allow(dead_code)] // consumed by tests until audit reporting lands
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result() -> Result<Outcome, ControlError> {
        Ok(Outcome::Verified {
            detail: serde_json::json!({
                "action": "volume_set",
                "before": 120,
                "after": 124,
                "scale": "0-200",
                "note": "x".repeat(500),
                "huge": [1, 2, 3],
            }),
        })
    }

    #[test]
    fn records_are_bounded() {
        let log = AuditLog::new();
        for _ in 0..(MAX_RECORDS + 40) {
            log.record(AuditRecord::from_outcome(
                "dev",
                CommandKind::PlayPause,
                &result(),
            ));
        }
        assert_eq!(log.len(), MAX_RECORDS);
    }

    #[test]
    fn records_keep_only_whitelisted_redacted_detail() {
        let log = AuditLog::new();
        log.record(AuditRecord::from_outcome(
            "dev",
            CommandKind::PlayPause,
            &result(),
        ));
        let record = log.recent().remove(0);
        assert_eq!(record.outcome, "verified");
        assert_eq!(record.detail["before"], 120);
        assert_eq!(record.detail["after"], 124);
        assert!(record.detail.get("scale").is_none());
        assert!(record.detail.get("huge").is_none());
        assert_eq!(record.detail["note"].as_str().unwrap().chars().count(), 200);
    }
}
