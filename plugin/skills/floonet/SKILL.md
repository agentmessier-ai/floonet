---
name: floonet
description: Carry a recent agent conversation from another folder — or another Mac on the LAN — into this session, find WHERE something was ever discussed across sessions/machines, message a live session, or pair with a new machine. Use when the user says "what was I doing in <folder/project>", "carry over / bring over the conversation from <folder>", "continue what I started in <other repo>", "pull my session from <project>", "floonet the conversation from my other Mac", "did I ever <do X>", "find where I talked about <X>", "message my other session about X", "pair with my other Mac", or otherwise wants context from — or wants to reach — an agent session that happened somewhere else.
allowed-tools: mcp__plugin_floonet_floonet__floo_search mcp__plugin_floonet_floonet__floo_sessions mcp__plugin_floonet_floonet__floo_turns mcp__plugin_floonet_floonet__floo_peers mcp__plugin_floonet_floonet__floo_discover mcp__plugin_floonet_floonet__floo_pair_request mcp__plugin_floonet_floonet__floo_pair_list mcp__plugin_floonet_floonet__floo_pair_reject mcp__plugin_floonet_floonet__floo_ask mcp__plugin_floonet_floonet__floo_reply mcp__plugin_floonet_floonet__floo_inbox mcp__plugin_floonet_floonet__floo_ack mcp__floonet__floo_search mcp__floonet__floo_sessions mcp__floonet__floo_turns mcp__floonet__floo_peers mcp__floonet__floo_discover mcp__floonet__floo_pair_request mcp__floonet__floo_pair_list mcp__floonet__floo_pair_reject mcp__floonet__floo_ask mcp__floonet__floo_reply mcp__floonet__floo_inbox mcp__floonet__floo_ack mcp__plugin_floonet_floonet__floo_live mcp__floonet__floo_live mcp__plugin_floonet_floonet__floo_note mcp__floonet__floo_note
---

# Floonet

Cross-session, cross-agent and cross-machine memory, backed by the `fl`/`fld` binaries.

**What is searchable:** every Claude Code, pi, codex and dsh session on this machine. That is the
point — from one agent you can read what another worked out. Cross-machine search additionally
needs a peer that has been discovered AND manually approved; never assume a peer is reachable
without checking `floo_peers` first.

**If a tool named below does not exist in this runtime, run the `fl` CLI equivalent instead.**
Harnesses expose different subsets: eight tools (`floo_search`, `_sessions`, `_turns`,
`_peers`, `_ask`, `_reply`, `_live`, `_note`) exist everywhere; inbox, ack, discovery and pairing
are tools under MCP and plain commands elsewhere. The capability is the same either way — only the
calling convention changes, and `fl <verb> --help` is authoritative for the arguments.

## "Which session discussed X" / "where did we talk about X"

Ask the index first: `floo_sessions` with `topic`. It searches an index of ALL
history, including sessions whose transcript the runtime has already deleted
(`content_available: false` — the row stays, the turns do not), and answers in
milliseconds where `floo_search` scans transcripts for tens of seconds.

- `topic` is a plain substring of at least 3 characters, in any language. It is
  not a keyword list: give the one distinctive word or phrase. Under 3
  characters is refused.
- It ignores `folder`, `since` and `until`; it covers everything indexed.
- Each item carries `address` (use it to message that session), `session_id`
  (for `floo_turns`), `cwd`, `title`, `last_turn_at`, `turn_count`.
- Sessions a program ran (`claude -p`, the Agent SDK, `codex exec`) keep no text
  and are never returned by `topic`.
- An empty list with a hint to run `fl index` means the index has not been
  built, not that nothing was discussed. Run it, or fall back to `floo_search`.
- The index holds what was typed and said in each session (not tool output,
  and at most 100 KB per session, earliest and latest turns kept), so a term
  from the middle of a very long session can still be missed. A miss here is
  not proof — try a second phrasing or `floo_search` before saying it never
  happened.

Use `floo_search` when you need the actual words (the excerpt), and
`floo_turns` only when the excerpt is not enough.

## "What was I doing in X" / "find where I talked about X"

1. `floo_search` with `query` (and `folder` if the user named a project). Omit `folder` to
   search everywhere. This returns coordinates + excerpts, not full conversations.
2. Check `coverage` in the result — `truncated: true` or a non-null `degraded` means the search
   didn't cover everything. Say so; never report "never happened" off a degraded scan.
3. Usually the excerpt IS the answer — report it and stop. `floo_turns` is the expensive
   tool (~3.7k tokens against ~13 for the same session via search), so escalate to it only when
   the excerpts genuinely aren't enough; then call it with that hit's `session_id`.
   Use `floo_sessions` first if you need to pick among several candidate sessions instead of
   jumping straight to the most recent hit. Both take `since`/`until` — narrow the window before
   widening the search, since an unscoped scan is the slow path and reports itself as degraded.

## "What was I doing this afternoon" / "what happened on <date>"

A question about a TIME, not about a phrase. Don't search for it — read the
window directly with `floo_turns`:

- `since` takes a duration (`"4h"`, `"2d"`) **or an absolute local time**
  (`"2026-08-04"`, `"2026-08-04T14:30"`). `until` is the exclusive end, so one
  day is `since: "2026-08-04", until: "2026-08-05"`.
- Omit `session_id` — finding it IS the question. Pass `folder` instead.
- Without `folder`, a window that matches several sessions is refused with the
  candidates listed, because reading one arbitrary session would answer a
  different question. Either narrow it or show the user the list and ask.
- Use `floo_sessions` with the same bounds for the cross-session view:
  *which* sessions were active then, without pulling any transcript.

`since` and `after_ts` page opposite ways and are not interchangeable: a window
keeps the NEWEST turns when it overflows, a cursor keeps the oldest. A truncated
response hands over the offset to continue from: `prev_offset` goes back as
`before_offset`, `next_offset` goes on as `after_offset`. Use it rather than a
timestamp: two turns can share one, and paging by it loses a turn.

`floo_turns` answers with text and tool names. Pass `detail: "full"` only when
the question is about what a tool was given or what it returned: it adds each
tool call's input and each result, up to 4 KB apiece, and costs that much more
context.

## "Pull the conversation from my other Mac" / cross-machine search

1. `floo_peers` — confirm the target machine is `trusted`. If it isn't there at all, run
   `floo_discover` to find it on the LAN, then see Pairing below.
2. `floo_search` with `all: true` — this fans out to every trusted peer and merges results.
   The response's `peers.failed` and `peers.no_address` arrays list any peer that didn't answer;
   surface those explicitly rather than silently dropping them, especially before telling the user
   "not found anywhere."

## Pairing a new machine

Trust is never automatic — a human must confirm identity out of band.

The discovery and introduction tools exist only under MCP. Approval is NOT a tool on any
surface: `fl pair approve <device-id>` is a CLI command a person runs, and it is the only step
that grants anything. Elsewhere the same steps are `fl discover <host>`, `fl pair request <addr>`,
`fl pair list`, then `fl pair approve`.

1. `floo_discover` to find candidates on the LAN (or get `host:port` from the user directly).
2. `floo_pair_request` with that `addr`. This does NOT grant trust — it just introduces both
   sides and returns a `device_id`.
3. Show the user the `device_id` and tell them to compare it with what `fl id` shows on the
   other machine. Pairing is two-sided: both machines need a person to approve.
4. Tell the user the exact command to run on each machine once the ids match:
   `fl pair approve <device_id>`. You cannot run it — approval is deliberately not a tool, so
   that no agent can grant trust on its own judgement.

## Messaging a live session

- `floo_ask` with `to` (the recipient's address, as `floo_live` lists it) and `message` enqueues a
  message into that session's mailbox and wakes it if it's in a tmux pane or an iTerm2 session —
  otherwise it's picked up next time that session runs `/fl inbox` itself. `to` is the OTHER
  session; your own id goes only in `from_session`. floonet refuses a message addressed to yourself
  or to another segment of your own conversation, and an argument it doesn't know — read the error
  and retry, don't work around it.
- Before choosing a target, read its `host` and `note` in `floo_live`. A `background` session (a
  Claude Code agent-view job) cannot be woken — it has no terminal — so it sees your message only
  at its next inbox check. When the same folder also has a terminal session, that one is usually
  the session the user is looking at. `has_conversation: false` means no transcript yet: either not
  spoken to yet, or a session that never started. The target does the work and replies — it applies
  its own judgement about risk, the same as it would for a request typed by its operator, so a
  destructive or irreversible task may still come back asking to confirm.
- `floo_inbox` drains the CURRENT session's own mailbox — call it if the user asks "did anyone
  message me" or you notice a `/fl inbox` control string. Where that tool is absent, `fl inbox`
  does the same thing.
- `floo_reply` answers a message from your inbox, using its `message_id`. Always prefer it over
  `floo_ask` for responding — see below.

### ask does not wait; reply is the only completion signal

`floo_ask` returns as soon as the message is queued. There is no callback, no blocking mode,
and no "is it done yet" query. When you need the other session's answer, send and then **end your
turn**, saying you're waiting — the reply arrives later as a `/fl inbox` wake that resumes you.
Don't `sleep`-poll `floo_turns` on the target: it is not slow but it is expensive — it dumps
real transcript into your context (~3.7k tokens against ~13 for the same session via search) — and
it still can't distinguish "working" from "done".

Symmetrically, when YOU receive a task: reply when you've finished it, not just when asked a
question. The sender has no other way to know.

Answer with `floo_reply` and the `message_id` from your inbox — never by calling `floo_ask`
with an address you constructed. A guessed address (a bare machine id, an ended session) is
accepted and then **silently never delivered**; that has really happened here. A message whose
`repliable` is `false` genuinely has no return path — say so instead of inventing one.

### drained is not the same as finished — ack when you're actually done

`floo_inbox` marks a message **read** the instant it hands it to you. That is not the same as
having acted on it — it is only "shown". Once you've actually finished one (replied to it, acted on
a note, or decided a note needs nothing), call `floo_ack` with its `message_id` — or run
`fl ack <id>` where that tool is absent. A message that
was shown but never acked is not lost: it stays visible forever via `floo_inbox` with
`pending: true` (`fl inbox --pending`), which is exactly the recovery path for a turn that ended mid-batch — compaction, a
crash, anything that stops you before you finish everything you drained. Check `pending: true`
**before** draining new messages, so older, unfinished work gets picked back up ahead of new work
rather than sitting invisible next to it.

## What NOT to do

- Don't kill, stop or restart a session on the strength of `fl live` / `floo_live` alone. Several
  entries can share one folder — a background session, the user's own terminal, a job that never
  started — and the user calls all of them by the folder's name. An agent asked to stop "the other
  one" killed the user's own terminal, which was showing the background session it meant. Ask the
  user for the pid or tty, and never signal a process whose ancestry is the user's terminal app:
  that is a window they are using.

- Don't try to work around approval being CLI-only (for example by running `fl pair approve`
  through a shell tool). It grants a peer read access to every session on this machine, and the
  person who owns them is the one who decides that.
- Don't retry a failed peer silently and report success from partial results; `floo_search`
  with `all: true` already tells you who didn't answer — pass that through.
