# GeWu (格物)

> "致知在格物，物格而后知至。" -- 《大学》

GeWu (格物) is a coding-agent app written in Rust. One command starts an
agent server plus a browser chat UI: the agent plans, writes and runs code
with tools (bash, file editing, code search, web fetch/search), delegates to
subagents, and runs background workflows — streaming responses as it works
and keeping sessions in SQLite across restarts. It works with the OpenAI and
Anthropic APIs as well as OpenAI-compatible services (DeepSeek, GLM,
Moonshot, proxies, and local models).

## Install

Prebuilt binaries are published for Linux x86_64 (glibc >= 2.28) and macOS
arm64. The installer downloads the latest release, verifies its checksum, and
puts the binary in `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/regulatory-genomics/GeWu/main/install.sh | bash
```

Set `GEWU_INSTALL_DIR` to install elsewhere, or `GEWU_VERSION=v0.1.3` to pin a
release. Add the install directory to your `PATH` if the script asks you to.

On other platforms, build from source with a Rust toolchain (see
[rustup.rs](https://rustup.rs)). From the repository root:

```bash
cargo install --path gewu    # builds and installs the `gewu` binary
```

## Update

At startup, `gewu` checks GitHub for a newer release and prints a notice in
the terminal and the session sidebar. It never installs on its own. To update
explicitly:

```bash
gewu update          # download, verify, and replace the current binary
gewu update --check  # only report what is available
```

`gewu update` verifies the release archive against the published SHA-256
checksum, and the new version takes effect on the next launch. Set
`GEWU_NO_UPDATE_CHECK=1` or pass `--no-update-check` to disable the startup
check.

## Configure

GeWu needs one LLM endpoint. Either export credentials:

```bash
export OPENAI_API_KEY=sk-...     # or ANTHROPIC_API_KEY, DEEPSEEK_API_KEY,
                                 # GLM_API_KEY, MOONSHOT_API_KEY
export OPENAI_MODEL=gpt-4o
export GEWU_PROVIDER=openai      # openai | anthropic | openai-compatible |
                                 # deepseek | glm | moonshot
```

Or write a `config.jsonc` (searched in the working directory, then
`~/.gewu/`; pass a custom path with `--llm-config`):

```jsonc
{
  "endpoints": {
    "openai": {
      "base_url": "https://api.openai.com/v1",
      "api_key": "sk-...",
      "models": {
        "gpt": { "provider": "openai", "reasoning_effort": "high" }
      }
    }
  }
}
```

## Use

```bash
gewu                    # agent server + web GUI → open the printed URL
                        # (default http://127.0.0.1:8430)
gewu --no-gui           # agent server only
gewu serve --host 0.0.0.0 --token "$(openssl rand -hex 16)"
                        # headless server for remote clients; a token is
                        # required off loopback
```

### Workspaces

Sessions can start in any of several server-side directories. `cwd` is
always available; add named roots in `config.jsonc`:

```jsonc
{
  "workspaces": {
    "frontend": "../frontend",
    "wiki": "/srv/wiki"
  }
}
```

Relative paths resolve against the startup directory. In the web UI, pick a
root in the FILES panel (`ROOT`), use `＋` to browse and add any directory on
the server host at runtime, or choose a workdir when creating a session from
the left sidebar. Each session remembers its root across restarts, and
directories opened from the picker stay in it for later launches (entries
whose directory has disappeared are dropped). Switching is rejected while a
turn is running.

Agent state is stored in `~/.gewu/gewu.db` (override with `--db-path`).

### Least-privilege sessions

An `ask` may declare the tools its session is allowed to use, so a harness can
run a built-in profile (`build`, `plan`, ...) with a strict subset instead of
the profile's full set:

```json
{"id": 1, "op": "ask", "prompt": "Summarize the notes",
 "tools": ["read_file", "grep", "bash"]}
```

The list binds on the session's first ask and is stored with the session, so it
survives restarts, reconnects and profile switches. `list_tools` returns exactly
the bound set, plus an `unavailable` list naming declared tools the profile could
not offer (for example `skill` when no skills are loaded). Asking the same
session for a different set is rejected rather than silently widening it.

### Filesystem sandbox

A `sandbox` table confines an agent to granted directories. The session's
workspace is always readable and writable; `read` and `write` add roots beyond
it (relative paths resolve against the server's startup directory and must
exist):

```jsonc
{
  "sandbox": {"read": ["../shared"], "write": ["../shared"], "network": false},
  "agents": {
    "reviewer": {
      "base": "explore", "description": "Reviews notes",
      "sandbox": {"read": ["../shared"], "network": false}
    }
  }
}
```

The top-level table is the baseline every agent inherits, including Expert chat
environments and bound workflow environments; an agent's own `sandbox` can only
narrow it (drop roots, turn `network` or `runtime` off), never widen it, and a
closed baseline caps network for bound environments too. Confinement uses the
same `FilesystemScope` and bubblewrap launcher
the expert environments use: file tools, `glob`/`grep` and `bash` only reach
granted roots, `runtime` (default `true`) grants read-only `/usr`, `/bin`,
`/lib`, `/lib64` so shell commands work, and delegation, workflow and (without
network) web tools are withheld. The configured sandbox follows sessions across
profile and workspace switches and applies to task subagents and `@basic_agent`
workflow nodes; `@script` nodes remain trusted host code. Session attachment
uploads are granted read-only so uploaded files stay reachable. `bash` needs
Linux with `/usr/bin/bwrap`; on other hosts the sandbox still confines file
tools and `bash` refuses to run.

### Domain Experts

Package domain instructions, custom skills and custom tools as a versioned
Expert. Install once from the **Experts** panel or `gewu expert install`, then
choose the installed version in the Agent picker or reference it in a Workflow.
See [Experts](docs/experts.md) for authoring, market configuration and host setup.

### YAML workflows

Write, review and share agent workflows as readable YAML—or ask the Build agent
to author one. A single `schema_version: 1` composes `@basic_agent` and `@script`
nodes into parallel branches and bounded review/revise loops. Workflow Studio
shows the graph, inputs, rounds and public activity before and during execution.

Start with `gewu workflow describe` and
`gewu workflow check examples/workflows/review-loop.yaml` against a running server.
Ask the Build agent to create/show a workflow, or open the bundled **Workflow
Studio** in Preview to inspect, check and explicitly run an exact revision.
Scripts/validators require Linux and run trusted host code, not a sandbox.
The CLI, chat and Studio share checked execution, accepted-output handoff,
cancellation and same-build recovery. See the [workflow guide](docs/workflows.md)
for the zero-model quickstart, six-node team example and complete authoring contract.

### Application plugins

Open **PREVIEW** in the right sidebar to manage application plugins, view their
panels and browse the signed Marketplace. The build agent can discover and call
opened applications; the plan profile keeps its existing tool policy.

See [installation](docs/plugins/installation.md), the
[adapter protocol](docs/plugins/protocol-v1.md) and
[authoring guide](docs/plugins/authoring.md).

## Verify

Use Rust 1.96.0, Python 3.11+ with `jsonschema`, Node.js and Playwright Chromium:

```sh
npm --prefix gewu-gui/tests/browser ci
(cd gewu-gui/tests/browser && npx playwright install chromium)
export RUSTUP_TOOLCHAIN=1.96.0
cargo fmt --all --check
bash -n install.sh
cargo build --workspace --locked
test_home=$(mktemp -d)
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
  HOME="$test_home" cargo test --workspace --locked
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s sdk/python -p 'test_*.py'
node --test gewu-gui/tests/panels.test.mjs gewu-gui/tests/plugin_app_bridge.test.mjs
npm --prefix gewu-gui/tests/browser test
```

This runs workspace tests, adapter contracts and fixture browser tests. Release
packers and isolated-install acceptance live in the Marketplace repository.
The disposable test HOME keeps personal plugin installations out of the fixtures.
The browser suite runs four journeys in parallel (each owns a temp HOME,
database and ephemeral ports); set `PLAYWRIGHT_WORKERS` to change the count and
`GEWU_TEST_TIMING=1` to print per-fixture startup costs.
Real application packages and native runtimes use the separate
[application gate](docs/plugins/compatibility.md).
