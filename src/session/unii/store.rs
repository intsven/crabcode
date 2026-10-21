//! The store: the chat on disk, so the memory survives a restart.
//!
//! Ported from the OpenCode plugin's `lib/store.ts`, in the same shape:
//! `main/` (the messages) and `tree/` (the nodes), JSON lines in a file per
//! day, and `view.json` (the view, written over).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::memory::{Kind, Msg, Node, Part, View};

/// A message, as it is kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMsg {
    kind: String,
    text: String,
    date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    imported: bool,
}

/// A node, as it is kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredNode {
    l: u32,
    i: u64,
    text: String,
    size: usize,
}

/// The view, as it is kept.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredView {
    parts: Vec<[u32; 2]>,
    #[serde(default)]
    batch: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The chat on disk.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// A store under `dir`.
    pub fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(dir.join("main"));
        let _ = std::fs::create_dir_all(dir.join("tree"));
        Self { dir }
    }

    /// The store's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The day a file holds, as the date of the moment.
    fn day() -> String {
        chrono::Utc::now().format("%Y-%m-%d").to_string()
    }

    fn main_file(&self) -> PathBuf {
        self.dir.join("main").join(format!("{}.jsonl", Self::day()))
    }

    fn tree_file(&self) -> PathBuf {
        self.dir.join("tree").join(format!("{}.jsonl", Self::day()))
    }

    /// A message, appended.
    pub fn append_message(&self, msg: &Msg) {
        let stored = StoredMsg {
            kind: msg.kind.as_str().to_string(),
            text: msg.text.clone(),
            date: msg.date.clone(),
            line: msg.line.clone(),
            session_id: msg.session_id.clone(),
            message_id: msg.message_id.clone(),
            imported: msg.imported,
        };
        append_line(
            &self.main_file(),
            &serde_json::to_string(&stored).unwrap_or_default(),
        );
    }

    /// A node, appended.
    pub fn append_node(&self, node: &Node) {
        let stored = StoredNode {
            l: node.part.l,
            i: node.part.i,
            text: node.text.clone(),
            size: node.size,
        };
        append_line(
            &self.tree_file(),
            &serde_json::to_string(&stored).unwrap_or_default(),
        );
    }

    /// The messages, as they were logged.
    pub fn messages(&self) -> Vec<Msg> {
        read_lines(&self.dir.join("main"))
            .into_iter()
            .filter_map(|line| {
                let stored: StoredMsg = serde_json::from_str(&line).ok()?;
                Some(Msg {
                    kind: match stored.kind.as_str() {
                        "unii" => Kind::Unii,
                        "tool" => Kind::Tool,
                        "echo" => Kind::Echo,
                        "work" => Kind::Work,
                        "note" => Kind::Note,
                        _ => Kind::User,
                    },
                    text: stored.text,
                    date: stored.date,
                    line: stored.line,
                    session_id: stored.session_id,
                    message_id: stored.message_id,
                    imported: stored.imported,
                })
            })
            .collect()
    }

    /// The nodes, as they were built.
    pub fn nodes(&self) -> Vec<Node> {
        read_lines(&self.dir.join("tree"))
            .into_iter()
            .filter_map(|line| {
                let stored: StoredNode = serde_json::from_str(&line).ok()?;
                Some(Node {
                    part: Part::new(stored.l, stored.i),
                    size: stored.size,
                    text: stored.text,
                })
            })
            .collect()
    }

    /// The view, as it was kept.
    pub fn view(&self) -> Option<View> {
        let text = std::fs::read_to_string(self.dir.join("view.json")).ok()?;
        let stored: StoredView = serde_json::from_str(&text).ok()?;
        Some(View {
            parts: stored
                .parts
                .iter()
                .map(|pair| Part::new(pair[0], pair[1] as u64))
                .collect(),
            size: 0,
            batch: stored.batch,
            high: 0,
        })
    }

    /// The view, written over.
    pub fn save_view(&self, view: &View) {
        let stored = StoredView {
            parts: view
                .parts
                .iter()
                .map(|part| [part.l, part.i as u32])
                .collect(),
            batch: view.batch,
        };
        let _ = std::fs::write(
            self.dir.join("view.json"),
            serde_json::to_string(&stored).unwrap_or_default(),
        );
    }

    /// The whole chat, as it was kept.
    pub fn load(&self) -> (Vec<Msg>, Vec<Node>, Option<View>) {
        (self.messages(), self.nodes(), self.view())
    }
}

/// A line, appended to a file.
fn append_line(path: &Path, line: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// The lines of a file per day, oldest first.
fn read_lines(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().map(|ext| ext == "jsonl").unwrap_or(false))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines() {
            if !line.trim().is_empty() {
                out.push(line.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::memory::Memory;
    use super::*;

    fn msg(text: &str) -> Msg {
        Msg {
            kind: Kind::User,
            text: text.to_string(),
            date: "2026-10-19T10:00:00.000Z".to_string(),
            line: None,
            session_id: None,
            message_id: Some("m1".to_string()),
            imported: false,
        }
    }

    #[test]
    fn a_message_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("unii-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir.clone());
        store.append_message(&msg("hello"));
        let messages = store.messages();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "hello");
        assert_eq!(messages[0].kind, Kind::User);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_node_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("unii-store-node-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir.clone());
        store.append_node(&Node {
            part: Part::new(0, 0),
            text: "a line".to_string(),
            size: 6,
        });
        let nodes = store.nodes();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].part, Part::new(0, 0));
        assert_eq!(nodes[0].text, "a line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_view_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("unii-store-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir.clone());
        store.save_view(&View {
            parts: vec![Part::new(0, 0), Part::new(1, 3)],
            size: 0,
            batch: true,
            high: 0,
        });
        let view = store.view().expect("a view");
        assert_eq!(view.parts, vec![Part::new(0, 0), Part::new(1, 3)]);
        assert!(view.batch);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_memory_reloads_from_what_was_kept() {
        let dir = std::env::temp_dir().join(format!("unii-store-mem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir.clone());
        store.append_message(&msg("one"));
        store.append_message(&msg("two"));
        store.append_node(&Node {
            part: Part::new(0, 0),
            text: "user: one".to_string(),
            size: 9,
        });
        let (log, nodes, view) = store.load();
        let mut memory = Memory::new();
        memory.load(log, nodes, view.as_ref());
        assert_eq!(memory.log.len(), 2);
        assert!(memory.built(Part::new(0, 0)));
        // The node that was not kept is built again, with no compactor: a
        // short message is its own line.
        memory.build_fits();
        assert!(memory.built(Part::new(0, 1)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
