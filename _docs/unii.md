# Unii, for Crabcode

**One chat that never ends.** Every message is kept, and every call sees a view
of the whole chat built from a binary tree of summaries. Nothing is thrown
away — what the view loses to age, the agent gets back by zooming into the
tree.

Crabcode keeps the session and the tools. This keeps the memory, and rebuilds
what the model sees on every call.

Ground truth: [github.com/intsven/uniichat](https://github.com/intsven/uniichat)
(Victor Taelin's UniiChat). The recipe it implements:
[OptChat](https://gist.github.com/VictorTaelin/91837951a5ce5b38f341ec1ba1df6449).
The same recipe, as an OpenCode plugin, is
[unii-opencode](https://github.com/intsven/unii-opencode).

---

## How it works

**One chat, a memory tree.** Every message is logged. Over the messages grows a
binary tree: node `(0,i)` is message `i` in at most 512 bytes, node `(l,i)`
merges `(l-1,2i)` and `(l-1,2i+1)`. A source that fits is its own node; a
bigger one is summarized by a cheaper model, in the background, as the messages
arrive.

**A view.** Each call sees the chat as one-line summaries, up to 128 KB,
oldest first:

```
<chat>
0+1|user: My favourite number is 42.
1+1|unii: Noted.
8+4|user: The Orbital build runs on buildbox-07; user: it takes 22 minutes; ...
</chat>
```

Past 128 KB the view merges the adjacent siblings whose parent is built and most
due — oldest first, in halves — so detail fades with age but nothing is lost.
Between batches the view only grows at its end, so each call reads most of its
input from the vendor's prompt cache.

**Zoom.** The agent opens any line into the two it was made from, and any
message whole, in pages:

```
zoom(id, n)   open line id+n into the two lines of n/2 under it
zoom(id, 1)   give message id whole
date(id)      the date and time of message id
search(text)  the original messages that hold text (off by default)
```

The view is the memory, and its latest word on a thing is the truth: the agent
finds what it needs in the view and zooms until it has it whole.

**Background.** The summaries are written by a compactor model while you talk.
The view only changes at its end, and each turn waits for the summaries it
shows. Crabcode's own auto-compaction is switched off — the memory replaces it.

---

## It is on by default

The memory is a built-in feature, not a plugin: Crabcode has no plugin API (it
ignores OpenCode's `plugin` key, and has no JS runtime, no WASM host, and no
dylib loader), so the memory lives in the code, where the seams are:

- the tree: `src/session/unii/memory.rs` — the nodes, the view, the zoom;
- the prompts: `src/session/unii/prompt.rs` — the agent's prompt, and the
  compaction's task;
- the store: `src/session/unii/store.rs` — the chat on disk;
- the service: `src/session/unii/mod.rs` — the memory of every chat, and the
  background summaries;
- the tools: `src/tools/unii.rs` — `zoom`, `date`, `search`;
- the turn: `src/llm/turn.rs` — the view goes in, the summaries are started.

Turn it off with:

```jsonc
{ "unii": { "enabled": false } }
```

---

## Settings

`unii` in `crabcode.jsonc` (the global one, `~/.config/crabcode/`, or the
project's `.crabcode/`).

| Key | Default | What it does |
| --- | --- | --- |
| `enabled` | `true` | whether the memory replaces the model's context |
| `compactor` | the chat's model | the model that writes the summaries, as `provider/model` |
| `view` | `128000` | how many bytes the view holds before it merges to half |
| `jobs` | `4` | how many summaries are written at once |
| `search` | `false` | the `search` tool; off, as in the recipe: zoom is the way in |

```jsonc
{
  "unii": {
    "enabled": true,
    "compactor": "openai/gpt-4.1-mini",
    "view": 128000,
    "jobs": 4,
    "search": false
  }
}
```

The compactor is the model that writes the summaries. A cheaper one than the
chat's is the point, but the chat's own model works.

---

## The chat on disk

```
<crabcode's state dir>/crabcode/unii/<the session's id>/
  main/2026-10-19.jsonl   the messages, one JSON line each
  tree/2026-10-19.jsonl   the nodes (the summaries), one JSON line each
  view.json               the view, written over
```

The state dir is `%LOCALAPPDATA%\crabcode` on Windows, `~/.local/state/crabcode`
elsewhere — the same place the session database lives.

A message is `{kind, text, date, line, session_id, message_id, imported}` with
`kind` one of `user`, `unii`, `tool`, `echo`, `work`, `note`. A node is
`{l, i, text, size}`.

The log is the memory: back it up.

---

## Catch-up: when the memory is behind

The view is made of summaries, and a summary is a model call: a long chat can
hold more messages than the tree has written yet. The tree is always catching
up, in the background, `jobs` summaries at a time. **Catch-up** is that work:
summarizing the messages the view still names but does not hold.

It matters because a turn can only send the lines the view has. When they are
missing, the turn does not send the whole chat (that is what makes a session
expensive after a long break): it waits up to 30 s for the lines the view needs,
and otherwise sends the newest messages that fit in `TAIL` (32 KB), cut on a user
message. The status line of the turn says `[unii] no view yet: sending the last
N of M messages`.

What to do about it:

- Nothing, usually: the next turn has the view, and the compactor keeps writing.
- `/unii` shows where it stands: how many messages are logged, how many the tree
  has summarized, and how many lines of the view are built.
- Turning it off (`"unii": { "enabled": false }`) makes `/compact` own the
  context again.

An interrupted run is no longer permanent: a compaction starts by asking again
for every node that is not built, so a session that fell behind catches up on
its next turn instead of waiting for a restart.

---

## What Crabcode does, and what the memory does

| | Crabcode | The memory |
| --- | --- | --- |
| the chat | a session, with its own history | the same chat, kept whole |
| the context | the session's messages | the view, then the current turn, whole |
| the past | compacted away by a summary | the tree, never thrown away |
| the tools | bash, read, write, … | plus `zoom`, `date`, `search` |
| the summaries | one per compaction | one per node, in the background |

---

## Faithfulness, and where it differs

Kept as UniiChat has it:

- the tree, the node size (512 bytes), the view's watermark (128 KB), the merge
  rule (most due first, `(T+1)/2^l - i`, oldest of equals), the view's
  rendering (`<chat>`, `id+n|text`), the two views (the chat's, and the
  compactions'), the turn's head (`Turn: the user's new message:`);
- the prompt: `prompt.txt` of UniiChat, one prompt for turns and compactions,
  the task telling the compactor which of the two it is doing;
- the compaction task: the 512-byte ruler, `<input>`, the "too long" retry, the
  shortest line of five attempts, the refusal clipped;
- the zoom: `id+n`, `+0` for a message, the two lines under a block, the pages
  of a long text, `No line id+n` when it is not a line;
- the files: `main/` and `tree/`, JSON lines in a file per day, `view.json`.

Different, and why:

- **The turn is never cut.** UniiChat bounds the turn at 128 KB and moves the
  rest into the view. Here the turn is sent whole (up to 32 KB of it), and the
  view's watermark bounds the past.
- **The chat is per session, not per user.** Crabcode has no single user, so
  the session's id is what tells the chats apart.
- **The agent's prompt comes first, then Crabcode's.** UniiChat's prompt ends
  with "your instructions at the end of this prompt"; Crabcode's own prompt
  and instructions follow it, so the tools and the project's `AGENTS.md` are
  still there.
- **The compactor calls the provider directly**, with the same system prompt
  and no tools, instead of going through a session of its own.
- **`search` is off by default**, as in the recipe. Zoom is the only way into
  the tree.
- **The memory is one turn behind.** A turn waits for the summaries the view
  shows, so the first turn of a long chat may wait for a few summaries. When
  the summaries are not written in time, the turn goes with the session's own
  history: nothing is lost, and the next turn has the view.

---

## Tests

```sh
cargo test unii
```

- `src/session/unii/memory.rs` — the tree, the view, the zoom (the tests of
  the OpenCode plugin, ported: the same cases).
- `src/session/unii/store.rs` — the chat on disk.
- `src/session/unii/mod.rs` — the service: what is logged, what the view shows,
  what the tools reach.
