use std::path::{Path, PathBuf};

use super::{
    pass_mcp_token, toml_string, write_private, Harness, Invocation, Settings, MCP_TOKEN_ENV,
    MCP_TYPING_HEADER,
};
use crate::local::tier::{LocalProbe, Tier, TierArgs, TierCtx};
use crate::runtime::Session;

/// A local turn's nubi server, as [`Harness::local_mcp`] wrote it for the
/// run: read back when the invocation is built (the nonce goes to the env).
#[derive(serde::Serialize, serde::Deserialize)]
struct LocalMcpFile {
    url: String,
    nonce: String,
    mandate_hash: Option<String>,
}

impl Codex {
    /// Where `prepare` keeps the mandate hash a local turn copies (palm
    /// #93), in the shape [`crate::local::policy`] reads from Claude's.
    fn mandate_file(settings: &Settings) -> PathBuf {
        settings.state_dir().join("codex-mcp.json")
    }

    /// A local agent's turn (K-MULTIHARNESS WS-2): the tier's own flags and
    /// profile, the nonce-only nubi server, the owner's login. Nothing of
    /// the runtime's shared MCP token or its LLM key reaches it.
    fn local_invocation(
        &self,
        settings: &Settings,
        local: &crate::local::policy::RunPolicy,
        args: &crate::local::tier::CodexTierArgs,
        system_prompt: &str,
        prompt: &str,
    ) -> Invocation {
        let mut inv = Invocation::default();
        let out = local
            .mcp_config
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| settings.state_dir())
            .join(format!("codex-{}.txt", uuid::Uuid::new_v4()));
        inv.arg("exec");
        inv.args.extend(args.args.iter().cloned());
        inv.arg("--output-last-message").arg(out.to_string_lossy());
        inv.output_file = Some(out);
        let instructions = match args.note.as_deref() {
            Some(n) => format!("{system_prompt}\n\n{n}"),
            None => system_prompt.to_string(),
        };
        inv.arg("-c").arg(format!(
            "developer_instructions={}",
            toml_string(&instructions)
        ));
        if settings.mcp.is_some() {
            match std::fs::read_to_string(&local.mcp_config)
                .ok()
                .and_then(|raw| serde_json::from_str::<LocalMcpFile>(&raw).ok())
            {
                Some(m) => {
                    let mut headers = format!(
                        "{}={}",
                        toml_string(MCP_TYPING_HEADER.0),
                        toml_string(MCP_TYPING_HEADER.1)
                    );
                    if let Some(h) = m.mandate_hash.as_deref() {
                        headers.push_str(&format!(
                            ",{}={}",
                            toml_string("X-Nubi-Mandate-Hash"),
                            toml_string(h)
                        ));
                    }
                    for c in [
                        format!("mcp_servers.nubi.url={}", toml_string(&m.url)),
                        format!(
                            "mcp_servers.nubi.bearer_token_env_var={}",
                            toml_string(crate::local::codex::NONCE_ENV)
                        ),
                        "mcp_servers.nubi.default_tools_approval_mode=\"approve\"".into(),
                        "mcp_servers.nubi.required=true".into(),
                        format!("mcp_servers.nubi.http_headers={{{headers}}}"),
                    ] {
                        inv.arg("-c").arg(c);
                    }
                    inv.env(crate::local::codex::NONCE_ENV, &m.nonce);
                }
                None => {
                    // No nonce file: no nubi server at all rather than the
                    // runtime's own token.
                    eprintln!("[nubi-agent] local run without its MCP config: no nubi tools");
                }
            }
        }
        for (k, v) in &args.env {
            inv.env(k, v);
        }
        if let Some(ref model) = settings.model {
            inv.arg("--model").arg(model);
        }
        inv.arg("-");
        inv.stdin = Some(prompt.to_string());
        inv
    }
}

/// The committed Codex proof record (D7).
fn proof() -> crate::local::proof::ProofFile {
    crate::local::proof::ProofFile::parse(crate::local::codex::PROOF)
}

/// OpenAI Codex CLI: `codex exec`.
pub struct Codex;

impl Harness for Codex {
    fn binary(&self) -> &'static str {
        "codex"
    }

    fn env_prefixes(&self) -> Vec<&'static str> {
        vec!["OPENAI_", "CODEX_"]
    }

    fn install_hint(&self) -> &'static str {
        "npm install -g @openai/codex"
    }

    fn memory_file(&self) -> &'static str {
        "AGENTS.md"
    }

    /// Only the mandate hash, for a local turn to copy (palm #93): a
    /// normal Codex run takes its server from `-c` flags, not a file.
    fn prepare(
        &self,
        settings: &Settings,
        _system_prompt: &str,
        mandate_hash: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut headers = serde_json::json!({});
        if let Some(h) = mandate_hash {
            headers["X-Nubi-Mandate-Hash"] = h.into();
        }
        let v = serde_json::json!({ "mcpServers": { "nubi": { "headers": headers } } });
        write_private(&Self::mandate_file(settings), &v.to_string())
    }

    // K-MULTIHARNESS WS-2: see crate::local::codex.

    fn local_tiers(&self, probe: &LocalProbe) -> Option<Vec<Tier>> {
        crate::local::codex::local_tiers(
            &proof(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            probe,
        )
    }

    fn has_local_mapping(&self) -> bool {
        crate::local::codex::has_mapping(&proof(), std::env::consts::OS)
    }

    fn local_probe(&self, bin: &Path) -> LocalProbe {
        crate::local::codex::probe(bin)
    }

    fn local_program(&self, resolved: &Path) -> PathBuf {
        crate::local::codex::native_binary(resolved)
    }

    fn cap_tier(&self, tier: Tier, workdir: &Path) -> Tier {
        crate::local::codex::cap_tier(tier, workdir, std::env::consts::OS)
    }

    fn config_self_test(&self, bin: &Path) -> Result<(), String> {
        crate::local::codex::strict_config_holds(&crate::local::codex::native_program(bin)?)
    }

    fn tier_args(&self, tier: Tier, ctx: &TierCtx) -> Option<TierArgs> {
        crate::local::codex::codex_args(tier, ctx).map(TierArgs::Codex)
    }

    fn login_probe(&self) -> Option<&'static [&'static str]> {
        Some(&["login", "status"])
    }

    fn login_state(&self, _ok: bool, out: &str) -> Option<bool> {
        crate::local::codex::login_state(out)
    }

    fn sandbox_probe(&self) -> Option<&'static [&'static str]> {
        Some(crate::local::codex::SANDBOX_PROBE)
    }

    fn self_test(&self, bin: &Path, _ctx: &TierCtx) -> Result<(), String> {
        crate::local::codex::self_test(bin, &proof(), std::env::consts::OS, std::env::consts::ARCH)
    }

    fn executed_binaries(&self, resolved: &Path) -> Result<Vec<PathBuf>, String> {
        crate::local::codex::executed_binaries(resolved)
    }

    /// The nonce stays in a 0600 file under the run's folder; the
    /// invocation hands it to Codex in [`crate::local::codex::NONCE_ENV`]
    /// (`bearer_token_env_var`), never in argv (M4).
    fn local_mcp(&self, mcp: &super::LocalMcp<'_>, run_dir: &Path) -> anyhow::Result<PathBuf> {
        let f = LocalMcpFile {
            url: mcp.url.to_string(),
            nonce: mcp.nonce.to_string(),
            mandate_hash: mcp.mandate_hash.map(str::to_string),
        };
        let path = run_dir.join("codex-mcp.json");
        write_private(&path, &serde_json::to_string(&f)?)?;
        Ok(path)
    }

    fn local_base_mcp_config(&self, settings: &Settings) -> Option<PathBuf> {
        Some(Self::mandate_file(settings))
    }

    // auth_mode: the default, a subscription (A3). Codex counts as an API
    // key only if nubi-agent itself put the key into the run's env and
    // `codex login status` said so; nubi-agent never does yet, and a
    // ChatGPT login beats OPENAI_API_KEY anyway. No api_key_tripwire
    // either: a member's Work is never started on Codex (D2-B).

    fn invocation(
        &self,
        settings: &Settings,
        system_prompt: &str,
        prompt: &str,
        _session: Option<&Session>,
    ) -> Invocation {
        if let Some(local) = settings.local_run.as_ref() {
            if let Some(TierArgs::Codex(args)) = local.harness_args.as_ref() {
                return self.local_invocation(settings, local, args, system_prompt, prompt);
            }
        }
        let mut inv = Invocation::default();
        // The answer goes to a file of its own; stdout also carries progress.
        let out = settings
            .state_dir()
            .join(format!("codex-{}.txt", uuid::Uuid::new_v4()));
        let _ = std::fs::create_dir_all(settings.state_dir());

        inv.arg("exec")
            // The workspace is a plain directory, not a git checkout.
            .arg("--skip-git-repo-check")
            .arg("--ephemeral")
            .arg("--output-last-message")
            .arg(out.to_string_lossy());
        inv.output_file = Some(out);

        // Added on top of Codex's own instructions, unlike AGENTS.md which
        // stays the agent's memory.
        inv.arg("-c").arg(format!(
            "developer_instructions={}",
            toml_string(system_prompt)
        ));

        if let Some(ref mcp) = settings.mcp {
            inv.arg("-c")
                .arg(format!("mcp_servers.nubi.url={}", toml_string(&mcp.url)))
                .arg("-c")
                .arg(format!(
                    "mcp_servers.nubi.bearer_token_env_var={}",
                    toml_string(MCP_TOKEN_ENV)
                ))
                // exec has nobody to ask, and without this it cancels every
                // nubi tool call as if the user had said no.
                .arg("-c")
                .arg("mcp_servers.nubi.default_tools_approval_mode=\"approve\"")
                // Otherwise the first turn can start before the server's tools
                // are listed, and the model never sees them.
                .arg("-c")
                .arg("mcp_servers.nubi.required=true")
                .arg("-c")
                .arg(format!(
                    "mcp_servers.nubi.http_headers={{{}={}}}",
                    toml_string(MCP_TYPING_HEADER.0),
                    toml_string(MCP_TYPING_HEADER.1)
                ));
            pass_mcp_token(settings, &mut inv);
        }

        if settings.skip_permissions {
            inv.arg("--dangerously-bypass-approvals-and-sandbox");
        }
        if let Some(ref model) = settings.model {
            inv.arg("--model").arg(model);
        }
        if let Some(ref url) = settings.llm_base_url {
            inv.arg("-c")
                .arg(format!("openai_base_url={}", toml_string(url)));
        }
        if let Some(ref key) = settings.llm_api_key {
            inv.env("CODEX_API_KEY", key);
        }

        // Read from stdin ("-") so a long room context never hits argv limits.
        inv.arg("-");
        inv.stdin = Some(prompt.to_string());
        inv
    }
}
