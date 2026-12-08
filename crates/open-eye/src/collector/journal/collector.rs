//! Reads system log entries: the systemd journal through `journalctl` on Linux,
//! the unified log through `log show` on macOS.

use crate::collector::DataCreationTime;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::process::Stdio;
use tokio::process::Command;

const JOURNALCTL: &str = "journalctl";
const MACOS_LOG: &str = "/usr/bin/log";
const MACOS_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.f%z";

/// What to read from the journal.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum JournalQuery {
    /// All entries between `since` and `until`, both inclusive.
    Range {
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    },
    /// The newest `n` entries. Not supported on macOS.
    Last(u32),
}

/// One journal entry. The named fields are shortcuts for the common ones,
/// `fields` holds everything the log tool returned. Field names in `fields`
/// differ between Linux and macOS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub timestamp: Option<DateTime<Utc>>,
    pub message: Option<String>,
    /// Syslog priority: 0 (emergency) to 7 (debug).
    /// On macOS derived from `messageType`.
    pub priority: Option<u8>,
    /// systemd unit on Linux, subsystem on macOS.
    pub unit: Option<String>,
    pub identifier: Option<String>,
    pub pid: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub command: Option<String>,
    pub executable: Option<String>,
    pub command_line: Option<String>,
    pub hostname: Option<String>,
    pub transport: Option<String>,
    pub boot_id: Option<String>,
    pub cursor: Option<String>,
    /// Raw log fields. Values are usually strings, but repeated fields are
    /// arrays and non UTF-8 values are arrays of bytes.
    pub fields: BTreeMap<String, Value>,
}

/// Result of a journal query, entries are ordered oldest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalLogs {
    pub collected_at: DateTime<Utc>,
    pub entries: Vec<JournalEntry>,
}

#[derive(Debug)]
pub enum JournalError {
    /// Neither `journalctl` nor the macOS `log` tool can be run.
    Unavailable,
    /// [`JournalQuery::Last`] was used on macOS.
    LastNotSupported,
    /// `since` is after `until`.
    InvalidRange,
    Io(std::io::Error),
    /// The log tool exited with an error.
    Command(String),
    Parse(serde_json::Error),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JournalError::Unavailable => write!(f, "no supported system log tool is available"),
            JournalError::LastNotSupported => write!(
                f,
                "invalid input: Last(n) is not supported on macOS because `log show` cannot \
                 limit by number of entries, use Range {{ since, until }} instead"
            ),
            JournalError::InvalidRange => write!(f, "since must not be after until"),
            JournalError::Io(e) => write!(f, "IO error: {}", e),
            JournalError::Command(s) => write!(f, "log command failed: {}", s),
            JournalError::Parse(e) => write!(f, "Invalid log output: {}", e),
        }
    }
}

impl std::error::Error for JournalError {}

impl From<std::io::Error> for JournalError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            ErrorKind::NotFound => JournalError::Unavailable,
            _ => JournalError::Io(e),
        }
    }
}

impl JournalLogs {
    /// Whether the system log can be read on this machine.
    pub async fn is_available() -> bool {
        if cfg!(target_os = "macos") {
            return std::path::Path::new(MACOS_LOG).exists();
        }
        Command::new(JOURNALCTL)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|status| status.success())
    }

    /// Reads the entries matching `query`.
    ///
    /// Only entries the current user is allowed to see are returned, run as
    /// root (or in the `systemd-journal` group) to get the whole system.
    /// The result is held in memory, so keep ranges reasonably small.
    ///
    /// On macOS only [`JournalQuery::Range`] works.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use open_eye::collector::journal::collector::{JournalLogs, JournalQuery};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let logs = JournalLogs::query(JournalQuery::Last(100)).await?;
    /// println!("{}", logs.to_json()?);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn query(query: JournalQuery) -> Result<JournalLogs, JournalError> {
        let macos = cfg!(target_os = "macos");
        let (program, args) = if macos {
            (MACOS_LOG, build_macos_args(query)?)
        } else {
            (JOURNALCTL, build_args(query)?)
        };
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;

        if !output.status.success() {
            return Err(JournalError::Command(format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }

        let entries = if macos {
            let mut entries = parse_output(&output.stdout, JournalEntry::from_macos_fields)?;
            // `log show` only takes whole seconds, so cut to the exact range.
            // This also drops lines which are not log entries.
            if let JournalQuery::Range { since, until } = query {
                entries.retain(|e| e.timestamp.is_some_and(|t| t >= since && t <= until));
            }
            entries
        } else {
            parse_output(&output.stdout, JournalEntry::from_fields)?
        };

        Ok(JournalLogs {
            collected_at: Utc::now(),
            entries,
        })
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

impl DataCreationTime for JournalLogs {
    fn get_data_creation_time(&self) -> i64 {
        self.collected_at.timestamp()
    }
}

fn build_args(query: JournalQuery) -> Result<Vec<String>, JournalError> {
    // --all keeps long and unprintable values, which are otherwise null
    let mut args: Vec<String> = ["--output=json", "--all", "--no-pager", "--quiet"]
        .map(String::from)
        .to_vec();

    match query {
        JournalQuery::Range { since, until } => {
            if since > until {
                return Err(JournalError::InvalidRange);
            }
            // "@<epoch>" is independent of the server's timezone
            let epoch =
                |t: DateTime<Utc>| format!("@{}.{:06}", t.timestamp(), t.timestamp_subsec_micros());
            args.push(format!("--since={}", epoch(since)));
            args.push(format!("--until={}", epoch(until)));
        }
        JournalQuery::Last(n) => args.push(format!("--lines={n}")),
    }

    Ok(args)
}

fn build_macos_args(query: JournalQuery) -> Result<Vec<String>, JournalError> {
    let JournalQuery::Range { since, until } = query else {
        return Err(JournalError::LastNotSupported);
    };
    if since > until {
        return Err(JournalError::InvalidRange);
    }
    // info and debug entries are left out by default
    let mut args: Vec<String> = ["show", "--style", "ndjson", "--info", "--debug"]
        .map(String::from)
        .to_vec();
    args.extend([
        "--start".to_string(),
        format!("@{}", since.timestamp()),
        "--end".to_string(),
        format!("@{}", until.timestamp() + 1),
    ]);

    Ok(args)
}

/// Both tools print one JSON object per line.
fn parse_output(
    output: &[u8],
    to_entry: fn(BTreeMap<String, Value>) -> JournalEntry,
) -> Result<Vec<JournalEntry>, JournalError> {
    output
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_slice(line)
                .map(to_entry)
                .map_err(JournalError::Parse)
        })
        .collect()
}

impl JournalEntry {
    fn from_fields(fields: BTreeMap<String, Value>) -> JournalEntry {
        let text = |key: &str| fields.get(key).and_then(value_to_string);
        let number = |key: &str| text(key).and_then(|v| v.parse::<u32>().ok());

        JournalEntry {
            timestamp: text("__REALTIME_TIMESTAMP")
                .and_then(|v| v.parse().ok())
                .and_then(DateTime::from_timestamp_micros),
            message: text("MESSAGE"),
            priority: text("PRIORITY").and_then(|v| v.parse().ok()),
            unit: text("_SYSTEMD_UNIT"),
            identifier: text("SYSLOG_IDENTIFIER"),
            pid: number("_PID"),
            uid: number("_UID"),
            gid: number("_GID"),
            command: text("_COMM"),
            executable: text("_EXE"),
            command_line: text("_CMDLINE"),
            hostname: text("_HOSTNAME"),
            transport: text("_TRANSPORT"),
            boot_id: text("_BOOT_ID"),
            cursor: text("__CURSOR"),
            fields,
        }
    }

    fn from_macos_fields(fields: BTreeMap<String, Value>) -> JournalEntry {
        let text = |key: &str| {
            fields
                .get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(String::from)
        };
        let number = |key: &str| {
            fields
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        };
        let executable = text("processImagePath");
        let process_name = executable
            .as_deref()
            .and_then(|path| path.rsplit('/').next())
            .map(String::from);

        JournalEntry {
            timestamp: text("timestamp")
                .and_then(|v| DateTime::parse_from_str(&v, MACOS_TIME_FORMAT).ok())
                .map(|t| t.with_timezone(&Utc)),
            message: text("eventMessage"),
            priority: text("messageType").and_then(|v| match v.as_str() {
                "Fault" => Some(2),
                "Error" => Some(3),
                "Default" => Some(5),
                "Info" => Some(6),
                "Debug" => Some(7),
                _ => None,
            }),
            unit: text("subsystem"),
            identifier: process_name.clone(),
            pid: number("processID"),
            uid: number("userID"),
            gid: None,
            command: process_name,
            executable,
            command_line: None,
            hostname: None,
            transport: None,
            boot_id: text("bootUUID"),
            cursor: None,
            fields,
        }
    }
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            // either the bytes of a non UTF-8 value or a repeated field
            let bytes: Option<Vec<u8>> = items
                .iter()
                .map(|v| v.as_u64().and_then(|b| u8::try_from(b).ok()))
                .collect();
            match bytes {
                Some(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                None => {
                    let parts: Vec<String> = items.iter().filter_map(value_to_string).collect();
                    Some(parts.join("\n"))
                }
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_args_for_last_n() {
        let args = build_args(JournalQuery::Last(25)).unwrap();

        assert!(args.contains(&"--output=json".to_string()));
        assert!(args.contains(&"--lines=25".to_string()));
    }

    #[test]
    fn builds_args_for_range() {
        let args = build_args(JournalQuery::Range {
            since: DateTime::from_timestamp_micros(1_700_000_000_000_005).unwrap(),
            until: DateTime::from_timestamp(1_700_000_060, 0).unwrap(),
        })
        .unwrap();

        assert!(args.contains(&"--since=@1700000000.000005".to_string()));
        assert!(args.contains(&"--until=@1700000060.000000".to_string()));
    }

    #[test]
    fn rejects_reversed_range() {
        let result = build_args(JournalQuery::Range {
            since: DateTime::from_timestamp(20, 0).unwrap(),
            until: DateTime::from_timestamp(10, 0).unwrap(),
        });

        assert!(matches!(result, Err(JournalError::InvalidRange)));
    }

    #[test]
    fn parses_entries_and_keeps_all_fields() {
        let output = br#"{"__REALTIME_TIMESTAMP":"1700000000000000","MESSAGE":"hello","PRIORITY":"6","_PID":"42","CUSTOM":"x"}
{"MESSAGE":[104,105],"PRIORITY":"3"}
"#;

        let entries = parse_output(output, JournalEntry::from_fields).unwrap();

        println!("{:#?}", entries);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].timestamp.unwrap().timestamp(), 1_700_000_000);
        assert_eq!(entries[0].message.as_deref(), Some("hello"));
        assert_eq!(entries[0].priority, Some(6));
        assert_eq!(entries[0].pid, Some(42));
        assert_eq!(entries[0].fields["CUSTOM"], "x");
        assert_eq!(entries[1].message.as_deref(), Some("hi"));
    }

    #[test]
    fn joins_repeated_fields() {
        let value = serde_json::json!(["a", "b"]);

        assert_eq!(value_to_string(&value).as_deref(), Some("a\nb"));
    }

    #[test]
    fn macos_rejects_last_n_with_explanation() {
        let error = build_macos_args(JournalQuery::Last(5)).unwrap_err();

        assert!(matches!(error, JournalError::LastNotSupported));
        assert!(error
            .to_string()
            .contains("Last(n) is not supported on macOS"));
    }

    #[test]
    fn parses_macos_entries() {
        let output = br#"{"timestamp":"2026-12-07 18:10:48.851593+0100","eventMessage":"hi","messageType":"Error","processID":334,"userID":0,"processImagePath":"\/usr\/libexec\/powerd","subsystem":""}
"#;

        let entries = parse_output(output, JournalEntry::from_macos_fields).unwrap();

        assert_eq!(
            entries[0].timestamp.unwrap().to_rfc3339(),
            "2026-12-07T17:10:48.851593+00:00"
        );
        assert_eq!(entries[0].message.as_deref(), Some("hi"));
        assert_eq!(entries[0].priority, Some(3));
        assert_eq!(entries[0].pid, Some(334));
        assert_eq!(entries[0].command.as_deref(), Some("powerd"));
        assert_eq!(entries[0].unit, None);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn reads_real_macos_log() {
        let until = Utc::now();
        let since = until - chrono::Duration::seconds(5);

        let logs = JournalLogs::query(JournalQuery::Range { since, until })
            .await
            .unwrap();

        println!(
            "{} entries, first: {:?}",
            logs.entries.len(),
            logs.entries.first()
        );
        assert!(!logs.entries.is_empty());
    }

    #[cfg(not(target_os = "macos"))]
    #[ignore = "requires journalctl"]
    #[tokio::test]
    async fn reads_real_journal() {
        let logs = JournalLogs::query(JournalQuery::Last(5)).await.unwrap();
        println!("{}", logs.to_json().unwrap());
        assert!(!logs.entries.is_empty() && logs.entries.len() <= 5);

        let range = JournalQuery::Range {
            since: logs.entries[0].timestamp.unwrap(),
            until: Utc::now(),
        };
        let ranged = JournalLogs::query(range).await.unwrap();
        assert!(ranged.entries.len() >= logs.entries.len());
    }
}
