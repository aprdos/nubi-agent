use std::path::{Path, PathBuf};

use super::claude::add_usage;
use super::opencode_local as local;
use super::{
    pass_mcp_token, write_private, Harness, Invocation, Parsed, Settings, MCP_TOKEN_ENV,
    MCP_TYPING_HEADER,
};
use crate::local::tier::{Tier, TierArgs};
use crate::runtime::{Session, TokenUsage};

/// OpenCode: `opencode run`.
pub struct OpenCode;

/// The provider id for an OpenAI-compatible gateway (nubi-managed's LLM
/// proxy): `--model nubi/<model>`. OpenCode's catalog does not know it, so
/// the config defines it whole.
pub const GATEWAY_PROVIDER: &str = "nubi";

/// Turn off what OpenCode would fetch or install at start behind a gateway
/// that only lets the LLM through: the models.dev catalog, self-update, LSP
/// servers and its default plugins.
const OFFLINE_ENV: [&str; 4] = [
    "OPENCODE_DISABLE_MODELS_FETCH",
    "OPENCODE_DISABLE_AUTOUPDATE",
    "OPENCODE_DISABLE_LSP_DOWNLOAD",
    "OPENCODE_DISABLE_DEFAULT_PLUGINS",
];

impl OpenCode {
    /// The provider and model ids out of `--model provider/model`. Only the
    /// first slash splits: `nubi/meta-llama/llama-3.3-70b` is the model
    /// `meta-llama/llama-3.3-70b` of provider `nubi`.
    fn provider_and_model(settings: &Settings) -> Option<(&str, &str)> {
        settings.model.as_deref().and_then(|m| m.split_once('/'))
    }

    fn behind_gateway(settings: &Settings) -> bool {
        Self::provider_and_model(settings).is_some_and(|(p, _)| p == GATEWAY_PROVIDER)
    }

    fn instructions_path(settings: &Settings) -> PathBuf {
        settings.state_dir().join("opencode-instructions.md")
    }

    /// The mandate hash `prepare` was given, in the shape a local turn
    /// reads it from (`mcpServers.nubi.headers`, palm #93).
    fn mandate_path(settings: &Settings) -> PathBuf {
        settings.state_dir().join("opencode-mandate.json")
    }

    /// A local agent's run (K-MULTIHARNESS WS-3): the tier's argv and env,
    /// and a config of ours only. Anything missing makes the config
    /// unparsable, so OpenCode refuses to start (fail closed); the
    /// preflight refuses the turn before that.
    fn local_invocation(
        settings: &Settings,
        local: &crate::local::policy::RunPolicy,
        prompt: &str,
        session: Option<&Session>,
    ) -> Invocation {
        let mut inv = Invocation::default();
        let Some(TierArgs::OpenCode(ref a)) = local.harness_args else {
            inv.arg("run");
            inv.env("OPENCODE_CONFIG_CONTENT", "{");
            return inv;
        };
        inv.args.extend(a.args.iter().cloned());
        if let Some(s) = session.filter(|s| s.resume) {
            inv.arg("--session").arg(&s.id);
        }
        if let Some(ref model) = settings.model {
            inv.arg("--model").arg(model);
        }
        for (k, v) in &a.env {
            inv.env(k, v);
        }
        // Only PATH from the turn builder's env (at T2 it puts the
        // nubi-git wrapper first); no other variable from Claude Code's
        // tier args reaches OpenCode.
        for (k, v) in local.claude.env.iter().filter(|(k, _)| k == "PATH") {
            inv.env(k, v);
        }
        inv.env(
            "OPENCODE_CONFIG_CONTENT",
            Self::local_config(settings, local, a).unwrap_or_else(|e| {
                eprintln!("[nubi-agent] opencode local config: {e}");
                "{".into()
            }),
        );
        inv.stdin = Some(prompt.to_string());
        inv
    }

    fn local_config(
        settings: &Settings,
        local: &crate::local::policy::RunPolicy,
        a: &crate::local::tier::OpenCodeTierArgs,
    ) -> Result<String, String> {
        let mcp: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&local.mcp_config).map_err(|e| format!("mcp config: {e}"))?,
        )
        .map_err(|e| format!("mcp config: {e}"))?;
        let instructions = [
            Self::instructions_path(settings)
                .to_string_lossy()
                .into_owned(),
            a.note_file.to_string_lossy().into_owned(),
        ];
        let provider = Self::config(settings).get("provider").cloned();
        local::config_content(&instructions, Some(&mcp), provider.as_ref(), &a.rules)
    }

    /// Inline config merged over the user's own, so nothing global changes.
    fn config(settings: &Settings) -> serde_json::Value {
        let mut config = serde_json::json!({
            // Added to OpenCode's own system prompt.
            "instructions": [Self::instructions_path(settings).to_string_lossy()],
            // An agent's sessions are the rooms' business: never published,
            // and the CLI is updated by whoever installed it.
            "autoupdate": false,
            "share": "disabled",
        });
        if let Some(ref mcp) = settings.mcp {
            config["mcp"] = serde_json::json!({
                "nubi": {
                    "type": "remote",
                    "url": mcp.url,
                    "enabled": true,
                    "oauth": false,
                    "headers": { "Authorization": format!("Bearer {{env:{MCP_TOKEN_ENV}}}"), MCP_TYPING_HEADER.0: MCP_TYPING_HEADER.1 }
                }
            });
        }
        // Base URL and key are set per provider, and the provider is the part
        // of the model id before the slash (anthropic/claude-sonnet-4-5).
        let Some((provider, model)) = Self::provider_and_model(settings) else {
            return config;
        };
        let mut options = serde_json::Map::new();
        if let Some(ref url) = settings.llm_base_url {
            options.insert("baseURL".into(), url.clone().into());
        }
        if let Some(ref key) = settings.llm_api_key {
            options.insert("apiKey".into(), key.clone().into());
        }
        if provider == GATEWAY_PROVIDER {
            // Not in OpenCode's catalog: the package that speaks it (bundled
            // with OpenCode, so nothing is installed) and the one model.
            config["provider"] = serde_json::json!({
                provider: {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "nubi",
                    "options": options,
                    "models": { model: {} },
                }
            });
        } else if !options.is_empty() {
            config["provider"] = serde_json::json!({ provider: { "options": options } });
        }
        config
    }
}

impl Harness for OpenCode {
    fn binary(&self) -> &'static str {
        "opencode"
    }

    fn env_prefixes(&self) -> Vec<&'static str> {
        // OpenCode talks to many providers; each reads its own key.
        vec![
            "OPENCODE_",
            "ANTHROPIC_",
            "OPENAI_",
            "GEMINI_",
            "GOOGLE_",
            "OPENROUTER_",
            "GROQ_",
            "XAI_",
        ]
    }

    fn install_hint(&self) -> &'static str {
        "npm install -g opencode-ai"
    }

    fn memory_file(&self) -> &'static str {
        "AGENTS.md"
    }

    /// OpenCode names its sessions itself (`ses_...`), so a new one runs
    /// without an id and the one it reports is kept for the room; a resume
    /// passes it back with `--session`. A session it no longer has fails
    /// the run, and the agent starts that room fresh.
    fn supports_sessions(&self) -> bool {
        true
    }

    fn prepare(
        &self,
        settings: &Settings,
        system_prompt: &str,
        mandate_hash: Option<&str>,
    ) -> anyhow::Result<()> {
        // Only a plain hash, in the shape the local turn reads (palm #93).
        let mandate = match mandate_hash {
            Some(h) => {
                serde_json::json!({"mcpServers": {"nubi": {"headers": {"X-Nubi-Mandate-Hash": h}}}})
            }
            None => serde_json::json!({}),
        };
        write_private(&Self::mandate_path(settings), &mandate.to_string())?;
        let has_provider = Self::provider_and_model(settings).is_some();
        if (settings.llm_base_url.is_some() || settings.llm_api_key.is_some()) && !has_provider {
            anyhow::bail!(
                "opencode sets the LLM base URL and key per provider; pass --model as provider/model"
            );
        }
        if Self::behind_gateway(settings) {
            if settings.llm_base_url.is_none() {
                anyhow::bail!(
                    "--model {GATEWAY_PROVIDER}/... needs --llm-base-url (the gateway's OpenAI-compatible root, ending in /v1)"
                );
            }
            if settings
                .llm_api_key
                .as_deref()
                .is_none_or(|k| k.trim().is_empty())
            {
                anyhow::bail!(
                    "--model {GATEWAY_PROVIDER}/... needs --llm-key (the gateway's proxy token)"
                );
            }
            if Self::provider_and_model(settings).is_some_and(|(_, m)| m.trim().is_empty()) {
                anyhow::bail!("--model {GATEWAY_PROVIDER}/ needs a model after the slash");
            }
        }
        write_private(&Self::instructions_path(settings), system_prompt)
    }

    fn invocation(
        &self,
        settings: &Settings,
        _system_prompt: &str,
        prompt: &str,
        session: Option<&Session>,
    ) -> Invocation {
        if let Some(ref local) = settings.local_run {
            return Self::local_invocation(settings, local, prompt, session);
        }
        let mut inv = Invocation::default();
        inv.arg("run").arg("--format").arg("json");
        if let Some(s) = session.filter(|s| s.resume) {
            inv.arg("--session").arg(&s.id);
        }
        if settings.skip_permissions {
            inv.arg("--auto");
        }
        if let Some(ref model) = settings.model {
            inv.arg("--model").arg(model);
        }
        inv.env(
            "OPENCODE_CONFIG_CONTENT",
            Self::config(settings).to_string(),
        );
        if Self::behind_gateway(settings) {
            for key in OFFLINE_ENV {
                inv.env(key, "1");
            }
        }
        pass_mcp_token(settings, &mut inv);
        // Read from stdin when it is not a terminal.
        inv.stdin = Some(prompt.to_string());
        inv
    }

    // K-MULTIHARNESS WS-3 (doc xxd0, see `opencode_local`).

    /// The tiers the headless proof record shows passed on this OS at the
    /// pinned version; none recorded: not offered.
    fn local_tiers(&self, _probe: &crate::local::tier::LocalProbe) -> Option<Vec<Tier>> {
        local::proven_tiers(local::PROOF_RECORD, std::env::consts::OS)
    }

    fn tier_args(&self, tier: Tier, ctx: &crate::local::tier::TierCtx) -> Option<TierArgs> {
        local::tier_args(tier, ctx, &super::child_env(self, &[]))
    }

    /// The pin or newer: a newer OpenCode runs only because every turn's
    /// preflight reads the config it resolved (D3).
    fn self_test(&self, bin: &Path, _ctx: &crate::local::tier::TierCtx) -> Result<(), String> {
        let out = crate::local::proc::output_timeout(
            std::process::Command::new(bin)
                .arg("--version")
                .stdin(std::process::Stdio::null()),
            None,
            std::time::Duration::from_secs(30),
        )
        .map_err(|e| format!("opencode --version: {e}"))?;
        local::version_ok(&String::from_utf8_lossy(&out.stdout))
    }

    /// The realpath of `opencode` (1.19.6's npm postinstall copies the
    /// native binary over `bin/opencode.exe`), or behind a node shim its
    /// platform package's native binary (N1).
    fn executed_binaries(&self, resolved: &Path) -> Result<Vec<PathBuf>, String> {
        crate::local::pin::executed_binaries(resolved, &local::natives())
    }

    fn local_mcp(&self, mcp: &super::LocalMcp<'_>, run_dir: &Path) -> anyhow::Result<PathBuf> {
        local::local_mcp(mcp.url, mcp.nonce, mcp.mandate_hash, run_dir)
    }

    /// Always a subscription (doc xxd0 v6 L3): nubi never reads
    /// `auth.json` (D11), and no build injects a provider key yet. No
    /// tripwire either, so a member's Work never starts on OpenCode.
    fn auth_mode(&self, _env: &dyn Fn(&str) -> Option<String>) -> crate::local::auth::AuthMode {
        crate::local::auth::AuthMode::Subscription
    }

    fn local_base_mcp_config(&self, settings: &Settings) -> Option<PathBuf> {
        Some(Self::mandate_path(settings))
    }

    /// Writes the run's empty config folders and note, then has OpenCode
    /// print the config and the agent's ruleset it resolved with exactly
    /// the run's env and folder: anything not ours refuses the turn (H2).
    fn local_preflight(
        &self,
        program: &std::ffi::OsStr,
        env: &[(std::ffi::OsString, std::ffi::OsString)],
        inv: &Invocation,
        policy: &crate::local::policy::RunPolicy,
    ) -> Result<(), String> {
        local::preflight(program, env, inv, policy)
    }

    /// JSON lines; the answer is the text of the last `text` event. Earlier
    /// ones are what the model said between tool calls. Every event names
    /// the session, and each `step_finish` (one per model call) carries its
    /// tokens and cost.
    fn parse_output(&self, stdout: &str) -> anyhow::Result<Parsed> {
        let mut parsed = Parsed::default();
        let mut answer = None;
        let mut steps = 0;
        let mut cost = None;
        for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(id) = event["sessionID"].as_str() {
                parsed.session_id = Some(id.to_string());
            }
            match event["type"].as_str() {
                Some("text") => answer = event["part"]["text"].as_str().map(str::to_string),
                Some("step_finish") => {
                    steps += 1;
                    let tokens = &event["part"]["tokens"];
                    add_usage(
                        &mut parsed.usage,
                        &TokenUsage {
                            input: tokens["input"].as_u64(),
                            output: tokens["output"].as_u64(),
                            cache_read: tokens["cache"]["read"].as_u64(),
                            cache_write: tokens["cache"]["write"].as_u64(),
                        },
                    );
                    if let Some(c) = event["part"]["cost"].as_f64() {
                        cost = Some(cost.unwrap_or(0.0) + c);
                    }
                }
                Some("error") => anyhow::bail!("opencode reported an error: {}", event),
                _ => {}
            }
        }
        parsed.text = answer.unwrap_or_default();
        parsed.num_turns = (steps > 0).then_some(steps);
        parsed.cost_usd = cost;
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::policy::RunPolicy;
    use crate::local::tier::TierCtx;

    /// The normal (non-local) run is unchanged by WS-3: same argv, and a
    /// config without any of the local run's keys (snapshot).
    #[test]
    fn a_normal_run_keeps_its_argv_and_config() {
        let settings = Settings {
            agent_id: "oc-snap".into(),
            model: Some("nubi/m".into()),
            llm_base_url: Some("http://gw/v1".into()),
            llm_api_key: Some("k".into()),
            mcp: Some(super::super::McpServer {
                url: "http://mcp/x".into(),
                token: "t".into(),
            }),
            ..Default::default()
        };
        let inv = OpenCode.invocation(&settings, "", "hi", None);
        assert_eq!(inv.args, ["run", "--format", "json", "--model", "nubi/m"]);
        let cfg = inv
            .env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
            .map(|(_, v)| v.clone())
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&cfg).unwrap();
        let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["autoupdate", "instructions", "mcp", "provider", "share"]
        );
        assert_eq!(v["mcp"]["nubi"]["url"], "http://mcp/x");
        assert_eq!(v["provider"]["nubi"]["options"]["baseURL"], "http://gw/v1");
        assert!(inv
            .env
            .iter()
            .any(|(k, _)| k == "OPENCODE_DISABLE_MODELS_FETCH"));
        assert!(!inv.env.iter().any(|(k, _)| k == "XDG_CONFIG_HOME"));
    }

    fn local_settings(tier: Tier, run: &Path) -> Settings {
        let ctx = TierCtx {
            workdir: run.join("wd"),
            run_dir: run.to_path_buf(),
            ..Default::default()
        };
        let env = |k: &str| (k == "HOME").then(|| "/home/u".to_string());
        let args = local::tier_args(tier, &ctx, &env);
        let mcp =
            local::local_mcp("http://127.0.0.1:7/mcp", "NONCE-1", Some("sha256:ab"), run).unwrap();
        Settings {
            agent_id: "oc-local-snap".into(),
            local_run: Some(RunPolicy {
                tier,
                claude: Default::default(),
                harness_args: args,
                mcp_config: mcp,
                workdir: run.join("wd"),
                add_dirs: vec![],
                plugin_dir: None,
                require_api_key: false,
                program: None,
            }),
            ..Default::default()
        }
    }

    /// Every local tier: the tier's argv, the isolation env, our config
    /// with the rules last; the nonce only in the 0600 token file.
    #[test]
    fn a_local_run_carries_the_tier_and_never_the_nonce() {
        let d = tempfile::tempdir().unwrap();
        for tier in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            let s = local_settings(tier, d.path());
            let Some(TierArgs::OpenCode(ref a)) = s.local_run.as_ref().unwrap().harness_args else {
                assert!(local::case_blind_patterns() && matches!(tier, Tier::T1 | Tier::T2));
                continue;
            };
            let inv = OpenCode.invocation(&s, "", "hi", None);
            assert_eq!(inv.args[..a.args.len()], a.args[..], "{tier}");
            assert_eq!(inv.args.contains(&"--auto".to_string()), tier == Tier::T3);
            let cfg = inv
                .env
                .iter()
                .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
                .map(|(_, v)| v.clone())
                .unwrap();
            assert!(
                cfg.ends_with(&format!(
                    ",\"permission\":{}}}",
                    local::permission_json(&a.rules).unwrap()
                )),
                "{tier}"
            );
            let v: serde_json::Value = serde_json::from_str(&cfg).unwrap();
            assert_eq!(v["lsp"], false);
            assert_eq!(v["formatter"], false);
            assert_eq!(
                v["mcp"]["nubi"]["headers"]["Authorization"],
                format!(
                    "Bearer {{file:{}}}",
                    d.path().join(local::TOKEN_FILE).display()
                )
            );
            assert_eq!(
                v["mcp"]["nubi"]["headers"]["X-Nubi-Mandate-Hash"],
                "sha256:ab"
            );
            assert!(!inv.args.iter().any(|x| x.contains("NONCE-1")));
            assert!(!inv.env.iter().any(|(_, x)| x.contains("NONCE-1")));
            for (k, val) in local::ISOLATION_ENV {
                assert!(inv.env.contains(&(k.to_string(), val.to_string())), "{k}");
            }
            assert_eq!(inv.stdin.as_deref(), Some("hi"));
        }
        assert_eq!(
            std::fs::read_to_string(d.path().join(local::TOKEN_FILE)).unwrap(),
            "NONCE-1"
        );
    }

    /// Without its OpenCode tier args a local run gets a config OpenCode
    /// refuses to parse, never a run without the tier (fail closed).
    #[test]
    fn a_local_run_without_its_tier_args_cannot_start() {
        let d = tempfile::tempdir().unwrap();
        let mut s = local_settings(Tier::Chat, d.path());
        s.local_run.as_mut().unwrap().harness_args = None;
        let inv = OpenCode.invocation(&s, "", "hi", None);
        assert!(inv
            .env
            .contains(&("OPENCODE_CONFIG_CONTENT".to_string(), "{".to_string())));
    }

    /// The committed record (Linux x64, 1.19.6): Chat only. T0 fails on a
    /// symlink out of the folder and the folder's `.opencode` plugins,
    /// T3 on those plugins; T1/T2 need T0.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_offers_opencode_at_chat_only() {
        assert_eq!(
            OpenCode.local_tiers(&Default::default()),
            Some(vec![Tier::Chat])
        );
    }

    #[test]
    fn opencode_is_always_a_subscription() {
        let key = |k: &str| {
            matches!(
                k,
                "OPENAI_API_KEY" | "ANTHROPIC_API_KEY" | "OPENCODE_API_KEY"
            )
            .then(|| "k".to_string())
        };
        assert_eq!(
            OpenCode.auth_mode(&key),
            crate::local::auth::AuthMode::Subscription
        );
        assert!(OpenCode.api_key_tripwire().is_none());
    }

    /// doc xxd0 v6 L3: an OpenCode login (`auth.json`) is never read and
    /// never makes an API key.
    #[test]
    fn opencode_auth_json_present_is_subscription() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join(".local/share/opencode");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("auth.json"),
            r#"{"openai":{"type":"api","key":"sk-x"}}"#,
        )
        .unwrap();
        let h = home.path().to_string_lossy().into_owned();
        let e = move |k: &str| (k == "HOME").then(|| h.clone());
        assert_eq!(
            OpenCode.auth_mode(&e),
            crate::local::auth::AuthMode::Subscription
        );
    }
}
