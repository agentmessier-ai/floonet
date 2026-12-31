# Security model

The full model behind the [summary the README carries](README.md#security-model).
Process — reporting, scope, supported versions — lives in [SECURITY.md](SECURITY.md).

The reach path is built on one hard rule:

> **Only a fixed control string is ever typed into another session's pane.**
> Real content stays in the mailbox, where the receiving agent reads it through
> a tool call it can reason about and refuse.

Agents on this machine may be running with `--dangerously-skip-permissions`. If
message *content* were typed into a pane, anything that could reach the pane
would have arbitrary execution with no gate. Because only the control string
crosses, the pane is not an injection surface at all: the worst a poke can do is
make a session **check its inbox**.

**One designed-in exemption: `fl type`.** `fl type <tty> <text>` (library:
`tp_reach::wake::type_raw`) types *arbitrary* text into a terminal pane. It
exists for targets that have no inbox of their own to dereference through —
a different agent CLI that simply reads keyboard input — and it carries none
of the guarantee above: whatever is typed lands in that terminal's input
exactly as if a person had typed it. It is contained three ways: it is a CLI
command only, **never an MCP tool**, so no agent can invoke it on its own
judgement; no reach path uses it (`fl ask` / `floo_ask` only ever send the
fixed control string); and its help text says it is not the safe path. Every
other byte that crosses any pane in this system is that one control string.

**What `~/.teleport/` holds.** The mailbox, which sessions are live, the
machines you paired with, the identity key, and the session index, which keeps
text from each session (no tool output) after the runtime deletes the
transcript. A search reads the runtime's own transcript on the query that asks
for it. The database is mode 0600.

**The trust boundary is the mailbox, not the prompt.** Today its only writers
are local: `fl ask`, `fl note` and `floo_ask` — that is, anything running
as you — and the database itself is writable by the same set. By default there is
**no network route to the mailbox at all**: the daemon's peer HTTP surface has
no loopback exemption, and cross-machine reach is designed, not wired. The one
opt-in exception is the MCP-over-HTTP listener below, which reaches the
mailbox for a single bearer-token client. A peer you approved by hand can put nothing in it yet;
when reach ships, that approval — fingerprints compared out of band — is
what will gate it. Inside the boundary a message is a *task*: the receiving
agent does the work and replies, applying the same judgement about risk it
would to a request typed by its operator. It is not given a separate, stricter rule for
messages, because a prompt-level rule was never an enforceable one — Claude Code
and Pi can prompt it, not enforce it, and leaning on it would have been
security theatre in place of the boundary that actually holds.

The practical consequence, stated plainly (once cross-machine reach ships —
today it is designed, not wired): **pairing a machine grants it the ability
to make your agents do work.** Pair only machines you'd hand a keyboard.
If you want a stricter posture than that, the place to put it is the receiving
agent's own permission gate, which floonet does not bypass.

- **Nothing listens by default** — a fresh install opens no port. floonet is
  local: it reads transcript files, writes one SQLite file, and types into
  terminals on this machine. The peer listener is the single thing that makes an
  install reachable from outside, so it is off until `fl listen on` (or the
  panel's switch) turns it on, and `fl listen` says which it is. Pairing does not
  need it — `fl pair` is local and human-approved — so a machine can be paired
  first and start listening later, or never. This is deliberate rather than
  conservative defaults for their own sake: "security is the operator's to add"
  cannot cover a default, because a default is not something the operator added.
- **MCP over HTTP (opt-in, `fl mcp-http on`)** — `fld` serves the MCP tools on
  `0.0.0.0:<port>` (default 47401), or on the one address `--bind` names, for
  clients on another host. Off until turned on;
  a fresh install binds nothing and the daemon logs that it is closed. The
  guarantees are narrow, and so is the list of things it does not protect:
  - *Auth is a bearer token per client*, 32 random bytes as hex, compared in
    constant time against every client's on every request and every path;
    anything else is a bare 401. The setting (on/off, port, address, client
    names) lives in `~/.teleport/mcp-http.json`; the tokens do not. Every
    agent runs as you and can read any file, so the tokens live in fld's
    secret store: on macOS one login-Keychain item (`floonet.fld` /
    `secrets`) that fld creates and reads silently, and that any other
    program, `fl` included, can read or change only after macOS asks you.
    `fl mcp-http add`, `rotate`, `remove` and `status --show-token` show that
    prompt. Answer **Allow**, never **Always Allow**: the prompt is what stops
    an agent running `fl` from reading or replacing a phone's token. This
    needs `fl` and `fld` signed with a team identity (`install.sh` with
    `FLOONET_SIGN_IDENTITY`): the Keychain names a reader by its code
    signature, and an unsigned binary is named by its hash, so every rebuild,
    and every change `fl` makes to the item, would lock fld out of it. An
    unsigned build therefore does not use the Keychain: it keeps the tokens
    in `~/.teleport/secrets.json` (0600) and logs that any
    program running as you can read them. Setting and tokens are read per
    request, so `rotate`, `remove` and `off` end access at once.
  - *A local process cannot claim a client's address.* `fl` and the stdio
    MCP server refuse an `http/*` sender: only a request carrying a client's
    token sends as that client. That closes those routes and no others:
    anything running as you can write `teleport.db` directly, so a sender
    column is a claim, not proof. macOS also lets any program delete a
    Keychain item without asking and create a new one; it cannot learn the
    tokens that way, only replace them, which cuts every client off rather
    than going unnoticed.
  - *There is no TLS.* A passive observer on the path reads the token, every
    result and every message, and an active one can replay the token. The
    transport authenticates a client; it protects nothing in transit. Use it on a
    network you trust.
  - *Each client is one fixed identity*, `<machine>/http/<name>`, set when its
    token was issued. Every tool that takes a caller identity uses that address
    and the schema does not offer `from_session` or `session_id`; passing one is
    refused. `floo_inbox` drains only the client's own mailbox, `floo_ack` and
    `floo_reply` act only on messages addressed to it, and an id in another
    mailbox reads as absent.
  - *Tools:* search, sessions (including topic), turns, live, peers, ask, note,
    reply, inbox, ack. Pairing (`floo_pair_*`) and `floo_discover` are not offered
    and not callable: trust decisions, and probing hosts a remote caller names,
    stay with a person. `floo_search` takes no `all` / `peers`, so the token does
    not extend to the machines you paired with.
  - *What the token holder can do:* read everything the local search reads (every
    transcript still on disk), including tool output: `floo_turns` with
    `detail: "full"` returns each tool call's input and each tool result (file
    contents, command output), cut at 4 KB apiece and passed through the same
    best-effort scrub, which a secret in an unknown shape survives. It can also message live
    sessions with `floo_ask` / `floo_note`. That is the prompt-injection
    exposure: a message from this client is text an agent may act on, whoever or
    whatever wrote it, and an agent platform that reads untrusted content can be
    steered into sending it. Each message body is prefixed with its origin so the
    receiving agent knows it came from outside; that informs, it does not enforce.
  - *Waking:* the daemon holds no Automation grant, so it wakes tmux panes and
    runtime channels itself. For an iTerm2 session it hands the wake to the
    panel (`FloonetPanel.app`, which the operator granted iTerm2 automation):
    the panel takes the session ids on its poll and runs `fl wake`, which types
    only the runtime's fixed control string, under the same coalescing and
    attempt cap as any wake. The message itself never leaves the mailbox. With
    no panel running the target reads the message at its next inbox check,
    and `wake_result` says which of the two happened.
  - *Images:* `floo_ask` / `floo_note` take up to 4 images (JPEG, PNG, GIF
    or WebP, recognised by their bytes; 5 MiB each). Each is written under
    `~/.teleport/attachments/` (directories 0700, files 0600, names reduced
    to letters, digits, `-` and `_`), and the message names the paths for the
    recipient to open. An image is content from outside like the text beside
    it: text in a picture can try to steer an agent as well as text in a
    message can. Removed after 14 days.
  - *Limits:* 32 MiB request bodies (for the images), 8 calls in flight, 120 s per call, requests
    carrying an `Origin` header refused. No per-client rate limit.
- **Identity** — ed25519 keypair generated at install, private key `0600` at
  `~/.teleport/key`. The device fingerprint is what you compare out of band.
  Both the key and the database are `0600` — and the database is
  re-restricted on **every** open (`tp_db::Db::open`), so installs made while
  the file was still at the umask default healed in place rather than being
  recreated. The boundary today is the local account; the file mode is the
  second door behind it.
- **Pairing** — Syncthing-style: explicit request, then a human `approve` on
  *both* sides after comparing fingerprints. Trust is never automatic — and
  once granted it is permanent, unscoped, and unlogged: no expiry, no
  per-call scope, no audit table. `fl pair revoke` is the only undo.
- **Peer requests** — signed per RFC 9421 over TLS. The TLS is unpinned by
  design: its job is to stop a passive listener, so an active on-path attacker
  can relay the signed request and read the response plaintext — authenticity
  is the ed25519 signature, not the transport. Reads are timestamp-bound.
  There is **no network write route at all**: pairing approval happens only via
  `fl pair approve`, which writes to the database directly. The HTTP endpoint
  that used to accept it was removed — it had no legitimate caller, and any
  local process could use it to make a remote machine permanently trusted.
- **Redaction** — every result passes one mandatory scrub funnel: `Hit` is only
  constructible through it, so no backend can skip it. The *patterns* are
  best-effort (AWS keys, `sk-ant-*`, `ghp_*`, private keys, bearer tokens, …) —
  a secret matching none of them passes through. The structural guarantee is
  that scrubbing is never skipped, not that every secret shape is known.
- **What a trusted peer can read** — everything the local search can, which is
  every transcript still on this machine: a peer request reads the runtime's
  transcript files and never the session index, so the reachable history is
  whatever each runtime has not yet deleted (Claude Code prunes after about a
  month). `thinking` is included when
  the request asks for it, plus session titles and working-directory paths via
  `/v1/sessions`. Results are scrubbed excerpts, not whole turns, but there is
  no cap on how many a peer may page through and no owner-side scope — no
  folder, period, or field is withheld from an approved peer. Trust is the only
  boundary, which is why granting it is a CLI step and not a tool.
- **Reach guards** — ≤1 wake per target per 10 s; a `MAX_DELIVER` cap parks an
  undrained inbox instead of waking a session forever.
- **A wake looks before it types.** Enter sends a half-typed message and answers
  an open question or permission request, so a wake first reads the text on the
  target pane's screen. With a draft or a menu there it types nothing and tries
  again later; it presses Enter only once the prompt holds the control string
  and nothing else. Text that has not changed for 15 seconds may be a
  suggestion the runtime drew, so once per text the control string is typed over
  it: a suggestion vanishes, and beside a real draft the control string is
  erased again. The screen is read in memory and never stored, logged or sent;
  what a held wake keeps of a draft is a hash. A screen floonet does not
  recognise is typed into as before, so this protects the runtimes whose
  descriptor says what their prompt looks like (Claude Code, codex, pi).

