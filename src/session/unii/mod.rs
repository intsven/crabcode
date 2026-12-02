//! The Unii service: the memory of every chat, and the tools that reach it.
//!
//! One memory per session. A session's messages are logged into its tree as
//! they are made; a background compactor summarizes them, so the model sees a
//! view of the whole chat instead of a slice of it, and can zoom back into
//! any message it needs.
//!
//! The service is the crabcode side of the Unii plugin: the tree
//! ([`memory`]), the prompts ([`prompt`]), and the store that keeps both on
//! disk between runs.

pub mod memory;
pub mod prompt;
pub mod store;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::session::types::{Message, MessageRole};

use memory::{Kind, Memory, Msg, Part};

/// The head of a turn: what the model reads before the user's words.
pub const HEAD: &str = "Turn: the user's new message:\n\n";

/// The most bytes of the current turn that are sent whole. The rest of the
/// chat is in the view.
pub const TAIL: usize = 32_000;

/// The service: the memories of every chat, and the work they need done.
pub struct Service {
    /// The memories, by session.
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Where the memories are kept.
    dir: std::path::PathBuf,
    /// Whether the memory replaces the model's context.
    enabled: AtomicBool,
    /// Whether the search tool is there.
    search: AtomicBool,
    /// The model that writes the summaries, and the provider it calls.
    compactor: Mutex<Option<(String, String)>>,
    /// The most bytes a view may hold, and how many summaries may run at once.
    limits: Mutex<(usize, usize)>,
}

/// One chat's memory, and the work behind it.
pub struct Session {
    /// The session's id.
    pub id: String,
    /// The tree.
    pub memory: Mutex<Memory>,
    /// The tree on disk.
    pub store: store::Store,
    /// The messages already logged, by their id.
    pub logged: Mutex<Vec<String>>,
    /// Whether a compactor is running for this session.
    pub compacting: AtomicBool,
    /// Woken when a summary is written, so a waiting turn can go on.
    pub notify: tokio::sync::Notify,
    /// The last error, for the user to see.
    pub error: Mutex<Option<String>>,
}

impl Service {
    /// A service with its memories under `dir`.
    pub fn new(dir: std::path::PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            sessions: Mutex::new(HashMap::new()),
            dir,
            enabled: AtomicBool::new(true),
            search: AtomicBool::new(false),
            compactor: Mutex::new(None),
            limits: Mutex::new((memory::HIGH, memory::JOBS)),
        }
    }

    /// Whether the memory replaces the model's context.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Turn the memory on or off.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Whether the search tool is there.
    pub fn search_enabled(&self) -> bool {
        self.search.load(Ordering::Relaxed)
    }

    /// Turn the search tool on or off.
    pub fn set_search(&self, search: bool) {
        self.search.store(search, Ordering::Relaxed);
    }

    /// The model that writes the summaries: a provider, and a model.
    pub fn set_compactor(&self, compactor: Option<(String, String)>) {
        *self.compactor.lock().unwrap() = compactor;
    }

    /// The model that writes the summaries.
    pub fn compactor(&self) -> Option<(String, String)> {
        self.compactor.lock().unwrap().clone()
    }

    /// The view's byte budget, and how many summaries may run at once.
    ///
    /// The tree is pure and keeps its own copies; a memory that is already
    /// loaded is re-measured, so a config reload takes effect without a
    /// restart.
    pub fn set_limits(&self, high: usize, jobs: usize) {
        let high = high.max(1);
        let jobs = jobs.max(1);
        *self.limits.lock().unwrap() = (high, jobs);
        // The memories are taken before their locks: never hold `limits` while
        // taking `sessions`, or a session being loaded deadlocks against this.
        let sessions: Vec<Arc<Session>> = self.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions {
            let mut memory = session.memory.lock().unwrap();
            memory.high = high;
            memory.view.high = high;
            memory.jobs = jobs;
            memory.refit();
        }
    }

    /// The view's byte budget, and how many summaries may run at once.
    pub fn limits(&self) -> (usize, usize) {
        *self.limits.lock().unwrap()
    }

    /// Where the memories are kept.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// The memory of a session, made on first use.
    pub fn session(&self, session_id: &str) -> Arc<Session> {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.get(session_id) {
            return session.clone();
        }
        let dir = self.dir.join(session_id);
        let store = store::Store::new(dir);
        let (log, nodes, view) = store.load();
        let mut memory = Memory::new();
        memory.load(log, nodes, view.as_ref());
        {
            let (high, jobs) = *self.limits.lock().unwrap();
            memory.high = high;
            memory.view.high = high;
            memory.jobs = jobs;
            memory.refit();
        }
        let logged = memory
            .log
            .iter()
            .filter_map(|root| root.msg.message_id.clone())
            .collect();
        let session = Arc::new(Session {
            id: session_id.to_string(),
            memory: Mutex::new(memory),
            store,
            logged: Mutex::new(logged),
            compacting: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
            error: Mutex::new(None),
        });
        sessions.insert(session_id.to_string(), session.clone());
        session
    }
}

/// The service: one per process.
static SERVICE: OnceLock<Arc<Service>> = OnceLock::new();

/// The service, made on first use.
pub fn service() -> Arc<Service> {
    SERVICE
        .get_or_init(|| {
            let dir = crate::persistence::get_data_dir().join("unii");
            Arc::new(Service::new(dir))
        })
        .clone()
}

/// A message, as the tree keeps it.
///
/// A user message is the user's words; an assistant message is the agent's
/// words, its tool calls and their results, kept apart so the compactor can
/// weigh them; a tool message is a result on its own.
pub fn log_message(message: &Message) -> Vec<Msg> {
    let date = message_date(message);
    let mut out = Vec::new();
    match message.role {
        MessageRole::User => {
            if message.content.trim().is_empty() {
                return out;
            }
            out.push(Msg {
                kind: Kind::User,
                text: message.content.clone(),
                date,
                line: None,
                session_id: None,
                message_id: Some(message.id.clone()),
                imported: false,
            });
        }
        MessageRole::Assistant => {
            let mut text = String::new();
            for part in &message.parts {
                match part.part_type.as_str() {
                    "text" => {
                        if let Some(value) = part.text_value() {
                            if !value.trim().is_empty() {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(value);
                            }
                        }
                    }
                    "tool_call" => {
                        let name = part.tool_name().unwrap_or("tool");
                        let args = part
                            .data
                            .get("args")
                            .map(|value| value.to_string())
                            .unwrap_or_default();
                        out.push(Msg {
                            kind: Kind::Tool,
                            text: format!("{name} {args}"),
                            date: date.clone(),
                            line: None,
                            session_id: None,
                            message_id: Some(message.id.clone()),
                            imported: false,
                        });
                    }
                    "tool_result" => {
                        let name = part.tool_name().unwrap_or("tool");
                        let status = part.tool_status().unwrap_or("ok");
                        let output = part
                            .data
                            .get("output_preview")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        out.push(Msg {
                            kind: Kind::Echo,
                            text: format!("{name} ({status}): {output}"),
                            date: date.clone(),
                            line: None,
                            session_id: None,
                            message_id: Some(message.id.clone()),
                            imported: false,
                        });
                    }
                    _ => {}
                }
            }
            if !text.trim().is_empty() {
                out.push(Msg {
                    kind: Kind::Unii,
                    text,
                    date,
                    line: None,
                    session_id: None,
                    message_id: Some(message.id.clone()),
                    imported: false,
                });
            }
        }
        MessageRole::Tool => {
            if message.content.trim().is_empty() {
                return out;
            }
            out.push(Msg {
                kind: Kind::Echo,
                text: message.content.clone(),
                date,
                line: None,
                session_id: None,
                message_id: Some(message.id.clone()),
                imported: false,
            });
        }
        MessageRole::System => {}
    }
    out
}

/// A message's date, as an ISO-8601 timestamp.
fn message_date(message: &Message) -> String {
    let secs = message
        .timestamp
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

/// Log a session's messages into its memory, and keep the tree on disk.
///
/// The messages already logged are skipped, so a session can be synced again
/// and again without duplicating anything.
pub fn sync(session: &Arc<Session>, messages: &[Message]) {
    let mut logged = session.logged.lock().unwrap();
    let mut memory = session.memory.lock().unwrap();
    for message in messages {
        if logged.iter().any(|id| id == &message.id) {
            continue;
        }
        for msg in log_message(message) {
            session.store.append_message(&msg);
            memory.append(msg);
        }
        logged.push(message.id.clone());
    }
    // The nodes that need no compactor: a short message is its own line.
    memory.build_fits();
    drop(memory);
    drop(logged);
    persist_built(session);
    session
        .store
        .save_view(&session.memory.lock().unwrap().saved());
}

/// Keep the nodes the tree built since the last call.
///
/// A node built without the compactor is built inside the tree alone; if it is
/// not written, a restart loads a view that names lines the tree does not hold,
/// and the memory can never be "ready" again.
fn persist_built(session: &Arc<Session>) {
    let nodes = session.memory.lock().unwrap().take_fresh();
    if nodes.is_empty() {
        return;
    }
    for node in &nodes {
        session.store.append_node(node);
    }
    session
        .store
        .save_view(&session.memory.lock().unwrap().saved());
}

/// The view of a session's chat: the lines the model sees.
pub fn view(session: &Arc<Session>, end: usize) -> String {
    let memory = session.memory.lock().unwrap();
    memory.render(end)
}

/// The tree of a session, for the tools.
pub fn with_memory<T>(session: &Arc<Session>, f: impl FnOnce(&Memory) -> T) -> T {
    let memory = session.memory.lock().unwrap();
    f(&memory)
}

/// The tools' kit: the view's lines, and the way back into them.
pub fn zoom(session: &Arc<Session>, id: u64, n: u64, at: usize) -> String {
    with_memory(session, |memory| memory::zoom(memory, id, n, at))
}

/// The date of a message.
pub fn date(session: &Arc<Session>, id: u64) -> String {
    with_memory(session, |memory| memory::date(memory, id))
}

/// The messages that hold a text.
pub fn search(session: &Arc<Session>, text: &str, before: Option<u64>) -> String {
    with_memory(session, |memory| memory::search(memory, text, before))
}

/// The index of a message in the tree, as the tree counts its entries.
///
/// A message may hold several entries (its words, its tool calls, their
/// results), so the index is the first of them.
pub fn tree_index_of_message(session: &Arc<Session>, message_id: &str) -> Option<usize> {
    let memory = session.memory.lock().unwrap();
    memory
        .log
        .iter()
        .find(|root| root.msg.message_id.as_deref() == Some(message_id))
        .map(|root| root.i)
}

/// The messages of a session, as the tree holds them: the tree's entries, in
/// order, with the kind and the date of each.
pub fn tree_entries(session: &Arc<Session>) -> Vec<(Kind, String, String)> {
    let memory = session.memory.lock().unwrap();
    memory
        .log
        .iter()
        .map(|root| (root.msg.kind, root.msg.text.clone(), root.msg.date.clone()))
        .collect()
}

/// The number of entries the tree holds.
pub fn tree_len(session: &Arc<Session>) -> usize {
    let memory = session.memory.lock().unwrap();
    memory.log.len()
}

/// The first entry of the tree that is not summarized yet.
pub fn first_unbuilt(session: &Arc<Session>) -> usize {
    let memory = session.memory.lock().unwrap();
    memory.first_unbuilt()
}

/// What the memory holds, for `/unii status`.
pub fn stats(session: &Arc<Session>) -> memory::Stats {
    with_memory(session, |memory| memory.stats())
}

/// The memory's status of a session, as `/unii status` prints it.
pub fn status_report(session_id: &str) -> String {
    status_report_for(&service(), session_id)
}

/// The memory's status in a service, as `/unii status` prints it.
pub fn status_report_for(service: &Service, session_id: &str) -> String {
    let compactor = service
        .compactor()
        .map(|(provider, model)| format!("{provider}/{model}"))
        .unwrap_or_else(|| "the chat's own model".to_string());
    let mut out = String::new();
    if !service.enabled() {
        out.push_str(
            "Unii memory: off\n  \
             the turn sends the normal compacted context; the tree is not written",
        );
        return out;
    }
    let dir = service.dir().join(session_id);
    out.push_str("Unii memory: on\n");
    out.push_str(&format!("  session: {session_id}\n"));
    out.push_str(&format!("  compactor: {compactor}\n"));
    if !dir.is_dir() {
        out.push_str("  tree: empty\n  status: nothing logged yet; the first turn writes it");
        return out;
    }
    let session = service.session(session_id);
    let stats = stats(&session);
    out.push_str(&format!(
        "  tree: {} entries, {} nodes, {} summarized\n",
        stats.entries, stats.nodes, stats.summarized
    ));
    out.push_str(&format!(
        "  view: {}/{} lines built, {} bytes (~{} tokens), budget {} bytes\n",
        stats.view_built,
        stats.view_lines,
        stats.view_bytes,
        stats.view_bytes / 4,
        stats.high
    ));
    let behind = stats.view_lines.saturating_sub(stats.view_built);
    if behind == 0 && stats.entries == stats.summarized {
        out.push_str("  status: up to date — the whole chat is in the view");
    } else {
        out.push_str(&format!(
            "  status: catching up — {behind} view line(s) and {} message(s) \
             not summarized yet\n  \
             a turn waits up to 30 s for the view, then answers from the newest \
             part of the chat; the summaries are written in the background",
            stats.entries.saturating_sub(stats.summarized)
        ));
    }
    out
}

/// The node the tree is building, and the text to build it from.
pub fn next_task(session: &Arc<Session>) -> Option<(Part, String)> {
    let task = session.memory.lock().unwrap().next_task();
    // The tree builds the nodes that need no compactor itself.
    persist_built(session);
    task
}

/// A node, built.
pub fn complete(session: &Arc<Session>, part: Part, text: String) {
    let mut memory = session.memory.lock().unwrap();
    memory.complete(part, text);
    drop(memory);
    persist_built(session);
    session.notify.notify_waiters();
}

/// A node whose summary failed.
pub fn fail(session: &Arc<Session>, part: Part, error: &str) {
    let mut memory = session.memory.lock().unwrap();
    memory.fail(part, error);
}

/// The compactor's own view, up to the node it builds.
pub fn context(session: &Arc<Session>, part: Part) -> String {
    let memory = session.memory.lock().unwrap();
    memory.context(part)
}

/// The task a compaction is given: the compactor's own view, the node to
/// build, and the text to build it from.
pub fn compaction_prompt(session: &Arc<Session>, part: Part, source: String) -> String {
    let context = context(session, part);
    let task = prompt::task(part);
    [context, task, source, "\n</input>".to_string()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The system prompt a compaction is given.
pub fn compaction_system() -> String {
    prompt::master(false)
}

/// Summarize what the tree is missing, in the background.
///
/// The tree asks for the nodes it needs; each one is a call to the
/// compactor model. A node that fails is asked again a few times, and a node
/// the compactor refuses keeps its source, clipped.
pub async fn compact(
    session: &Arc<Session>,
    provider_name: String,
    model: String,
    cancel_token: tokio_util::sync::CancellationToken,
) {
    // One compactor at a time: the others wait their turn.
    loop {
        if cancel_token.is_cancelled() {
            return;
        }
        if session
            .compacting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    let system = compaction_system();
    // Everything the tree asked for before, again: a run that was cut short
    // leaves nodes marked busy and never asked for a second time, and only a
    // restart used to clear that.
    {
        let mut memory = session.memory.lock().unwrap();
        memory.requeue_all();
    }
    persist_built(session);
    while !cancel_token.is_cancelled() {
        let Some((part, source)) = next_task(session) else {
            break;
        };
        let user = compaction_prompt(session, part, source.clone());
        let result = crate::llm::client::compact_for_unii(
            provider_name.clone(),
            model.clone(),
            system.clone(),
            user,
            cancel_token.clone(),
        )
        .await;
        match result {
            Ok(text) if !text.is_empty() => complete(session, part, text),
            Ok(_) => {
                // A refusal: the node is its source, clipped.
                let clipped = memory::cut(&memory::flat(&source));
                complete(session, part, clipped);
            }
            Err(error) => fail(session, part, &error.to_string()),
        }
    }

    session.compacting.store(false, Ordering::SeqCst);
}

/// The raw history, bounded, for a turn the memory cannot serve yet.
///
/// The whole chat must never go out: a session whose summaries are not written
/// is exactly where a turn would otherwise carry hundreds of thousands of
/// tokens. Keep the newest messages that fit, and cut on a user message, so no
/// tool result arrives without the call that asked for it.
pub fn bounded_fallback(history: &[Message], budget: usize) -> Vec<Message> {
    let context = crate::session::compaction::filter_messages_for_context(history);
    let sizes: Vec<usize> = context.iter().map(message_bytes).collect();
    let mut from = context.len();
    let mut size = 0usize;
    while from > 0 {
        if from < context.len() && size + sizes[from - 1] > budget {
            break;
        }
        size += sizes[from - 1];
        from -= 1;
    }
    if from > 0 {
        if let Some(at) = context[from..]
            .iter()
            .position(|message| message.role == MessageRole::User)
        {
            from += at;
        }
    }
    context[from..].to_vec()
}

/// The bytes a message takes: its words and its parts.
fn message_bytes(message: &Message) -> usize {
    message.content.len()
        + serde_json::to_string(&message.parts)
            .map(|parts| parts.len())
            .unwrap_or(0)
}

/// The model-visible context of a session: the view of the whole chat, and
/// the messages of the current turn, whole.
pub struct Context {
    /// The messages the model sees.
    pub messages: Vec<Message>,
    /// The view: the whole chat, as one-line summaries.
    pub view: String,
    /// How many of the tree's entries the view covers.
    pub covered: usize,
}

/// Wait for the summaries the view needs, up to a moment.
///
/// `true` when every line the view to `end` would show is built, `false` when
/// it is not and the caller should fall back to its own context. Only the view
/// matters here: the messages after `end` are in the turn, not in the view.
pub async fn settle(session: &Arc<Session>, end: usize, timeout: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if view_ready(session, end) {
            return true;
        }
        let notified = session.notify.notified();
        if view_ready(session, end) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        let _ = tokio::time::timeout_at(deadline, notified).await;
    }
}

/// Whether every line the view to `end` would show is built.
pub fn view_ready(session: &Arc<Session>, end: usize) -> bool {
    session.memory.lock().unwrap().view_ready(end)
}

/// The model-visible context of a session, built from its memory.
///
/// The whole chat is kept, and shown as a view: one line per message, older
/// messages merged into bigger lines as the chat grows. The messages of the
/// current turn are sent whole, so the model sees the turn it is answering.
///
/// `None` means the memory cannot serve the context yet: the summaries are
/// not written. The caller then uses its own context, and nothing is lost.
pub async fn context_for(
    session: &Arc<Session>,
    history: &[Message],
    tail_budget: usize,
) -> Option<Context> {
    sync(session, history);

    // The tree's entries, and the message each came from.
    let entries: Vec<(String, usize)> = {
        let memory = session.memory.lock().unwrap();
        memory
            .log
            .iter()
            .map(|root| (root.msg.message_id.clone().unwrap_or_default(), root.size))
            .collect()
    };
    if entries.is_empty() {
        return None;
    }

    // The current turn starts at the last thing the user said.
    let last_user = history
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::User)
        .map(|message| message.id.clone());
    let turn = match last_user {
        Some(id) => entries.iter().position(|(entry, _)| *entry == id)?,
        None => entries.len(),
    };

    // The tail: the most recent entries, whole, up to the budget. The cut
    // falls on a message boundary: a message is either whole in the tail or
    // whole in the view.
    let mut from = entries.len();
    let mut size = 0usize;
    while from > turn {
        size += entries[from - 1].1;
        if from < entries.len() && size > tail_budget {
            break;
        }
        from -= 1;
    }
    let boundary = message_boundary(&entries, from);

    // The summaries the view shows must be written; otherwise the model
    // would be missing the chat.
    if !settle(session, boundary, std::time::Duration::from_secs(30)).await {
        return None;
    }

    let view = {
        let memory = session.memory.lock().unwrap();
        memory.render(boundary)
    };

    // The messages of the tail, whole. The others are in the view.
    let mut kept: Vec<Message> = Vec::new();
    for message in history {
        let at = entries
            .iter()
            .position(|(entry, _)| *entry == message.id)
            .unwrap_or(entries.len());
        if at >= boundary {
            kept.push(message.clone());
        }
    }
    if kept.is_empty() {
        return None;
    }

    // The view goes in front of the turn: the user's words, when there are
    // any, so the model reads the memory before the question.
    let head = format!("{view}\n{HEAD}");
    match kept
        .iter()
        .position(|message| message.role == MessageRole::User)
    {
        Some(at) => prepend_text(&mut kept[at], &head),
        None => {
            // No user message in the turn: the view goes in front of the
            // first message that is not the system prompt.
            match kept
                .iter()
                .position(|message| message.role != MessageRole::System)
            {
                Some(at) => prepend_text(&mut kept[at], &format!("{view}\n")),
                None => {
                    // Only the system prompt: the view stands on its own.
                    kept.push(Message::user(head));
                }
            }
        }
    }

    Some(Context {
        messages: kept,
        view,
        covered: boundary,
    })
}

/// The entry a cut falls on: the first entry of the message it is in.
fn message_boundary(entries: &[(String, usize)], from: usize) -> usize {
    if from >= entries.len() || from == 0 {
        return from;
    }
    // The cut is between two entries. When they are the same message, the
    // cut moves back to that message's first entry: a message is either
    // whole in the tail or whole in the view.
    if entries[from - 1].0 == entries[from].0 {
        let id = entries[from - 1].0.clone();
        return entries
            .iter()
            .position(|(entry, _)| *entry == id)
            .unwrap_or(from);
    }
    from
}

/// Put a text in front of a message's words.
fn prepend_text(message: &mut Message, head: &str) {
    message.content = format!("{head}{}", message.content);
    for part in message.parts.iter_mut() {
        if part.part_type == "text" {
            if let Some(serde_json::Value::String(text)) = part.data.get_mut("text") {
                text.insert_str(0, head);
            }
            return;
        }
    }
    message
        .parts
        .insert(0, crate::session::types::MessagePart::text(head));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Message {
        Message::user(text)
    }

    fn temp_service(tag: &str) -> (Service, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("unii-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Service::new(dir.clone()), dir)
    }

    #[test]
    fn a_user_message_is_logged_as_the_users_words() {
        let logged = log_message(&user("hello"));
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0].kind, Kind::User);
        assert_eq!(logged[0].text, "hello");
    }

    #[test]
    fn an_assistant_message_keeps_its_words_calls_and_results_apart() {
        let mut message = Message::assistant("I looked.");
        message.add_tool_call_part("call_1", "read", serde_json::json!({"path": "a"}));
        message.add_or_update_tool_result_part(serde_json::json!({
            "id": "call_1",
            "name": "read",
            "status": "ok",
            "output_preview": "contents",
        }));
        let logged = log_message(&message);
        let kinds: Vec<Kind> = logged.iter().map(|msg| msg.kind).collect();
        assert!(kinds.contains(&Kind::Unii));
        assert!(kinds.contains(&Kind::Tool));
        assert!(kinds.contains(&Kind::Echo));
    }

    #[test]
    fn a_system_message_is_not_chat() {
        let logged = log_message(&Message::system("you are crabcode"));
        assert!(logged.is_empty());
    }

    #[tokio::test]
    async fn the_context_is_the_view_and_the_turn() {
        let (service, dir) = temp_service("context");
        let session = service.session("s-ctx");
        let history = vec![user("one"), user("two")];
        let context = context_for(&session, &history, TAIL)
            .await
            .expect("a context");

        // The last user message is the turn: it is sent whole.
        assert_eq!(context.messages.len(), 1);
        assert!(context.messages[0].content.ends_with("two"));
        // The older message is in the view.
        assert!(context.view.contains("0+1|user: one"));
        assert_eq!(context.covered, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_view_comes_before_the_users_words() {
        let (service, dir) = temp_service("context-head");
        let session = service.session("s-head");
        let history = vec![user("one"), user("two")];
        let context = context_for(&session, &history, TAIL)
            .await
            .expect("a context");

        let content = &context.messages[0].content;
        assert!(content.starts_with("<chat>"));
        assert!(content.contains("Turn: the user's new message:"));
        assert!(content.ends_with("two"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_view_is_not_put_in_the_system_prompt() {
        let (service, dir) = temp_service("context-system");
        let session = service.session("s-system");
        let history = vec![Message::system("you are crabcode"), user("one")];
        let context = context_for(&session, &history, TAIL)
            .await
            .expect("a context");

        let system = context
            .messages
            .iter()
            .find(|message| message.role == MessageRole::System);
        if let Some(system) = system {
            assert!(!system.content.contains("<chat>"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_is_logged_once() {
        let (service, dir) = temp_service("once");
        let session = service.session("s1");
        let messages = vec![user("hello"), user("again")];
        sync(&session, &messages);
        sync(&session, &messages);
        assert_eq!(tree_len(&session), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_view_shows_the_chat() {
        let (service, dir) = temp_service("view");
        let session = service.session("s2");
        sync(&session, &[user("one"), user("two")]);
        let rendered = view(&session, 2);
        assert!(rendered.contains("0+1|user: one"));
        assert!(rendered.contains("1+1|user: two"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tools_reach_the_messages() {
        let (service, dir) = temp_service("tools");
        let session = service.session("s3");
        sync(&session, &[user("the needle is here")]);
        assert!(zoom(&session, 0, 1, 0).contains("the needle is here"));
        assert!(search(&session, "needle", None).contains("1 messages hold"));
        assert!(date(&session, 0).contains("20"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_is_found_in_the_tree() {
        let (service, dir) = temp_service("index");
        let session = service.session("s4");
        let message = user("hello");
        sync(&session, std::slice::from_ref(&message));
        assert_eq!(tree_index_of_message(&session, &message.id), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fallback_sends_only_the_newest_messages_that_fit() {
        let history: Vec<Message> = (0..40)
            .map(|i| user(&format!("{i}: {}", "x".repeat(4_000))))
            .collect();
        let kept = bounded_fallback(&history, 10_000);
        assert!(kept.len() < history.len(), "the whole chat must not go out");
        assert!(kept.len() <= 3, "kept {}", kept.len());
        assert_eq!(
            kept.first()
                .map(|message| message.role == MessageRole::User),
            Some(true)
        );
    }

    #[test]
    fn the_fallback_leaves_out_a_message_too_big_for_the_budget() {
        let history = vec![
            user("older question"),
            Message::assistant(&"y".repeat(20_000)),
            user("the new question"),
            Message::assistant("the answer"),
        ];
        let kept = bounded_fallback(&history, 5_000);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].content, "the new question");
        assert_eq!(kept[1].content, "the answer");
    }

    #[test]
    fn a_node_built_without_the_compactor_reaches_the_store() {
        let (service, dir) = temp_service("kept");
        let session = service.session("s-kept");
        sync(&session, &[user("hello")]);
        // A node built in the tree alone must be on disk: a restart that finds
        // the view naming it without it can never settle again.
        assert!(session
            .store
            .nodes()
            .iter()
            .any(|node| node.part == Part::new(0, 0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_report_counts_what_the_tree_holds() {
        let (service, dir) = temp_service("status");
        let session = service.session("s-status");
        sync(&session, &[user("one"), user("two")]);
        let stats = stats(&session);
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.summarized, 2);
        assert_eq!(stats.view_lines, 2);
        assert_eq!(stats.view_built, 2);
        assert!(stats.view_bytes > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_report_says_a_short_chat_is_up_to_date() {
        let (service, dir) = temp_service("status-up");
        let session = service.session("s-up");
        sync(&session, &[user("one"), user("two")]);
        let report = status_report_for(&service, "s-up");
        assert!(report.contains("Unii memory: on"), "{report}");
        assert!(report.contains("tree: 2 entries"), "{report}");
        assert!(report.contains("up to date"), "{report}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_status_report_says_a_session_with_no_memory_has_none_yet() {
        let (service, dir) = temp_service("status-empty");
        let report = status_report_for(&service, "s-none");
        assert!(report.contains("nothing logged yet"), "{report}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reloaded_memory_can_serve_the_whole_view() {
        let (service, dir) = temp_service("reload-ready");
        {
            let session = service.session("s-ready");
            let history: Vec<Message> = (0..6).map(|i| user(&format!("message {i}"))).collect();
            sync(&session, &history);
            let end = tree_len(&session);
            assert!(view_ready(&session, end), "the view is built before reload");
        }
        // A new process: the messages and the nodes come back from disk alone.
        let service = Service::new(dir.clone());
        let session = service.session("s-ready");
        let end = tree_len(&session);
        assert_eq!(end, 6);
        assert!(
            view_ready(&session, end),
            "a node built without the compactor must survive a restart, \
             or the view can never be served again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
