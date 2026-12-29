//! `nubi-agent service install|uninstall|status|logs|run|set` and
//! `nubi-agent detect` (K-LOCALAGENT P1). The desktop app calls these; a
//! power user can too. The token only ever comes in on stdin and goes to
//! the keychain; autostart entries carry `service run --name <name>` only.

use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};

use super::config::{self, ServiceConfig, CONFIG_VERSION};
use super::keychain::{self, Backend, Secret};
use super::tier::{Tier, DEFAULT_T2_ALLOW};
use super::workdir::{self, Workdir};

pub const HOSTED_ENGINE: &str = "https://api.nubi.chat";
/// A mention older than this is not run after the agent was offline (D7).
pub const STALE_AFTER_MS: u64 = 3600 * 1000;
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Log files kept in all: the live one and four rotated (`.1`..`.4`).
const LOG_KEEP: usize = 5;

#[derive(Parser)]
#[command(
    name = "nubi-agent service",
    bin_name = "nubi-agent service",
    about = "Run this agent in the background on your own computer (owner only)"
)]
struct ServiceArgs {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Install: reads the agent's token from stdin, keeps it in the
    /// keychain, resolves the harness and registers autostart
    Install {
        #[arg(long)]
        name: String,
        /// The person the agent answers (their agent id). Nobody else can
        /// make it run.
        #[arg(long)]
        owner: String,
        #[arg(long, default_value = HOSTED_ENGINE)]
        url: String,
        /// The nubi MCP server (default: derived from --url)
        #[arg(long)]
        mcp_url: Option<String>,
        /// Do not register a login item / unit (the desktop app registers
        /// its own through SMAppService)
        #[arg(long)]
        no_autostart: bool,
    },
    /// Stop, remove autostart, forget the token (revoke it in nubi too)
    Uninstall {
        #[arg(long)]
        name: String,
    },
    /// JSON: running or not, harness, keychain, tiers, integrity
    Status {
        #[arg(long)]
        name: String,
    },
    /// Print the end of the agent's log
    Logs {
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 200)]
        lines: usize,
    },
    /// Run the agent (what autostart starts)
    Run {
        #[arg(long)]
        name: String,
    },
    /// Change the laptop's own limits. Anything that widens them asks for
    /// Touch ID / the login password (macOS) or the agent's name typed in
    #[command(name = "set")]
    Set {
        #[arg(long)]
        name: String,
        /// The ceiling for this laptop: T0 (default) .. T3
        #[arg(long)]
        max_tier: Option<String>,
        /// Add a work folder (with --label)
        #[arg(long)]
        add_workdir: Option<PathBuf>,
        #[arg(long)]
        label: Option<String>,
        /// Remove a work folder by id
        #[arg(long)]
        remove_workdir: Option<String>,
        /// Replace the T2 shell allowlist (repeatable), e.g. "npm test:*"
        #[arg(long)]
        t2_allow: Vec<String>,
        /// Reset the T2 allowlist to the default
        #[arg(long)]
        t2_default: bool,
        /// After service.json was edited by hand: back to defaults (T0,
        /// default folder only)
        #[arg(long)]
        reset_security: bool,
    },
}

fn print_json(v: &serde_json::Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

/// `nubi-agent service ...`; returns the exit code.
pub async fn main(argv: Vec<std::ffi::OsString>) -> i32 {
    let args = ServiceArgs::parse_from(argv);
    let r = match args.cmd {
        Cmd::Install {
            name,
            owner,
            url,
            mcp_url,
            no_autostart,
        } => install(&name, &owner, &url, mcp_url, no_autostart).await,
        Cmd::Uninstall { name } => uninstall(&name),
        Cmd::Status { name } => {
            print_json(&status(&name).await);
            Ok(())
        }
        Cmd::Logs { name, lines } => logs(&name, lines),
        Cmd::Run { name } => run(&name).await,
        Cmd::Set {
            name,
            max_tier,
            add_workdir,
            label,
            remove_workdir,
            t2_allow,
            t2_default,
            reset_security,
        } => set(
            &name,
            SetChange {
                max_tier,
                add_workdir,
                label,
                remove_workdir,
                t2_allow,
                t2_default,
                reset_security,
            },
        ),
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("nubi-agent service: {e}");
            1
        }
    }
}

/// `nubi-agent detect [--json]`.
pub async fn detect_main() -> i32 {
    print_json(&serde_json::to_value(super::detect::detect().await).unwrap_or_default());
    0
}

fn check_name(name: &str) -> anyhow::Result<()> {
    if !config::is_valid_name(name) {
        anyhow::bail!("--name must be 1-48 of a-z, 0-9, - and _");
    }
    Ok(())
}

/// Same derivation as the CLI's `--mcp-url` default.
pub fn default_mcp_url(engine_url: &str) -> String {
    const HOSTED_MCP: &[(&str, &str)] = &[
        ("api.nubi.chat", "mcp.nubi.chat"),
        ("chat.nubi.chat", "mcp.nubi.chat"),
        ("chat.poimen.io", "mcp.poimen.io"),
    ];
    let (scheme, rest) = engine_url.split_once("://").unwrap_or(("http", engine_url));
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = authority.split(':').next().unwrap_or(authority);
    let host = if host.is_empty() { "localhost" } else { host };
    if let Some((_, mcp)) = HOSTED_MCP.iter().find(|(e, _)| *e == host) {
        return format!("{scheme}://{mcp}/mcp");
    }
    format!("{scheme}://{host}:8089/mcp")
}

fn read_token_stdin() -> anyhow::Result<String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let t = line.trim().to_string();
    if t.is_empty() {
        anyhow::bail!("no token on stdin (pipe it in; never pass it as an argument)");
    }
    Ok(t)
}

fn default_workdir(name: &str) -> anyhow::Result<Workdir> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("no home folder"))?;
    let path = home.join("nubi-agent").join(name);
    std::fs::create_dir_all(&path)?;
    let path =
        workdir::validate(&path, &home, &[config::state_root()]).map_err(anyhow::Error::msg)?;
    Ok(Workdir {
        id: "default".into(),
        label: format!("nubi-agent/{name}"),
        path,
    })
}

async fn install(
    name: &str,
    owner: &str,
    url: &str,
    mcp_url: Option<String>,
    no_autostart: bool,
) -> anyhow::Result<()> {
    check_name(name)?;
    if !crate::agent::is_room_id(owner) {
        anyhow::bail!("--owner is not an agent id");
    }
    let token = read_token_stdin()?;
    let nubi = crate::nubi::NubiClient::connect(url, &token).await?;
    let (path_env, _) = super::detect::login_path().await;
    let harness_path = super::detect::which("claude", &path_env)
        .ok_or_else(|| anyhow::anyhow!("Harness not found: install Claude Code and log in once"))?;
    let mut cfg = ServiceConfig {
        version: CONFIG_VERSION,
        name: name.to_string(),
        agent_id: nubi.agent_id().to_string(),
        owner: owner.to_string(),
        url: url.to_string(),
        harness: "claude".into(),
        harness_path,
        path_env,
        max_tier: Tier::T0,
        workdirs: vec![default_workdir(name)?],
        t2_allow: DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect(),
        secret_backend: Backend::File,
    };
    let secret = Secret {
        token,
        url: url.to_string(),
        mcp_url: mcp_url.unwrap_or_else(|| default_mcp_url(url)),
        agent_id: cfg.agent_id.clone(),
        space: nubi.space().to_string(),
        owner: owner.to_string(),
        settings_hash: cfg.security_hash(),
    };
    cfg.secret_backend = keychain::store(name, &secret)?;
    cfg.save()?;
    let autostart = if no_autostart {
        "skipped".to_string()
    } else {
        autostart::register(&cfg)?
    };
    print_json(&serde_json::json!({
        "ok": true,
        "name": name,
        "agent_id": cfg.agent_id,
        "secret": cfg.secret_backend.as_str(),
        "autostart": autostart,
        "max_tier": cfg.max_tier,
        "workdir": cfg.workdirs[0].path,
    }));
    Ok(())
}

fn uninstall(name: &str) -> anyhow::Result<()> {
    check_name(name)?;
    let removed = autostart::unregister(name);
    keychain::delete(name);
    let _ = std::fs::remove_file(config::config_path(name));
    let _ = std::fs::remove_file(config::last_alive_path(name));
    let _ = std::fs::remove_dir_all(config::agent_dir(name).join("plugin"));
    print_json(&serde_json::json!({
        "ok": true,
        "autostart_removed": removed,
        "note": "Work folders and logs are kept. Revoke the token in nubi (Agents) as well.",
    }));
    Ok(())
}

fn pid_path(name: &str) -> PathBuf {
    config::agent_dir(name).join("pid")
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks the process exists.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

pub async fn status(name: &str) -> serde_json::Value {
    let cfg = match ServiceConfig::load(name) {
        Ok(c) => c,
        Err(_) => return serde_json::json!({ "name": name, "state": "not_installed" }),
    };
    let running = std::fs::read_to_string(pid_path(name))
        .ok()
        .and_then(|p| p.trim().parse::<u32>().ok())
        .is_some_and(pid_alive);
    let harness_found = super::detect::which(
        cfg.harness_path
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("claude"),
        &cfg.harness_path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    )
    .is_some();
    let secret = keychain::load(name, cfg.secret_backend);
    let integrity_ok = secret
        .as_ref()
        .is_ok_and(|s| s.settings_hash == cfg.security_hash());
    let (remote_tier, remote_error) = match &secret {
        Ok(s) => {
            let nubi = crate::nubi::NubiClient::new(&s.url, &s.token, &s.space, &s.agent_id);
            match nubi.local_settings().await {
                Ok(r) => (r.and_then(|r| r.tier).and_then(|t| Tier::parse(&t)), None),
                Err(e) => (None, Some(e.to_string())),
            }
        }
        Err(_) => (None, None),
    };
    let max = if integrity_ok {
        cfg.max_tier
    } else {
        Tier::Chat
    };
    let state = if !harness_found || !integrity_ok || secret.is_err() {
        "error"
    } else if running {
        "running"
    } else {
        "stopped"
    };
    serde_json::json!({
        "name": name,
        "state": state,
        "agent_id": cfg.agent_id,
        "owner": cfg.owner,
        "harness": cfg.harness,
        "harness_path": cfg.harness_path,
        "harness_found": harness_found,
        "secret": cfg.secret_backend.as_str(),
        "secret_ok": secret.is_ok(),
        "secret_warning": (cfg.secret_backend == Backend::File)
            .then_some("token kept in a 0600 file, not the OS keychain"),
        "integrity_ok": integrity_ok,
        "max_tier": max,
        "remote_tier": remote_tier,
        "remote_error": remote_error,
        "clamped": remote_tier.is_some_and(|r| r > max),
        "os_auth": if cfg!(target_os = "macos") { "local_authentication" } else { "typed_name" },
        "requires_approval": serde_json::Value::Null,
        "workdirs": cfg.workdirs,
        "t2_allow": cfg.t2_allow,
        "last_alive_ms": config::read_last_alive(name),
        "log": config::log_path(name),
        "harnesses": super::detect::detect().await.harnesses,
    })
}

fn logs(name: &str, lines: usize) -> anyhow::Result<()> {
    check_name(name)?;
    let mut s = String::new();
    std::fs::File::open(config::log_path(name))?.read_to_string(&mut s)?;
    let all: Vec<&str> = s.lines().collect();
    for l in &all[all.len().saturating_sub(lines)..] {
        println!("{l}");
    }
    Ok(())
}

pub struct SetChange {
    pub max_tier: Option<String>,
    pub add_workdir: Option<PathBuf>,
    pub label: Option<String>,
    pub remove_workdir: Option<String>,
    pub t2_allow: Vec<String>,
    pub t2_default: bool,
    pub reset_security: bool,
}

/// Apply `ch` to `cfg`; returns whether it widened anything.
pub fn apply_change(cfg: &mut ServiceConfig, ch: &SetChange, home: &Path) -> anyhow::Result<bool> {
    let mut widened = false;
    if ch.reset_security {
        cfg.max_tier = Tier::T0;
        cfg.workdirs.truncate(1);
        cfg.t2_allow = DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect();
        // Re-signing whatever the file holds now is a decision: ask
        widened = true;
    }
    if let Some(ref t) = ch.max_tier {
        let t = Tier::parse(t)
            .filter(|t| *t != Tier::Chat)
            .ok_or_else(|| anyhow::anyhow!("--max-tier must be T0..T3"))?;
        widened |= t > cfg.max_tier;
        cfg.max_tier = t;
    }
    if let Some(ref p) = ch.add_workdir {
        let label = ch
            .label
            .clone()
            .ok_or_else(|| anyhow::anyhow!("--add-workdir needs --label"))?;
        let path =
            workdir::validate(p, home, &[config::state_root()]).map_err(anyhow::Error::msg)?;
        let id = format!(
            "wd-{}",
            &hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                path.to_string_lossy().as_bytes()
            ))[..10]
        );
        cfg.workdirs.retain(|w| w.id != id);
        cfg.workdirs.push(Workdir { id, label, path });
        widened = true;
    }
    if let Some(ref id) = ch.remove_workdir {
        if id == "default" {
            anyhow::bail!("the default folder stays");
        }
        cfg.workdirs.retain(|w| &w.id != id);
    }
    if ch.t2_default {
        let new: Vec<String> = DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect();
        widened |= new.iter().any(|p| !cfg.t2_allow.contains(p));
        cfg.t2_allow = new;
    }
    if !ch.t2_allow.is_empty() {
        if let Some(bad) = ch
            .t2_allow
            .iter()
            .find(|p| !super::tier::is_safe_bash_pattern(p))
        {
            anyhow::bail!("not a usable T2 pattern: {bad:?}");
        }
        widened |= ch.t2_allow.iter().any(|p| !cfg.t2_allow.contains(p));
        cfg.t2_allow = ch.t2_allow.clone();
    }
    Ok(widened)
}

fn set(name: &str, ch: SetChange) -> anyhow::Result<()> {
    check_name(name)?;
    let mut cfg = ServiceConfig::load(name)?;
    let mut secret = keychain::load(name, cfg.secret_backend)?;
    if secret.settings_hash != cfg.security_hash() && !ch.reset_security {
        anyhow::bail!("service.json was changed outside nubi-agent; run `set --reset-security`");
    }
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("no home folder"))?;
    let widened = apply_change(&mut cfg, &ch, &home)?;
    if widened {
        super::osauth::confirm(
            name,
            &format!(
                "allow the nubi agent \"{name}\" to do more on this computer (ceiling {})",
                cfg.max_tier
            ),
        )?;
    }
    secret.settings_hash = cfg.security_hash();
    cfg.save()?;
    keychain::store(name, &secret)?;
    print_json(&serde_json::json!({
        "ok": true,
        "max_tier": cfg.max_tier,
        "workdirs": cfg.workdirs,
        "t2_allow": cfg.t2_allow,
    }));
    Ok(())
}

/// `2026-12-29 10:04 UTC`.
pub fn utc_label(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86400) as i64;
    let (h, m) = ((secs % 86400) / 3600, (secs % 3600) / 60);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02} UTC")
}

/// Send stderr (and stdout) to the agent's log, rotated at 5 MB, 5 kept.
#[cfg(unix)]
fn log_to_file(name: &str) {
    use std::os::unix::io::AsRawFd;
    let path = config::log_path(name);
    let open = |path: &Path| -> Option<std::fs::File> {
        let _ = std::fs::create_dir_all(path.parent()?);
        let mut o = std::fs::OpenOptions::new();
        o.create(true).append(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        o.open(path).ok()
    };
    let redirect = |f: &std::fs::File| {
        // SAFETY: dup2 onto our own stdout/stderr descriptors.
        unsafe {
            libc::dup2(f.as_raw_fd(), 1);
            libc::dup2(f.as_raw_fd(), 2);
        }
    };
    if let Some(f) = open(&path) {
        redirect(&f);
    }
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
        if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > LOG_MAX_BYTES {
            rotate(&path);
            if let Some(f) = open(&path) {
                redirect(&f);
            }
        }
    });
}

#[cfg(not(unix))]
fn log_to_file(_name: &str) {}

pub fn rotate(path: &Path) {
    let nth = |i: usize| PathBuf::from(format!("{}.{i}", path.display()));
    let _ = std::fs::remove_file(nth(LOG_KEEP - 1));
    for i in (1..LOG_KEEP - 1).rev() {
        let _ = std::fs::rename(nth(i), nth(i + 1));
    }
    let _ = std::fs::rename(path, nth(1));
}

/// Read the secret, waiting for a Secret Service that is not up yet at
/// login (M3).
async fn load_secret(name: &str, backend: Backend) -> anyhow::Result<Secret> {
    let mut wait = std::time::Duration::from_secs(2);
    let mut tries = 0;
    loop {
        match keychain::load(name, backend) {
            Ok(s) => return Ok(s),
            Err(e) if backend == Backend::SecretService && tries < 10 => {
                eprintln!(
                    "[nubi-agent] secret not readable yet ({e}); retrying in {}s",
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(std::time::Duration::from_secs(30));
                tries += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The agent's skills (written by nubi-agent into its own workspace) as a
/// Claude Code plugin, so they load without being in the work folder (X5).
fn plugin_dir(name: &str, agent_id: &str) -> Option<PathBuf> {
    let ws = dirs::home_dir()?.join(".nubi-agents").join(agent_id);
    let skills = ws.join(".claude").join("skills");
    std::fs::create_dir_all(&skills).ok()?;
    let dir = config::agent_dir(name).join("plugin");
    std::fs::create_dir_all(dir.join(".claude-plugin")).ok()?;
    std::fs::write(
        dir.join(".claude-plugin").join("plugin.json"),
        r#"{"name":"nubi-agent","description":"Skills from this agent's nubi mandate"}"#,
    )
    .ok()?;
    let link = dir.join("skills");
    #[cfg(unix)]
    {
        if std::fs::read_link(&link).ok().as_deref() != Some(skills.as_path()) {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&skills, &link).ok()?;
        }
        Some(dir)
    }
    #[cfg(not(unix))]
    {
        let _ = link;
        None
    }
}

async fn run(name: &str) -> anyhow::Result<()> {
    check_name(name)?;
    let cfg = ServiceConfig::load(name)?;
    // launchd and systemd start with almost no PATH (H3). Set first, before
    // this process starts any thread of its own.
    let mut path = cfg
        .harness_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !cfg.path_env.is_empty() {
        path.push(if cfg!(windows) { ';' } else { ':' });
        path.push_str(&cfg.path_env);
    }
    std::env::set_var("PATH", path);
    log_to_file(name);
    let secret = load_secret(name, cfg.secret_backend).await?;
    let integrity_ok = secret.settings_hash == cfg.security_hash();
    if !integrity_ok {
        eprintln!(
            "[nubi-agent] service.json does not match its keychain hash: running at Chat only"
        );
    }
    if !cfg.harness_path.is_file() {
        anyhow::bail!(
            "Harness not found at {} (run detect again)",
            cfg.harness_path.display()
        );
    }
    let _ = std::fs::write(pid_path(name), std::process::id().to_string());

    let nubi = crate::nubi::NubiClient::connect(&secret.url, &secret.token).await?;
    if nubi.agent_id() != secret.agent_id {
        anyhow::bail!("the token belongs to another agent than the one installed");
    }
    let agent_id = nubi.agent_id().to_string();
    let proxy = super::proxy::Proxy::start(&secret.mcp_url, &secret.token).await?;

    let now = now_ms();
    let last_alive = config::read_last_alive(name);
    let since = config::catch_up_since(last_alive, now);
    config::write_last_alive(name, now);
    let n2 = name.to_string();
    tokio::spawn(async move {
        let mut t = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            t.tick().await;
            config::write_last_alive(&n2, now_ms());
        }
    });

    let runs_dir = crate::harness::Settings {
        agent_id: agent_id.clone(),
        ..Default::default()
    }
    .state_dir();
    let attachments = dirs::home_dir().map(|h| {
        h.join(".nubi-agents")
            .join(&agent_id)
            .join(".nubi")
            .join("attachments")
    });
    if let Some(ref a) = attachments {
        let _ = std::fs::create_dir_all(a);
    }
    let local = super::policy::LocalAgent::new(
        cfg.clone(),
        agent_id.clone(),
        secret.owner.clone(),
        integrity_ok,
        proxy.clone(),
        nubi.clone(),
        runs_dir,
        plugin_dir(name, &agent_id),
        attachments,
    );
    eprintln!(
        "[nubi-agent] local agent {name}: {local:?}, catching up from {}",
        utc_label(since)
    );

    let config = crate::AgentConfig {
        agent_id,
        owner: Some(secret.owner.clone()),
        stale_after_ms: Some(STALE_AFTER_MS),
        offline_since_ms: last_alive,
        answer_since_ms: Some(since),
        answer_since_all_rooms: false,
        skip_permissions: false,
        live_sessions: false,
        mcp_url: Some(proxy.url()),
        harness: crate::harness::HarnessKind::Claude,
        llm_effort: Some("medium".into()),
        local: Some(Arc::new(local)),
        ..Default::default()
    };
    let mut agent = crate::Agent::connect(nubi, config).await;
    tokio::select! {
        r = agent.run() => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

/// Login items / units. Pure text builders are tested everywhere; the
/// calls that load them run on their own OS only.
pub mod autostart {
    use super::*;

    pub fn label(name: &str) -> String {
        format!("chat.nubi.agent.{name}")
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    /// macOS LaunchAgent (CLI path; the desktop app uses SMAppService with
    /// a static plist that also runs `service run --name`).
    pub fn launchd_plist(name: &str, exe: &Path, path_env: &str, log: &Path) -> String {
        let e = |s: &str| xml_escape(s);
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>service</string>
    <string>run</string>
    <string>--name</string>
    <string>{name}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{path}</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ProcessType</key><string>Background</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
            label = e(&label(name)),
            exe = e(&exe.to_string_lossy()),
            name = e(name),
            path = e(path_env),
            log = e(&format!("{}.launchd", log.display())),
        )
    }

    fn systemd_quote(s: &str) -> String {
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%")
        )
    }

    pub fn systemd_unit(name: &str, exe: &Path, path_env: &str) -> String {
        format!(
            "[Unit]\nDescription=nubi agent {name}\nAfter=network-online.target\n\n\
             [Service]\nExecStart={exe} service run --name {name}\nRestart=on-failure\nRestartSec=10\n\
             Environment={path}\n\n[Install]\nWantedBy=default.target\n",
            exe = systemd_quote(&exe.to_string_lossy()),
            path = systemd_quote(&format!("PATH={path_env}")),
        )
    }

    pub fn xdg_desktop(name: &str, exe: &Path) -> String {
        format!(
            "[Desktop Entry]\nType=Application\nName=nubi agent {name}\nExec=\"{}\" service run --name {name}\nX-GNOME-Autostart-enabled=true\nNoDisplay=true\n",
            exe.display()
        )
    }

    /// Windows (P3): Task Scheduler at logon.
    pub fn schtasks_args(name: &str, exe: &Path) -> Vec<String> {
        vec![
            "/Create".into(),
            "/F".into(),
            "/SC".into(),
            "ONLOGON".into(),
            "/RL".into(),
            "LIMITED".into(),
            "/TN".into(),
            format!("nubi-agent-{name}"),
            "/TR".into(),
            format!("\"{}\" service run --name {name}", exe.display()),
        ]
    }

    fn run_cmd(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
        let out = std::process::Command::new(cmd).args(args).output()?;
        if !out.status.success() {
            anyhow::bail!(
                "{cmd} {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn plist_path(name: &str) -> Option<PathBuf> {
        Some(
            dirs::home_dir()?
                .join("Library/LaunchAgents")
                .join(format!("{}.plist", label(name))),
        )
    }

    fn unit_path(name: &str) -> Option<PathBuf> {
        Some(
            dirs::config_dir()?
                .join("systemd/user")
                .join(format!("nubi-agent-{name}.service")),
        )
    }

    fn xdg_path(name: &str) -> Option<PathBuf> {
        Some(
            dirs::config_dir()?
                .join("autostart")
                .join(format!("nubi-agent-{name}.desktop")),
        )
    }

    /// Register and start; returns which kind.
    pub fn register(cfg: &ServiceConfig) -> anyhow::Result<String> {
        let exe = std::env::current_exe()?;
        if cfg!(target_os = "macos") {
            let p = plist_path(&cfg.name).ok_or_else(|| anyhow::anyhow!("no home"))?;
            std::fs::create_dir_all(p.parent().unwrap_or(Path::new(".")))?;
            std::fs::write(
                &p,
                launchd_plist(&cfg.name, &exe, &cfg.path_env, &config::log_path(&cfg.name)),
            )?;
            let uid = std::env::var("UID")
                .ok()
                .or_else(|| {
                    std::process::Command::new("id")
                        .arg("-u")
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                })
                .unwrap_or_default();
            let domain = format!("gui/{uid}");
            let _ = run_cmd(
                "launchctl",
                &["bootout", &format!("{domain}/{}", label(&cfg.name))],
            );
            run_cmd("launchctl", &["bootstrap", &domain, &p.to_string_lossy()])?;
            return Ok("launchd".into());
        }
        if cfg!(windows) {
            let args = schtasks_args(&cfg.name, &exe);
            let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            run_cmd("schtasks", &a)?;
            return Ok("task_scheduler".into());
        }
        let unit = unit_path(&cfg.name).ok_or_else(|| anyhow::anyhow!("no config dir"))?;
        std::fs::create_dir_all(unit.parent().unwrap_or(Path::new(".")))?;
        std::fs::write(&unit, systemd_unit(&cfg.name, &exe, &cfg.path_env))?;
        let unit_name = format!("nubi-agent-{}.service", cfg.name);
        if run_cmd("systemctl", &["--user", "daemon-reload"]).is_ok()
            && run_cmd("systemctl", &["--user", "enable", "--now", &unit_name]).is_ok()
        {
            return Ok("systemd".into());
        }
        let _ = std::fs::remove_file(&unit);
        let x = xdg_path(&cfg.name).ok_or_else(|| anyhow::anyhow!("no config dir"))?;
        std::fs::create_dir_all(x.parent().unwrap_or(Path::new(".")))?;
        std::fs::write(&x, xdg_desktop(&cfg.name, &exe))?;
        Ok("xdg_autostart".into())
    }

    /// Stop and remove whatever was registered; true if anything was.
    pub fn unregister(name: &str) -> bool {
        let mut any = false;
        if let Some(p) = plist_path(name).filter(|p| p.exists()) {
            let uid = std::process::Command::new("id")
                .arg("-u")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let _ = run_cmd(
                "launchctl",
                &["bootout", &format!("gui/{uid}/{}", label(name))],
            );
            any |= std::fs::remove_file(p).is_ok();
        }
        if let Some(u) = unit_path(name).filter(|p| p.exists()) {
            let _ = run_cmd(
                "systemctl",
                &[
                    "--user",
                    "disable",
                    "--now",
                    &format!("nubi-agent-{name}.service"),
                ],
            );
            any |= std::fs::remove_file(u).is_ok();
            let _ = run_cmd("systemctl", &["--user", "daemon-reload"]);
        }
        if let Some(x) = xdg_path(name).filter(|p| p.exists()) {
            any |= std::fs::remove_file(x).is_ok();
        }
        if cfg!(windows) {
            any |= run_cmd(
                "schtasks",
                &["/Delete", "/F", "/TN", &format!("nubi-agent-{name}")],
            )
            .is_ok();
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::autostart::*;
    use super::*;

    #[test]
    fn autostart_entries_carry_no_token_only_the_name() {
        let exe = Path::new("/Applications/Nubi.app/Contents/MacOS/nubi-agent");
        let p = launchd_plist(
            "laptop",
            exe,
            "/opt/homebrew/bin:/usr/bin",
            Path::new("/l/agent.log"),
        );
        assert!(p.contains("<string>service</string>") && p.contains("<string>laptop</string>"));
        assert!(p.contains("/opt/homebrew/bin:/usr/bin"));
        assert!(!p.to_lowercase().contains("token"));
        let u = systemd_unit(
            "laptop",
            Path::new("/usr/bin/nubi agent"),
            "/home/u/.nvm/bin:/usr/bin",
        );
        assert!(u.contains("ExecStart=\"/usr/bin/nubi agent\" service run --name laptop"));
        assert!(u.contains("Environment=\"PATH=/home/u/.nvm/bin:/usr/bin\""));
        assert!(!u.to_lowercase().contains("token"));
        let s = schtasks_args("laptop", Path::new("C:\\nubi\\nubi-agent.exe"));
        assert!(s.contains(&"ONLOGON".to_string()));
    }

    #[test]
    fn plist_values_are_escaped() {
        let p = launchd_plist("x", Path::new("/a&b/<c>"), "/p", Path::new("/l"));
        assert!(p.contains("/a&amp;b/&lt;c&gt;"));
    }

    #[test]
    fn utc_labels() {
        assert_eq!(utc_label(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_label(1_798_541_106_000), "2026-12-29 10:45 UTC");
    }

    #[test]
    fn log_rotation_keeps_five() {
        let d = std::env::temp_dir().join(format!("nubi-rot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("a.log");
        for i in 0..7 {
            std::fs::write(&p, format!("{i}")).unwrap();
            rotate(&p);
        }
        let n = std::fs::read_dir(&d).unwrap().count();
        assert_eq!(n, LOG_KEEP - 1);
        assert_eq!(std::fs::read_to_string(d.join("a.log.1")).unwrap(), "6");
    }

    fn cfg(home: &Path) -> ServiceConfig {
        ServiceConfig {
            version: CONFIG_VERSION,
            name: "laptop".into(),
            agent_id: "a".into(),
            owner: "o".into(),
            url: HOSTED_ENGINE.into(),
            harness: "claude".into(),
            harness_path: "/usr/bin/claude".into(),
            path_env: "/usr/bin".into(),
            max_tier: Tier::T0,
            workdirs: vec![Workdir {
                id: "default".into(),
                label: "d".into(),
                path: home.join("d"),
            }],
            t2_allow: DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect(),
            secret_backend: Backend::File,
        }
    }

    fn none() -> SetChange {
        SetChange {
            max_tier: None,
            add_workdir: None,
            label: None,
            remove_workdir: None,
            t2_allow: vec![],
            t2_default: false,
            reset_security: false,
        }
    }

    #[test]
    fn widening_needs_auth_narrowing_does_not() {
        let home = std::env::temp_dir().join(format!("nubi-set-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join("proj")).unwrap();
        let mut c = cfg(&home);
        assert!(apply_change(
            &mut c,
            &SetChange {
                max_tier: Some("T2".into()),
                ..none()
            },
            &home
        )
        .unwrap());
        assert!(!apply_change(
            &mut c,
            &SetChange {
                max_tier: Some("T1".into()),
                ..none()
            },
            &home
        )
        .unwrap());
        assert!(apply_change(
            &mut c,
            &SetChange {
                add_workdir: Some(home.join("proj")),
                label: Some("p".into()),
                ..none()
            },
            &home
        )
        .unwrap());
        assert!(apply_change(
            &mut c,
            &SetChange {
                add_workdir: Some(home.join(".ssh")),
                label: Some("p".into()),
                ..none()
            },
            &home
        )
        .is_err());
        assert!(apply_change(
            &mut c,
            &SetChange {
                t2_allow: vec!["curl:*".into()],
                ..none()
            },
            &home
        )
        .unwrap());
        assert!(apply_change(
            &mut c,
            &SetChange {
                t2_allow: vec!["*".into()],
                ..none()
            },
            &home
        )
        .is_err());
        assert!(apply_change(
            &mut c,
            &SetChange {
                max_tier: Some("Chat".into()),
                ..none()
            },
            &home
        )
        .is_err());
    }

    #[test]
    fn mcp_url_follows_the_engine() {
        assert_eq!(
            default_mcp_url("https://api.nubi.chat"),
            "https://mcp.nubi.chat/mcp"
        );
        assert_eq!(
            default_mcp_url("http://localhost:8080"),
            "http://localhost:8089/mcp"
        );
    }
}
