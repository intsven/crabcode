//! Keeping a session's prompt cache warm while it is idle.
//!
//! A provider drops a cache entry after a minute or two without a request.
//! The next turn then pays full price for the whole prefix -- system prompt,
//! tool schemas, the memory's view -- even though none of it changed. Warming
//! re-sends the last request with a short keep-alive question appended, so the
//! prefix stays cached and the next real turn only pays for its new bytes
//! (cached input is typically 50x cheaper than fresh input).
//!
//! Modelled on opencode V2's `opencode.warming` plugin:
//!
//! - off unless `warming` is set in the config;
//! - the interval is `interval` or, for `"auto"`, a little under the five
//!   minutes most explicit caches last;
//! - pings stop `duration` after the last real request;
//! - only the session the user is actually working in is kept warm, and only
//!   while nothing is streaming (a ping must never race a real turn).
//!
//! The last request is kept as the bytes that went on the wire, not as a
//! transcript: the ping must reproduce the prefix byte for byte, or the
//! provider sees a different prompt and caches nothing.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::config::configuration::WarmingConfig;
use crate::llm::client::WarmPayload;

/// What a keep-alive asks for, when the config names nothing.
pub const DEFAULT_PROMPT: &str =
    "This is a keep-alive request. Do not perform any work or use tools. Reply with exactly: OK";

/// `"auto"`: a little under the five minutes most explicit caches last.
pub const AUTO_INTERVAL: Duration = Duration::from_secs(4 * 60);

/// How often the background loop looks for a ping to send.
const TICK: Duration = Duration::from_secs(15);

/// The requests in flight right now. A ping waits for zero.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

#[derive(Default)]
struct State {
    settings: Option<Settings>,
    /// The session the user is working in, if it has sent a request since.
    active_session: Option<String>,
    /// The last request of that session, and when to ping it again.
    pending: Option<Pending>,
}

#[derive(Clone)]
struct Settings {
    prompt: String,
    interval: Duration,
    duration: Duration,
}

struct Pending {
    payload: WarmPayload,
    /// The epoch of the last request (real or ping).
    last: Instant,
    /// When pings stop, counted from the last real request.
    until: Instant,
}

/// A request in flight, so warming holds off while it runs.
pub struct ActiveGuard;

impl ActiveGuard {
    pub fn new() -> Self {
        ACTIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Default for ActiveGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether anything is streaming right now.
pub fn busy() -> bool {
    ACTIVE.load(Ordering::SeqCst) > 0
}

/// Take the memory's settings from the merged config.
///
/// Called on startup and on every config reload. The background loop is
/// started once, the first time warming is on.
pub fn configure(config: &WarmingConfig) {
    let settings = config.enabled.then(|| Settings {
        prompt: config
            .prompt
            .clone()
            .unwrap_or_else(|| DEFAULT_PROMPT.to_string()),
        interval: config
            .interval_secs
            .map_or(AUTO_INTERVAL, |secs| Duration::from_secs(secs.max(1))),
        duration: config.duration(),
    });
    // One line per config apply: the difference between "off" and "on but
    // never armed" is otherwise invisible from outside the process.
    crate::emit_log!(
        "[warming] {} interval={}s duration={}s",
        if config.enabled { "on" } else { "off" },
        config.interval().as_secs(),
        config.duration().as_secs()
    );
    {
        let mut state = state().lock().unwrap();
        state.settings = settings;
        // Off, or a shorter window: nothing that is waiting stays valid.
        if state.settings.is_none() {
            state.pending = None;
        }
    }
    if config.enabled {
        ensure_started();
    }
}

/// Whether warming is on.
pub fn enabled() -> bool {
    state().lock().unwrap().settings.is_some()
}

/// The session the user is working in: only it is kept warm.
///
/// A subagent's request must not take over the warm slot, so the app marks the
/// session a turn was started in and the request hook only records that one.
pub fn set_active_session(session_id: &str) {
    let mut state = state().lock().unwrap();
    if state.active_session.as_deref() != Some(session_id) {
        state.active_session = Some(session_id.to_string());
        state.pending = None;
    }
}

/// Record the request that just went out, so it can be re-sent later.
///
/// Ignored when warming is off, when the request belongs to some other session
/// (a subagent, a compaction call), or while a ping is the thing that sent it.
pub fn note(session_id: &str, payload: WarmPayload) {
    let mut state = state().lock().unwrap();
    let Some(settings) = state.settings.as_ref() else {
        return;
    };
    if state.active_session.as_deref() != Some(session_id) {
        return;
    }
    crate::emit_debug!(
        "[warming] armed messages={} tools={}",
        payload.messages.len(),
        payload.tools.len()
    );
    let now = Instant::now();
    state.pending = Some(Pending {
        payload,
        last: now,
        until: now + settings.duration,
    });
}

/// The ping that is due now, if one is.
fn due(now: Instant) -> Option<(WarmPayload, String)> {
    let mut state = state().lock().unwrap();
    let prompt = state.settings.as_ref()?.prompt.clone();
    let interval = state.settings.as_ref()?.interval;
    let pending = state.pending.as_mut()?;
    if now >= pending.until {
        state.pending = None;
        return None;
    }
    if now.duration_since(pending.last) < interval {
        return None;
    }
    pending.last = now;
    Some((pending.payload.clone(), prompt))
}

fn ensure_started() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(TICK).await;
            // Never ping over a real request: the ping would share the cache
            // key and the two replies would interleave.
            if busy() || !enabled() {
                continue;
            }
            let Some((payload, prompt)) = due(Instant::now()) else {
                continue;
            };
            match crate::llm::client::warm_request(&payload, &prompt).await {
                Ok(()) => crate::emit_log!("[warming] kept the session's prompt cache warm"),
                Err(error) => crate::emit_log!("[warming] ping failed: {}", error),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(interval: Duration, duration: Duration) -> Settings {
        Settings {
            prompt: "ping".to_string(),
            interval,
            duration,
        }
    }

    fn store(interval: Duration, duration: Duration) {
        let mut state = state().lock().unwrap();
        state.settings = Some(settings(interval, duration));
        state.active_session = Some("s1".to_string());
        state.pending = Some(Pending {
            payload: WarmPayload::for_test(),
            last: Instant::now(),
            until: Instant::now() + duration,
        });
    }

    #[test]
    fn a_ping_waits_for_the_interval() {
        store(Duration::from_secs(60), Duration::from_secs(600));
        assert!(due(Instant::now()).is_none(), "too early");
        let later = Instant::now() + Duration::from_secs(61);
        assert!(due(later).is_some(), "due once the interval has passed");
        // A ping that was sent resets the clock.
        assert!(due(later).is_none());
        assert!(due(later + Duration::from_secs(61)).is_some());
    }

    #[test]
    fn pings_stop_when_the_window_closes() {
        store(Duration::from_secs(60), Duration::from_secs(120));
        assert!(due(Instant::now() + Duration::from_secs(121)).is_none());
        assert!(
            state().lock().unwrap().pending.is_none(),
            "an expired session is forgotten, not pinged forever"
        );
    }

    #[test]
    fn nothing_is_due_when_warming_is_off() {
        {
            let mut state = state().lock().unwrap();
            state.settings = None;
            state.pending = None;
        }
        assert!(due(Instant::now() + Duration::from_secs(600)).is_none());
        assert!(!enabled());
    }

    #[test]
    fn auto_interval_is_under_a_five_minute_cache() {
        assert_eq!(AUTO_INTERVAL, Duration::from_secs(240));
        assert!(AUTO_INTERVAL < Duration::from_secs(300));
    }
}
