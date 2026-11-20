use anyhow::Result;
use chrono::Local;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum in-memory entries kept for the logs viewer (`/logs`).
const MAX_RING_ENTRIES: usize = 1000;
/// Session ids are user-influenced; only these chars survive into a file name.
const MAX_SESSION_ID_LEN: usize = 64;

// Logging is always on: the ring buffer feeds the `/logs` viewer and every
// entry is appended to a per-session file under `<state>/crabcode/logs/`.
// `set_enabled` is kept for `--emit-logs` compat but no longer gates writes.
static LOGGING_ENABLED: AtomicBool = AtomicBool::new(true);
static RING: Mutex<VecDeque<LogEntry>> = Mutex::new(VecDeque::new());
static CURRENT_SESSION: Mutex<Option<String>> = Mutex::new(None);

/// Bounded channel feeding a background thread that owns the log file handle.
/// UI-thread callers only `try_send`, so disk I/O never blocks them.
const LOG_CHANNEL_CAP: usize = 4096;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
const LOG_FLUSH_BATCH: usize = 64;

static LOG_TX: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();

fn log_tx() -> &'static mpsc::SyncSender<String> {
    LOG_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(LOG_CHANNEL_CAP);
        thread::spawn(move || log_writer(rx));
        tx
    })
}

/// Background writer: keeps one append handle open per session path and
/// flushes buffered lines periodically. Runs off the UI thread.
fn log_writer(rx: mpsc::Receiver<String>) {
    let mut file: Option<fs::File> = None;
    let mut current_path: Option<PathBuf> = None;
    let mut buf: Vec<String> = Vec::with_capacity(LOG_FLUSH_BATCH);
    let mut last_flush = Instant::now();

    let due = |buf: &Vec<String>, last: &Instant| -> bool {
        buf.len() >= LOG_FLUSH_BATCH || last.elapsed() >= LOG_FLUSH_INTERVAL
    };

    while let Ok(line) = rx.recv() {
        let path = current_log_file();
        let need_reopen = file.is_none() || current_path.as_ref() != Some(&path);
        if need_reopen {
            if let Some(mut f) = file.take() {
                let _ = f.flush();
            }
            let dir = logs_dir();
            let _ = fs::create_dir_all(&dir);
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(f) => {
                    file = Some(f);
                    current_path = Some(path);
                }
                Err(_) => {
                    // Cannot persist; drop the line, never block the caller.
                    continue;
                }
            }
        }

        buf.push(line);
        if due(&buf, &last_flush) {
            if let Some(f) = file.as_mut() {
                for line in buf.drain(..) {
                    let _ = f.write_all(line.as_bytes());
                }
                let _ = f.flush();
            }
            buf.clear();
            last_flush = Instant::now();
        }
    }

    // Drain any buffered lines before the thread exits.
    if !buf.is_empty() {
        if let Some(f) = file.as_mut() {
            for line in buf.drain(..) {
                let _ = f.write_all(line.as_bytes());
            }
            let _ = f.flush();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogLevel {
    Error,
    Warning,
    Info,
    Debug,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Error => "ERROR",
            LogLevel::Warning => "WARN",
            LogLevel::Info => "INFO",
            LogLevel::Debug => "DEBUG",
        }
    }

    pub fn all() -> [LogLevel; 4] {
        [
            LogLevel::Error,
            LogLevel::Warning,
            LogLevel::Info,
            LogLevel::Debug,
        ]
    }
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
    pub session_id: Option<String>,
}

impl LogEntry {
    pub fn display_line(&self) -> String {
        format!(
            "[{}] [{}] {}",
            self.timestamp,
            self.level.as_str(),
            self.message
        )
    }
}

pub fn set_enabled(_enabled: bool) {
    // Always-on since the logs viewer needs history. Kept so `--emit-logs`
    // and existing call sites keep compiling.
    LOGGING_ENABLED.store(true, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    true
}

/// Point subsequent file writes at this session's log file.
pub fn set_session(session_id: &str) {
    if let Ok(mut current) = CURRENT_SESSION.lock() {
        *current = Some(session_id.to_string());
    }
}

pub fn current_session_id() -> Option<String> {
    CURRENT_SESSION.lock().ok().and_then(|s| s.clone())
}

fn sanitize_session_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    let short: String = trimmed.chars().take(MAX_SESSION_ID_LEN).collect();
    if short.is_empty() {
        "app".to_string()
    } else {
        short
    }
}

pub fn logs_dir() -> PathBuf {
    crate::persistence::get_data_dir().join("logs")
}

pub fn current_log_file() -> PathBuf {
    let session = CURRENT_SESSION
        .lock()
        .ok()
        .and_then(|s| s.clone())
        .unwrap_or_default();
    let name = if session.is_empty() {
        "app".to_string()
    } else {
        sanitize_session_id(&session)
    };
    logs_dir().join(format!("session-{}.log", name))
}

#[allow(unused_must_use)]
pub fn log_at(level: LogLevel, message: &str) -> Result<()> {
    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let session_id = CURRENT_SESSION.lock().ok().and_then(|s| s.clone());
    let entry = LogEntry {
        timestamp: timestamp.clone(),
        level,
        message: message.to_string(),
        session_id: session_id.clone(),
    };

    if let Ok(mut ring) = RING.lock() {
        ring.push_back(entry);
        while ring.len() > MAX_RING_ENTRIES {
            ring.pop_front();
        }
    }

    let session_tag = session_id
        .as_deref()
        .unwrap_or("app")
        .chars()
        .take(24)
        .collect::<String>();
    let log_line = format!(
        "[{}] [{}] [{}] {}\n",
        timestamp,
        level.as_str(),
        session_tag,
        message.replace(['\n', '\r'], " "),
    );

    // Offload the file write to the background writer so per-call disk I/O
    // (create_dir_all + open append + write_all) never blocks the UI thread,
    // e.g. while the agent loop streams and emits one log line per chunk.
    let _ = log_tx().try_send(log_line);

    Ok(())
}

/// Back-compat entry point: unlevelled messages are `Info`.
pub fn log(message: &str) -> Result<()> {
    log_at(LogLevel::Info, message)
}

pub fn error(message: &str) -> Result<()> {
    log_at(LogLevel::Error, message)
}

pub fn warn(message: &str) -> Result<()> {
    log_at(LogLevel::Warning, message)
}

pub fn info(message: &str) -> Result<()> {
    log_at(LogLevel::Info, message)
}

pub fn debug(message: &str) -> Result<()> {
    log_at(LogLevel::Debug, message)
}

/// Snapshot of the in-memory ring, oldest first.
pub fn entries() -> Vec<LogEntry> {
    RING.lock()
        .map(|ring| ring.iter().cloned().collect())
        .unwrap_or_default()
}

pub fn filtered_entries(levels: &[LogLevel]) -> Vec<LogEntry> {
    RING.lock()
        .map(|ring| {
            ring.iter()
                .filter(|e| levels.contains(&e.level))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn clear_entries() {
    if let Ok(mut ring) = RING.lock() {
        ring.clear();
    }
}

#[macro_export]
macro_rules! emit_log {
    ($message:expr) => {{
        let _ = $crate::logging::log($message);
    }};
    ($fmt:expr, $($arg:tt)*) => {{
        let _ = $crate::logging::log(&format!($fmt, $($arg)*));
    }};
}

#[macro_export]
macro_rules! emit_error {
    ($message:expr) => {{
        let _ = $crate::logging::error($message);
    }};
    ($fmt:expr, $($arg:tt)*) => {{
        let _ = $crate::logging::error(&format!($fmt, $($arg)*));
    }};
}

#[macro_export]
macro_rules! emit_warn {
    ($message:expr) => {{
        let _ = $crate::logging::warn($message);
    }};
    ($fmt:expr, $($arg:tt)*) => {{
        let _ = $crate::logging::warn(&format!($fmt, $($arg)*));
    }};
}

#[macro_export]
macro_rules! emit_debug {
    ($message:expr) => {{
        let _ = $crate::logging::debug($message);
    }};
    ($fmt:expr, $($arg:tt)*) => {{
        let _ = $crate::logging::debug(&format!($fmt, $($arg)*));
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_caps_at_max_entries() {
        clear_entries();
        for i in 0..(MAX_RING_ENTRIES + 50) {
            let _ = log_at(LogLevel::Info, &format!("ring-cap-marker msg {}", i));
        }
        let all = entries();
        assert_eq!(all.len(), MAX_RING_ENTRIES);
        // Other tests share the ring; only assert the cap holds and our
        // marker made it in.
        assert!(all.iter().any(|e| e.message.contains("ring-cap-marker")));
        clear_entries();
    }

    #[test]
    fn level_filter_keeps_only_selected() {
        clear_entries();
        let _ = log_at(LogLevel::Error, "level-filter-marker boom");
        let _ = log_at(LogLevel::Info, "level-filter-marker hello");
        let _ = log_at(LogLevel::Debug, "level-filter-marker detail");
        // Other tests share the global ring, so scope every assertion to
        // this test's marker.
        let marked = |list: Vec<LogEntry>| {
            list.into_iter()
                .filter(|e| e.message.contains("level-filter-marker"))
                .collect::<Vec<_>>()
        };
        let errors = marked(filtered_entries(&[LogLevel::Error]));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("boom"));
        let all = marked(filtered_entries(&LogLevel::all()));
        assert_eq!(all.len(), 3);
        clear_entries();
    }

    #[test]
    fn sanitize_session_id_rejects_path_traversal() {
        assert_eq!(sanitize_session_id("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_session_id(""), "app");
        assert_eq!(sanitize_session_id("abc-123_X"), "abc-123_X");
    }
}
