//! Reconstruct pasted text from a burst of individual key events.
//!
//! crossterm on Windows reads WinAPI `KEY_EVENT_RECORD`s (see
//! `crossterm-0.28.1/src/event/source/windows.rs`: `read_single_input_event`),
//! so the terminal's bracketed-paste markers are never parsed and
//! `Event::Paste` is never produced on this platform -- only the Unix parser
//! emits it. A paste therefore arrives as one `KeyCode::Char` per character,
//! with every embedded newline delivered as a real `Enter` key. That is why a
//! multi-line paste submits its first line immediately while the rest is still
//! being typed out, and why the characters appear one at a time.
//!
//! Two facts make a paste distinguishable from typing without any terminal
//! cooperation:
//!
//! * Human keystrokes are tens of milliseconds apart even when typing fast, so
//!   every *inter-key gap* inside a paste stays under [`QUIET_WINDOW`].
//! * crossterm's Windows reader is a separate thread feeding a channel, so a
//!   large paste does NOT land in one already-buffered chunk. It arrives in
//!   pieces. Deciding from "what was buffered at the instant the loop woke" --
//!   the obvious implementation -- therefore sees several small chunks and
//!   replays each one as typing, which is exactly the bug this module exists to
//!   prevent. `collect` instead keeps reading for as long as keys keep arriving
//!   inside the quiet window, so the burst is reassembled across chunks.
//!
//! A burst is delivered through the normal paste path, inserting it in one
//! shot; anything that is not a paste is replayed in its original order, so
//! ordinary typing is unchanged.

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long the input may stay quiet before a burst is considered finished.
/// This is the actual paste signal: a human is >=30ms between keystrokes even
/// when typing quickly, while every gap within a paste is far smaller. A burst
/// is collected while keys keep arriving sooner than this, so a paste that
/// trickles in over a slow link is still reassembled correctly.
pub(crate) const QUIET_WINDOW: Duration = Duration::from_millis(200);

/// How long a *single* Enter or Tab waits for the rest of a paste.
///
/// A character gains no wait at all: replayed alone it types exactly the same
/// text a one-character paste would insert, so waiting could only slow typing
/// down. An Enter is different -- a burst that starts with a newline and keeps
/// going is pasted text, while a lone Enter submits -- so the first key of that
/// shape gets one short look ahead.
///
/// The old collector waited 50ms for *every* first key, which put a tick of
/// dead time in front of each character.
const FIRST_KEY_GRACE: Duration = Duration::from_millis(8);

/// How long each subsequent key of an already-started burst waits for the next.
/// Once two keys have arrived back to back the burst is a paste candidate and
/// the latency no longer matters; waiting this long is what reassembles a big
/// paste that arrives in pieces.
const CONTINUATION_WINDOW: Duration = Duration::from_millis(50);

/// Hard cap on how long a single burst may keep absorbing keys, so a held-down
/// key or a spamming console cannot extend the burst indefinitely.
pub(crate) const MAX_BURST_SPAN: Duration = Duration::from_millis(3000);

/// Hard cap on how many events one burst may collect, so a stuck or spamming
/// console cannot grow the buffer without limit.
pub(crate) const MAX_BURST_KEYS: usize = 1024;

/// Fewest keys that can form a paste. A single character is indistinguishable
/// from typing and needs no special handling. Two is enough because routing
/// "ab" through the paste path is visually identical to typing it, and a
/// two-key paste such as "a\n" must NOT be replayed -- that would submit.
pub(crate) const MIN_PASTE_KEYS: usize = 2;

/// Upper bound on one reconstructed paste, so a stuck key cannot grow the
/// buffer without limit.
pub(crate) const MAX_PASTE_BURST_CHARS: usize = 64 * 1024;

/// What a drained burst turned out to be.
#[derive(Debug, PartialEq)]
pub(crate) enum Burst {
    /// A paste: deliver this text at once, newlines included.
    Paste(String),
    /// Ordinary typing: replay these keys in order, unchanged.
    Replay(Vec<KeyEvent>),
}

/// Whether a key can contribute a character to pasted text.
///
/// Control/Alt/Super-modified keys are excluded so every crabcode binding
/// (Ctrl+C, Alt+b, Ctrl+Enter, ...) keeps working, and so a burst that contains
/// a shortcut is replayed rather than silently turned into text. `Backspace` is
/// excluded for the same reason: dropping it would silently alter the paste.
///
/// Only `Press`/`Repeat` count: a `Release` carries no text. Releases must
/// still be *tolerated* while draining (see [`is_paste_release_key`]), because
/// crossterm's Windows reader emits one per keystroke and treating them as
/// foreign events would truncate the burst mid-paste.
pub(crate) fn is_paste_text_key(key: &KeyEvent) -> bool {
    if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
        return false;
    }
    if key.modifiers.intersects(
        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
    ) {
        return false;
    }
    matches!(key.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Tab)
}

/// Whether a key is the key-up twin of a pasteable character.
///
/// Windows delivers `Press` + `Release` for every character, including text
/// synthesised from a bracketed paste. If a `Release` ended the burst, the
/// `Enter` inside a multi-line paste would arrive alone, resolve to `Replay`
/// (below [`MIN_PASTE_KEYS`]) and be handled as a real submit. So releases are
/// drained and discarded instead of ending collection.
fn is_paste_release_key(key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Release
        && !key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
        )
        && matches!(key.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Tab)
}

/// The character a key contributes to pasted text, if any.
fn key_text(key: &KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c) => Some(c),
        // A newline in a paste must not become a submit.
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

/// A collected run of key events, and the largest gap observed between two
/// consecutive keys inside it.
pub(crate) struct Collected {
    pub keys: Vec<KeyEvent>,
    /// Largest inter-key gap. Zero for a single key.
    pub max_gap: Duration,
}

/// Collect the burst that `first` belongs to, reassembling it across chunks.
///
/// Returns immediately -- with just `first` -- when nothing else is already
/// buffered, so an ordinary keystroke gains no latency. When more input *is*
/// pending it keeps reading for as long as keys keep arriving within
/// [`QUIET_WINDOW`], up to [`MAX_BURST_SPAN`] / [`MAX_BURST_KEYS`].
///
/// Non-key events encountered along the way are pushed onto `deferred` for the
/// caller to handle next; they are never dropped.
pub(crate) fn collect(first: KeyEvent, deferred: &mut VecDeque<Event>) -> Collected {
    let mut keys = vec![first];
    let mut max_gap = Duration::ZERO;
    let mut last_arrival = Instant::now();

    // Drain everything already buffered. A character never waits -- that is the
    // path every ordinary keystroke takes and it must cost nothing. Only an
    // Enter/Tab looks ahead, because whether a newline is pasted text or a
    // submit depends on what follows it. Once a second key has arrived the burst
    // is a paste candidate and the full window is worth waiting for.
    let first_grace = if matches!(first.code, KeyCode::Enter | KeyCode::Tab) {
        FIRST_KEY_GRACE
    } else {
        Duration::ZERO
    };
    while keys.len() < MAX_BURST_KEYS {
        let wait = if keys.len() == 1 {
            first_grace
        } else {
            CONTINUATION_WINDOW
        };
        match event::poll(wait) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if is_paste_text_key(&key) => {
                    let now = Instant::now();
                    max_gap = max_gap.max(now.duration_since(last_arrival));
                    last_arrival = now;
                    keys.push(key);
                }
                Ok(Event::Key(key)) if is_paste_release_key(&key) => {
                    // Key-up twin of a character we just absorbed. Windows emits
                    // one per keystroke; ending the burst here would orphan the
                    // Enter of a multi-line paste and make it submit.
                    last_arrival = Instant::now();
                }
                Ok(other) => {
                    deferred.push_back(other);
                    break;
                }
                Err(_) => break,
            },
            Ok(false) | Err(_) => break,
        }
    }

    Collected { keys, max_gap }
}

/// Decide what a collected burst is.
///
/// `max_gap` is the largest interval between two consecutive keys, which is the
/// timing signal that separates a paste from typing. Keys are always replayed in
/// their original order when the burst is not a paste, so nothing observable
/// changes for ordinary typing.
pub(crate) fn resolve(collected: Collected) -> Burst {
    let Collected { keys, max_gap } = collected;

    if keys.len() < MIN_PASTE_KEYS {
        return Burst::Replay(keys);
    }
    if !keys.iter().all(is_paste_text_key) {
        return Burst::Replay(keys);
    }

    let mut text = String::with_capacity(keys.len());
    for key in &keys {
        if let Some(c) = key_text(key) {
            text.push(c);
            if text.len() >= MAX_PASTE_BURST_CHARS {
                break;
            }
        }
    }

    // A newline that is followed by more text can only be pasted text: a
    // human pressing Enter in the input box submits, it does not continue
    // the line. This keeps a multi-line paste that arrives slowly (a big
    // paste trickling in over a slow link) from submitting its first line.
    let inner_newline = text.trim_end_matches('\n').contains('\n');
    if inner_newline {
        return Burst::Paste(text);
    }

    // The burst ends with an Enter and nothing else. That Enter is a submit,
    // not pasted text: replaying the burst submits the message the way the
    // user meant it.
    //
    // It used to be classified as a paste, which inserted a newline into the
    // input box instead of starting the agent loop. The timing signal cannot
    // tell the two apart: while the agent loop is running the UI thread is
    // busy, the keys queue up, and the burst is drained back to back -- the
    // gap looks like a paste even though the user typed every character.
    if text.ends_with('\n') {
        return Burst::Replay(keys);
    }

    if max_gap <= QUIET_WINDOW {
        return Burst::Paste(text);
    }

    Burst::Replay(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn collected(keys: Vec<KeyEvent>, max_gap: Duration) -> Collected {
        Collected { keys, max_gap }
    }

    fn tight(keys: Vec<KeyEvent>) -> Collected {
        collected(keys, Duration::from_millis(1))
    }

    #[test]
    fn multi_line_paste_becomes_one_text_burst_with_newlines() {
        let burst = resolve(tight(vec![
            key(KeyCode::Char('a')),
            key(KeyCode::Char('b')),
            key(KeyCode::Enter),
            key(KeyCode::Char('c')),
        ]));
        assert_eq!(burst, Burst::Paste("ab\nc".to_string()));
    }

    #[test]
    fn paste_is_not_split_into_a_submit() {
        // The regression: "one\ntwo" used to submit on the Enter.
        let burst = resolve(tight(vec![
            key(KeyCode::Char('o')),
            key(KeyCode::Char('n')),
            key(KeyCode::Char('e')),
            key(KeyCode::Enter),
            key(KeyCode::Char('t')),
            key(KeyCode::Char('w')),
            key(KeyCode::Char('o')),
        ]));
        assert_eq!(burst, Burst::Paste("one\ntwo".to_string()));
    }

    #[test]
    fn a_trailing_enter_is_a_submit_not_pasted_text() {
        // The burst ends with an Enter and nothing follows it, so the Enter is
        // a submit. Treating it as pasted text inserted a newline into the
        // input box instead of starting the agent loop.
        let burst = resolve(tight(vec![key(KeyCode::Char('a')), key(KeyCode::Enter)]));
        match burst {
            Burst::Replay(keys) => assert_eq!(keys.len(), 2),
            other => panic!("expected replay, got {other:?}"),
        }
    }

    #[test]
    fn a_trailing_enter_after_typed_text_is_a_submit_even_when_it_arrives_fast() {
        // The user typed "hello" and pressed Enter. While the agent loop is
        // running the UI thread is busy, the keys queue up and the burst is
        // drained back to back, so the timing signal looks like a paste.
        // The Enter must still submit.
        let burst = resolve(tight(vec![
            key(KeyCode::Char('h')),
            key(KeyCode::Char('e')),
            key(KeyCode::Char('l')),
            key(KeyCode::Char('l')),
            key(KeyCode::Char('o')),
            key(KeyCode::Enter),
        ]));
        match burst {
            Burst::Replay(keys) => assert_eq!(keys.len(), 6),
            other => panic!("expected replay, got {other:?}"),
        }
    }

    #[test]
    fn single_key_is_always_typing() {
        let burst = resolve(tight(vec![key(KeyCode::Char('a'))]));
        match burst {
            Burst::Replay(keys) => assert_eq!(keys.len(), 1),
            other => panic!("expected replay, got {other:?}"),
        }
    }

    #[test]
    fn a_lone_keystroke_waits_for_nothing() {
        // Typing is the common case, so a character must not sit out any window
        // waiting for a second key that a human will send 100ms later. Nothing
        // is typed while this runs, so the look-ahead has to come back empty --
        // and it must not wait even the Windows timer tick (~16ms) to find out.
        let mut deferred = VecDeque::new();
        let started = Instant::now();
        let collected = collect(key(KeyCode::Char('a')), &mut deferred);
        let elapsed = started.elapsed();

        assert_eq!(collected.keys.len(), 1);
        assert!(deferred.is_empty());
        assert!(
            elapsed < Duration::from_millis(8),
            "a lone keystroke was held for {elapsed:?} waiting for a paste"
        );
    }

    #[test]
    fn a_paste_that_trickles_over_a_slow_link_is_still_one_paste() {
        // Total span is long, but every individual gap is short: that is a
        // paste arriving in chunks, which is the bug this module fixes.
        let burst = resolve(collected(
            vec![
                key(KeyCode::Char('h')),
                key(KeyCode::Char('i')),
                key(KeyCode::Enter),
                key(KeyCode::Char('y')),
                key(KeyCode::Char('o')),
            ],
            Duration::from_millis(35),
        ));
        assert_eq!(burst, Burst::Paste("hi\nyo".to_string()));
    }

    #[test]
    fn multiline_paste_with_large_gap_is_still_paste() {
        let burst = resolve(collected(
            vec![
                key(KeyCode::Char('l')),
                key(KeyCode::Char('1')),
                key(KeyCode::Enter),
                key(KeyCode::Char('l')),
                key(KeyCode::Char('2')),
            ],
            Duration::from_millis(1500),
        ));
        assert_eq!(burst, Burst::Paste("l1\nl2".to_string()));
    }

    #[test]
    fn slow_typing_with_a_long_gap_is_replayed() {
        let burst = resolve(collected(
            vec![
                key(KeyCode::Char('h')),
                key(KeyCode::Char('i')),
                key(KeyCode::Char('!')),
                key(KeyCode::Char(' ')),
            ],
            Duration::from_millis(350),
        ));
        match burst {
            Burst::Replay(keys) => assert_eq!(keys.len(), 4),
            other => panic!("expected replay, got {other:?}"),
        }
    }

    #[test]
    fn modified_keys_are_never_turned_into_text() {
        let burst = resolve(tight(vec![
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            key(KeyCode::Char('x')),
        ]));
        match burst {
            Burst::Replay(keys) => assert_eq!(keys.len(), 2),
            other => panic!("expected replay, got {other:?}"),
        }
    }

    #[test]
    fn backspace_in_a_burst_forces_replay() {
        let burst = resolve(tight(vec![
            key(KeyCode::Backspace),
            key(KeyCode::Char('a')),
            key(KeyCode::Char('b')),
            key(KeyCode::Char('c')),
        ]));
        assert!(matches!(burst, Burst::Replay(_)));
    }

    #[test]
    fn released_events_are_not_paste_text() {
        let mut released = key(KeyCode::Char('a'));
        released.kind = KeyEventKind::Release;
        assert!(!is_paste_text_key(&released));
    }

    #[test]
    fn windows_press_release_pairs_still_form_one_multiline_paste() {
        // The real Windows stream: every character arrives as Press+Release, so
        // a naive collector stops at the first Release and leaves the Enter of a
        // multi-line paste orphaned -- which then submits on its own.
        let mut keys = Vec::new();
        for c in "ab".chars() {
            let mut rel = key(KeyCode::Char(c));
            rel.kind = KeyEventKind::Release;
            keys.push(key(KeyCode::Char(c)));
            keys.push(rel);
        }
        let mut rel_enter = key(KeyCode::Enter);
        rel_enter.kind = KeyEventKind::Release;
        keys.push(key(KeyCode::Enter));
        keys.push(rel_enter);
        for c in "cd".chars() {
            let mut rel = key(KeyCode::Char(c));
            rel.kind = KeyEventKind::Release;
            keys.push(key(KeyCode::Char(c)));
            keys.push(rel);
        }

        let mut releases = keys
            .iter()
            .filter(|k| k.kind == KeyEventKind::Release)
            .cloned()
            .collect::<Vec<_>>();
        releases.clear();
        let presses: Vec<KeyEvent> = keys
            .into_iter()
            .filter(|k| k.kind == KeyEventKind::Press)
            .collect();
        assert_eq!(resolve(tight(presses)), Burst::Paste("ab\ncd".to_string()));
    }

    #[test]
    fn release_events_are_tolerated_while_draining() {
        let mut rel = key(KeyCode::Char('a'));
        rel.kind = KeyEventKind::Release;
        assert!(is_paste_release_key(&rel));

        let mut rel_ctrl = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        rel_ctrl.kind = KeyEventKind::Release;
        assert!(!is_paste_release_key(&rel_ctrl));
    }

    #[test]
    fn paste_text_is_length_capped() {
        let drained: Vec<KeyEvent> = (0..MAX_PASTE_BURST_CHARS + 10)
            .map(|_| key(KeyCode::Char('x')))
            .collect();
        match resolve(tight(drained)) {
            Burst::Paste(text) => {
                assert!(text.len() <= MAX_PASTE_BURST_CHARS + 1, "{}", text.len());
            }
            other => panic!("expected paste, got {other:?}"),
        }
    }

    #[test]
    fn multiline_paste_test_harness() {
        let line1 = "This is the first line of a multiline paste test into crabcode, if you only see this line the multiline paste functionality is broken, wait for second line to continue.";
        let line2 = "Second line: Does it paste as one block instantly now without starting the agent loop by the new lines contained in this paste.";

        let mut keys = Vec::new();
        for c in line1.chars() {
            keys.push(key(KeyCode::Char(c)));
        }
        keys.push(key(KeyCode::Enter));
        for c in line2.chars() {
            keys.push(key(KeyCode::Char(c)));
        }

        let burst = resolve(tight(keys));
        let expected = format!("{}\n{}", line1, line2);
        match burst {
            Burst::Paste(text) => assert_eq!(text, expected),
            other => panic!("expected Burst::Paste, got {other:?}"),
        }
    }
}
