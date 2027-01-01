use std::path::{Path, PathBuf};

use super::{
    with_instructions, write_private, Harness, Invocation, Parsed, Settings, MCP_TYPING_HEADER,
};
use crate::local::tier::{
    case_spellings, is_safe_run_code_pattern, is_safe_t2_command, protected_names, AgyTierArgs,
    LocalProbe, Tier, TierArgs, TierCtx,
};
use crate::runtime::{Session, TokenUsage};

/// Google Antigravity CLI (`agy`): `agy --no-server -p ... --output-format
/// stream-json` (K-MULTIHARNESS WS-4).
///
/// agy runs each turn's task itself, end to end (its own tools, its own
/// agent loop); nubi never uses it as a raw model endpoint for a loop of
/// its own, and never reads its OAuth token (legal-f1, D11).
pub struct Agy;

/// The local-agent proof record (D7, D9): exact agy versions whose headless
/// suite (`tests/local_agy_headless.rs`) passed, with the tiers it proved.
/// A row exists only once the Chat cases passed too. Empty until the S0
/// spike items 1-5 are proven on a real install: agy has no local mapping
/// yet and is not selectable (`detect` says "segera").
const PROOF_RECORD: &[(&str, &[Tier])] = &[];

/// The run's settings file, next to its nonce files (never in the work
/// folder, never saved by agy: `--settings` is session-only).
const TIER_SETTINGS_FILE: &str = "agy-settings.json";

/// Case spellings per protected name, beyond which only the name as
/// written is denied (`opencode.json` has 12 letters: 4096 rules). Whether
/// agy matches paths case-insensitively is an open S0 item.
const MAX_CASE_LETTERS: u32 = 7;

impl Agy {
    fn settings_path(settings: &Settings) -> PathBuf {
        settings.state_dir().join("agy-settings.json")
    }

    /// agy loads MCP servers only from `~/.gemini/config/mcp_config.json`
    /// or the workspace's `.agents/mcp_config.json`: no per-run flag. The
    /// agent's own workspace gets the nubi server; the file is 0600 and
    /// holds the token at rest inside the work tree, because agy documents
    /// only static `headers` (no env interpolation, docs `mcp` "Custom
    /// headers"). So [`Self::normal_settings`] denies agy reading that file
    /// and writing anything under `.agents/` (durian rv-ws4 L1).
    fn mcp_config_path(workspace: &Path) -> PathBuf {
        workspace.join(".agents").join("mcp_config.json")
    }

    /// The session settings of a normal (non-local) run.
    fn normal_settings(settings: &Settings) -> serde_json::Value {
        let mut s = serde_json::json!({
            // Pinned: unset, `-p` runs in `auto` where the sandbox exists.
            "agentMode": "",
            "toolPermission": "request-review",
            "permissions": { "allow": ["mcp(nubi/*)"] },
        });
        if let Some(ref ws) = settings.workspace {
            // The CLI asks before trusting a folder; headless cannot answer.
            // Trusted means the hooks/plugins/MCP in `<ws>/.agents/` load,
            // hence no writes there by the agent itself (rv-ws4 L1, L4).
            s["trustedWorkspaces"] = serde_json::json!([ws.to_string_lossy()]);
            let agents = ws.join(".agents");
            s["permissions"]["deny"] = serde_json::json!([
                format!("read_file({})", Self::mcp_config_path(ws).to_string_lossy()),
                format!("write_file({})", agents.to_string_lossy()),
                format!("write_file({}/*)", agents.to_string_lossy()),
            ]);
        }
        if settings.llm_api_key.is_some() {
            // Only `modelProvider: gemini` makes agy use GEMINI_API_KEY.
            s["modelProvider"] = "gemini".into();
        }
        s
    }
}

impl Harness for Agy {
    fn binary(&self) -> &'static str {
        "agy"
    }

    fn env_prefixes(&self) -> Vec<&'static str> {
        vec!["GEMINI_", "AGY_", "GOOGLE_"]
    }

    fn install_hint(&self) -> &'static str {
        "curl -fsSL https://antigravity.google/cli/install.sh | bash"
    }

    fn memory_file(&self) -> &'static str {
        "AGENTS.md"
    }

    /// agy names its conversations itself; a new run goes without an id
    /// and the `conversation_id` it reports is kept for the room, a resume
    /// passes it back with `--conversation`.
    fn supports_sessions(&self) -> bool {
        true
    }

    fn prepare(
        &self,
        settings: &Settings,
        _system_prompt: &str,
        _mandate_hash: Option<&str>,
    ) -> anyhow::Result<()> {
        write_private(
            &Self::settings_path(settings),
            &serde_json::to_string_pretty(&Self::normal_settings(settings))?,
        )?;
        match (&settings.mcp, &settings.workspace) {
            (Some(mcp), Some(ws)) => {
                let mut headers = serde_json::json!({
                    "Authorization": format!("Bearer {}", mcp.token),
                });
                headers[MCP_TYPING_HEADER.0] = MCP_TYPING_HEADER.1.into();
                let config = serde_json::json!({
                    "mcpServers": { "nubi": { "serverUrl": mcp.url, "headers": headers } }
                });
                write_private(
                    &Self::mcp_config_path(ws),
                    &serde_json::to_string_pretty(&config)?,
                )
            }
            (Some(_), None) => {
                eprintln!(
                    "[nubi-agent] agy loads MCP servers only from a workspace; \
                     no workspace, so no nubi tools"
                );
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn invocation(
        &self,
        settings: &Settings,
        system_prompt: &str,
        prompt: &str,
        session: Option<&Session>,
    ) -> Invocation {
        let mut inv = Invocation::default();
        // Its own embedded server: never attach to (or start) the shared
        // local CLI server another session could reach.
        inv.arg("--no-server")
            .arg("--output-format")
            .arg("stream-json")
            // A prompt that starts with `/` must not expand a skill.
            .arg("--disable-slash-commands")
            .arg("--settings")
            .arg(Self::settings_path(settings).to_string_lossy().into_owned());
        if let Some(s) = session.filter(|s| s.resume) {
            inv.arg("--conversation").arg(&s.id);
        }
        if settings.skip_permissions {
            inv.arg("--dangerously-skip-permissions");
        }
        if let Some(ref model) = settings.model {
            inv.arg("--model").arg(model);
        }
        if let Some(ref effort) = settings.effort {
            inv.arg("--effort").arg(effort);
        }
        if let Some(ref url) = settings.llm_base_url {
            inv.env("GOOGLE_GEMINI_BASE_URL", url);
        }
        if let Some(ref key) = settings.llm_api_key {
            inv.env("GEMINI_API_KEY", key);
        }
        // No documented system prompt flag: it leads the prompt.
        inv.arg("-p").arg(with_instructions(system_prompt, prompt));
        inv
    }

    /// NDJSON: one `init`, `step_update`s, one `result` (same shape as
    /// `--output-format json`). The answer is the result's `response`;
    /// without a result, the `agent_response` text deltas.
    fn parse_output(&self, stdout: &str) -> anyhow::Result<Parsed> {
        let mut parsed = Parsed::default();
        let mut deltas = String::new();
        let mut result = None;
        for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(id) = event["conversation_id"].as_str().filter(|s| !s.is_empty()) {
                parsed.session_id = Some(id.to_string());
            }
            match event["event"].as_str() {
                Some("step_update") => {
                    let step = &event["step_update"];
                    if step["step_type"] == "agent_response" {
                        if let Some(t) = step["text_delta"].as_str() {
                            deltas.push_str(t);
                        }
                    }
                }
                Some("result") => result = Some(event["result"].clone()),
                _ => {}
            }
        }
        let Some(result) = result else {
            if deltas.is_empty() {
                anyhow::bail!("agy printed no result event");
            }
            parsed.text = deltas;
            return Ok(parsed);
        };
        if let Some(id) = result["conversation_id"].as_str().filter(|s| !s.is_empty()) {
            parsed.session_id = Some(id.to_string());
        }
        let usage = &result["usage"];
        parsed.usage = TokenUsage {
            input: usage["input_tokens"].as_u64(),
            output: usage["output_tokens"].as_u64(),
            cache_read: usage["cache_read_tokens"].as_u64(),
            cache_write: None,
        };
        parsed.num_turns = result["num_turns"].as_u64();
        parsed.duration_ms = result["duration_seconds"]
            .as_f64()
            .map(|s| (s * 1000.0).round() as u64);
        let status = result["status"].as_str().unwrap_or("");
        if status != "SUCCESS" {
            parsed.is_error = true;
            parsed.error = Some(
                result["error"]
                    .as_str()
                    .filter(|e| !e.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("agy ended with status {status:?}")),
            );
        }
        parsed.text = result["response"]
            .as_str()
            .map(str::to_string)
            .unwrap_or(deltas);
        Ok(parsed)
    }

    // K-MULTIHARNESS WS-4 local mapping. Capped: not selectable until the
    // S0 spike is proven on a real install (see PROOF_RECORD).

    /// None while the proof record is empty (no proven mapping: "segera").
    /// Then only an exact version in the record (D9: agy has no self-test),
    /// logged in, with the tiers that version proved.
    fn local_tiers(&self, probe: &LocalProbe) -> Option<Vec<Tier>> {
        if PROOF_RECORD.is_empty() {
            return None;
        }
        Some(proven_tiers(PROOF_RECORD, probe))
    }

    fn tier_args(&self, tier: Tier, ctx: &TierCtx) -> Option<TierArgs> {
        Some(TierArgs::Agy(agy_tier_args(tier, ctx)))
    }

    /// `agy login --status`: exit 0 signed in, 1 not.
    fn login_probe(&self) -> Option<&'static [&'static str]> {
        Some(&["login", "--status"])
    }

    /// None that fails closed: agy prints no resolved settings, and its
    /// docs say unknown `settings.json` keys are ignored (kept, not
    /// refused), so a canary key proves nothing. Exact versions only (D9).
    fn self_test(&self, _bin: &Path, _ctx: &TierCtx) -> Result<(), String> {
        Err("agy has no fail-closed self-test: only versions in its proof record run".into())
    }

    /// The realpath of `agy` when it is a native binary (the installer's
    /// `~/.local/bin/agy`). A script wrapper (an npm shim, a launcher)
    /// spawns something unknown: not selectable until S0 tells what.
    fn executed_binaries(&self, resolved: &Path) -> Result<Vec<PathBuf>, String> {
        let bins = crate::local::pin::executed_binaries(resolved, &[])?;
        match bins.first() {
            Some(real) if crate::local::pin::is_script(real) => Err(format!(
                "agy at {} is a script wrapper; the native binary it runs is unknown",
                real.display()
            )),
            _ => Ok(bins),
        }
    }

    /// Always a subscription (D10, A3): agy uses `GEMINI_API_KEY` only
    /// with `modelProvider: gemini`, which nubi-agent does not yet set from
    /// signed config, and its stream shows no key source a tripwire could
    /// check. So only the owner triggers it, and no member Work runs on it.
    fn auth_mode(&self, _env: &dyn Fn(&str) -> Option<String>) -> crate::local::auth::AuthMode {
        crate::local::auth::AuthMode::Subscription
    }
}

/// The tiers `probe` may use per `record`: an exact version match, logged
/// in, else none (the Chat floor of a proven install).
fn proven_tiers(record: &[(&str, &[Tier])], probe: &LocalProbe) -> Vec<Tier> {
    if probe.logged_in != Some(true) {
        return Vec::new();
    }
    let Some(v) = probe.version.as_deref() else {
        return Vec::new();
    };
    record
        .iter()
        .find(|(rv, _)| *rv == v)
        .map(|(_, t)| t.to_vec())
        .unwrap_or_default()
}

/// One local turn's agy args and session settings, per the WS-4 table.
///
/// Rules are `action(target)`, Deny > Ask > Allow; a tool needing approval
/// in headless is soft-denied (the run goes on, exit 0, stderr notice). So
/// "deny" here means a deny rule, and anything left to the default Ask is
/// refused too. An MCP server other than nubi is left to that default:
/// denying `mcp(*)` would also beat the `mcp(nubi/*)` allow.
pub fn agy_tier_args(tier: Tier, ctx: &TierCtx) -> AgyTierArgs {
    let path = |p: &Path| p.to_string_lossy().into_owned();
    let mut allow = vec!["mcp(nubi/*)".to_string()];
    let mut deny: Vec<String> = vec!["read_url(*)".into(), "execute_url(*)".into()];
    match tier {
        Tier::Chat => {
            deny.extend(["read_file(*)", "write_file(*)", "command(*)"].map(String::from));
        }
        Tier::T0 => {
            deny.extend(["write_file(*)", "command(*)"].map(String::from));
            // Explicit, not left to agy's "auto-allowed in workspace" default
            // (whose workspace is the cwd).
            allow.push(format!("read_file({})", path(&ctx.workdir)));
            allow.extend(
                ctx.attachments
                    .iter()
                    .map(|a| format!("read_file({})", path(a))),
            );
        }
        Tier::T1 | Tier::T2 => {
            if tier == Tier::T1 {
                deny.push("command(*)".into());
            } else {
                allow.extend(t2_rules(ctx));
            }
            // Deny beats allow: the protected names below stay unwritable.
            allow.push(format!("write_file({})", path(&ctx.workdir)));
            allow.extend(
                ctx.attachments
                    .iter()
                    .map(|a| format!("read_file({})", path(a))),
            );
            deny.extend(
                ctx.attachments
                    .iter()
                    .map(|a| format!("write_file({})", path(a))),
            );
            deny.extend(protected_writes(&ctx.workdir));
        }
        Tier::T3 => {}
    }
    let mut settings = serde_json::json!({
        "agentMode": "",
        "toolPermission": "request-review",
        "enableTerminalSandbox": false,
        "allowNonWorkspaceAccess": false,
        "trustedWorkspaces": [],
        "permissions": { "allow": allow, "ask": [], "deny": deny },
    });
    let file = ctx.run_dir.join(TIER_SETTINGS_FILE);
    let mut args = vec![
        "--no-server".to_string(),
        "--disable-slash-commands".to_string(),
        "--settings".to_string(),
        path(&file),
    ];
    if tier == Tier::T3 {
        args.push("--dangerously-skip-permissions".into());
        settings["permissions"] = serde_json::json!({ "allow": ["mcp(nubi/*)"] });
    }
    AgyTierArgs {
        args,
        env: Vec::new(),
        settings_file: Some(file),
        settings_json: serde_json::to_string_pretty(&settings).unwrap_or_default(),
    }
}

/// T2: one anchored rule per allowed command, every token exact (M6). Git
/// goes through `nubi-git`, which re-checks (`is_safe_t2_command`); run-code
/// only when the owner opted in, never in a Work.
fn t2_rules(ctx: &TierCtx) -> Vec<String> {
    let mut cmds: Vec<String> = if ctx.repo.is_some() {
        ctx.t2_allow
            .iter()
            .filter(|p| is_safe_t2_command(p))
            .filter_map(|p| p.trim().strip_prefix("git "))
            .map(|rest| format!("{} {rest}", crate::local::gitwrap::WRAPPER))
            .collect()
    } else {
        Vec::new()
    };
    if !ctx.kerja {
        cmds.extend(
            ctx.t2_run_code
                .iter()
                .filter(|p| is_safe_run_code_pattern(p))
                .map(|p| p.trim().to_string()),
        );
    }
    cmds.iter()
        .map(|c| format!("command(regex:^{}$)", regex_escape(c)))
        .collect()
}

/// Escape regex metacharacters so a command matches only literally. Only
/// the real ones: identity escapes like `\-` are refused by some engines
/// (durian rv-ws4 L2).
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if "\\.+*?()|[]{}^$".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Deny writes to every protected name at the top of the work folder, in
/// every case spelling up to [`MAX_CASE_LETTERS`] letters. Nested ones
/// (`sub/.git`) have no documented glob in agy's rules: an open S0 item.
fn protected_writes(workdir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for name in protected_names() {
        let spellings =
            case_spellings(name, MAX_CASE_LETTERS).unwrap_or_else(|| vec![name.to_string()]);
        for s in spellings {
            out.push(format!("write_file({})", workdir.join(s).to_string_lossy()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::tier::DEFAULT_T2_ALLOW;

    fn ctx() -> TierCtx {
        TierCtx {
            workdir: PathBuf::from("/home/u/proj"),
            attachments: vec![PathBuf::from("/home/u/.nubi/att")],
            repo: Some(PathBuf::from("/home/u/proj")),
            t2_allow: DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect(),
            t2_run_code: vec!["cargo test".into()],
            kerja: false,
            proxy_mcp: "http://127.0.0.1:1/mcp".into(),
            run_dir: PathBuf::from("/tmp/run"),
            ..Default::default()
        }
    }

    fn rules(a: &AgyTierArgs, list: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(&a.settings_json).unwrap();
        v["permissions"][list]
            .as_array()
            .map(|l| l.iter().map(|r| r.as_str().unwrap().to_string()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn not_selectable_until_a_proof_record_exists() {
        assert!(PROOF_RECORD.is_empty());
        let probe = LocalProbe {
            version: Some("1.6.7".into()),
            logged_in: Some(true),
            ..Default::default()
        };
        assert_eq!(Agy.local_tiers(&probe), None);
        assert_eq!(Agy.local_tiers(&LocalProbe::default()), None);
    }

    #[test]
    fn proven_tiers_need_the_exact_version_and_a_login() {
        let rec: &[(&str, &[Tier])] = &[("1.6.7", &[Tier::T0, Tier::T1])];
        let p = |v: &str, l: Option<bool>| LocalProbe {
            version: Some(v.into()),
            logged_in: l,
            ..Default::default()
        };
        assert_eq!(
            proven_tiers(rec, &p("1.6.7", Some(true))),
            vec![Tier::T0, Tier::T1]
        );
        assert!(proven_tiers(rec, &p("1.6.8", Some(true))).is_empty());
        assert!(proven_tiers(rec, &p("1.6.7", None)).is_empty());
        assert!(proven_tiers(rec, &p("1.6.7", Some(false))).is_empty());
    }

    #[test]
    fn every_tier_pins_the_mode_and_its_own_server_and_never_saves() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            let a = agy_tier_args(t, &ctx());
            assert_eq!(
                &a.args[..3],
                ["--no-server", "--disable-slash-commands", "--settings"]
            );
            assert_eq!(
                a.settings_file.as_deref(),
                Some(Path::new("/tmp/run/agy-settings.json"))
            );
            let v: serde_json::Value = serde_json::from_str(&a.settings_json).unwrap();
            assert_eq!(v["agentMode"], "", "{t:?}: never auto");
            assert_eq!(v["toolPermission"], "request-review");
            assert_eq!(v["trustedWorkspaces"], serde_json::json!([]));
            assert!(rules(&a, "allow").contains(&"mcp(nubi/*)".to_string()));
            assert!(rules(&a, "ask").is_empty(), "{t:?}: ask beats allow");
            assert!(a.env.is_empty(), "{t:?}: nothing in env (no nonce, no key)");
            assert_eq!(
                a.args
                    .contains(&"--dangerously-skip-permissions".to_string()),
                t == Tier::T3
            );
        }
    }

    #[test]
    fn chat_denies_reading_writing_commands_and_the_web() {
        let deny = rules(&agy_tier_args(Tier::Chat, &ctx()), "deny");
        for r in [
            "read_file(*)",
            "write_file(*)",
            "command(*)",
            "read_url(*)",
            "execute_url(*)",
        ] {
            assert!(deny.contains(&r.to_string()), "{r}");
        }
        assert!(
            !deny.iter().any(|r| r.starts_with("mcp(")),
            "would beat the nubi allow"
        );
    }

    #[test]
    fn t0_reads_attachments_but_writes_and_runs_nothing() {
        let a = agy_tier_args(Tier::T0, &ctx());
        let deny = rules(&a, "deny");
        assert!(deny.contains(&"write_file(*)".to_string()));
        assert!(deny.contains(&"command(*)".to_string()));
        assert!(!deny.contains(&"read_file(*)".to_string()));
        let allow = rules(&a, "allow");
        assert!(allow.contains(&"read_file(/home/u/.nubi/att)".to_string()));
        assert!(allow.contains(&"read_file(/home/u/proj)".to_string()));
        assert!(!allow.iter().any(|r| r.starts_with("write_file(")));
    }

    #[test]
    fn t1_writes_no_protected_name_no_attachment_and_runs_nothing() {
        let a = agy_tier_args(Tier::T1, &ctx());
        let allow = rules(&a, "allow");
        assert!(allow.contains(&"write_file(/home/u/proj)".to_string()));
        assert!(!allow.contains(&"write_file(/home/u/.nubi/att)".to_string()));
        let deny = rules(&a, "deny");
        assert!(deny.contains(&"command(*)".to_string()));
        assert!(deny.contains(&"write_file(/home/u/.nubi/att)".to_string()));
        for p in [
            ".git",
            ".GIT",
            ".Git",
            ".agents",
            ".AGENTS",
            ".gemini",
            ".claude",
            ".mcp.json",
            "opencode.json",
        ] {
            assert!(
                deny.contains(&format!("write_file(/home/u/proj/{p})")),
                "{p}"
            );
        }
        assert!(!deny.contains(&"write_file(*)".to_string()));
    }

    #[test]
    fn t2_allows_each_command_exactly_and_no_run_code_in_a_work() {
        let a = agy_tier_args(Tier::T2, &ctx());
        let allow = rules(&a, "allow");
        let deny = rules(&a, "deny");
        assert!(!deny.contains(&"command(*)".to_string()));
        assert!(
            allow.contains(&"command(regex:^nubi-git status$)".to_string()),
            "{allow:?}"
        );
        assert!(allow.contains(&"command(regex:^cargo test$)".to_string()));
        assert!(
            !allow.iter().any(|r| r.starts_with("command(regex:^git ")),
            "raw git"
        );
        assert!(allow
            .iter()
            .all(|r| !r.starts_with("command(") || (r.contains("^") && r.ends_with("$)"))));

        let mut k = ctx();
        k.kerja = true;
        let allow = rules(&agy_tier_args(Tier::T2, &k), "allow");
        assert!(!allow.iter().any(|r| r.contains("cargo")), "doc ypky M2");

        let mut plain = ctx();
        plain.repo = None;
        let allow = rules(&agy_tier_args(Tier::T2, &plain), "allow");
        assert!(!allow
            .iter()
            .any(|r| r.contains("nubi") && r.starts_with("command(")));
    }

    #[test]
    fn regex_escape_leaves_no_metacharacter_live() {
        assert_eq!(regex_escape("a.b*c|d$(e)"), "a\\.b\\*c\\|d\\$\\(e\\)");
    }

    #[test]
    fn regex_escape_leaves_plain_punctuation_alone() {
        // rv-ws4 L2: `-`, `#`, `&`, `~` are not metacharacters.
        assert_eq!(regex_escape("npm test -- --run"), "npm test -- --run");
        assert_eq!(regex_escape("a#b&c~d"), "a#b&c~d");
        assert_eq!(regex_escape("cargo test -p x"), "cargo test -p x");
    }

    #[test]
    fn auth_is_always_a_subscription() {
        let env = |k: &str| (k == "GEMINI_API_KEY").then(|| "k".to_string());
        assert_eq!(
            Agy.auth_mode(&env),
            crate::local::auth::AuthMode::Subscription
        );
        assert!(Agy.api_key_tripwire().is_none());
    }

    #[test]
    fn self_test_fails_closed() {
        assert!(Agy.self_test(Path::new("/x/agy"), &ctx()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_native_binary_is_pinned_and_a_wrapper_is_not_selectable() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("nubi-agy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let native = d.join("agy-native");
        std::fs::write(&native, b"\x7fELF agy").unwrap();
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = d.join("agy");
        std::os::unix::fs::symlink(&native, &link).unwrap();
        assert_eq!(
            Agy.executed_binaries(&link).unwrap(),
            vec![std::fs::canonicalize(&native).unwrap()]
        );
        let wrapper = d.join("agy-wrapper");
        std::fs::write(&wrapper, b"#!/bin/sh\nexec agy-native \"$@\"\n").unwrap();
        assert!(Agy.executed_binaries(&wrapper).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn settings() -> Settings {
        Settings {
            agent_id: "bot".into(),
            workspace: Some(PathBuf::from("/home/u/.nubi-agents/bot")),
            ..Default::default()
        }
    }

    #[test]
    fn normal_run_streams_on_its_own_server_with_the_prompt_last() {
        let s = Settings {
            model: Some("gemini-helium".into()),
            llm_api_key: Some("key".into()),
            llm_base_url: Some("https://gw.example/v1".into()),
            ..settings()
        };
        let inv = Agy.invocation(&s, "SYS", "hello", None);
        assert_eq!(
            &inv.args[..5],
            [
                "--no-server",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--settings"
            ]
        );
        assert!(inv
            .args
            .windows(2)
            .any(|w| w == ["--model", "gemini-helium"]));
        assert_eq!(inv.args[inv.args.len() - 2], "-p");
        let p = inv.args.last().unwrap();
        assert!(p.contains("SYS") && p.ends_with("hello"));
        assert!(!inv
            .args
            .contains(&"--dangerously-skip-permissions".to_string()));
        assert!(
            !inv.args.iter().any(|a| a.contains("key")),
            "key never in argv"
        );
        assert!(inv
            .env
            .iter()
            .any(|(k, v)| k == "GEMINI_API_KEY" && v == "key"));
        assert!(Agy::normal_settings(&s)["modelProvider"] == "gemini");
        assert!(Agy::normal_settings(&settings())
            .get("modelProvider")
            .is_none());
    }

    #[test]
    fn a_resume_passes_the_conversation_back() {
        let s = Session {
            id: "c-1".into(),
            resume: true,
        };
        let inv = Agy.invocation(&settings(), "", "hi", Some(&s));
        assert!(inv.args.windows(2).any(|w| w == ["--conversation", "c-1"]));
        let fresh = Session {
            id: "c-1".into(),
            resume: false,
        };
        let inv = Agy.invocation(&settings(), "", "hi", Some(&fresh));
        assert!(!inv.args.contains(&"--conversation".to_string()));
    }

    #[test]
    fn parses_the_result_event() {
        let out = r#"{"event":"init","conversation_id":"c3","init":{"cwd":"/w","tools":[],"permission_mode":"request-review"}}
{"event":"step_update","step_update":{"conversation_id":"c3","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"partial"}}
{"event":"result","result":{"conversation_id":"c3","status":"SUCCESS","response":"Done.\n","duration_seconds":6.88,"num_turns":1,"usage":{"input_tokens":10,"output_tokens":5,"thinking_tokens":1,"cache_read_tokens":3,"total_tokens":16}}}"#;
        let p = Agy.parse_output(out).unwrap();
        assert_eq!(p.text, "Done.\n");
        assert_eq!(p.session_id.as_deref(), Some("c3"));
        assert_eq!(p.usage.input, Some(10));
        assert_eq!(p.usage.cache_read, Some(3));
        assert_eq!(p.duration_ms, Some(6880));
        assert!(!p.is_error);
    }

    #[test]
    fn an_error_status_is_an_error() {
        let out = r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection"}}"#;
        let p = Agy.parse_output(out).unwrap();
        assert!(p.is_error);
        assert_eq!(p.error.as_deref(), Some("invalid model selection"));
        assert_eq!(p.session_id, None);
    }

    #[test]
    fn without_a_result_the_deltas_are_the_answer() {
        let out = r#"{"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","text_delta":"Hel"}}
{"event":"step_update","step_update":{"step_type":"agent_response","state":"DONE","text_delta":"lo"}}"#;
        assert_eq!(Agy.parse_output(out).unwrap().text, "Hello");
        assert!(Agy.parse_output("").is_err());
    }

    #[test]
    fn prepare_puts_the_nubi_server_in_the_workspace_only() {
        let root = std::env::temp_dir().join(format!("nubi-agy-prep-{}", uuid::Uuid::new_v4()));
        let s = Settings {
            agent_id: format!("agy-{}", uuid::Uuid::new_v4()),
            workspace: Some(root.clone()),
            mcp: Some(super::super::McpServer {
                url: "https://mcp.example/mcp".into(),
                token: "tok".into(),
            }),
            ..Default::default()
        };
        Agy.prepare(&s, "SYS", None).unwrap();
        let cfg: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(Agy::mcp_config_path(&root)).unwrap())
                .unwrap();
        assert_eq!(
            cfg["mcpServers"]["nubi"]["serverUrl"],
            "https://mcp.example/mcp"
        );
        assert_eq!(
            cfg["mcpServers"]["nubi"]["headers"]["Authorization"],
            "Bearer tok"
        );
        assert_eq!(cfg["mcpServers"]["nubi"]["headers"]["X-Nubi-Typing"], "off");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(Agy::mcp_config_path(&root))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let set: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(Agy::settings_path(&s)).unwrap())
                .unwrap();
        assert_eq!(set["agentMode"], "");
        assert_eq!(set["trustedWorkspaces"][0], root.to_string_lossy().as_ref());
        // rv-ws4 L1: the token file is unreadable, `.agents/` unwritable.
        let deny: Vec<String> = serde_json::from_value(set["permissions"]["deny"].clone()).unwrap();
        let mcp = Agy::mcp_config_path(&root);
        assert!(deny.contains(&format!("read_file({})", mcp.to_string_lossy())));
        let agents = root.join(".agents");
        assert!(deny.contains(&format!("write_file({})", agents.to_string_lossy())));
        assert!(deny.contains(&format!("write_file({}/*)", agents.to_string_lossy())));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(s.state_dir());
    }
}
