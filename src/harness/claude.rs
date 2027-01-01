use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::{write_private, Harness, Invocation, OutputWatch, Parsed, Settings, REPLY_SCHEMA};
use crate::local::tier::Tier;
use crate::runtime::{Session, TokenUsage};

/// Tools the agent must never call: they are either host-only (the agent
/// runtime manages them) or cannot work inside a headless `-p` run.
const DISALLOWED_TOOLS: &str = "\
    SendMessage,ListAgents,Workflow,ScheduleWakeup,\
    CronCreate,CronDelete,CronList,\
    EnterWorktree,ExitWorktree,\
    ReportFindings,NotebookEdit";

/// The header naming the room a live session serves (see
/// [`Settings::mcp_room_scope`]).
pub const SCOPE_ROOM_HEADER: &str = "X-Nubi-Scope-Room";

/// The header naming the room whose message a live session serves (a
/// thread itself, not its parent). nubi-mcp reads it only to pick the team
/// a resource created without `team_id` lands in (K-TEAM §2.5); it grants
/// nothing. Sent by every live session that knows its room, scoped or not.
pub const TRIGGER_ROOM_HEADER: &str = "X-Nubi-Trigger-Room";

/// Under the state dir: the room-scoped MCP configs of live sessions.
pub const MCP_SCOPE_DIR: &str = "mcp-scope";

/// An external MCP server delivered via `NUBI_MCPX_SERVERS`.
#[derive(Debug, Clone)]
struct McpxServer {
    name: String,
    url: String,
}

/// K6 name contract: `^[a-z0-9][a-z0-9-]{1,30}$`, must not contain "nubi".
fn is_valid_mcpx_name(name: &str) -> bool {
    let len = name.len();
    if !(2..=31).contains(&len) {
        return false;
    }
    if name.contains("nubi") {
        return false;
    }
    let first = name.as_bytes()[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn parse_mcpx_servers(raw: &str, gateway_origin: &str) -> Vec<McpxServer> {
    if raw.is_empty() {
        return Vec::new();
    }
    let entries: Vec<serde_json::Value> = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[nubi-agent] NUBI_MCPX_SERVERS: invalid JSON, ignoring: {e}");
            return Vec::new();
        }
    };
    let origin = gateway_origin.trim_end_matches('/');
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for entry in entries {
        let name = match entry.get("name").and_then(|v| v.as_str()) {
            Some(n) => n.to_string(),
            None => {
                eprintln!("[nubi-agent] NUBI_MCPX_SERVERS: skipping entry without valid name");
                continue;
            }
        };
        let url = match entry.get("url").and_then(|v| v.as_str()) {
            Some(u) => u.to_string(),
            None => {
                eprintln!(
                    "[nubi-agent] NUBI_MCPX_SERVERS: skipping entry {:?} without valid url",
                    name
                );
                continue;
            }
        };
        if !is_valid_mcpx_name(&name) {
            eprintln!(
                "[nubi-agent] NUBI_MCPX_SERVERS: ignoring server with invalid name {:?}",
                name
            );
            continue;
        }
        if !seen.insert(name.clone()) {
            eprintln!(
                "[nubi-agent] NUBI_MCPX_SERVERS: ignoring duplicate {:?}",
                name
            );
            continue;
        }
        let expected = format!("{origin}/_mcpx/{name}");
        if url != expected {
            eprintln!(
                "[nubi-agent] NUBI_MCPX_SERVERS: ignoring {:?}: url does not match gateway",
                name
            );
            continue;
        }
        result.push(McpxServer { name, url });
    }
    result
}

/// Anthropic Claude Code: `claude -p`.
pub struct Claude;

impl Claude {
    fn mcp_config_path(settings: &Settings) -> PathBuf {
        settings.state_dir().join("claude-mcp.json")
    }

    /// The MCP config of one live session for `room`: the shared one plus
    /// an `X-Nubi-Trigger-Room` header naming the room and, with
    /// [`Settings::mcp_room_scope`], an `X-Nubi-Scope-Room` header naming
    /// its family (a thread's parent, so a session may post in its own
    /// threads). A path of its own per session, written when the session
    /// starts and removed when it ends (see [`Invocation::files`]), since it
    /// carries the token.
    fn session_mcp_config(settings: &Settings, room: &str) -> anyhow::Result<(PathBuf, String)> {
        let scope = crate::agent::family_of(room);
        let shared = std::fs::read_to_string(Self::mcp_config_path(settings))?;
        let mut config: serde_json::Value = serde_json::from_str(&shared)?;
        let headers = config["mcpServers"]["nubi"]["headers"]
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("no nubi MCP server in the shared config"))?;
        headers.insert(TRIGGER_ROOM_HEADER.into(), room.into());
        if settings.mcp_room_scope {
            headers.insert(SCOPE_ROOM_HEADER.into(), scope.clone().into());
        }
        let room_part = if crate::agent::is_safe_path_segment(&scope) {
            scope.clone()
        } else {
            format!("{:016x}", crate::live::prompt_key(&scope))
        };
        let name = format!("{room_part}.{}.json", uuid::Uuid::new_v4().simple());
        let path = settings.state_dir().join(MCP_SCOPE_DIR).join(name);
        Ok((path, serde_json::to_string_pretty(&config)?))
    }

    /// Flags and environment both kinds of run share.
    fn common(
        inv: &mut Invocation,
        settings: &Settings,
        system_prompt: &str,
        session: Option<&Session>,
        mcp_config: Option<PathBuf>,
    ) {
        if settings.skip_permissions {
            inv.arg("--dangerously-skip-permissions");
        }
        if let Some(ref model) = settings.model {
            inv.arg("--model").arg(model);
        }
        if let Some(ref model) = settings.fallback_model {
            inv.arg("--fallback-model").arg(model);
        }
        if let Some(ref effort) = settings.effort {
            inv.arg("--effort").arg(effort);
        }
        // Appended, not replacing: Claude Code's own prompt carries its tool
        // guidance for Bash/Edit/Read, which the agent uses as much as nubi.
        match settings
            .local_run
            .as_ref()
            .and_then(|l| l.claude.note.as_deref())
        {
            // A local agent's tier: the exact commands it may run (K-LOCALAGENT round 4 L2)
            Some(note) => inv
                .arg("--append-system-prompt")
                .arg(format!("{system_prompt}\n\n{note}")),
            None => inv.arg("--append-system-prompt").arg(system_prompt),
        };
        match session {
            Some(s) if s.resume => {
                inv.arg("--resume").arg(&s.id);
            }
            Some(s) => {
                inv.arg("--session-id").arg(&s.id);
            }
            None => {}
        }
        if settings.mcp.is_none() {
            // No nubi server configured: nothing to load or to keep out.
        } else if let Some(mcp_config) = mcp_config {
            inv.arg("--mcp-config")
                .arg(mcp_config.to_string_lossy())
                .arg("--strict-mcp-config");
            // Headless runs cannot answer a permission prompt, so without
            // this every nubi tool call is denied unless the agent also
            // runs with --skip-permissions. The `=` form keeps the
            // variadic flag from swallowing the next argument.
            let mut allowed = "mcp__nubi".to_string();
            // A live session's own config is only written when the session
            // starts: read it from the pending files, else from disk
            let pending = inv
                .files
                .iter()
                .find(|(path, _)| *path == mcp_config)
                .map(|(_, contents)| contents.clone());
            if let Some(contents) = pending.or_else(|| std::fs::read_to_string(&mcp_config).ok()) {
                if let Ok(config) = serde_json::from_str::<serde_json::Value>(&contents) {
                    if let Some(servers) = config["mcpServers"].as_object() {
                        for name in servers.keys() {
                            if name != "nubi" {
                                allowed.push(',');
                                allowed.push_str("mcp__");
                                allowed.push_str(name);
                            }
                        }
                    }
                }
            }
            // A local agent's tier adds its own (T1 Edit/Write, T2 Bash
            // patterns), merged into the one flag rather than replacing it.
            if let Some(ref local) = settings.local_run {
                for a in &local.claude.allowed {
                    allowed.push(',');
                    allowed.push_str(a);
                }
            }
            inv.arg(format!("--allowedTools={allowed}"));
        } else {
            // No nubi tools at all, and none from a settings file either.
            inv.arg("--strict-mcp-config");
        }
        let mut disallowed = DISALLOWED_TOOLS.to_string();
        if let Some(ref local) = settings.local_run {
            // T1/T2 also keep git's own files out of reach (K-LOCALAGENT M2)
            for d in &local.claude.disallowed {
                disallowed.push(',');
                disallowed.push_str(d);
            }
        }
        inv.arg(format!("--disallowedTools={disallowed}"));
        if let Some(ref local) = settings.local_run {
            // The tier (K-LOCALAGENT): --restricted, --tools, dontAsk
            inv.args.extend(local.claude.args.iter().cloned());
            for (k, v) in &local.claude.env {
                inv.env(k, v);
            }
            for dir in &local.add_dirs {
                inv.arg(format!("--add-dir={}", dir.to_string_lossy()));
            }
            if let Some(ref plugin) = local.plugin_dir {
                inv.arg("--plugin-dir").arg(plugin.to_string_lossy());
            }
        }
        if let Some(pct) = settings.compact_at_pct {
            // Claude Code's own auto-compaction, as a share of the context
            // window; the default waits until the window is nearly full.
            inv.env("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", pct.to_string());
        }
        if let Some(tokens) = settings.compact_window {
            // Without an explicit window, Claude Code (2.1.3xx, outside its
            // remote mode) skips threshold compaction, the percentage above
            // included, and compacts only when the API answers "prompt is
            // too long". A gateway like Kiro answers a full context with its
            // own 400 instead, which Claude Code retries until the turn
            // fails. Naming the window makes the threshold count again.
            inv.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", tokens.to_string());
        }
        if let Some(ref url) = settings.llm_base_url {
            inv.env("ANTHROPIC_BASE_URL", url);
            // Behind a custom base URL, Claude Code (2.1.247+) defers MCP tools
            // behind ToolSearch and `tool_reference` blocks. Through a Kiro
            // gateway the model then calls tools by mangled names (XML in the
            // name), the upstream refuses every later request carrying that
            // call, and the session is stuck. Load the tools up front instead,
            // unless the operator says this gateway handles the search: up
            // front, every tool definition is paid for on every model call.
            if !settings.tool_search {
                inv.env("ENABLE_TOOL_SEARCH", "false");
            }
        }
        if let Some(ref key) = settings.llm_api_key {
            inv.env("ANTHROPIC_API_KEY", key);
        }
    }
}

impl Harness for Claude {
    fn local_base_mcp_config(&self, settings: &Settings) -> Option<PathBuf> {
        Some(Self::mcp_config_path(settings))
    }

    fn binary(&self) -> &'static str {
        "claude"
    }

    /// K-MULTIHARNESS WS-1: the version gate `detect` always had
    /// ([`crate::local::detect::claude_tiers`]), unchanged.
    fn local_tiers(&self, probe: &crate::local::tier::LocalProbe) -> Option<Vec<Tier>> {
        Some(crate::local::detect::claude_tiers(probe.version.as_deref()))
    }

    /// Exactly [`crate::local::tier::claude_args`] (golden test
    /// `local::golden`).
    fn tier_args(
        &self,
        tier: Tier,
        ctx: &crate::local::tier::TierCtx,
    ) -> Option<crate::local::tier::TierArgs> {
        Some(crate::local::tier::TierArgs::Claude(
            crate::local::tier::claude_args(
                tier,
                &ctx.t2_allow,
                &ctx.t2_run_code,
                ctx.repo.as_deref(),
            ),
        ))
    }

    fn login_probe(&self) -> Option<&'static [&'static str]> {
        Some(&["auth", "status"])
    }

    /// The version gate (WS-1 keeps Claude's behaviour; WS-1b adds more).
    fn self_test(&self, bin: &Path, _ctx: &crate::local::tier::TierCtx) -> Result<(), String> {
        let out = crate::local::proc::output_timeout(
            std::process::Command::new(bin)
                .arg("--version")
                .stdin(std::process::Stdio::null()),
            None,
            std::time::Duration::from_secs(5),
        )
        .map_err(|e| format!("claude --version: {e}"))?;
        let version = crate::local::detect::version_of(&String::from_utf8_lossy(&out.stdout));
        if crate::local::detect::claude_tiers(version.as_deref()).is_empty() {
            return Err(format!(
                "Claude Code {} is older than the tested 2.1.322",
                version.as_deref().unwrap_or("(unknown version)")
            ));
        }
        Ok(())
    }

    /// The realpath of `claude` (a native install's symlink into
    /// `~/.local/share/claude/versions/<v>` followed). For an npm install
    /// that is only the package's `cli.js` entry: no native list is given,
    /// so the rest of the package and the shim's `node` are not pinned
    /// (WS-1b pins the package folder; durian rv-ws1 L6d).
    fn executed_binaries(&self, resolved: &Path) -> Result<Vec<PathBuf>, String> {
        crate::local::pin::executed_binaries(resolved, &[])
    }

    /// `mcp.json` in Claude Code's format: the proxy URL and the nonce,
    /// nothing from any other file (durian M3).
    fn local_mcp(&self, mcp: &super::LocalMcp<'_>, run_dir: &Path) -> anyhow::Result<PathBuf> {
        let mut headers = serde_json::json!({
            "Authorization": format!("Bearer {}", mcp.nonce),
        });
        headers[super::MCP_TYPING_HEADER.0] = super::MCP_TYPING_HEADER.1.into();
        if let Some(h) = mcp.mandate_hash {
            headers["X-Nubi-Mandate-Hash"] = h.into();
        }
        let config = serde_json::json!({
            "mcpServers": {
                "nubi": { "type": "http", "url": mcp.url, "headers": headers }
            }
        });
        let path = run_dir.join("mcp.json");
        write_private(&path, &serde_json::to_string_pretty(&config)?)?;
        Ok(path)
    }

    /// G1: [`crate::local::auth::claude_auth_mode`].
    fn auth_mode(&self, env: &dyn Fn(&str) -> Option<String>) -> crate::local::auth::AuthMode {
        crate::local::auth::claude_auth_mode(env)
    }

    fn env_prefixes(&self) -> Vec<&'static str> {
        // Bedrock and Vertex need the cloud's own credentials, but only when
        // Claude Code is told to use them.
        let mut p = vec!["ANTHROPIC_", "CLAUDE_"];
        if std::env::var_os("CLAUDE_CODE_USE_BEDROCK").is_some() {
            p.push("AWS_");
        }
        if std::env::var_os("CLAUDE_CODE_USE_VERTEX").is_some() {
            p.extend(["GOOGLE_", "CLOUD_ML_", "VERTEX_"]);
        }
        p
    }

    fn install_hint(&self) -> &'static str {
        "npm install -g @anthropic-ai/claude-code"
    }

    fn memory_file(&self) -> &'static str {
        "CLAUDE.md"
    }

    fn supports_sessions(&self) -> bool {
        true
    }

    fn structured_replies(&self) -> bool {
        true
    }

    /// Claude Code loads project skills from `.claude/skills/` in its cwd.
    fn skills_dir(&self, workspace: &Path) -> Option<PathBuf> {
        Some(workspace.join(".claude").join("skills"))
    }

    fn prepare(
        &self,
        settings: &Settings,
        _system_prompt: &str,
        mandate_hash: Option<&str>,
    ) -> anyhow::Result<()> {
        if let Some(ref mcp) = settings.mcp {
            let mut headers =
                serde_json::json!({ "Authorization": format!("Bearer {}", mcp.token) });
            headers[super::MCP_TYPING_HEADER.0] = super::MCP_TYPING_HEADER.1.into();
            if let Some(hash) = mandate_hash {
                headers["X-Nubi-Mandate-Hash"] = serde_json::Value::String(hash.to_string());
            }
            let mut servers = serde_json::json!({
                "nubi": {
                    "type": "http",
                    "url": mcp.url,
                    "headers": headers
                }
            });
            if let Ok(gateway) = std::env::var("NUBI_GATEWAY_URL") {
                if !gateway.is_empty() {
                    if let Ok(raw) = std::env::var("NUBI_MCPX_SERVERS") {
                        let mcpx = parse_mcpx_servers(&raw, &gateway);
                        if !mcpx.is_empty() {
                            match std::env::var("NUBI_PROXY_TOKEN") {
                                Ok(proxy_token) => {
                                    for s in &mcpx {
                                        servers[&s.name] = serde_json::json!({
                                            "type": "http",
                                            "url": s.url,
                                            "headers": {
                                                "Authorization": format!("Bearer {proxy_token}")
                                            }
                                        });
                                    }
                                }
                                Err(_) => {
                                    eprintln!(
                                        "[nubi-agent] NUBI_PROXY_TOKEN not set, skipping {} mcpx server(s)",
                                        mcpx.len()
                                    );
                                }
                            }
                        }
                    }
                }
            }
            let config = serde_json::json!({ "mcpServers": servers });
            write_private(
                &Self::mcp_config_path(settings),
                &serde_json::to_string_pretty(&config)?,
            )?;
        }
        Ok(())
    }

    fn invocation(
        &self,
        settings: &Settings,
        system_prompt: &str,
        prompt: &str,
        session: Option<&Session>,
    ) -> Invocation {
        let mut inv = Invocation::default();
        inv.arg("-p").arg(prompt);
        // JSON carries is_error, num_turns, session_id, cost and the
        // structured reply; plain text carries none of them. Streamed, so
        // [`ReplyWatch`] can stop the run once it has its reply; the last
        // event is the same result object `json` prints.
        inv.arg("--output-format").arg("stream-json");
        inv.arg("--verbose");
        inv.arg("--json-schema").arg(REPLY_SCHEMA.to_string());
        // Room-scoped, a one-shot run gets no nubi tools: it does not know
        // its room, and the shared config would reach every room. Its reply
        // still goes to the room through the runtime.
        let mcp_config = match settings.local_run {
            // A local agent's run: its own config, the nonce only
            Some(ref local) => Some(local.mcp_config.clone()),
            None => (!settings.mcp_room_scope).then(|| Self::mcp_config_path(settings)),
        };
        Self::common(&mut inv, settings, system_prompt, session, mcp_config);
        inv
    }

    /// A session that stays up: messages arrive on stdin as stream-json, one
    /// `result` event ends each turn, and a background command finishing
    /// starts a turn of its own. No reply schema (Claude Code holds it to the
    /// first turn only); the agent answers with nubi_send instead.
    fn live_invocation(
        &self,
        settings: &Settings,
        system_prompt: &str,
        session: Option<&Session>,
        send_scope: Option<&Path>,
        room: Option<&str>,
    ) -> Option<Invocation> {
        // A local agent never runs live (its service sets live_sessions
        // off): a live session's own `--settings` (the send guard's hooks)
        // would meet the tier's `disableAllHooks` (K-LOCALAGENT round 4 L10).
        if settings.local_run.is_some() {
            return None;
        }
        let mut inv = Invocation::default();
        let mcp_config = match room {
            Some(room) if settings.mcp.is_some() => {
                match Self::session_mcp_config(settings, room) {
                    Ok((path, contents)) => {
                        inv.files.push((path.clone(), contents));
                        path
                    }
                    Err(e) if settings.mcp_room_scope => {
                        // Not live, then: the one-shot run gets no nubi
                        // tools (see `invocation`).
                        eprintln!("[nubi-agent] No room-scoped MCP config for {room}: {e}");
                        return None;
                    }
                    Err(e) => {
                        // Unscoped, the shared config still works; only the
                        // trigger room (a default team for creates) is lost.
                        eprintln!("[nubi-agent] No session MCP config for {room}: {e}");
                        Self::mcp_config_path(settings)
                    }
                }
            }
            _ => Self::mcp_config_path(settings),
        };
        inv.arg("-p");
        inv.arg("--input-format").arg("stream-json");
        inv.arg("--output-format").arg("stream-json");
        inv.arg("--verbose");
        // Each message of ours is echoed when the session takes it up, which
        // is how a turn we started is told from one it started itself.
        inv.arg("--replay-user-messages");
        Self::common(&mut inv, settings, system_prompt, session, Some(mcp_config));
        // The send guard: a PreToolUse hook (this binary) checks every
        // nubi_send against the scope file (family lock) and the shared dedup
        // file (cross-turn destination dedup).
        if let Some(scope) = send_scope {
            match std::env::current_exe() {
                Ok(exe) => {
                    let dedup = settings.state_dir().join("send-dedup.json");
                    inv.arg("--settings").arg(crate::send_guard::hook_settings(
                        &exe,
                        scope,
                        Some(&dedup),
                    ));
                }
                Err(e) => eprintln!("[nubi-agent] No send guard: cannot locate nubi-agent ({e})"),
            }
        }
        Some(inv)
    }

    fn send_guard(&self) -> bool {
        true
    }

    fn watch(&self) -> Option<Box<dyn OutputWatch>> {
        Some(Box::new(ReplyWatch::default()))
    }

    /// stream-json's `system`/`init` event names where the key came from;
    /// 2.1.322 says `"ANTHROPIC_API_KEY"` with the env key and `"none"`
    /// on a subscription login.
    fn api_key_tripwire(&self) -> Option<Box<dyn super::ApiKeyTripwire>> {
        Some(Box::new(ApiKeySourceTripwire::default()))
    }

    /// One `result` object. Claude prints it even when it failed, with
    /// `is_error` set and the reason in `result`.
    fn parse_output(&self, stdout: &str) -> anyhow::Result<Parsed> {
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(Parsed::default());
        }
        // The result event is last in a stream; tolerate a stray line around
        // the JSON (a warning, say) by falling back to the last object.
        let objects: Vec<serde_json::Value> = trimmed
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
            .filter(|v| v.is_object())
            .collect();
        let value = objects
            .iter()
            .find(|v| v["type"] == "result")
            .or_else(|| objects.first())
            .cloned()
            .or_else(|| serde_json::from_str(trimmed).ok())
            .ok_or_else(|| {
                anyhow::anyhow!("claude printed something other than JSON: {}", trimmed)
            })?;

        let is_error = value["is_error"].as_bool().unwrap_or(false);
        let result = value["result"].as_str().unwrap_or_default().to_string();
        Ok(Parsed {
            text: if is_error {
                String::new()
            } else {
                result.clone()
            },
            structured: value
                .get("structured_output")
                .cloned()
                .filter(|v| !v.is_null()),
            is_error,
            error: is_error.then(|| {
                let subtype = value["subtype"].as_str().unwrap_or("error");
                match value["api_error_status"].as_u64() {
                    Some(code) => format!("{subtype} (HTTP {code}): {result}"),
                    None => format!("{subtype}: {result}"),
                }
            }),
            num_turns: value["num_turns"].as_u64(),
            session_id: value["session_id"].as_str().map(String::from),
            cost_usd: value["total_cost_usd"].as_f64(),
            duration_ms: value["duration_ms"].as_u64(),
            usage: usage(&value["usage"]),
            model_usage: value["modelUsage"]
                .as_object()
                .map(|models| {
                    models
                        .iter()
                        .map(|(model, u)| {
                            let usage = TokenUsage {
                                input: u["inputTokens"].as_u64(),
                                output: u["outputTokens"].as_u64(),
                                cache_read: u["cacheReadInputTokens"].as_u64(),
                                cache_write: u["cacheCreationInputTokens"].as_u64(),
                            };
                            (model.clone(), usage)
                        })
                        .collect()
                })
                .unwrap_or_default(),
            denied: denials(&value),
        })
    }
}

/// The tools Claude Code refused for want of permission (`dontAsk` +
/// `--permission-prompts none`). The full calls go to the local log only;
/// the room hears categories (K-LOCALAGENT v5 low (c)).
fn denials(result: &serde_json::Value) -> Vec<String> {
    let Some(list) = result["permission_denials"].as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|d| {
            let tool = d["tool_name"].as_str()?;
            eprintln!(
                "[nubi-agent] permission denied: {tool} {}",
                short_input(&d["tool_input"])
            );
            Some(tool.to_string())
        })
        .collect()
}

fn short_input(v: &serde_json::Value) -> String {
    let s = v.to_string();
    match s.char_indices().nth(300) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s,
    }
}

/// Stops a Claude run as soon as its structured reply is accepted. Claude
/// Code ends a run only when the model answers without a tool call, so after
/// the reply it calls the model once more, with the whole conversation as
/// input, for a closing line nobody reads. On a short turn that call is half
/// the tokens. It can also loop there: a model that reads the tool result of
/// its own StructuredOutput as a new, empty message (a gateway that turns a
/// tool-result-only turn into "(empty placeholder)" does that) replies again
/// and again until the turn timeout.
#[derive(Default)]
struct ReplyWatch {
    session_id: Option<String>,
    /// Ids of every StructuredOutput call seen.
    calls: HashSet<String>,
    /// StructuredOutput calls whose result has not come back yet, by id.
    pending: HashMap<String, serde_json::Value>,
    /// The last reply Claude accepted. Claude Code's `structured_output` is
    /// the input of the call it accepted, so this is the same object the
    /// result event would carry.
    reply: Option<serde_json::Value>,
    /// Usage per assistant message: the stream repeats a message once per
    /// content block, with the same id and usage each time.
    messages: HashMap<String, (String, TokenUsage)>,
    /// Events that came without an id, each counted as its own.
    unnamed: u64,
    /// Why the run failed, when the watch stopped it for a failure rather
    /// than after a reply.
    failure: Option<String>,
}

/// G1/A3 on the real run: a member's Work turn goes on only once Claude
/// Code's init event says it uses `ANTHROPIC_API_KEY`. Anything else (a
/// subscription login, `apiKeyHelper`, a missing field, an assistant or
/// tool event before init) stops it, before any tool has run.
#[derive(Default)]
pub(crate) struct ApiKeySourceTripwire {
    proven: bool,
}

impl super::ApiKeyTripwire for ApiKeySourceTripwire {
    fn line(&mut self, line: &str) -> Option<String> {
        if self.proven {
            return None;
        }
        let event = serde_json::from_str::<serde_json::Value>(line.trim()).ok()?;
        if event["type"] != "system" {
            return Some(format!(
                "Claude Code sent {} before its init event: its key source is unproven",
                event["type"].as_str().unwrap_or("an event")
            ));
        }
        // Other system events (hooks, retries) may come first.
        if event["subtype"] != "init" {
            return None;
        }
        match event["apiKeySource"].as_str() {
            Some("ANTHROPIC_API_KEY") => {
                self.proven = true;
                None
            }
            Some(other) => Some(format!(
                "Claude Code started with key source {other:?}, not ANTHROPIC_API_KEY"
            )),
            None => Some("Claude Code's init event names no key source".into()),
        }
    }

    fn proven(&self) -> bool {
        self.proven
    }
}

/// Why [`ReplyWatch`] stops a run that went well.
const REPLY_ACCEPTED: &str = "its reply was accepted";

impl ReplyWatch {
    /// An event's id, or a fresh one when it has none, so events without
    /// an id are never merged into one.
    fn id_or_fresh(&mut self, id: &serde_json::Value) -> String {
        match id.as_str() {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => {
                self.unnamed += 1;
                format!("unnamed-{}", self.unnamed)
            }
        }
    }
}

impl OutputWatch for ReplyWatch {
    fn line(&mut self, line: &str) -> Option<String> {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            return None;
        };
        // Subagents stream their own messages; only the main loop answers.
        if !event["parent_tool_use_id"].is_null() {
            return None;
        }
        match event["type"].as_str() {
            Some("system") => {
                if let Some(id) = event["session_id"].as_str() {
                    self.session_id = Some(id.to_string());
                }
                // Claude Code retries every API error up to ten times with
                // backoff, minutes in all. A rejected key will not get better.
                let status = event["error_status"].as_u64();
                if event["subtype"] == "api_retry" && matches!(status, Some(401 | 403)) {
                    let reason = format!(
                        "the LLM API rejected the key (HTTP {}). Check --llm-key / \
                         NUBI_LLM_KEY and --llm-base-url, or the CLI's own login",
                        status.unwrap_or_default()
                    );
                    self.failure = Some(reason.clone());
                    return Some(reason);
                }
            }
            Some("assistant") => {
                let message = &event["message"];
                let id = self.id_or_fresh(&message["id"]);
                if let std::collections::hash_map::Entry::Vacant(e) = self.messages.entry(id) {
                    let model = message["model"].as_str().unwrap_or_default().to_string();
                    e.insert((model, usage(&message["usage"])));
                }
                for block in message["content"].as_array().into_iter().flatten() {
                    if block["type"] != "tool_use" || block["name"] != "StructuredOutput" {
                        continue;
                    }
                    let call = self.id_or_fresh(&block["id"]);
                    // The same call streamed again is not a new call.
                    if !self.calls.insert(call.clone()) {
                        continue;
                    }
                    self.pending.insert(call, block["input"].clone());
                }
            }
            Some("user") => {
                for block in event["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] != "tool_result" {
                        continue;
                    }
                    let Some(input) = block["tool_use_id"]
                        .as_str()
                        .and_then(|id| self.pending.remove(id))
                    else {
                        continue;
                    };
                    // A reply that failed the schema is asked for again.
                    if block["is_error"] != true {
                        self.reply = Some(input);
                        return Some(REPLY_ACCEPTED.into());
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn parsed(&self) -> Parsed {
        let mut total = TokenUsage::default();
        let mut model_usage: BTreeMap<String, TokenUsage> = BTreeMap::new();
        for (model, u) in self.messages.values() {
            add_usage(&mut total, u);
            if !model.is_empty() {
                add_usage(model_usage.entry(model.clone()).or_default(), u);
            }
        }
        Parsed {
            is_error: self.failure.is_some(),
            error: self.failure.clone(),
            structured: self.reply.clone(),
            num_turns: Some(self.messages.len() as u64),
            session_id: self.session_id.clone(),
            usage: total,
            model_usage,
            ..Default::default()
        }
    }
}

/// Tokens in one API message's `usage`.
fn usage(u: &serde_json::Value) -> TokenUsage {
    TokenUsage {
        input: u["input_tokens"].as_u64(),
        output: u["output_tokens"].as_u64(),
        cache_read: u["cache_read_input_tokens"].as_u64(),
        cache_write: u["cache_creation_input_tokens"].as_u64(),
    }
}

pub(super) fn add_usage(total: &mut TokenUsage, u: &TokenUsage) {
    let add = |a: &mut Option<u64>, b: Option<u64>| {
        if let Some(b) = b {
            *a = Some(a.unwrap_or(0) + b);
        }
    };
    add(&mut total.input, u.input);
    add(&mut total.output, u.output);
    add(&mut total.cache_read, u.cache_read);
    add(&mut total.cache_write, u.cache_write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::McpServer;
    use std::path::PathBuf;

    fn test_settings(workspace: PathBuf) -> Settings {
        Settings {
            agent_id: "test-agent".to_string(),
            mcp: Some(McpServer {
                url: "http://localhost:8089/mcp".to_string(),
                token: "nubi_test_token".to_string(),
            }),
            workspace: Some(workspace),
            ..Default::default()
        }
    }

    #[test]
    fn prepare_writes_mandate_hash_header_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();

        Claude
            .prepare(&settings, "SYS", Some("sha256:abc"))
            .unwrap();

        let path = Claude::mcp_config_path(&settings);
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let headers = &config["mcpServers"]["nubi"]["headers"];
        assert_eq!(headers["X-Nubi-Mandate-Hash"].as_str(), Some("sha256:abc"),);
        assert_eq!(headers["X-Nubi-Typing"], "off", "the run owns typing");
        assert!(headers["Authorization"]
            .as_str()
            .unwrap()
            .starts_with("Bearer "),);
    }

    #[test]
    fn prepare_omits_mandate_hash_header_when_none() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();

        Claude.prepare(&settings, "SYS", None).unwrap();

        let path = Claude::mcp_config_path(&settings);
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let headers = &config["mcpServers"]["nubi"]["headers"];
        assert!(headers["X-Nubi-Mandate-Hash"].is_null());
        assert!(headers["Authorization"]
            .as_str()
            .unwrap()
            .starts_with("Bearer "),);
    }

    fn mcp_config_arg(inv: &Invocation) -> String {
        let i = inv.args.iter().position(|a| a == "--mcp-config").unwrap();
        inv.args[i + 1].clone()
    }

    #[test]
    fn a_scoped_live_session_names_its_room_to_the_mcp_server() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            mcp_room_scope: true,
            agent_id: format!("scope-{}", uuid::Uuid::new_v4()),
            ..test_settings(dir.path().to_path_buf())
        };
        Claude
            .prepare(&settings, "SYS", Some("sha256:abc"))
            .unwrap();

        let room = Claude
            .live_invocation(&settings, "SYS", None, None, Some("wa1"))
            .unwrap();
        let thread = Claude
            .live_invocation(&settings, "SYS", None, None, Some("thread.wa1.7"))
            .unwrap();
        let other = Claude
            .live_invocation(&settings, "SYS", None, None, Some("wa2"))
            .unwrap();

        // Nothing is written until the session starts: the config is one of
        // its own files, at the path --mcp-config names.
        let scoped = |inv: &Invocation| -> serde_json::Value {
            assert_eq!(inv.files.len(), 1);
            let (path, contents) = &inv.files[0];
            assert_eq!(path.to_string_lossy(), mcp_config_arg(inv));
            assert!(path.starts_with(settings.state_dir().join(MCP_SCOPE_DIR)));
            assert!(!path.exists());
            serde_json::from_str(contents).unwrap()
        };
        let read = |p: String| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        };
        let config = scoped(&room);
        let headers = &config["mcpServers"]["nubi"]["headers"];
        assert_eq!(headers[SCOPE_ROOM_HEADER], "wa1");
        assert_eq!(headers[TRIGGER_ROOM_HEADER], "wa1");
        // The rest of the shared config stays.
        assert_eq!(headers["X-Nubi-Mandate-Hash"], "sha256:abc");
        assert!(headers["Authorization"]
            .as_str()
            .unwrap()
            .starts_with("Bearer "));
        assert_eq!(
            config["mcpServers"]["nubi"]["url"],
            "http://localhost:8089/mcp"
        );
        // A thread's session is scoped to its parent room, so it may post
        // there; each session still has a file of its own to remove.
        assert_eq!(
            scoped(&thread)["mcpServers"]["nubi"]["headers"][SCOPE_ROOM_HEADER],
            "wa1"
        );
        assert_eq!(
            scoped(&thread)["mcpServers"]["nubi"]["headers"][TRIGGER_ROOM_HEADER],
            "thread.wa1.7"
        );
        assert_ne!(mcp_config_arg(&thread), mcp_config_arg(&room));
        let other = scoped(&other);
        assert_eq!(
            other["mcpServers"]["nubi"]["headers"][SCOPE_ROOM_HEADER],
            "wa2"
        );
        // The shared config never names a room.
        let shared = read(Claude::mcp_config_path(&settings).to_string_lossy().into());
        assert!(shared["mcpServers"]["nubi"]["headers"][SCOPE_ROOM_HEADER].is_null());
    }

    #[test]
    fn without_room_scope_live_sessions_name_their_trigger_room_only() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            agent_id: format!("scope-{}", uuid::Uuid::new_v4()),
            ..test_settings(dir.path().to_path_buf())
        };
        Claude
            .prepare(&settings, "SYS", Some("sha256:abc"))
            .unwrap();
        let config_of = |room: &str| -> (Invocation, serde_json::Value) {
            let inv = Claude
                .live_invocation(&settings, "SYS", None, None, Some(room))
                .unwrap();
            assert_eq!(inv.files.len(), 1);
            let (path, contents) = &inv.files[0];
            assert_eq!(path.to_string_lossy(), mcp_config_arg(&inv));
            assert!(!path.exists(), "written only when the session starts");
            let config = serde_json::from_str(contents).unwrap();
            (inv, config)
        };
        let (room_inv, room) = config_of("g1");
        let headers = &room["mcpServers"]["nubi"]["headers"];
        assert_eq!(headers[TRIGGER_ROOM_HEADER], "g1");
        // Unscoped: no room limit, the rest of the shared config stays.
        assert!(headers[SCOPE_ROOM_HEADER].is_null());
        assert_eq!(headers["X-Nubi-Mandate-Hash"], "sha256:abc");
        assert_eq!(headers["X-Nubi-Typing"], "off");
        // A thread names itself, not its parent: the team follows from it.
        let (thread_inv, thread) = config_of("thread.g1.7");
        assert_eq!(
            thread["mcpServers"]["nubi"]["headers"][TRIGGER_ROOM_HEADER],
            "thread.g1.7"
        );
        assert_ne!(mcp_config_arg(&thread_inv), mcp_config_arg(&room_inv));
        // The shared config never names a room.
        let shared: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(Claude::mcp_config_path(&settings)).unwrap(),
        )
        .unwrap();
        assert!(shared["mcpServers"]["nubi"]["headers"][TRIGGER_ROOM_HEADER].is_null());
    }

    #[test]
    fn without_room_scope_or_a_room_live_sessions_share_one_mcp_config() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            agent_id: format!("scope-{}", uuid::Uuid::new_v4()),
            ..test_settings(dir.path().to_path_buf())
        };
        Claude.prepare(&settings, "SYS", None).unwrap();
        let inv = Claude
            .live_invocation(&settings, "SYS", None, None, None)
            .unwrap();
        assert_eq!(
            mcp_config_arg(&inv),
            Claude::mcp_config_path(&settings).to_string_lossy()
        );
        assert!(inv.files.is_empty());
    }

    #[test]
    fn a_scoped_session_without_its_config_does_not_go_live() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            mcp_room_scope: true,
            agent_id: format!("scope-{}", uuid::Uuid::new_v4()),
            ..test_settings(dir.path().to_path_buf())
        };
        // prepare() never ran: no shared config to scope.
        assert!(Claude
            .live_invocation(&settings, "SYS", None, None, Some("wa1"))
            .is_none());
        // Asked without a room (is live on at all?), it still answers.
        assert!(Claude
            .live_invocation(&settings, "SYS", None, None, None)
            .is_some());
        // The one-shot run the turn falls back to gets no nubi tools, not
        // the shared config that reaches every room.
        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        assert!(!inv.args.iter().any(|a| a == "--mcp-config"));
        assert!(!inv.args.iter().any(|a| a.starts_with("--allowedTools")));
        assert!(inv.args.iter().any(|a| a == "--strict-mcp-config"));
    }

    #[test]
    fn a_scoped_one_shot_run_gets_no_nubi_tools() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            mcp_room_scope: true,
            agent_id: format!("scope-{}", uuid::Uuid::new_v4()),
            ..test_settings(dir.path().to_path_buf())
        };
        Claude.prepare(&settings, "SYS", None).unwrap();
        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        assert!(!inv.args.iter().any(|a| a == "--mcp-config"));
        assert!(inv.args.iter().any(|a| a == "--strict-mcp-config"));
        // Unscoped, it keeps the shared config.
        let unscoped = Settings {
            mcp_room_scope: false,
            ..settings
        };
        let inv = Claude.invocation(&unscoped, "SYS", "hi", None);
        assert_eq!(
            mcp_config_arg(&inv),
            Claude::mcp_config_path(&unscoped).to_string_lossy()
        );
        assert!(inv.args.iter().any(|a| a == "--strict-mcp-config"));
    }

    #[test]
    fn strict_mcp_config_present_when_mcp_config_set() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();
        Claude.prepare(&settings, "SYS", None).unwrap();

        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        assert!(inv.args.iter().any(|a| a == "--mcp-config"));
        assert!(inv.args.iter().any(|a| a == "--strict-mcp-config"));
    }

    #[test]
    fn strict_mcp_config_absent_without_mcp_server() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            mcp: None,
            ..test_settings(dir.path().to_path_buf())
        };
        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        assert!(!inv.args.iter().any(|a| a == "--mcp-config"));
        assert!(!inv.args.iter().any(|a| a == "--strict-mcp-config"));
    }

    const GW: &str = "https://gw";

    #[test]
    fn parse_mcpx_servers_with_valid_json() {
        let servers = parse_mcpx_servers(
            r#"[{"name":"firecrawl","url":"https://gw/_mcpx/firecrawl"}]"#,
            GW,
        );
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "firecrawl");
        assert_eq!(servers[0].url, "https://gw/_mcpx/firecrawl");
    }

    #[test]
    fn parse_mcpx_servers_with_two_servers() {
        let servers = parse_mcpx_servers(
            r#"[{"name":"firecrawl","url":"https://gw/_mcpx/firecrawl"},{"name":"search","url":"https://gw/_mcpx/search"}]"#,
            GW,
        );
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name, "firecrawl");
        assert_eq!(servers[1].name, "search");
    }

    #[test]
    fn parse_mcpx_servers_rejects_names_containing_nubi() {
        for bad in ["nubi-x", "my-nubi", "x-nubi-y"] {
            let raw = format!(r#"[{{"name":"{bad}","url":"https://gw/_mcpx/{bad}"}}]"#);
            assert!(
                parse_mcpx_servers(&raw, GW).is_empty(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn parse_mcpx_servers_rejects_names_outside_contract() {
        for bad in ["A", "a", "-ab", "x__y", "X-upper", &"a".repeat(32)] {
            let raw = format!(r#"[{{"name":"{bad}","url":"https://gw/_mcpx/{bad}"}}]"#);
            assert!(
                parse_mcpx_servers(&raw, GW).is_empty(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn parse_mcpx_servers_ignores_duplicates() {
        let servers = parse_mcpx_servers(
            r#"[{"name":"ab","url":"https://gw/_mcpx/ab"},{"name":"ab","url":"https://gw/_mcpx/ab"}]"#,
            GW,
        );
        assert_eq!(servers.len(), 1);
    }

    #[test]
    fn parse_mcpx_servers_invalid_json_returns_empty() {
        assert!(parse_mcpx_servers("not json", GW).is_empty());
    }

    #[test]
    fn parse_mcpx_servers_empty_string_returns_empty() {
        assert!(parse_mcpx_servers("", GW).is_empty());
    }

    #[test]
    fn parse_mcpx_servers_skips_malformed_entries() {
        let servers = parse_mcpx_servers(
            r#"[{"name":"ab","url":"https://gw/_mcpx/ab"},{"name":null},{"url":"https://gw/_mcpx/cd"}]"#,
            GW,
        );
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "ab");
    }

    #[test]
    fn parse_mcpx_servers_rejects_url_outside_gateway() {
        let servers = parse_mcpx_servers(
            r#"[{"name":"ab","url":"https://evil.example/_mcpx/ab"}]"#,
            GW,
        );
        assert!(servers.is_empty());
    }

    #[test]
    fn parse_mcpx_servers_rejects_url_with_extra_path() {
        let servers =
            parse_mcpx_servers(r#"[{"name":"ab","url":"https://gw/_mcpx/ab/extra"}]"#, GW);
        assert!(servers.is_empty());
    }

    const TEST_GATEWAY: &str = "http://localhost:8089";
    const TEST_MCPX_URL: &str = "http://localhost:8089/_mcpx/firecrawl";
    const TEST_MCPX_SEARCH_URL: &str = "http://localhost:8089/_mcpx/search";

    static MCPX_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const TEST_PROXY_TOKEN: &str = "proxy-tok-test-1234";

    fn set_mcpx_env(servers_json: &str) {
        std::env::set_var("NUBI_GATEWAY_URL", TEST_GATEWAY);
        std::env::set_var("NUBI_MCPX_SERVERS", servers_json);
        std::env::set_var("NUBI_PROXY_TOKEN", TEST_PROXY_TOKEN);
    }

    fn clear_mcpx_env() {
        std::env::remove_var("NUBI_GATEWAY_URL");
        std::env::remove_var("NUBI_MCPX_SERVERS");
        std::env::remove_var("NUBI_PROXY_TOKEN");
    }

    #[test]
    fn mcpx_servers_in_config_and_allowed_tools() {
        let _lock = MCPX_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();

        set_mcpx_env(&format!(
            r#"[{{"name":"firecrawl","url":"{TEST_MCPX_URL}"}}]"#
        ));

        Claude.prepare(&settings, "SYS", None).unwrap();

        let path = Claude::mcp_config_path(&settings);
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(config["mcpServers"]["firecrawl"]["url"], TEST_MCPX_URL);
        assert_eq!(
            config["mcpServers"]["firecrawl"]["headers"]["Authorization"],
            format!("Bearer {TEST_PROXY_TOKEN}"),
        );
        assert_eq!(config["mcpServers"]["firecrawl"]["type"], "http");
        // engine token must NOT appear in mcpx entries
        assert_ne!(
            config["mcpServers"]["firecrawl"]["headers"]["Authorization"],
            config["mcpServers"]["nubi"]["headers"]["Authorization"],
        );

        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        let allowed = inv
            .args
            .iter()
            .find(|a| a.starts_with("--allowedTools="))
            .unwrap();
        assert!(allowed.contains("mcp__nubi"));
        assert!(allowed.contains("mcp__firecrawl"));

        clear_mcpx_env();
    }

    #[test]
    fn a_live_sessions_own_config_keeps_mcpx_in_allowed_tools() {
        let _lock = MCPX_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();
        set_mcpx_env(&format!(
            r#"[{{"name":"firecrawl","url":"{TEST_MCPX_URL}"}}]"#
        ));
        Claude.prepare(&settings, "SYS", None).unwrap();

        // The session config is still pending (written when it starts)
        let inv = Claude
            .live_invocation(&settings, "SYS", None, None, Some("g1"))
            .unwrap();
        assert!(!inv.files[0].0.exists());
        let allowed = inv
            .args
            .iter()
            .find(|a| a.starts_with("--allowedTools="))
            .unwrap();
        assert!(allowed.contains("mcp__nubi"), "{allowed}");
        assert!(allowed.contains("mcp__firecrawl"), "{allowed}");

        clear_mcpx_env();
    }

    #[test]
    fn mcpx_two_servers_shared_config() {
        let _lock = MCPX_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();

        set_mcpx_env(&format!(
            r#"[{{"name":"firecrawl","url":"{TEST_MCPX_URL}"}},{{"name":"search","url":"{TEST_MCPX_SEARCH_URL}"}}]"#,
        ));

        Claude.prepare(&settings, "SYS", None).unwrap();

        let path = Claude::mcp_config_path(&settings);
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(config["mcpServers"]["firecrawl"]["url"].is_string());
        assert!(config["mcpServers"]["search"]["url"].is_string());

        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        let allowed = inv
            .args
            .iter()
            .find(|a| a.starts_with("--allowedTools="))
            .unwrap();
        assert!(allowed.contains("mcp__firecrawl"));
        assert!(allowed.contains("mcp__search"));

        clear_mcpx_env();
    }

    #[test]
    fn mcpx_servers_in_scoped_config() {
        let _lock = MCPX_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            mcp_room_scope: true,
            agent_id: format!("mcpx-scope-{}", uuid::Uuid::new_v4()),
            ..test_settings(dir.path().to_path_buf())
        };
        std::fs::create_dir_all(settings.state_dir()).unwrap();

        set_mcpx_env(&format!(
            r#"[{{"name":"search","url":"{TEST_MCPX_SEARCH_URL}"}}]"#
        ));

        Claude.prepare(&settings, "SYS", None).unwrap();

        let inv = Claude
            .live_invocation(&settings, "SYS", None, None, Some("room1"))
            .unwrap();
        let (_, contents) = &inv.files[0];
        let config: serde_json::Value = serde_json::from_str(contents).unwrap();
        assert_eq!(config["mcpServers"]["search"]["url"], TEST_MCPX_SEARCH_URL);
        assert_eq!(
            config["mcpServers"]["search"]["headers"]["Authorization"],
            format!("Bearer {TEST_PROXY_TOKEN}"),
        );
        // scope header only on nubi, not on mcpx entries
        assert!(config["mcpServers"]["nubi"]["headers"][SCOPE_ROOM_HEADER]
            .as_str()
            .is_some());
        assert!(config["mcpServers"]["search"]["headers"][SCOPE_ROOM_HEADER].is_null());

        clear_mcpx_env();
    }

    #[test]
    fn mcpx_skipped_without_proxy_token() {
        let _lock = MCPX_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();

        std::env::set_var("NUBI_GATEWAY_URL", TEST_GATEWAY);
        std::env::set_var(
            "NUBI_MCPX_SERVERS",
            format!(r#"[{{"name":"firecrawl","url":"{TEST_MCPX_URL}"}}]"#),
        );
        std::env::remove_var("NUBI_PROXY_TOKEN");

        Claude.prepare(&settings, "SYS", None).unwrap();

        let path = Claude::mcp_config_path(&settings);
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(config["mcpServers"]["firecrawl"].is_null());
        assert!(config["mcpServers"]["nubi"]["url"].is_string());

        clear_mcpx_env();
    }

    #[test]
    fn mcpx_skipped_without_gateway_url() {
        let _lock = MCPX_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();

        std::env::remove_var("NUBI_GATEWAY_URL");
        std::env::set_var(
            "NUBI_MCPX_SERVERS",
            format!(r#"[{{"name":"firecrawl","url":"{TEST_MCPX_URL}"}}]"#),
        );
        std::env::set_var("NUBI_PROXY_TOKEN", TEST_PROXY_TOKEN);

        Claude.prepare(&settings, "SYS", None).unwrap();

        let path = Claude::mcp_config_path(&settings);
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(config["mcpServers"]["firecrawl"].is_null());
        assert!(config["mcpServers"]["nubi"]["url"].is_string());

        clear_mcpx_env();
    }

    #[test]
    fn no_mcpx_servers_keeps_only_nubi_in_allowed_tools() {
        let _lock = MCPX_ENV_LOCK.lock().unwrap();
        clear_mcpx_env();

        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings(dir.path().to_path_buf());
        std::fs::create_dir_all(settings.state_dir()).unwrap();
        Claude.prepare(&settings, "SYS", None).unwrap();

        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        let allowed = inv
            .args
            .iter()
            .find(|a| a.starts_with("--allowedTools="))
            .unwrap();
        assert_eq!(allowed, "--allowedTools=mcp__nubi");
    }

    /// K-LOCALAGENT round 4 L10, L2: a local run is never live (its tier's
    /// `disableAllHooks` would meet the send guard's hook settings), and its
    /// tier note reaches the system prompt.
    #[test]
    fn a_local_run_is_never_live_and_carries_its_tier_note() {
        use crate::local::policy::RunPolicy;
        use crate::local::tier::{claude_args, Tier};
        let dir = tempfile::tempdir().unwrap();
        let mut claude = claude_args(Tier::T2, &["git status".into()], &[], Some(dir.path()));
        claude.note = Some("NOTE-91".into());
        let settings = Settings {
            local_run: Some(RunPolicy {
                tier: Tier::T2,
                claude,
                harness_args: None,
                mcp_config: dir.path().join("mcp.json"),
                workdir: dir.path().to_path_buf(),
                add_dirs: Vec::new(),
                plugin_dir: None,
                require_api_key: false,
                program: None,
            }),
            ..test_settings(dir.path().to_path_buf())
        };
        assert!(Claude
            .live_invocation(&settings, "SYS", None, None, Some("wa1"))
            .is_none());
        let inv = Claude.invocation(&settings, "SYS", "hi", None);
        let i = inv
            .args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .unwrap();
        assert_eq!(inv.args[i + 1], "SYS\n\nNOTE-91");
        assert_eq!(
            inv.args.iter().filter(|a| *a == "--settings").count(),
            1,
            "only the no-hooks settings"
        );
    }
}
