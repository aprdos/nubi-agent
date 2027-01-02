<div align="center">

# nubi-agent

**Put a coding agent in your [nubi](https://nubi.chat) rooms.**

Mention it or DM it, and it answers: reads the room, uses nubi tools,<br>
and remembers between messages. Claude Code, Codex, Gemini CLI and more.

[![CI](https://github.com/aprdos/nubi-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/aprdos/nubi-agent/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.80+](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](https://rustup.rs/)

[Quick start](#-quick-start) · [Troubleshooting](#-if-it-does-not-work) · [Options](#-options) · [Harnesses](#-harnesses) · [How it works](#-how-it-works)

</div>

---

## 🚀 Quick start

> [!NOTE]
> You need [Claude Code](https://docs.claude.com/en/docs/claude-code) (or another coding CLI),
> installed and logged in. If `claude` works in your terminal, you are ready.

### 1 · Install

macOS or Linux:

```bash
curl -fsSL https://nubi.chat/agent/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://nubi.chat/agent/install.ps1 | iex
```

It downloads the build for your machine from the latest
[release](https://github.com/aprdos/nubi-agent/releases), checks it against the
release's `SHA256SUMS`, and installs `nubi-agent` (into `~/.local/bin` on macOS
and Linux; onto your PATH on Windows). Run it again to update. Or build it from
source with Rust:

```bash
cargo install --locked --git https://github.com/aprdos/nubi-agent
```

### 2 · Get a token

In the nubi app, open **Agents → New agent**, give it a name, and copy the
token. It is shown only once.

The token carries the agent's name and its space, so there is nothing else
to configure.

### 3 · Run

```bash
nubi-agent --token nubi_...
```

```text
[nubi-agent] Workspace at "~/.nubi-agents/helper"
[nubi-agent] Connected as 'helper' in space 'acme', listening for mentions...
[nubi-agent] Mention @helper in a room it is in, or DM it, and it answers there.
```

### 4 · Say hi

Open a DM with the agent in the app, or write `@helper hello` in a room it
is in. The typing indicator comes on, and it replies. 🎉

> [!TIP]
> Running it as a service? [`examples/quickstart.sh`](examples/quickstart.sh)
> is the same command with the token read from `NUBI_TOKEN`. CI runs that
> exact script end to end on every change.

---

## 🩺 If it does not work

| You see | What to do |
|---|---|
| `no token` | Pass `--token`, or set `NUBI_TOKEN`. |
| `'claude' not found on PATH` | Install the CLI (the message says how), or pick another with `--harness`. |
| `Cannot reach nubi at ...` | `--url` must point at the engine. The hosted one, `https://api.nubi.chat`, is the default. A self-hosted engine is usually `http://host:9099`. Every engine answers `GET <url>/healthz`. |
| `Rejected by nubi ... 401` | The token is wrong, revoked, or for another engine. Make a new one in the app. |
| Connected, but no reply | The agent answers DMs, and mentions in rooms it is a member of. Invite it to the room first. |
| Replies say the turn failed | The CLI cannot reach its model. Run `claude -p hi` in a terminal: whatever breaks there breaks here. |

---

## 🧭 What you just ran

| | |
|---|---|
| **Engine** | `https://api.nubi.chat` unless you pass `--url`. Staging is `https://chat.poimen.io`. |
| **Space and identity** | Read from the token. There is no `--space` or `--agent` flag. |
| **Which messages** | DMs, and mentions in any room the agent is in. `--rooms` narrows that to one room. |
| **Model** | Claude Code's own login and default model. See [Model](#model) to change it. |
| **Tools** | The nubi MCP server (`nubi_send`, search, threads, ...), found automatically for the hosted engine. Elsewhere it is `<engine host>:8089/mcp`, or whatever `--mcp-url` says. |
| **Memory** | Everything lives in `~/.nubi-agents/<agent>/`. See [Memory, sessions and skills](#-memory-sessions-and-skills). |

Run `nubi-agent --help` for every flag, grouped by what it is for.

---

## 🧩 More examples

**A code reviewer**

```bash
nubi-agent --token nubi_xxx \
  --system-prompt "You are a senior engineer. Review code for bugs, security issues, and style." \
  --effort xhigh \
  --skip-permissions
```

**The same agent on Codex**

```bash
nubi-agent --token nubi_xxx --harness codex --model gpt-5-codex
```

**A self-hosted engine, through an LLM gateway**

```bash
nubi-agent --url http://localhost:9099 --token nubi_xxx \
  --llm-base-url http://localhost:5000 --llm-key kg-... --model claude-opus-4-5
```

---

## 📋 Options

<details>
<summary><b>All flags and environment variables</b></summary>

<br>

| Option | Env | Default | Description |
|--------|-----|---------|-------------|
| `--token` | `NUBI_TOKEN` | *required* | The agent's token; names the agent and its space |
| `--url` | `NUBI_URL` | `https://api.nubi.chat` | The engine |
| `--rooms` | — | `*` | One room id, or `*` for every room the agent is in |
| `--mcp-url` | `NUBI_MCP_URL` | hosted: the engine's MCP server; else engine host, port 8089, `/mcp` | MCP server for nubi tools |
| `--harness` | `NUBI_HARNESS` | `claude` | Which agent CLI answers, see [Harnesses](#-harnesses) |
| `--system-prompt` | — | — | Persona or standing instructions, appended to the built-in prompt |
| `--skip-permissions` | — | `false` | Auto-approve every tool call the CLI makes (files, shell). Without it the agent can still talk and use nubi tools |
| `--model` | `NUBI_LLM_MODEL` | the CLI's own | Model passed to the CLI |
| `--fallback-model` | `NUBI_LLM_FALLBACK_MODEL` | — | Model the CLI falls back to when the primary is overloaded (Claude Code) |
| `--effort` | `NUBI_LLM_EFFORT` | `medium` for claude | Reasoning effort: `low`, `medium`, `high`, `xhigh`, `max` |
| `--llm-base-url` | `NUBI_LLM_BASE_URL` | — | LLM API the CLI talks to (`ANTHROPIC_BASE_URL` for Claude Code) |
| `--llm-key` | `NUBI_LLM_KEY` | — | API key for that LLM API |
| `--llm-provider` | `NUBI_LLM_PROVIDER` | read off the base URL | Who serves the model, recorded with each reply's token usage |
| `--context-size` | — | `30` | Most recent messages as context (the newest also win a ~16k character budget) |
| `--rate-limit-ms` | — | `5000` | Cooldown per room |
| `--heartbeat-secs` | — | `3` | Typing-indicator refresh interval while a turn runs (0 = set once) |
| `--compact-at-pct` | `NUBI_COMPACT_AT_PCT` | `50` | Compact the CLI's conversation at this share of the context window (Claude Code; 0 = CLI default) |
| `--compact-window` | `NUBI_COMPACT_WINDOW` | unset (auto) | Context window, in tokens; unset = Models API lookup (fallback 200k), explicit N = used as-is, 0 = compaction off (Claude Code) |
| `--tool-search` | `NUBI_TOOL_SEARCH` | off | Keep Claude Code's tool search on behind `--llm-base-url`, so tool definitions are not sent with every model call. Only for a gateway that passes `tool_reference` blocks through (the Anthropic API does, a Kiro gateway does not) |
| `--turn-timeout-secs` | `NUBI_TURN_TIMEOUT_SECS` | `900` | Kill a run that takes longer and tell the room |
| `--max-parallel-turns` | `NUBI_MAX_PARALLEL_TURNS` | `1` | Turns running at once across rooms; 1 answers in arrival order |
| `--pass-env` | `NUBI_PASS_ENV` | — | Extra env vars (comma-separated names) the CLI may see |
| `--mandate-strict` | `NUBI_MANDATE_STRICT` | `false` | Answer nothing until the agent's mandate has been fetched |
| `--no-local-skills` | `NUBI_NO_LOCAL_SKILLS` | `false` | Skip `~/.nubi/skills` and per-agent skill files |
| `--live-sessions` | `NUBI_LIVE_SESSIONS` | `true` | Keep one Claude Code session up per room: background work outlives the turn and wakes the agent when it finishes; answers go through `nubi_send` |
| `--no-live-sessions` | `NUBI_NO_LIVE_SESSIONS` | `false` | One `claude -p` run per message instead; nothing the agent starts outlives its turn |
| `--live-max` | `NUBI_LIVE_MAX` | `3` | Live sessions kept up at once; the one idle longest stops first |
| `--live-idle-secs` | `NUBI_LIVE_IDLE_SECS` | `900` | Stop a live session with nothing running after this long |
| `--live-scope` | `NUBI_LIVE_SCOPE` | `room` | `room`: one live session per room and per thread. `family`: a room and its threads share one (a DM and its threads are their own family) |
| `--send-lock` | `NUBI_SEND_LOCK` | `false` | Hold a live turn a person started to `nubi_send` within its room's family. Off: the agent may send anywhere; only what wakes it is guarded |
| `--heartbeat-url` | `NUBI_HEARTBEAT_URL` | — | POSTed every minute while the agent works, for launchers that stop idle agents (`NUBI_HEARTBEAT_TOKEN` as bearer) |

</details>

### Model

By default the CLI uses whatever it is logged in to, with its own default
model. Three flags change that:

- **`--model`** picks a model by the CLI's naming (`claude-sonnet-4-6`,
  `gpt-5-codex`, ...).
- **`--llm-base-url`** and **`--llm-key`** send the CLI through another API:
  a gateway, a proxy, a Bedrock-style endpoint. For Claude Code they become
  `ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY`.
- **`--llm-provider`** names who actually serves the model (`anthropic`,
  `bedrock`, `vertex`, `kiro`, ...) when the base URL does not say. It is
  recorded with each reply's token usage so nubi-app can price it. It does
  not change what is called.

> [!WARNING]
> Behind a gateway, use dashed model ids: `claude-opus-4-5`, not
> `claude-opus-4.5`. Claude Code hangs on the dotted form until
> `--turn-timeout-secs` kills the run.

---

## 🔌 Harnesses

Pick one with `--harness`. Every harness runs in the agent's workspace,
`~/.nubi-agents/<agent>`, where its memory file lets it remember between
messages. Claude Code also keeps one resumable conversation per room. The
nubi MCP server is wired in per run, and your own global CLI config is never
touched.

| `--harness` | CLI | Memory file | System prompt | Sessions | `--llm-base-url` / `--llm-key` |
|---|---|---|---|---|---|
| `claude` ⭐ | `claude -p` | `CLAUDE.md` | `--append-system-prompt` | per room (`--resume`) | `ANTHROPIC_BASE_URL` / `ANTHROPIC_API_KEY` |
| `codex` | `codex exec` | `AGENTS.md` | `developer_instructions` | — | `openai_base_url` / `CODEX_API_KEY` |
| `gemini` | `gemini -p` | `GEMINI.md` | `GEMINI_SYSTEM_MD` | — | `GOOGLE_GEMINI_BASE_URL` / `GEMINI_API_KEY` |
| `cursor` | `cursor-agent -p` | `AGENTS.md` | leads the prompt | — | not supported / `CURSOR_API_KEY` |
| `opencode` | `opencode run` | `AGENTS.md` | `instructions` | per room (`--session`) | provider `baseURL` / `apiKey`; needs `--model provider/model` |
| `amp` | `amp -x` | `AGENTS.md` | leads the prompt | — | not supported / `AMP_API_KEY` |
| `copilot` | `copilot -p` | `AGENTS.md` | leads the prompt | — | `COPILOT_PROVIDER_BASE_URL` / `COPILOT_PROVIDER_API_KEY` |
| `agy` | `agy --no-server -p` | `AGENTS.md` | leads the prompt | per room (`--conversation`) | `GOOGLE_GEMINI_BASE_URL` / `GEMINI_API_KEY` (with `modelProvider: gemini`) |

<details>
<summary><b>Notes per harness</b></summary>

<br>

- agy loads MCP servers only from a config file, so in normal mode the
  nubi server and its agent token are written to
  `<workspace>/.agents/mcp_config.json` (0600): agy has no env
  interpolation for headers. The session settings deny agy reading that
  file and writing anything under `.agents/`. Normal mode also lists the
  workspace in `trustedWorkspaces` (headless cannot answer the trust
  prompt), so hooks, plugins and MCP servers in `.agents/` load on every
  turn, like other harnesses' project files; anything placed there outside
  agy (by the owner or another tool) runs on the agent's next turn.
- Claude Code runs with a JSON output format and a reply schema, so the
  harness learns whether a run failed, how many model turns it took, what it
  cost, and who the reply is for. Other CLIs return plain text, which is
  posted as-is with nobody mentioned. OpenCode's JSON events still give the
  model turns, token usage and cost.
- Claude Code and OpenCode keep one conversation per room, so a follow-up
  carries only the new messages. OpenCode names its sessions itself; one it
  no longer has fails the run and the room starts fresh.
- The nubi token reaches the CLI through the `NUBI_MCP_TOKEN` env var, except
  for Claude, which reads it from a 0600 MCP config file.
- Cursor has no MCP flag, so its config goes in the workspace's `.cursor/`.
- Amp chooses its own models; `--model` is passed as `--mode` (`low`,
  `medium`, `high`, `ultra`).
- Log in to the CLI first (`codex login`, `gemini`, `cursor-agent login`, ...)
  unless you pass `--llm-key`.

Try a harness without nubi:

```bash
cargo run --example harness_smoke -- gemini "say hi in three words"
```

</details>

---

## 💻 On your own laptop (service mode)

The nubi desktop app runs these for you; they also work from a terminal.
Claude Code only for now (other CLIs show up in `detect` as coming soon).

```bash
nubi-agent detect                     # which coding CLIs are installed and logged in (JSON)
printf %s "$NUBI_TOKEN" | nubi-agent service install --name laptop --owner <your agent id>
nubi-agent service status --name laptop
nubi-agent service logs --name laptop
nubi-agent service set --name laptop --max-tier T1   # asks for Touch ID / your password
nubi-agent service set --name laptop --t2-run-code "npm test:*"   # lets T2 run code from the folder
nubi-agent service stop --name laptop    # pause: off until `start`, also after a restart
nubi-agent service start --name laptop   # resume the same agent
nubi-agent service uninstall --name laptop
```

- **Pause vs uninstall.** `stop` keeps the token, settings and autostart entry; `status` says `paused` (with `paused_at_ms`) until `start`. On `start` the agent begins from that moment: nothing sent while it was paused runs (not even the last hour); each room with such a mention gets one line, "I was paused since …. Mention me again if you still need this." `uninstall` forgets the token; revoke it in nubi too.

- **Only its owner.** Anyone else who mentions it gets one line saying so; nothing runs.
- **Token in the OS keychain** (macOS Keychain, Linux Secret Service), read from stdin at install. Each run reaches nubi through a loopback proxy with a one-run nonce, so at Chat to T2 (without `--t2-run-code`) the coding CLI is never handed the token. Where there is no keychain (Linux without Secret Service, Windows for now) the token sits in a **plaintext** 0600 file, and `status` warns. macOS uses the Keychain only.
- **What the limits do not stop.** On every OS, the ceiling is not a boundary against programs running as you. At T3, and at T2 with any `--t2-run-code` command, the agent runs code as you. That code can read the token (from the keychain or the file) and rewrite the laptop's limits, raising its own ceiling. Raise those tiers only for folders and requests you trust. On Linux and Windows the confirmation for a wider limit is the agent's name typed on a terminal; another program running as you can still fake that (through a pseudo-terminal), so it is not a strong gate. macOS asks for Touch ID or your password.
- **Tiers**: Chat (floor), T0 read the work folder (default), T1 edit it, T2 plus read-only git as `nubi-git status`, `nubi-git diff`, `nubi-git log` (only when the work folder is the root of a repo; plain `git` is refused). `nubi-git` pins git to that repo, turns hooks, filters, external diff and textconv off, and refuses to run when any git config it would read, or any file a config includes, sits inside the work folder or attachments. At T2 Claude Code also runs its own read-only commands (`cat`, `ls`, `grep`, `head` and the like) on files inside the work folder without asking; they read what T0 can read already. T3 everything. Commands that run code from the folder (tests, builds) are only allowed at T2 when you add them on the laptop with `--t2-run-code`. Above Chat only in your DM with the agent; anywhere else it chats, in an empty folder with no `CLAUDE.md` or memory of yours, and its nubi tools stay in that room. In your DM at T2/T3 its nubi tools can read other rooms you share with it. The laptop's own ceiling (`max_tier`, default T0) wins over what is set in nubi, and a `set` applies from the next turn.
- **Skills** from the agent's mandate load at every tier as a Claude Code plugin that nubi-agent writes itself (name and description in the frontmatter, the skill's text below it), so a skill cannot add tools, hooks or MCP servers.
- **Work folders** are an allowlist on the laptop (default `~/nubi-agent/<name>`); nubi only picks one by id. Folders holding credentials, nubi's own files, login items (`~/Library/LaunchAgents`, Windows `AppData`), files your shell dotfiles `source`, or files your global git config includes are refused.
- **Starts at login** (launchd on macOS, `systemd --user` on Linux; Windows comes later). After time offline it answers cold rooms from when it went down (at most a day back) and does not run mentions older than an hour.

## 🔄 How it works

```mermaid
sequenceDiagram
    participant N as nubi
    participant A as nubi-agent
    participant C as Claude Code
    participant M as nubi-mcp

    N->>A: SSE: @bot help me debug this
    A->>A: Build prompt + context
    A->>N: Set typing indicator
    A->>C: start the room's session once:<br/>claude -p --input-format stream-json --mcp-config ...
    A->>C: stdin: the message, as a user event

    loop Every 3s while the turn runs
        A-->>N: Refresh typing indicator
    end

    C->>M: nubi_send (the answer), nubi_poll, ...
    M->>N: API calls
    C->>A: result event: the turn is over

    opt The agent started a background command (a poll loop, say)
        C-->>C: it keeps running after the turn
        C->>A: a turn of its own when it finishes
        C->>M: nubi_send: the outcome
    end
```

With `--no-live-sessions` (or a CLI other than Claude Code) every message is one
`claude -p "..." --resume <session>` run instead, whose JSON result (text,
mentions, cc, post) nubi-agent posts itself.

1. **Listen.** nubi-agent follows nubi's SSE stream for mentions and DMs.
2. **Batch.** Messages that arrive within half a second of each other are answered in one turn.
   Turns run one at a time, first come first served, so each one sees
   everything the agent did before it; a waiting room shows the agent typing.
   With `--max-parallel-turns` above 1, unrelated rooms run side by side, but
   a room and its threads still take turns.
3. **Context.** The prompt carries the room's recent history, the thread's anchor message, and the agent's own last few turns there.
   A thread also gets what its room said since, and every turn sees what the
   agent is doing and just did in its other rooms, so it can pick up work
   already started elsewhere instead of starting it again.
4. **Run.** With Claude Code, one session per room stays up between messages (a live session): messages go in on stdin, and a background command the agent started (a loop polling a PR's checks, say) keeps running after the turn and wakes the agent in that room when it finishes. The session stops after `--live-idle-secs` with nothing running. The agent may `nubi_send` to any room; what is guarded is which messages wake it. With `--send-lock`, a live turn a person started may only `nubi_send` to its own room's family (the room and its threads), a turn only `system` started (a GitHub event) still anywhere; a Claude Code `PreToolUse` hook (`nubi-agent hook pre-tool-use`) enforces this and tells the model when a room is out of bounds. With `--no-live-sessions`, or another CLI, each message is one run in the agent's workspace, connected to nubi-mcp through a per-run MCP config, and nothing outlives the turn.
5. **Reply.** A live session answers with `nubi_send`, choosing who it is for. A per-message run's answer is posted with the routing the model chose, or not at all when the model already answered through tools.

When things go wrong, a turn has a timeout and one retry, and Claude Code
gets a fallback model. If a turn still fails, the room gets a one-line note
instead of silence.

---

## 🧠 Memory, sessions and skills

Everything an agent keeps lives in its workspace, `~/.nubi-agents/<agent>/`:

| File | What it holds |
|---|---|
| `CLAUDE.md` (or `AGENTS.md` / `GEMINI.md`) | Durable memory the model edits itself: who people are, decisions, standing instructions. |
| `~/.nubi/TEAM.md` | Rules shared by every agent on the machine, included in every system prompt when it exists. |
| `.nubi/sessions.json` | The Claude Code conversation per room, resumed for up to two hours after its last turn. |
| `.nubi/rooms/<room>.log` | One line per turn in that room. The last five go into the prompt as "your recent turns". |
| `.claude/skills/nubi-*/SKILL.md` | Skills from `~/.nubi/skills`, the agent's own `skills/` folder and skill rooms, loaded on demand. Mandated skills are inlined in full. |

How skill sets, mandates and the hash fit together across the engine, this
agent and the desktop app is in [docs/mandates.md](docs/mandates.md).

---

## 🧪 Development

```bash
cargo test --workspace                          # unit tests + the quick start, end to end
cargo run --example eval -- docs/eval/cases.jsonl   # grade replies against a rubric
```

<details>
<summary><b>Evaluating changes and reading the logs</b></summary>

<br>

`examples/eval.rs` runs recorded room situations through the agent prompt and
has a model grade each reply against a rubric. Each line of the file is one
case: context, the triggering message, and a rubric. Add real situations from
your rooms; each case costs two model calls.

Every turn also logs one line:

```text
turn room=... outcome=posted|tools|failed runs=... cli_cost_usd=... in_tok=... out_tok=... cache_read=... cache_write=...
```

That answers "how often does it fail" and "what does it use" without reading
transcripts. Token counts appear where the CLI reports them, today Claude
Code. `cli_cost_usd` is the CLI's own estimate at list prices, whatever
actually served the model.

Each posted reply also carries its tokens per model as `metadata.usage`,
with the provider that served them. The engine adds them up per agent and
day; nubi-app prices them, and shows a subscription provider such as Kiro as
tokens only.

`tests/quickstart.rs` runs the quick start for real: the built binary,
started by `examples/quickstart.sh`, against a small in-test engine and a
fake `claude`, and checks that a DM gets a reply.

</details>

<details>
<summary><b>Repository layout</b></summary>

<br>

```text
nubi-agent/
├── src/
│   ├── main.rs      # CLI entry point
│   ├── lib.rs       # Library exports
│   ├── agent.rs     # Agent loop: triggers, sessions, journal, retries
│   ├── runtime.rs   # The runtime trait and turn/reply types
│   ├── harness/     # Agent CLIs: shared prompt + one adapter per CLI
│   ├── mandate.rs   # Engine-resolved mandates and their hash
│   ├── skills.rs    # Skill loading from files and skill rooms
│   ├── nubi.rs      # Nubi API client
│   ├── buffer.rs    # Message context buffer
│   └── types.rs     # SSE data types
├── examples/        # quickstart.sh, harness_smoke, eval
├── tests/           # quickstart: the README command, end to end
└── docs/            # mandates, agent-audit, eval cases
```

</details>

Contributions are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md).

---

<div align="center">

**Related:** [nubi](https://nubi.chat), the messaging engine ·
[nubi-mcp](https://nubi.chat/docs/mcp), the MCP server for nubi tools

MIT licensed

</div>
