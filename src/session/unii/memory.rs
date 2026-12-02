//! The Unii memory: a binary tree of summaries over a chat that never ends.
//!
//! Ported from the OpenCode plugin's `lib/memory.ts` (which follows
//! UniiChat's `Memory.ts`), with the same shapes and the same rules:
//!
//! - Node `(0, i)` covers message `i`; node `(l, i)` merges `(l-1, 2i)` and
//!   `(l-1, 2i+1)`. A source that fits in [`NODE`] bytes is its own node; a
//!   bigger one is summarized by a compactor.
//! - A view lists the nodes covering the chat, oldest first, and merges the
//!   most due pairs when it grows past `high` bytes.
//! - `zoom` opens a line into the two lines under it, and into a message
//!   whole; `date` gives a message's date; `search` finds the messages that
//!   hold a text.
//!
//! The tree is pure: it holds no I/O and makes no calls of its own. The
//! caller takes the nodes to build with [`Memory::next_task`], summarizes
//! them, and hands the text back with [`Memory::complete`]. That keeps the
//! tree testable and leaves the concurrency to the caller.

use std::collections::HashMap;

/// The most bytes a node's text may hold.
pub const NODE: usize = 512;
/// The most bytes a view may hold before it merges to half.
pub const HIGH: usize = 128_000;
/// The most bytes a compactor's own view may hold.
pub const SEEN: usize = 32_000;
/// How many summaries may run at once.
pub const JOBS: usize = 8;
/// How many times a node is asked for before it is given up on.
pub const TRIES: usize = 5;
/// The most characters of a long text a tool call may return at once.
pub const CAP: usize = 30_000;
/// What a view says about a message it has not summarized yet.
pub const WAIT: &str = "(not summarized yet: zoom it)";

/// A message's kind, as in UniiChat: the user's words, the agent's replies,
/// its tool calls, their results, a subagent's report, a memory from before
/// this chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    User,
    Unii,
    Tool,
    Echo,
    Work,
    Note,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::User => "user",
            Kind::Unii => "unii",
            Kind::Tool => "tool",
            Kind::Echo => "echo",
            Kind::Work => "work",
            Kind::Note => "note",
        }
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A message, as logged.
#[derive(Clone, Debug)]
pub struct Msg {
    pub kind: Kind,
    pub text: String,
    /// When it was said, as an ISO-8601 timestamp.
    pub date: String,
    /// The line it was logged with, when it is its own.
    pub line: Option<String>,
    /// The session it came from, so a turn can be matched back to the tree.
    pub session_id: Option<String>,
    /// The message it came from, so a turn can be matched back to the tree.
    pub message_id: Option<String>,
    /// Whether the message was imported from before this chat.
    pub imported: bool,
}

/// A message, as kept: its index in the log, and its size in bytes.
#[derive(Clone, Debug)]
pub struct Root {
    pub msg: Msg,
    pub i: usize,
    pub size: usize,
}

/// A node's place in the tree: its level, and its index at that level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Part {
    pub l: u32,
    pub i: u64,
}

impl Part {
    pub fn new(l: u32, i: u64) -> Self {
        Self { l, i }
    }

    /// The first message the node covers.
    pub fn from(&self) -> u64 {
        self.i << self.l
    }

    /// The message after the one the node covers.
    pub fn to(&self) -> u64 {
        (self.i + 1) << self.l
    }

    /// How many messages the node covers.
    pub fn span(&self) -> u64 {
        1u64 << self.l
    }

    /// Where the node sits, as `id+n`.
    pub fn reference(&self) -> String {
        format!("{}+{}", self.from(), self.span())
    }

    /// The two nodes a merge is made of.
    pub fn halves(&self) -> (Part, Part) {
        (
            Part::new(self.l.saturating_sub(1), self.i * 2),
            Part::new(self.l.saturating_sub(1), self.i * 2 + 1),
        )
    }
}

/// A node, once built.
#[derive(Clone, Debug)]
pub struct Node {
    pub part: Part,
    pub text: String,
    pub size: usize,
}

/// What the tree holds, and how much of it the model can already read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The messages logged.
    pub entries: usize,
    /// The nodes built, at every level.
    pub nodes: usize,
    /// The messages summarized (their own line built).
    pub summarized: usize,
    /// The lines of the view.
    pub view_lines: usize,
    /// The lines of the view that are built.
    pub view_built: usize,
    /// The bytes those built lines take.
    pub view_bytes: usize,
    /// The most bytes a view may hold.
    pub high: usize,
    /// How many summaries may run at once.
    pub jobs: usize,
}

/// A view: the nodes it holds, the bytes they take, and whether it is
/// mid-batch.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub parts: Vec<Part>,
    pub size: usize,
    pub batch: bool,
    pub high: usize,
}

/// What a compactor is asked to do.
#[derive(Clone, Debug)]
pub struct Compress {
    /// The text to compress (a message) or merge (two lines).
    pub source: String,
    /// The node to build.
    pub part: Part,
    /// The compactor's own view, up to the node.
    pub context: String,
    /// The "too long" note, when a line came back over the limit.
    pub note: Option<String>,
    /// Whether the source holds imported records.
    pub historical: bool,
}

/// The tree: the log of messages, the nodes built from them, and the views
/// over them.
pub struct Memory {
    /// The messages, in the order they came.
    pub log: Vec<Root>,
    /// The nodes, by place.
    pub nodes: HashMap<Part, Node>,
    /// The view the model sees.
    pub view: View,
    /// The compactor's own view.
    pub seen: View,
    /// The nodes to build, oldest first.
    ready: Vec<Part>,
    /// The nodes whose halves are not built yet.
    deferred: Vec<Part>,
    /// The nodes being built now.
    busy: std::collections::HashSet<Part>,
    /// The nodes built since they were last taken, for the store to keep.
    fresh: Vec<Node>,
    /// How many times a node was asked for.
    tries: HashMap<Part, u32>,
    /// Set while the log is being loaded, so nothing builds before it is whole.
    loading: bool,
    closed: bool,
    /// The last error a compactor left, if any.
    last_error: Option<String>,
    /// The most bytes a view may hold.
    pub high: usize,
    /// The most bytes a compactor's view may hold.
    pub seen_high: usize,
    /// How many summaries may run at once.
    pub jobs: usize,
}

impl Default for Memory {
    fn default() -> Self {
        Self::new()
    }
}

impl Memory {
    /// A tree over nothing.
    pub fn new() -> Self {
        Self {
            log: Vec::new(),
            nodes: HashMap::new(),
            view: View {
                high: HIGH,
                ..View::default()
            },
            seen: View {
                high: SEEN,
                ..View::default()
            },
            ready: Vec::new(),
            deferred: Vec::new(),
            busy: std::collections::HashSet::new(),
            fresh: Vec::new(),
            tries: HashMap::new(),
            loading: false,
            closed: false,
            last_error: None,
            high: HIGH,
            seen_high: SEEN,
            jobs: JOBS,
        }
    }

    /// The log, and the tree, as they were kept.
    pub fn load(&mut self, log: Vec<Msg>, nodes: Vec<Node>, view: Option<&View>) {
        self.fresh.clear();
        self.log = log
            .into_iter()
            .enumerate()
            .map(|(i, msg)| Root {
                size: bytes(&show(&msg)),
                msg,
                i,
            })
            .collect();
        self.nodes.clear();
        for node in nodes {
            self.nodes.insert(node.part, node);
        }
        self.loading = true;
        self.ready.clear();
        self.deferred.clear();
        if let Some(view) = view {
            self.view.parts = view.parts.clone();
            self.view.batch = view.batch;
            self.refresh_sizes();
        }
        self.seen.parts.clear();
        self.seen.size = 0;
        self.loading = false;
        // The nodes not built, oldest first.
        for i in 0..self.log.len() {
            let part = Part::new(0, i as u64);
            if !self.built(part) {
                self.ready.push(part);
            }
        }
        self.rebuild_merges();
        self.fit();
    }

    /// A message, as logged.
    pub fn append(&mut self, msg: Msg) -> Root {
        let root = Root {
            size: bytes(&show(&msg)),
            msg,
            i: self.log.len(),
        };
        self.log.push(root.clone());
        if !self.loading {
            self.ready.push(Part::new(0, root.i as u64));
            self.fit();
        }
        root
    }

    /// The message at an index.
    pub fn message(&self, i: usize) -> Option<&Root> {
        self.log.get(i)
    }

    /// The node at a place, if built.
    pub fn node(&self, part: Part) -> Option<&Node> {
        self.nodes.get(&part)
    }

    /// Whether a node is built.
    pub fn built(&self, part: Part) -> bool {
        self.nodes.contains_key(&part)
    }

    /// The text of a node: its line, or what stands in for it until it is
    /// built.
    pub fn text(&self, part: Part) -> String {
        if let Some(node) = self.nodes.get(&part) {
            return node.text.clone();
        }
        if part.l == 0 {
            if let Some(root) = self.log.get(part.i as usize) {
                return root.msg.line.clone().unwrap_or_else(|| show(&root.msg));
            }
            return WAIT.to_string();
        }
        WAIT.to_string()
    }

    /// What a node is made of: a message, or two lines joined.
    pub fn source(&self, part: Part) -> Option<String> {
        if part.l == 0 {
            let root = self.log.get(part.i as usize)?;
            return Some(root.msg.line.clone().unwrap_or_else(|| show(&root.msg)));
        }
        let (a, b) = part.halves();
        let left = self.nodes.get(&a)?;
        let right = self.nodes.get(&b)?;
        Some(format!("{}\n{}", flat(&left.text), flat(&right.text)))
    }

    /// The next node to build, with the text to build it from.
    ///
    /// `None` means there is nothing to build: every node is built, or
    /// waiting for halves that are not built yet.
    pub fn next_task(&mut self) -> Option<(Part, String)> {
        if self.closed {
            return None;
        }
        self.requeue_deferred();
        loop {
            let Some(part) = self.pick() else { break };
            let Some(at) = self.ready.iter().position(|p| *p == part) else {
                continue;
            };
            self.ready.remove(at);
            match self.source(part) {
                // Its halves are not built yet: it comes back when they are.
                None => self.deferred.push(part),
                Some(source) => {
                    if bytes(&source) <= NODE {
                        // A source that fits is its own node: it is built at
                        // once, with no compactor.
                        self.complete(part, source);
                        continue;
                    }
                    self.busy.insert(part);
                    return Some((part, source));
                }
            }
        }
        None
    }

    /// Build the nodes that need no compactor: a source that fits is its own
    /// node. The rest wait for the compactor.
    pub fn build_fits(&mut self) {
        self.requeue_deferred();
        loop {
            let Some(part) = self.pick() else { break };
            let Some(at) = self.ready.iter().position(|p| *p == part) else {
                continue;
            };
            self.ready.remove(at);
            match self.source(part) {
                None => self.deferred.push(part),
                Some(source) => {
                    if bytes(&source) <= NODE {
                        self.complete(part, source);
                    } else {
                        // It needs the compactor: it goes back in the queue.
                        self.ready.insert(at, part);
                        break;
                    }
                }
            }
        }
    }

    /// The deferred ones, whose halves may be built now.
    fn requeue_deferred(&mut self) {
        if self.deferred.is_empty() {
            return;
        }
        let deferred = std::mem::take(&mut self.deferred);
        let mut again = Vec::new();
        let mut left = Vec::new();
        for part in deferred {
            if self.source(part).is_none() {
                left.push(part);
            } else {
                again.push(part);
            }
        }
        self.deferred = left;
        self.ready.extend(again);
    }

    /// A node, built.
    pub fn complete(&mut self, part: Part, text: String) {
        self.busy.remove(&part);
        let node = Node {
            part,
            size: bytes(&text),
            text,
        };
        self.fresh.push(node.clone());
        self.nodes.insert(part, node);
        // Its sibling built, the parent is ready.
        let sibling = Part::new(part.l, part.i ^ 1);
        if self.built(sibling) {
            self.ready.push(Part::new(part.l + 1, part.i >> 1));
        }
        self.fit();
    }

    /// The nodes built since the last call, so they can be kept on disk.
    ///
    /// A node built without the compactor (a source that fits in [`NODE`]) is
    /// built inside the tree itself; unless the caller takes it, it lives only
    /// in memory and a restart comes back with a tree it cannot render.
    pub fn take_fresh(&mut self) -> Vec<Node> {
        std::mem::take(&mut self.fresh)
    }

    /// Whether the view to `end` is whole: every line the model would read is
    /// built.
    ///
    /// [`Self::render`] skips a line that is not built, so a view that is not
    /// ready would silently lose the messages under that line.
    pub fn view_ready(&self, end: usize) -> bool {
        self.view
            .parts
            .iter()
            .take_while(|part| part.from() < end as u64)
            .all(|part| self.built(*part))
    }

    /// Ask again for everything not built, so a tree whose compactor stopped
    /// catches up without a restart.
    pub fn requeue_all(&mut self) {
        self.busy.clear();
        self.deferred.clear();
        self.ready.clear();
        for i in 0..self.log.len() {
            let part = Part::new(0, i as u64);
            if !self.built(part) {
                self.ready.push(part);
            }
        }
        self.rebuild_merges();
        self.fit();
    }

    /// A node whose summary failed: it is asked again, a few times.
    pub fn fail(&mut self, part: Part, error: &str) {
        self.busy.remove(&part);
        self.last_error = Some(format!(
            "unii: compaction of {} failed: {error}",
            part.reference()
        ));
        crate::emit_log!("{}", self.last_error.clone().unwrap_or_default());
        let tries = self.tries.entry(part).or_insert(0);
        *tries += 1;
        if *tries <= TRIES as u32 {
            self.ready.push(part);
        }
    }

    /// The nodes to build, oldest first: by the message they end at, and
    /// merges before leaves at the same message.
    fn pick(&self) -> Option<Part> {
        let mut best: Option<Part> = None;
        let mut best_ctx = u64::MAX;
        let mut best_level = -1i64;
        for part in &self.ready {
            let end = part.to();
            let level = part.l as i64;
            if end < best_ctx || (end == best_ctx && level > best_level) {
                best = Some(*part);
                best_ctx = end;
                best_level = level;
            }
        }
        best
    }

    /// The last error a compactor left, if any.
    pub fn error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// The last error, taken.
    pub fn take_error(&mut self) -> Option<String> {
        self.last_error.take()
    }

    /// Whether the node holds imported records.
    pub fn historical(&self, part: Part) -> bool {
        let from = part.from() as usize;
        let to = part.to() as usize;
        (from..to.min(self.log.len())).any(|i| {
            self.log
                .get(i)
                .map(|root| root.msg.imported)
                .unwrap_or(false)
        })
    }

    /// The bytes a node takes in a view.
    fn size_of(&self, part: Part) -> usize {
        bytes(&line(part, &self.text(part)))
    }

    /// The message index after the view's last line.
    fn end(view: &View) -> u64 {
        view.parts.last().map(|part| part.to()).unwrap_or(0)
    }

    /// The view to a message: the lines dropped, the messages appended.
    fn reach(&self, view: &mut View, end: u64) {
        let mut keep = Vec::new();
        for part in &view.parts {
            if part.from() >= end {
                break;
            }
            keep.push(*part);
        }
        let dropped: Vec<Part> = view.parts.iter().skip(keep.len()).copied().collect();
        view.parts = keep;
        for part in &dropped {
            view.size = view.size.saturating_sub(self.size_of(*part));
        }
        let mut i = Self::end(view);
        while i < end {
            let part = Part::new(0, i);
            view.parts.push(part);
            view.size += self.size_of(part);
            i += 1;
        }
    }

    /// The bytes of both views, recounted.
    fn refresh_sizes(&mut self) {
        let view_size = self.view.parts.iter().map(|part| self.size_of(*part)).sum();
        let seen_size = self.seen.parts.iter().map(|part| self.size_of(*part)).sum();
        self.view.size = view_size;
        self.seen.size = seen_size;
    }

    /// Each view to its end; a batch starts as a view passes `high`.
    fn fit(&mut self) {
        let log_len = self.log.len() as u64;
        {
            let mut view = std::mem::take(&mut self.view);
            self.reach(&mut view, log_len);
            self.view = view;
        }
        {
            let end = (self.first_unbuilt() as u64).min(log_len);
            let mut view = std::mem::take(&mut self.seen);
            self.reach(&mut view, end);
            self.seen = view;
        }
        let mut changed = false;
        for which in 0..2 {
            let (parts, size, batch) = if which == 0 {
                (self.view.parts.clone(), self.view.size, self.view.batch)
            } else {
                (self.seen.parts.clone(), self.seen.size, self.seen.batch)
            };
            let high = self.high_for(which);
            if size <= high && !batch {
                continue;
            }
            let before = parts.len();
            let (merged, merged_size) = self.merge(&parts, high);
            if merged_size <= (high / 2).max(size.saturating_sub(high)) || batch {
                if which == 0 {
                    self.view.parts = merged;
                    self.view.size = merged_size;
                } else {
                    self.seen.parts = merged;
                    self.seen.size = merged_size;
                }
            }
            if which == 0 && self.view.parts.len() != before {
                changed = true;
            }
            let over_half = self.view.size > self.high / 2;
            if which == 0 {
                self.view.batch = over_half;
            } else {
                self.seen.batch = over_half;
            }
        }
        if changed {
            self.refresh_sizes();
        }
    }

    /// The most bytes a view may hold.
    fn high_for(&self, which: usize) -> usize {
        if which == 0 {
            self.high
        } else {
            self.seen_high
        }
    }

    /// A view's most due pairs merged down to half, as their parents allow:
    /// a pair whose parent is built, most due first
    /// (`(T + 1) / 2^l - i`, `T` the view's end: its age from its last
    /// message, in halves), the oldest of equals.
    fn merge(&self, from: &[Part], high: usize) -> (Vec<Part>, usize) {
        let t = from.last().map(|part| part.to()).unwrap_or(0);
        let low = high / 2;
        let mut parts = from.to_vec();
        let mut size = from.iter().map(|part| self.size_of(*part)).sum::<usize>();
        loop {
            let Some(k) = self.most_due(&parts, t) else {
                break;
            };
            let a = parts[k];
            let b = parts[k + 1];
            let up = Part::new(a.l + 1, a.i / 2);
            size = size
                .saturating_add(self.size_of(up))
                .saturating_sub(self.size_of(a))
                .saturating_sub(self.size_of(b));
            parts.splice(k..k + 2, [up]);
            if size <= low {
                break;
            }
        }
        (parts, size)
    }

    /// The index of the pair to merge next, if there is one.
    fn most_due(&self, parts: &[Part], t: u64) -> Option<usize> {
        let mut best: Option<usize> = None;
        let mut due = f64::NEG_INFINITY;
        for k in 0..parts.len().saturating_sub(1) {
            let a = parts[k];
            let b = parts[k + 1];
            if a.l != b.l || a.i % 2 != 0 || b.i != a.i + 1 {
                continue;
            }
            if !self.built(Part::new(a.l + 1, a.i / 2)) {
                continue;
            }
            let age = (t as f64 + 1.0) / (1u64 << a.l) as f64 - a.i as f64;
            if age > due {
                due = age;
                best = Some(k);
            }
        }
        best
    }

    /// The first message not summarized yet.
    pub fn first_unbuilt(&self) -> usize {
        for i in 0..self.log.len() {
            if !self.built(Part::new(0, i as u64)) {
                return i;
            }
        }
        self.log.len()
    }

    /// What the tree holds, for `/unii status`.
    pub fn stats(&self) -> Stats {
        let summarized = (0..self.log.len())
            .filter(|i| self.built(Part::new(0, *i as u64)))
            .count();
        let built: Vec<Part> = self
            .view
            .parts
            .iter()
            .copied()
            .filter(|part| self.built(*part))
            .collect();
        Stats {
            entries: self.log.len(),
            nodes: self.nodes.len(),
            summarized,
            view_lines: self.view.parts.len(),
            view_built: built.len(),
            view_bytes: built.iter().map(|part| self.size_of(*part)).sum(),
            high: self.high,
            jobs: self.jobs,
        }
    }

    /// Re-measure both views, after their limits changed.
    pub fn refit(&mut self) {
        self.fit();
    }

    /// The view the model sees: the nodes covering the chat to `end`, oldest
    /// first.
    pub fn render(&self, end: usize) -> String {
        let mut lines = String::new();
        for part in &self.view.parts {
            if part.from() >= end as u64 {
                break;
            }
            if !self.built(*part) {
                continue;
            }
            lines.push_str(&line(*part, &self.text(*part)));
            lines.push('\n');
        }
        format!("<chat>\n{lines}</chat>\n")
    }

    /// The view a compactor sees: its own, up to the node it builds.
    pub fn context(&self, part: Part) -> String {
        let upto = part.to().min(self.first_unbuilt() as u64);
        let mut lines = String::new();
        for p in &self.seen.parts {
            if p.from() >= upto {
                break;
            }
            if !self.built(*p) {
                continue;
            }
            lines.push_str(&line(*p, &self.text(*p)));
            lines.push('\n');
        }
        format!("<chat>\n{lines}</chat>\n")
    }

    /// The merges whose halves are built, so they can be built too.
    fn rebuild_merges(&mut self) {
        let count = self.log.len();
        for level in 1..=24u32 {
            let n = 1u64 << level;
            let mut i = 0u64;
            while i * n < count as u64 {
                let part = Part::new(level, i);
                if !self.built(part) {
                    let (a, b) = part.halves();
                    if self.built(a) && self.built(b) {
                        self.ready.push(part);
                    }
                }
                i += 1;
            }
        }
    }

    /// The view, as it is kept.
    pub fn saved(&self) -> View {
        View {
            parts: self.view.parts.clone(),
            size: self.view.size,
            batch: self.view.batch,
            high: self.high,
        }
    }

    /// Nothing more is asked for.
    pub fn close(&mut self) {
        self.closed = true;
        self.ready.clear();
        self.deferred.clear();
    }

    /// Whether the tree was closed.
    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

/// The bytes of a text.
pub fn bytes(text: &str) -> usize {
    text.len()
}

/// Newlines become spaces, so a line stays a line.
pub fn flat(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

/// The first [`NODE`] bytes of a text, whole characters only.
pub fn cut(text: &str) -> String {
    let mut end = NODE.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// A node as a line of a view.
pub fn line(part: Part, text: &str) -> String {
    format!("{}|{}", part.reference(), flat(text))
}

/// A message as a line of its own.
pub fn show(msg: &Msg) -> String {
    format!("{}: {}", msg.kind, msg.text)
}

/// Open the line `id+n` of the view into the two lines of `n/2` under it; `n`
/// = 1 gives the message whole.
pub fn zoom(memory: &Memory, id: u64, n: u64, at: usize) -> String {
    let Some(part) = zoom_part(memory, id, n) else {
        return format!(
            "No line {id}+{n}: n is a power of 2, id a multiple of n. The tree's roots: {}.",
            roots(memory)
        );
    };
    if n == 1 {
        let Some(root) = memory.message(id as usize) else {
            return format!("No message {id}.");
        };
        let mut msg = root.msg.clone();
        msg.text = clip_page(&msg.text, at);
        return format!("{id}+0|{}", show(&msg));
    }
    let (left, right) = part.halves();
    [left, right]
        .iter()
        .map(|half| match memory.node(*half) {
            Some(node) => line(*half, &node.text),
            None => format!("{}|{WAIT}", half.reference()),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The line a zoom asks for, if it is one.
fn zoom_part(memory: &Memory, id: u64, n: u64) -> Option<Part> {
    if n < 1 || id % n != 0 {
        return None;
    }
    let level = 63 - n.leading_zeros() as u32;
    if (1u64 << level) != n {
        return None;
    }
    if id + n > memory.log.len() as u64 {
        return None;
    }
    Some(Part::new(level, id / n))
}

/// The tree's roots, as a zoom that found nothing says.
fn roots(memory: &Memory) -> String {
    let mut out = Vec::new();
    let mut id = 0u64;
    for level in (0..=30u32).rev() {
        let n = 1u64 << level;
        if id + n <= memory.log.len() as u64 {
            out.push(Part::new(level, id / n).reference());
            id += n;
        }
    }
    out.join(", ")
}

/// The date and time of message `id`.
pub fn date(memory: &Memory, id: u64) -> String {
    match memory.message(id as usize) {
        Some(root) => root.msg.date.clone(),
        None => format!("No message {id}."),
    }
}

/// The original messages that hold a text, newest first.
pub fn search(memory: &Memory, text: &str, before: Option<u64>) -> String {
    const SEARCH_PAGE: usize = 20;
    const SNIPPET: usize = 200;
    let needle = text.to_lowercase();
    let mut hits: Vec<u64> = Vec::new();
    let mut i = memory.log.len();
    while i > 0 {
        i -= 1;
        if let Some(before) = before {
            if i as u64 >= before {
                continue;
            }
        }
        let Some(root) = memory.log.get(i) else {
            continue;
        };
        if matches!(root.msg.kind, Kind::Tool | Kind::Echo)
            && (root.msg.text.starts_with("zoom") || root.msg.text.starts_with("search"))
        {
            // A zoom or a search only copies memory: it is no news.
            continue;
        }
        if root.msg.text.to_lowercase().contains(&needle) {
            hits.push(i as u64);
        }
        if hits.len() >= SEARCH_PAGE {
            break;
        }
    }
    if hits.is_empty() {
        return format!("No message holds \"{text}\".");
    }
    let mut lines = Vec::new();
    for i in &hits {
        let Some(root) = memory.message(*i as usize) else {
            continue;
        };
        let date: String = root.msg.date.chars().take(21).collect();
        let snippet: String = root
            .msg
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(SNIPPET)
            .collect();
        let place = match where_in(memory, *i) {
            Some(where_) => format!(" (in {where_})"),
            None => String::new(),
        };
        lines.push(format!(
            "{i}{place} · {date} · {}: {snippet}",
            root.msg.kind
        ));
    }
    let footer = if hits.len() >= SEARCH_PAGE && hits[hits.len() - 1] > 0 {
        format!(
            "\nOlder matches: search again with before: {}.",
            hits[hits.len() - 1]
        )
    } else {
        String::new()
    };
    format!(
        "{} messages hold \"{text}\", newest first:\n{}{footer}",
        hits.len(),
        lines.join("\n")
    )
}

/// The view line that holds a message, if any.
fn where_in(memory: &Memory, index: u64) -> Option<String> {
    for part in &memory.view.parts {
        if index >= part.from() && index < part.to() {
            return Some(part.reference());
        }
    }
    None
}

/// Where the page of a text from `at` ends: `CAP` characters on, after its
/// last newline if it has one, else where a character ends.
fn clip_end(text: &str, at: usize) -> usize {
    let count = text.chars().count();
    if count - at <= CAP {
        return count;
    }
    let end = at + CAP;
    let mut last_newline = None;
    for (index, ch) in text.chars().enumerate().skip(at).take(end - at) {
        if ch == '\n' {
            last_newline = Some(index + 1);
        }
    }
    match last_newline {
        Some(newline) if newline >= at => newline,
        _ => end,
    }
}

/// A text in pages.
pub fn clip_page(text: &str, at: usize) -> String {
    let count = text.chars().count();
    let at = at.min(count);
    let end = clip_end(text, at);
    let body: String = text.chars().skip(at).take(end - at).collect();
    if end < count {
        format!(
            "{body}\n[characters {}-{} of {count}; go on with at {end}]",
            at + 1,
            end
        )
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text: &str) -> Msg {
        Msg {
            kind: Kind::User,
            text: text.to_string(),
            date: "2026-10-19T10:00:00.000Z".to_string(),
            line: None,
            session_id: None,
            message_id: None,
            imported: false,
        }
    }

    /// Build every node the tree asks for, with a compactor that shortens.
    fn drain(memory: &mut Memory) {
        let mut guard = 0;
        while let Some((part, source)) = memory.next_task() {
            guard += 1;
            assert!(guard < 1000, "the tree should settle");
            // A compactor that says what it was given, in one short line.
            let text: String = source
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(60)
                .collect();
            memory.complete(part, text);
        }
    }

    #[test]
    fn a_message_is_logged_with_its_index_and_size() {
        let mut memory = Memory::new();
        let root = memory.append(msg("hello"));
        assert_eq!(root.i, 0);
        assert!(root.size > 0);
        assert_eq!(memory.log.len(), 1);
    }

    #[test]
    fn a_short_message_is_its_own_node() {
        let mut memory = Memory::new();
        memory.append(msg("hi"));
        drain(&mut memory);
        assert!(memory.built(Part::new(0, 0)));
    }

    #[test]
    fn a_long_message_is_summarized_by_the_compactor() {
        let mut memory = Memory::new();
        memory.append(msg(&"x".repeat(2000)));
        drain(&mut memory);
        assert!(memory.built(Part::new(0, 0)));
        assert!(memory.text(Part::new(0, 0)).len() < 2000);
    }

    #[test]
    fn a_line_is_id_and_text() {
        let mut memory = Memory::new();
        memory.append(msg("hello"));
        drain(&mut memory);
        assert_eq!(memory.render(1), "<chat>\n0+1|user: hello\n</chat>\n");
    }

    #[test]
    fn the_view_covers_the_chat_oldest_first() {
        let mut memory = Memory::new();
        for text in ["one", "two", "three"] {
            memory.append(msg(text));
        }
        drain(&mut memory);
        assert_eq!(
            memory.render(3),
            "<chat>\n0+1|user: one\n1+1|user: two\n2+1|user: three\n</chat>\n"
        );
    }

    #[test]
    fn a_merged_line_covers_the_messages_it_was_made_from() {
        let mut memory = Memory::new();
        memory.append(msg("one"));
        memory.append(msg("two"));
        drain(&mut memory);
        assert!(memory.built(Part::new(1, 0)));
        let text = memory.text(Part::new(1, 0));
        assert!(text.contains("one"));
        assert!(text.contains("two"));
    }

    #[test]
    fn a_view_over_its_size_merges_the_oldest_pair_down_to_half() {
        let mut memory = Memory::new();
        memory.high = 400;
        memory.seen_high = 200;
        for i in 0..20 {
            memory.append(msg(&format!("message number {i} with some words in it")));
        }
        drain(&mut memory);
        let view = memory.render(20);
        assert!(view.len() < 400, "the view should fit: {view}");
        assert!(memory.view.parts[0].l > 0);
        assert!(view.contains("0+"));
    }

    #[test]
    fn zoom_gives_a_message_whole() {
        let mut memory = Memory::new();
        memory.append(msg("the whole message"));
        drain(&mut memory);
        assert_eq!(zoom(&memory, 0, 1, 0), "0+0|user: the whole message");
    }

    #[test]
    fn zoom_opens_a_block_as_its_two_halves() {
        let mut memory = Memory::new();
        memory.append(msg("one"));
        memory.append(msg("two"));
        drain(&mut memory);
        let out = zoom(&memory, 0, 2, 0);
        assert!(out.contains("0+1|user: one"));
        assert!(out.contains("1+1|user: two"));
    }

    #[test]
    fn zoom_says_so_when_the_line_is_not_one() {
        let mut memory = Memory::new();
        memory.append(msg("one"));
        drain(&mut memory);
        assert!(zoom(&memory, 3, 2, 0).starts_with("No line 3+2"));
    }

    #[test]
    fn date_gives_a_message_date() {
        let mut memory = Memory::new();
        memory.append(msg("one"));
        assert!(date(&memory, 0).contains("2026"));
        assert_eq!(date(&memory, 9), "No message 9.");
    }

    #[test]
    fn search_finds_the_original_messages_newest_first() {
        let mut memory = Memory::new();
        memory.append(msg("the needle is here"));
        let mut second = msg("nothing here");
        second.kind = Kind::Unii;
        memory.append(second);
        let mut third = msg("the needle again");
        third.kind = Kind::Unii;
        memory.append(third);
        let out = search(&memory, "needle", None);
        assert!(out.contains("2 messages hold"));
        assert!(out.find("the needle again").unwrap() < out.find("the needle is here").unwrap());
    }

    #[test]
    fn a_failed_node_is_asked_again() {
        let mut memory = Memory::new();
        memory.append(msg(&"x".repeat(2000)));
        let (part, _) = memory.next_task().expect("a node to build");
        memory.fail(part, "the model is down");
        assert!(memory.error().is_some());
        assert!(
            memory.next_task().is_some(),
            "the node should be asked again"
        );
    }

    #[test]
    fn a_node_built_without_the_compactor_is_kept_for_the_store() {
        let mut memory = Memory::new();
        memory.append(msg("hi"));
        memory.build_fits();
        let fresh = memory.take_fresh();
        assert!(
            fresh.iter().any(|node| node.part == Part::new(0, 0)),
            "a node built in the tree alone must be offered to the store"
        );
        assert!(memory.take_fresh().is_empty(), "a node is kept once");
    }

    #[test]
    fn a_view_is_ready_only_when_its_lines_are_built() {
        let mut memory = Memory::new();
        memory.append(msg(&"x".repeat(2000)));
        assert!(!memory.view_ready(1), "the line needs the compactor");
        let (part, _) = memory.next_task().expect("a node to build");
        memory.complete(part, "short".to_string());
        assert!(memory.view_ready(1));
    }

    #[test]
    fn requeue_all_asks_again_for_a_node_left_busy() {
        let mut memory = Memory::new();
        memory.append(msg(&"x".repeat(2000)));
        let (part, _) = memory.next_task().expect("a node to build");
        // The run that took it died before answering: nothing will ever
        // complete it, and without a restart the tree would stay unfinished.
        assert!(memory.next_task().is_none());
        memory.requeue_all();
        assert_eq!(memory.next_task().map(|(part, _)| part), Some(part));
    }

    #[test]
    fn a_tree_reloads_from_what_was_kept() {
        let mut memory = Memory::new();
        memory.append(msg("one"));
        memory.append(msg("two"));
        drain(&mut memory);
        let log: Vec<Msg> = memory.log.iter().map(|root| root.msg.clone()).collect();
        let nodes: Vec<Node> = memory.nodes.values().cloned().collect();
        let view = memory.saved();

        let mut reloaded = Memory::new();
        reloaded.load(log, nodes, Some(&view));
        assert_eq!(reloaded.log.len(), 2);
        assert!(reloaded.built(Part::new(0, 0)));
        assert_eq!(reloaded.render(2), memory.render(2));
    }
}
