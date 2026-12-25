# gewu-gui

Browser-based GUI for a GeWu server (`gewu-server serve`), built on the
[`gewu-client`](../gewu-client/README.md) library.

> Tip: `cargo run -p gewu` starts the server and this GUI together in one
> process and opens the browser — no need to run the two commands below by
> hand. Use them when you want the pieces split across machines or terminals.

Start a server first:

```bash
cargo run -p gewu-server -- serve
```

Then launch the GUI and open <http://127.0.0.1:8430>:

```bash
cargo run -p gewu-gui
# or open the browser automatically
cargo run -p gewu-gui -- --open
```

The GUI is a stateful proxy, not a separate agent runtime. It opens its own
upstream connections to `gewu-server` and serves a single-page app to the
browser, so the server does not need to be exposed to every browser.

## Options

| Flag | Default | Description |
|------|---------|-------------|
| `--host` | `127.0.0.1` | Host the GUI's HTTP/WebSocket listener binds to; use `0.0.0.0` for remote browsers |
| `--port` | `8430` | Port for the GUI's HTTP and WebSocket listener |
| `--server` | `ws://127.0.0.1:8420` | Upstream server: `ws://`, `wss://`, or `tcp://host:port` (also `GEWU_SERVER`) |
| `--server-http` | `http://127.0.0.1:8422` | Upstream HTTP file-transfer endpoint (also `GEWU_SERVER_HTTP`) |
| `--token` | — | Shared token required from browsers (also `GEWU_GUI_TOKEN`) |
| `--allow-anonymous` | off | Permit a non-loopback bind without a token |
| `--open` | off | Open the GUI in the default browser after starting |
| `--log-level` | `info` | `error`, `warn`, `info`, `debug`, or `trace` |

A bare `host:port` in `--server` is treated as TCP.

## Remote access

The browser only needs to reach the GUI port. The upstream server connection
is made by `gewu-gui`.

```bash
# on the machine running the agent
cargo run -p gewu-server -- serve

# expose the GUI to the network, protected by a token
cargo run -p gewu-gui -- --host 0.0.0.0 --token "$(openssl rand -hex 16)"
```

The first browser frame must then carry the token; the page asks for it and
remembers it in `localStorage`. Wrong tokens are rejected with `unauthorized`
and the socket is closed. Supplying a token on a loopback bind is allowed but
optional.

**`gewu-gui` runs an agent with tool access.** A browser that passes the token
— or any browser at all when `--allow-anonymous` is used off-loopback — can
run shell commands on the GUI's machine. Bind to loopback unless you have a
reverse proxy, TLS, and a strong token.

File uploads (picker or drag-and-drop) are part of the same surface: they
write into the upstream server's working-directory root, capped at 50 MB per
file, with traversal names sanitized and existing files overwritten. The
browser streams the raw file to a single-use same-origin `/upload/<ticket>`
URL, which the GUI streams to the upstream HTTP endpoint with the server token;
the WebSocket message caps do not bound upload size. Large attachments use the
same streamed path into the session's attachment store.

Downloads use a separate HTTP path because a browser download cannot carry the
WebSocket auth frame. Right-clicking a file or folder in the tree offers
**Download…**; the GUI mints a 120-second ticket and returns a same-origin
`/download/<ticket>` URL. The browser never sees the GUI or server token in a
URL. The GUI streams the file (or folder ZIP) from the upstream endpoint
configured with `--server-http`, attaching the server token as a bearer
credential when one is configured.

## Sessions

Running turns belong to the upstream server, not the browser connection.
Closing or refreshing the browser detaches without interrupting work; opening
the GUI again restores the saved transcript and subscribes to active turns.
Stop explicitly cancels a turn; closing a session cancels and deletes
that session. Turns do not survive an agent-server restart.

Active-turn reconnect history is limited to 16 MiB; exceeding it cancels the
turn. Turns also have a one-hour execution limit. These are currently fixed
server safeguards, not configurable options.

On startup the GUI opens **every stored session** in the left sidebar, grouped
by workspace, and focuses the newest. Titles come from the first user prompt,
falling back to the short session id or `new`. Each session has its own
upstream connection, so an ask can keep streaming while you work in another.
Open tabs and their workspaces are shared live: opening or closing a view in
one window updates every other window connected to the same GUI, and closing a
view everywhere also stops its running turn. Only the set is shared; each
window keeps its own focused tab, draft, and scroll position. A view with no
conversation yet (a `new` tab) is a draft in the window that opened it, and
joins the shared set with its first message. The set is remembered across
reloads and GUI restarts in `~/.gewu/gui-views.json`. It is keyed by the
session store's own identity, which the server mints once per database, so it
follows the conversations across GUI and server restarts and port changes. A
first run with no remembered set adopts the views the connecting window had
open.
**Open workspace** at the top of the left sidebar opens the workspace picker;
choosing a directory starts a fresh session there and remembers the folder, so
the picker offers it again after a restart. A remembered folder whose
directory has disappeared is dropped from the picker. `×` next to a session
closes it **and permanently deletes that session from the server's store**,
with no confirmation. Subagent sessions spawned by the `task` tool are not
listed: they belong to the conversation that launched them and are deleted
together with it. Subagents cannot spawn further subagents.

The left sessions sidebar and the right files sidebar collapse independently
with an animated transition. When the sessions sidebar is collapsed, the brand
icon floats in the top-left corner; hovering or focusing it reveals
**Open sidebar**. The files sidebar starts hidden and its floating control
reopens it. On narrow screens both sidebars become overlay drawers with a
clickable scrim, and `Esc` closes an open drawer.

## Background jobs

A `bash` call made with `run_in_background` outlives the turn that started it.
The GUI keeps that visible with one pulse per conversation: a row whose turn
is running and a row whose background jobs are running both show the same
green heartbeat. When the selected conversation is idle, its `N background
jobs` chip replaces the `idle` phase in the status strip; while it is
thinking the chip steps aside for the turn's own phase. The chip counts the
selected conversation's jobs and lists them when clicked; choosing one
switches to it and opens the live output, where **Stop job** cancels it. The
indicators update as soon as a job starts, clear when the job settles or its
process cleanup is confirmed, and are restored from the session snapshot
after a reconnect. A completion still raises its usual notice.

## Interaction

Application Preview has an **Expand editor** control. It makes the application
the main canvas without reloading its iframe. **Restore layout** returns the
original sidebars and widths. Conversation can dock right (with a resizable
divider), below as a compact composer, or stay hidden. Pending questions and
**Stop conversation** remain reachable in the canvas toolbar. Narrow windows
use the bottom dock without changing the saved right-dock preference. Widths
and dock preference are remembered locally; refresh starts in the normal layout.

| Control | Action |
|---------|--------|
| `Enter` | Send the prompt |
| `Shift+Enter` | Insert a newline |
| `Esc` | Interrupt the running ask |
| `Ctrl+B` | Show or hide the files sidebar (available tools, working directory) |
| Workspace header | Expand or collapse its session list |
| Send / Stop | Send the composer / interrupt (buttons) |
| Session click | Switch sessions |
| `×` on a session | Close the session |
| Tool row / `… +N lines` | Expand or collapse tool output |
| `+ Explored: …` | Expand or collapse a run of tool calls |
| Question card tabs | Switch between the agent's questions; Submit answers them all, Dismiss returns "dismissed" |
| Scroll to top / `Load earlier messages` | Fetch the previous page of the transcript |
| `⬆` in the file tree | Open a file picker; selected files upload into the working-directory root |
| Drag files onto the page | Upload the dropped files the same way |
| `↻` in the file tree | Refresh the file listing |
| Right-click a tree file or folder | Download it (folders arrive as a ZIP) |
| Right-click an `.html` file → Preview | Render the page in a sandboxed new window |

The transcript streams assistant text and replaces it with rendered Markdown
when the reply finishes. The status line shows the phase, `provider/model`, the
short session id, and context usage (`34k (26%)`), turning yellow from 80%.
The usage figure is anchored to the prompt size the provider reported for the
last request (the change since is estimated); before any provider report it is
a purely local estimate and is prefixed with `~`.
While the agent is blocked on a `question` form the phase reads `Waiting…` in
amber; answering or dismissing the form restores the usual `Busy`.
While the provider is backing off after a failed request the phase reads
`Retry in Ns` in red, counting down with the retry notice; once the request
restarts it returns to `Busy`.
Models that support reasoning effort get an `effort` picker next to the model
(`low`, `medium`, `high`, `max`). It starts at the model's configured effort;
`default` leaves the effort to the provider (no effort is sent), so a
configured effort can be overridden by the provider's own default. The choice
is saved per session.
Scrolling up pins the history; scrolling back to the bottom re-follows streamed
output. A dropped GUI connection reconnects with backoff and asks for a fresh
snapshot; an `unauthorized` error returns to the token prompt.

Only the active session's transcript is rendered. Long conversations open on
the newest 100 blocks; scrolling to the top auto-loads older 50-block pages.
While following output, the rendered window is kept under roughly 150 blocks
and evicted back to the newest 100; scrolling up pauses eviction so older
history stays readable.

## Incremental updates

The GUI avoids re-rendering the transcript while an ask streams. Submitting a
prompt appends the user block; the first assistant delta appends a streaming
block and later deltas append text in place; tool runs append their card and
fill its output in place; only the terminal frame (and session switches) re-render
the whole transcript. When a targeted update does not match the browser's DOM,
it falls back to a full refresh.

## Rendering and safety

Server-rendered HTML fragments are the only thing inserted with `innerHTML`.
All user- and model-authored text is HTML-escaped by Rust, Markdown raw HTML is
neutralized into text, and `javascript:`, `vbscript:`, and `data:` link/image
destinations are replaced with `#`. Streamed deltas are appended with
`textContent`, so partial assistant output cannot inject markup either.

`read_file` images are the one place the GUI emits a `data:` URL itself. Only
the raster allowlist (`image/png`, `image/jpeg`, `image/gif`, `image/webp`)
produced by the tool is inlined, the payload is attribute-escaped, and cards
wider than 4 MB of base64 show a text note instead. The CSP therefore allows
`img-src 'self' https: data:`; Markdown cannot use that allowance because its
`data:` destinations never reach the page.

**Preview** on an `.html`/`.htm` file renders it in a new window through the
same kind of short-lived ticket as downloads (one hour, so reloading works).
The response is `text/html` with a CSP `sandbox` (scripts, forms, popups and
downloads allowed, no `allow-same-origin`): the page runs its own JavaScript in
an opaque origin, so it cannot read the GUI token from `localStorage`, reuse
its cookies, or call the authenticated socket. External CDN assets still load;
relative files next to the HTML are not resolved, so pages must be
self-contained.

Assistant Markdown supports LaTeX math: `$…$` and `\(…\)` render inline,
`$$…$$` and `\[…\]` render as display blocks, converted server-side to MathML
Core (`math-core`) so no JavaScript or external fonts are needed. Math inside
code spans and fenced blocks stays literal; TeX that fails to convert shows
its escaped source instead. Prices like `$5 and $10` are left as plain text.
The Markdown-to-HTML pipeline lives in the shared `gewu-markdown` crate, so
the GUI and Lab render identical, already-sanitized HTML.

## Layout

```
gewu-gui
  src/cli.rs        flags and upstream endpoint parsing
  src/protocol.rs   browser <-> GUI JSON messages
  src/download.rs   short-lived HTTP download and HTML preview tickets
  src/workspace.rs  tabs over the shared SessionModel
  src/session.rs    per-browser workspace, upstream connections, event loop
  src/view.rs       transcript/tool/status rendering to HTML
  src/server.rs     axum router, static assets, token auth, /ws, /download
  src/lib.rs        startup, security checks, listener
  assets/           index.html, app.js, app.css (embedded at build time)
  assets/fonts/     Inter and JetBrains Mono (woff2, SIL OFL 1.1; see OFL-*.txt)
```

Conversation state lives in `gewu-client::session`, which replays history
and applies streamed events. Rendering stays in Rust; the browser script only
swaps in HTML snapshots and appends text deltas.
The **Applications** panel shows configured plugins, running calls, and views. The GUI can run on a different machine from the agent server; set `--server-http` as well as `--server` so resource tickets can reach the backend. See [plugin installation](../docs/plugins/installation.md).
