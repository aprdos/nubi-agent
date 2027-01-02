//! `nubi-agent service install|uninstall|stop|start|status|logs|run|set` and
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
#[cfg(unix)]
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Log files kept in all: the live one and four rotated (`.1`..`.4`).
const LOG_KEEP: usize = 5;
/// last-alive is first written this long after start (durian L6).
const CATCH_UP_GRACE_SECS: u64 = 300;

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
        /// The coding CLI the agent runs (K-MULTIHARNESS): `claude`, or
        /// with LOCAL_MULTI_HARNESS on a CLI with a proven tier mapping
        /// (`codex`), pinned to the binary found now (D5)
        #[arg(long, default_value = "claude")]
        harness: String,
        /// The agent's name in nubi (K-MULTILOCAL B3): a label for the
        /// desktop list and the OS prompt, not signed
        #[arg(long)]
        display_name: Option<String>,
        /// The space the agent belongs to (label, not signed)
        #[arg(long)]
        space_id: Option<String>,
        /// The space's name (label, not signed)
        #[arg(long)]
        space_name: Option<String>,
    },
    /// Stop, remove autostart, forget the token (revoke it in nubi too)
    Uninstall {
        #[arg(long)]
        name: String,
    },
    /// Pause: stop the agent on this computer and keep it off (also after
    /// a restart) until `service start`. Keeps its token, settings and
    /// autostart entry; the agent stays in nubi
    Stop {
        #[arg(long)]
        name: String,
    },
    /// Resume an agent paused with `service stop`: the same agent again
    Start {
        #[arg(long)]
        name: String,
    },
    /// JSON: running or not, harness, keychain, tiers, integrity
    Status {
        #[arg(long)]
        name: String,
        /// Also run `detect` (a login shell and a probe per CLI: slower)
        #[arg(long)]
        harnesses: bool,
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
        /// Replace T2's exact shell commands (repeatable), e.g. "git status".
        /// No wildcards; git options that write or read elsewhere are refused
        #[arg(long)]
        t2_allow: Vec<String>,
        /// Reset T2's commands to the default (read-only git)
        #[arg(long)]
        t2_default: bool,
        /// Replace the commands that RUN CODE FROM THE WORK FOLDER at T2
        /// (repeatable), e.g. "npm test:*". Off unless set here
        #[arg(long)]
        t2_run_code: Vec<String>,
        /// Allow no command that runs code from the work folder
        #[arg(long)]
        t2_run_code_clear: bool,
        /// After service.json was edited by hand: every security field back
        /// to its default (T0, default folder only, default T2 commands, no
        /// code-running commands, harness found again)
        #[arg(long)]
        reset_security: bool,
        /// Turns that may run at once across rooms, 1..4 (default 1). No
        /// confirmation: it changes how many run together, not what they
        /// may do. Applies from the next turn, without a restart
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=4))]
        parallel_turns: Option<u8>,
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
            harness,
            display_name,
            space_id,
            space_name,
        } => {
            install(
                &name,
                &owner,
                &url,
                mcp_url,
                no_autostart,
                &harness,
                Labels {
                    display_name,
                    space_id,
                    space_name,
                },
            )
            .await
        }
        Cmd::Uninstall { name } => uninstall(&name),
        Cmd::Stop { name } => stop(&name),
        Cmd::Start { name } => start(&name),
        Cmd::Status { name, harnesses } => {
            print_json(&status(&name, harnesses).await);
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
            t2_run_code,
            t2_run_code_clear,
            reset_security,
            parallel_turns,
        } => set(
            &name,
            SetChange {
                max_tier,
                add_workdir,
                label,
                remove_workdir,
                t2_allow,
                t2_default,
                t2_run_code,
                t2_run_code_clear,
                reset_security,
                parallel_turns,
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

/// The CLI `harness` names, found on `path_env` and, other than Claude
/// Code, checked and pinned now (D5, N1): a proven tier mapping, the
/// rollout flag, the files it executes, and its self-test (D3/D9). What a
/// later turn compares against; only a new setup (OS-confirmed) re-pins.
pub fn find_and_pin(
    harness: &str,
    path_env: &str,
) -> anyhow::Result<(PathBuf, Option<Vec<super::pin::PinnedBin>>)> {
    use crate::harness::HarnessKind;
    let kind = config::harness_kind(harness)
        .ok_or_else(|| anyhow::anyhow!("unknown harness {harness:?}"))?;
    let h = kind.harness();
    let path = super::detect::which(h.binary(), path_env).ok_or_else(|| {
        anyhow::anyhow!("Harness not found: install {} and log in once", h.binary())
    })?;
    if kind == HarnessKind::Claude {
        return Ok((path, None));
    }
    if !config::multi_harness_enabled() {
        anyhow::bail!(
            "{} as a local agent is not enabled (LOCAL_MULTI_HARNESS)",
            h.binary()
        );
    }
    if !h.has_local_mapping() {
        anyhow::bail!("{} can't run as a local agent yet", h.binary());
    }
    // Pinned first, then the self-test, then the pinned files checked again
    // (rv-ws2 L3): a swap between the two is caught, never pinned untested.
    let files = h.executed_binaries(&path).map_err(anyhow::Error::msg)?;
    let pin = super::pin::pin(&files).map_err(anyhow::Error::msg)?;
    h.self_test(&path, &super::tier::TierCtx::default())
        .map_err(anyhow::Error::msg)?;
    let now = h.executed_binaries(&path).map_err(anyhow::Error::msg)?;
    super::pin::PinCache::default()
        .verify(&pin, &now)
        .map_err(|e| anyhow::anyhow!("{} changed during setup: {e}", h.binary()))?;
    if h.local_tiers(&h.local_probe(&path)).is_none() {
        anyhow::bail!(
            "{} {}: this version is not proven to hold any tier here",
            h.binary(),
            path.display()
        );
    }
    Ok((path, Some(pin)))
}

/// `service install`'s labels (K-MULTILOCAL B3, M4a): shown only.
#[derive(Default)]
struct Labels {
    display_name: Option<String>,
    space_id: Option<String>,
    space_name: Option<String>,
}

/// A label as stored: control characters (newlines too) dropped, trimmed,
/// at most 200 characters; empty = none.
fn clean_label(v: Option<String>) -> Option<String> {
    let v: String = v?.chars().filter(|c| !c.is_control()).take(200).collect();
    let v = v.trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// Most characters of the display name in the OS prompt (N5).
const PROMPT_NAME_MAX: usize = 40;

/// How the OS prompt names the agent (doc b0la N5): one line,
/// `"<display_name>" (<name>)`, the display name cleaned and cut to 40
/// characters. It is not signed and another process of the same user can
/// change it, so the real slot name always follows in brackets. Without
/// one: `"<name>"` as before.
fn prompt_agent(name: &str, display_name: Option<&str>) -> String {
    let shown: String = display_name
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown = shown.replace('"', "'");
    if shown.is_empty() {
        return format!("\"{name}\"");
    }
    let cut = if shown.chars().count() > PROMPT_NAME_MAX {
        let head: String = shown.chars().take(PROMPT_NAME_MAX - 1).collect();
        format!("{}…", head.trim_end())
    } else {
        shown
    };
    format!("\"{cut}\" ({name})")
}

/// Another installed name on this computer that already runs `agent_id`
/// (K-MULTILOCAL M3, layer 2): one agent never runs in two slots, they
/// would answer twice and share `~/.nubi-agents/<agent_id>`. Only names
/// that are really installed count (N4): `installed` says so (their secret
/// is stored, or they run); a service.json left by an old uninstall does
/// not block.
fn installed_elsewhere(
    agents_root: &std::path::Path,
    own: &str,
    agent_id: &str,
    installed: impl Fn(&str, &ServiceConfig) -> bool,
) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(agents_root)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n != own && config::is_valid_name(n))
        .collect();
    names.sort();
    names.into_iter().find(|n| {
        ServiceConfig::load_from(&agents_root.join(n).join("service.json"))
            .is_ok_and(|c| c.agent_id == agent_id && installed(n, &c))
    })
}

/// Labels for an install: each flag given wins; one left out keeps the
/// value of the previous install of the same agent (`old`).
fn keep_labels(new: Labels, old: Option<&ServiceConfig>) -> Labels {
    let Some(old) = old else { return new };
    Labels {
        display_name: new.display_name.or_else(|| old.display_name.clone()),
        space_id: new.space_id.or_else(|| old.space_id.clone()),
        space_name: new.space_name.or_else(|| old.space_name.clone()),
    }
}

/// Whether name `n` is installed: its secret is stored where its
/// service.json says, it runs, or its autostart entry is registered (a
/// locked Linux keyring reads as "not stored", durian rv-b3 L1).
fn is_installed(n: &str, cfg: &ServiceConfig) -> bool {
    keychain::exists(n, cfg.secret_backend)
        || running_pid(n).is_some()
        || autostart::is_registered(n)
}

async fn install(
    name: &str,
    owner: &str,
    url: &str,
    mcp_url: Option<String>,
    no_autostart: bool,
    harness: &str,
    labels: Labels,
) -> anyhow::Result<()> {
    check_name(name)?;
    if !crate::agent::is_room_id(owner) {
        anyhow::bail!("--owner is not an agent id");
    }
    let (path_env, _) = super::detect::login_path().await;
    // Checked before the token is read: nothing is stored for a CLI that
    // cannot run.
    let (harness_path, harness_pin) = {
        let (h, p) = (harness.to_string(), path_env.clone());
        tokio::task::spawn_blocking(move || find_and_pin(&h, &p)).await??
    };
    let token = read_token_stdin()?;
    let nubi = crate::nubi::NubiClient::connect(url, &token).await?;
    // Before anything is stored (M3): the same agent in another slot
    let agent_id = nubi.agent_id().to_string();
    let root = config::state_root().join("agents");
    let other = {
        let (n, a) = (name.to_string(), agent_id.clone());
        tokio::task::spawn_blocking(move || installed_elsewhere(&root, &n, &a, is_installed))
            .await?
    };
    if let Some(other) = other {
        anyhow::bail!(
            "agent {agent_id} already runs on this computer as \"{other}\": turn that one off first"
        );
    }
    if config::harness_kind(harness) == Some(crate::harness::HarnessKind::Claude) {
        // e2e F1: an old CLI would install fine and fail on the first request
        super::detect::claude_supported(&harness_path, &path_env)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
    }
    // A reinstall of the same agent without label flags (desktop flag off,
    // older app) keeps the labels it had (durian rv-b3 L2)
    let labels = {
        let old = ServiceConfig::load(name)
            .ok()
            .filter(|c| c.agent_id == agent_id);
        keep_labels(labels, old.as_ref())
    };
    let mut cfg = ServiceConfig {
        version: CONFIG_VERSION,
        name: name.to_string(),
        agent_id: nubi.agent_id().to_string(),
        owner: owner.to_string(),
        url: url.to_string(),
        harness: harness.to_string(),
        harness_path,
        path_env,
        max_tier: Tier::T0,
        workdirs: vec![default_workdir(name)?],
        t2_allow: DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect(),
        t2_run_code: Vec::new(),
        secret_backend: keychain::preferred(),
        harness_pin,
        max_parallel_turns: None,
        display_name: clean_label(labels.display_name),
        space_id: clean_label(labels.space_id),
        space_name: clean_label(labels.space_name),
    };
    let _lock = settings_lock(name)?;
    let mut secret = Secret {
        token,
        url: url.to_string(),
        mcp_url: mcp_url.unwrap_or_else(|| default_mcp_url(url)),
        agent_id: cfg.agent_id.clone(),
        space: nubi.space().to_string(),
        owner: owner.to_string(),
        settings_hash: cfg.security_hash(),
    };
    store_signed(name, &mut cfg, &mut secret)?;
    cfg.save()?;
    // A new setup runs: a pause of the old one ends here.
    clear_paused(name);
    // A service already running under this name keeps its old token and
    // limits otherwise (durian L9). It exits non-zero, so launchd
    // (KeepAlive SuccessfulExit=false) and systemd (on-failure) start the
    // new install even when nothing below registers it (round 3 M5).
    let was_running = stop_running(name, true);
    let autostart = if no_autostart {
        "skipped".to_string()
    } else {
        autostart::register(&cfg)?
    };
    // xdg autostart has no supervisor: start the new install ourselves.
    if was_running && autostart == "xdg_autostart" {
        spawn_detached(name)?;
    }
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
    // Not while an install or `set` is writing (round 4 L8).
    let _settings = settings_lock(name)?;
    let removed = autostart::unregister(name);
    // Also a run the desktop app started itself (durian L9).
    stop_running(name, false);
    let _ = std::fs::remove_file(pid_path(name));
    keychain::delete(name);
    let _ = std::fs::remove_file(config::config_path(name));
    let _ = std::fs::remove_file(config::last_alive_path(name));
    let _ = std::fs::remove_dir_all(config::agent_dir(name).join("plugin"));
    clear_paused(name);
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

/// Written by `service stop`, removed by `service start`, uninstall and a
/// new install. While it exists `service run` exits 0 at once, so launchd
/// (KeepAlive SuccessfulExit=false), systemd (on-failure) and a logon task
/// leave the agent off, also after a restart. Holds the ms it was paused.
fn paused_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("paused")
}

/// When the agent in `agent_dir` was paused (ms); a marker that can't be
/// parsed still counts as paused (0).
fn paused_at_in(agent_dir: &Path) -> Option<u64> {
    let s = std::fs::read_to_string(paused_path_in(agent_dir)).ok()?;
    Some(s.trim().parse().unwrap_or(0))
}

fn write_paused_in(agent_dir: &Path, now_ms: u64) -> std::io::Result<()> {
    // Kept from the first stop: a second stop doesn't move the time.
    if paused_at_in(agent_dir).is_some() {
        return Ok(());
    }
    std::fs::create_dir_all(agent_dir)?;
    std::fs::write(paused_path_in(agent_dir), now_ms.to_string())
}

/// Left by `service start` for the run it starts: when the pause began, so
/// the rooms hear "I was paused since …" rather than "offline" (durian L1).
fn resumed_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("resumed")
}

/// Uninstall and a new install: no pause, and nothing left to say about one.
fn clear_paused_in(agent_dir: &Path) -> bool {
    let _ = std::fs::remove_file(resumed_path_in(agent_dir));
    std::fs::remove_file(paused_path_in(agent_dir)).is_ok()
}

/// `service start`: the marker becomes the resumed note, "<paused at>
/// <turned on at>" (ms). False when the agent wasn't paused.
fn resume_paused_in(agent_dir: &Path, now_ms: u64) -> bool {
    let Some(paused_at) = paused_at_in(agent_dir) else {
        return false;
    };
    let written =
        std::fs::write(resumed_path_in(agent_dir), format!("{paused_at} {now_ms}")).is_ok();
    let _ = std::fs::remove_file(paused_path_in(agent_dir));
    written
}

/// The run after a resume: (paused at, turned on at). Kept until catch-up
/// had its chance (drop_resumed_in), so a relaunch after an early crash
/// still treats the pause as a pause (durian round 2 L1). A note without
/// the second number (written by 5ebc53c) counts as turned on at its mtime.
fn read_resumed_in(agent_dir: &Path) -> Option<(u64, u64)> {
    let path = resumed_path_in(agent_dir);
    let s = std::fs::read_to_string(&path).ok()?;
    let mut parts = s.split_whitespace();
    let paused_at = parts.next()?.parse().ok()?;
    let on_at = match parts.next().and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(paused_at),
    };
    Some((paused_at, on_at))
}

fn drop_resumed_in(agent_dir: &Path) {
    let _ = std::fs::remove_file(resumed_path_in(agent_dir));
}

fn paused_at(name: &str) -> Option<u64> {
    paused_at_in(&config::agent_dir(name))
}

fn clear_paused(name: &str) -> bool {
    clear_paused_in(&config::agent_dir(name))
}

/// `service stop`: pause. The marker first, so the service manager (or a
/// restart) that starts it again finds it and exits 0; then the running
/// process is stopped like uninstall does, nothing else touched.
fn stop(name: &str) -> anyhow::Result<()> {
    check_name(name)?;
    let _settings = settings_lock(name)?;
    if ServiceConfig::load(name).is_err() {
        anyhow::bail!("not_installed: {name} is not set up on this computer");
    }
    write_paused_in(&config::agent_dir(name), now_ms())?;
    let was_running = stop_running(name, false);
    // Windows has no pid check (stop_running is unix only): end the task.
    #[cfg(windows)]
    let was_running = autostart::end_task(name) || was_running;
    print_json(&serde_json::json!({
        "ok": true,
        "name": name,
        "state": "paused",
        "was_running": was_running,
        "paused_at_ms": paused_at(name),
    }));
    Ok(())
}

/// `service start`: resume a pause. Removes the marker and asks whatever
/// registered the agent to start it (the desktop's SMAppService job is
/// loaded under the same label, so kickstart finds it too).
fn start(name: &str) -> anyhow::Result<()> {
    check_name(name)?;
    let _settings = settings_lock(name)?;
    if ServiceConfig::load(name).is_err() {
        anyhow::bail!("not_installed: {name} is not set up on this computer");
    }
    let dir = config::agent_dir(name);
    let (was_paused, started) = if running_pid(name).is_some() {
        // A stop still in progress: the live process never reads a resumed
        // note, so a crash days later must not count as this pause (round 2 L2)
        (clear_paused_in(&dir), "already_running".to_string())
    } else {
        (resume_paused_in(&dir, now_ms()), autostart::start(name)?)
    };
    print_json(&serde_json::json!({
        "ok": true,
        "name": name,
        "was_paused": was_paused,
        "started": started,
    }));
    Ok(())
}

/// The binary the running service was started from, written by it next to
/// the pid file. An app can be registered from more than one copy (macOS
/// picks one by bundle id, stg e2e 2027-01-01: a CI build folder), so the
/// app compares this with its own bundle.
fn exe_path(name: &str) -> PathBuf {
    config::agent_dir(name).join("exe")
}

/// Written before a reinstall stops the running service: that one then
/// exits non-zero so its service manager starts it again (round 3 M5).
fn restart_marker(name: &str) -> PathBuf {
    config::agent_dir(name).join("restart")
}

/// Sign `cfg` into `secret` and store it. The backend is part of the hash
/// (round 3 M1): if the secret lands somewhere else than `cfg` says (Secret
/// Service gone, file fallback), sign again for where it went.
fn store_signed(name: &str, cfg: &mut ServiceConfig, secret: &mut Secret) -> anyhow::Result<()> {
    secret.settings_hash = cfg.security_hash();
    let went = keychain::store(name, secret)?;
    if went != cfg.secret_backend {
        cfg.secret_backend = went;
        secret.settings_hash = cfg.security_hash();
        // Into the same place, no second probe (round 4 L9).
        keychain::store_to(name, secret, went)?;
    }
    Ok(())
}

/// Held while install or `set` reads, changes and writes the settings, so
/// two of them cannot lose each other's change (round 3 L6).
struct SettingsLock(
    #[allow(dead_code)] std::fs::File,
    #[allow(dead_code)] PathBuf,
);

#[cfg(unix)]
fn settings_lock(name: &str) -> anyhow::Result<SettingsLock> {
    use std::os::unix::io::AsRawFd;
    let path = config::agent_dir(name).join("settings.lock");
    private_dir(path.parent().unwrap_or(Path::new(".")))?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    // Waited for up to 2 min, like Windows: a `set` left at its prompt
    // never hangs the desktop's install or uninstall (round 5 L10).
    for _ in 0..1200 {
        // SAFETY: flock on a descriptor we own, non-blocking.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(SettingsLock(f, path));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
            anyhow::bail!("cannot lock {}: {e}", path.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    anyhow::bail!(
        "another nubi-agent install, set or uninstall for {name} is still running; try again when it ends"
    )
}

/// Windows (P3): the lock file opened with no sharing, so a second opener
/// fails until the first handle closes, which a crash does too (round 4
/// L8: no takeover of a lock a live `set` still holds at its prompt).
/// Waited for up to 2 min.
#[cfg(not(unix))]
fn settings_lock(name: &str) -> anyhow::Result<SettingsLock> {
    let path = config::agent_dir(name).join("settings.lock");
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    for _ in 0..1200 {
        if let Ok(f) = exclusive_open(&path) {
            return Ok(SettingsLock(f, path));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    anyhow::bail!(
        "another nubi-agent install, set or uninstall for {name} is still running; try again when it ends"
    )
}

/// Open (creating) `path` with no sharing: held until the handle closes.
#[cfg(windows)]
fn exclusive_open(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(path)
}

#[cfg(all(not(unix), not(windows)))]
fn exclusive_open(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
}

/// Start `service run --name` in the background, outside this process's
/// group (xdg autostart after a reinstall stopped the old one).
fn spawn_detached(name: &str) -> anyhow::Result<()> {
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["service", "run", "--name", name])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    super::proc::new_session(&mut cmd);
    super::proc::no_window(&mut cmd).spawn()?;
    Ok(())
}

/// Whether a `service run` for `name` holds its single-instance lock: the
/// liveness test that a recycled pid cannot fool (round 3 L8).
#[cfg(unix)]
fn lock_held(name: &str) -> bool {
    use std::os::unix::io::AsRawFd;
    let Ok(f) = std::fs::OpenOptions::new()
        .write(true)
        .open(config::lock_path(name))
    else {
        return false;
    };
    // SAFETY: flock on a descriptor we own; released when `f` drops.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) != 0 }
}

/// The pid in the pid file, if that process is still `service run` for
/// this name (a recycled pid is left alone).
fn running_pid(name: &str) -> Option<u32> {
    let pid = std::fs::read_to_string(pid_path(name))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    if !pid_alive(pid) {
        return None;
    }
    // The pid file outlives its process; the lock does not (round 3 L8).
    #[cfg(unix)]
    if !lock_held(name) {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        let is_ours = args
            .windows(2)
            .any(|w| w[0] == b"--name" && w[1] == name.as_bytes())
            && args.contains(&&b"service"[..])
            && args.contains(&&b"run"[..]);
        if !is_ours {
            return None;
        }
    }
    Some(pid)
}

/// Stop a running `service run` for `name` (SIGTERM: it ends its harness
/// runs first) and wait up to 10 s for it to go. With `restart`, it exits
/// non-zero so its service manager starts it again. Returns whether one
/// was running.
fn stop_running(name: &str, restart: bool) -> bool {
    #[cfg(unix)]
    if let Some(pid) = running_pid(name) {
        if pid == std::process::id() {
            return false;
        }
        if restart {
            let _ = std::fs::write(restart_marker(name), "");
        }
        // SAFETY: plain integers, no memory effects.
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        for _ in 0..100 {
            if !pid_alive(pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        return true;
    }
    #[cfg(not(unix))]
    let _ = (name, restart);
    false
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

pub async fn status(name: &str, with_harnesses: bool) -> serde_json::Value {
    let cfg = match ServiceConfig::load(name) {
        Ok(c) => c,
        Err(_) => return not_installed(name),
    };
    let running = running_pid(name).is_some();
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
    let secret = keychain::load_async(name, cfg.secret_backend).await;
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
    let stopped_reason = std::fs::read_to_string(stopped_path(name))
        .ok()
        .filter(|_| !running);
    // What the running process itself last hit (it may differ from this
    // read: an app replaced under it, stg e2e F1).
    let running_error = read_degraded(name).filter(|_| running);
    let running_exe = std::fs::read_to_string(exe_path(name))
        .ok()
        .filter(|_| running);
    let paused_at_ms = paused_at(name);
    let state = service_state(
        !harness_found || !integrity_ok || secret.is_err() || running_error.is_some(),
        paused_at_ms.is_some(),
        stopped_reason.is_some(),
        running,
    );
    let mut v = serde_json::json!({
        "name": name,
        "state": state,
        "agent_id": cfg.agent_id,
        "owner": cfg.owner,
        "harness": cfg.harness,
        "harness_path": cfg.harness_path,
        "harness_found": harness_found,
        "secret": cfg.secret_backend.as_str(),
        "secret_ok": secret.is_ok() && running_error.is_none(),
        "running_error": running_error,
        "running_exe": running_exe,
        "secret_warning": (cfg.secret_backend == Backend::File)
            .then_some("token kept in a plaintext 0600 file, not the OS keychain"),
        "stopped_reason": stopped_reason,
        "paused_at_ms": paused_at_ms,
        "integrity_ok": integrity_ok,
        "max_tier": max,
        "remote_tier": remote_tier,
        "remote_error": remote_error,
        "clamped": remote_tier.is_some_and(|r| r > max),
        "os_auth": if cfg!(target_os = "macos") { "local_authentication" } else { "typed_name" },
        "requires_approval": serde_json::Value::Null,
        "workdirs": cfg.workdirs,
        "t2_allow": cfg.t2_allow,
        "t2_run_code": cfg.t2_run_code,
        // Always present (also 1): the desktop hides its control for a
        // binary without it (rv-plan-a A2).
        "max_parallel_turns": cfg.parallel_turns(),
        "t2_run_code_note": (!cfg.t2_run_code.is_empty())
            .then_some("these T2 commands run code from the work folder with your account"),
        "last_alive_ms": config::read_last_alive(name),
        "log": config::log_path(name),
        "harnesses": if with_harnesses {
            serde_json::to_value(super::detect::detect().await.harnesses).unwrap_or_default()
        } else {
            serde_json::Value::Null
        },
    });
    put_labels(&mut v, &cfg);
    v
}

/// `service status`'s state. Paused (and no longer running) wins: the agent
/// was turned off on purpose, whatever its settings would say when it runs;
/// the error fields are still in the status. Still running with the marker
/// = a stop in progress, so "running".
fn service_state(error: bool, paused: bool, stopped_error: bool, running: bool) -> &'static str {
    if paused && !running {
        "paused"
    } else if error {
        "error"
    } else if stopped_error {
        "stopped_error"
    } else if running {
        "running"
    } else {
        "stopped"
    }
}

/// Status of a name with no service.json. It still carries the label keys
/// (null), so the desktop can tell a binary that takes `--display-name` etc.
/// from an older one before anything is installed (durian rv-b4 N1).
fn not_installed(name: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "state": "not_installed",
        "paused_at_ms": null,
        "display_name": null,
        "space_id": null,
        "space_name": null,
    })
}

/// Always present in `service status` (null when unset): labels for the
/// desktop's list of this computer's agents across spaces (K-MULTILOCAL B3).
fn put_labels(v: &mut serde_json::Value, cfg: &ServiceConfig) {
    if let Some(o) = v.as_object_mut() {
        o.insert("display_name".into(), serde_json::json!(cfg.display_name));
        o.insert("space_id".into(), serde_json::json!(cfg.space_id));
        o.insert("space_name".into(), serde_json::json!(cfg.space_name));
    }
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
    pub t2_run_code: Vec<String>,
    pub t2_run_code_clear: bool,
    pub reset_security: bool,
    /// K-MULTILOCAL A: 1..=4; never widens (D2).
    pub parallel_turns: Option<u8>,
}

/// What `--reset-security` puts back: every security field from scratch,
/// nothing kept from a file that failed its hash check (durian M8).
pub struct ResetTo {
    pub default_workdir: Workdir,
    pub harness_path: PathBuf,
    /// None for Claude Code (unpinned until WS-1b).
    pub harness_pin: Option<Vec<super::pin::PinnedBin>>,
    pub path_env: String,
}

/// Apply `ch` to `cfg`; returns whether it widened anything.
pub fn apply_change(
    cfg: &mut ServiceConfig,
    ch: &SetChange,
    home: &Path,
    reset: Option<ResetTo>,
) -> anyhow::Result<bool> {
    let mut widened = false;
    if ch.reset_security {
        let r = reset.ok_or_else(|| anyhow::anyhow!("nothing to reset to"))?;
        cfg.max_tier = Tier::T0;
        cfg.workdirs = vec![r.default_workdir];
        cfg.t2_allow = DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect();
        cfg.t2_run_code.clear();
        cfg.harness_path = r.harness_path;
        cfg.harness_pin = r.harness_pin;
        cfg.path_env = r.path_env;
        // Signing a new hash is a decision: ask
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
            .find(|p| !super::tier::is_safe_t2_command(p))
        {
            anyhow::bail!(
                "not a usable T2 command: {bad:?} (exact commands only; for tests use --t2-run-code)"
            );
        }
        widened |= ch.t2_allow.iter().any(|p| !cfg.t2_allow.contains(p));
        cfg.t2_allow = ch.t2_allow.clone();
    }
    if ch.t2_run_code_clear {
        cfg.t2_run_code.clear();
    }
    if !ch.t2_run_code.is_empty() {
        if let Some(bad) = ch
            .t2_run_code
            .iter()
            .find(|p| !super::tier::is_safe_run_code_pattern(p))
        {
            anyhow::bail!("not a usable command pattern: {bad:?}");
        }
        widened |= ch.t2_run_code.iter().any(|p| !cfg.t2_run_code.contains(p));
        cfg.t2_run_code = ch.t2_run_code.clone();
    }
    if let Some(n) = ch.parallel_turns {
        if !(1..=config::MAX_PARALLEL_TURNS).contains(&n) {
            anyhow::bail!("--parallel-turns must be 1..{}", config::MAX_PARALLEL_TURNS);
        }
        // How many turns run together, not what one may do: no prompt.
        cfg.max_parallel_turns = Some(n);
    }
    Ok(widened)
}

/// Every security field, as the confirmation names them.
pub fn describe_security(cfg: &ServiceConfig) -> String {
    let folders: Vec<String> = cfg
        .workdirs
        .iter()
        .map(|w| w.path.display().to_string())
        .collect();
    // Every signed field (round 3 L13): PATH decides which programs the
    // agent's commands run.
    let mut s = format!(
        "ceiling {}; folders {}; T2 commands {}; harness {}; PATH {}; secret in {}",
        cfg.max_tier,
        folders.join(", "),
        cfg.t2_allow.join(" | "),
        cfg.harness_path.display(),
        cfg.path_env,
        cfg.secret_backend.as_str(),
    );
    if !cfg.t2_run_code.is_empty() {
        s.push_str(&format!(
            "; RUNS CODE FROM THE FOLDER: {}",
            cfg.t2_run_code.join(" | ")
        ));
    }
    // Every pinned file by realpath and sha256 (rv-ws2 L7): a swapped
    // native binary behind the same path shows here.
    if let Some(pins) = &cfg.harness_pin {
        let files: Vec<String> = pins
            .iter()
            .map(|p| format!("{} sha256 {}", p.realpath.display(), p.sha256))
            .collect();
        s.push_str(&format!("; pinned {}", files.join(", ")));
    }
    s
}

/// The `--version` line of the binary a turn spawns for `cfg`'s CLI, for
/// the confirmation (rv-ws2 L7). None when it does not answer.
fn harness_version(cfg: &ServiceConfig) -> Option<String> {
    let kind = config::harness_kind(&cfg.harness)?;
    let program = kind.harness().local_program(&cfg.harness_path);
    let mut cmd = std::process::Command::new(program);
    cmd.arg("--version");
    let out =
        super::proc::output_timeout(&mut cmd, None, std::time::Duration::from_secs(10)).ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

fn set(name: &str, ch: SetChange) -> anyhow::Result<()> {
    check_name(name)?;
    // Read, change and write under one lock (round 3 L6).
    let _lock = settings_lock(name)?;
    let mut cfg = ServiceConfig::load(name)?;
    let mut secret = keychain::load(name, cfg.secret_backend)?;
    if secret.settings_hash != cfg.security_hash() && !ch.reset_security {
        anyhow::bail!("service.json was changed outside nubi-agent; run `set --reset-security`");
    }
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("no home folder"))?;
    let reset = if ch.reset_security {
        let path_env = super::detect::login_path_blocking().unwrap_or_else(|| {
            super::detect::absolute_only(&std::env::var("PATH").unwrap_or_default())
        });
        // The same CLI, found and (other than Claude Code) pinned again:
        // the confirm below is the owner's OK to the new pin (D5).
        let (harness_path, harness_pin) = find_and_pin(&cfg.harness, &path_env)?;
        Some(ResetTo {
            default_workdir: default_workdir(name)?,
            harness_path,
            harness_pin,
            path_env,
        })
    } else {
        None
    };
    let (old_path, old_harness, old_backend) = (
        cfg.path_env.clone(),
        cfg.harness_path.clone(),
        cfg.secret_backend,
    );
    let widened = apply_change(&mut cfg, &ch, &home, reset)?;
    // Where the secret goes, decided before the prompt so it names that
    // place (round 5 L11).
    if ch.reset_security {
        cfg.secret_backend = keychain::preferred();
    }
    if widened {
        let version = if ch.reset_security {
            harness_version(&cfg)
                .map(|v| format!("; version {v}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        super::osauth::confirm(
            name,
            &format!(
                "allow the nubi agent {} on this computer: {}{version}",
                prompt_agent(name, cfg.display_name.as_deref()),
                describe_security(&cfg)
            ),
        )?;
    }
    // The secret first, then the file naming where it went (durian M7),
    // signed with the rest (round 3 M1). Exactly where the prompt said: a
    // keyring that is down never moves the token into the plaintext file
    // (round 5 L11). Only a token already in the file may stay there.
    secret.settings_hash = cfg.security_hash();
    if let Err(e) = keychain::store_to(name, &secret, cfg.secret_backend) {
        if cfg.secret_backend == old_backend || old_backend != keychain::Backend::File {
            anyhow::bail!(
                "nothing changed: the token could not be stored in {} ({e}). Unlock the \
                 keyring (or start the Secret Service) and run this again",
                cfg.secret_backend.as_str()
            );
        }
        eprintln!(
            "[nubi-agent] {} is not reachable ({e}); the token stays in its 0600 file",
            cfg.secret_backend.as_str()
        );
        cfg.secret_backend = old_backend;
        secret.settings_hash = cfg.security_hash();
        keychain::store_to(name, &secret, old_backend)?;
    }
    cfg.save()?;
    // A running service pinned PATH and the harness at its start: a reset
    // that changed either restarts it, else every turn would run at Chat
    // until the next login (round 5 L11).
    let restarted =
        (cfg.path_env != old_path || cfg.harness_path != old_harness) && stop_running(name, true);
    if restarted && autostart::xdg_only(name) {
        spawn_detached(name)?;
    }
    print_json(&serde_json::json!({
        "ok": true,
        "max_tier": cfg.max_tier,
        "workdirs": cfg.workdirs,
        "t2_allow": cfg.t2_allow,
        "t2_run_code": cfg.t2_run_code,
        "max_parallel_turns": cfg.parallel_turns(),
        "secret": cfg.secret_backend.as_str(),
        "note": if restarted {
            "PATH or the harness changed: the running service was restarted to pick it up"
        } else {
            "a running service picks this up on its next turn"
        },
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
            // A Secret Service not up yet, or a keychain still locked after
            // a restart (round 4 L6), is waited for; a missing item is not.
            Err(e)
                if backend != Backend::File
                    && keychain::supported(backend)
                    && !keychain::is_missing(&e)
                    && tries < 10 =>
            {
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

/// This computer's clock minus the engine's, from the `Date` header of one
/// request (1 s resolution). 0 when it cannot be read.
async fn engine_skew_ms(url: &str) -> i64 {
    let before = now_ms();
    let Ok(resp) = reqwest::Client::new()
        .get(format!("{}/health", url.trim_end_matches('/')))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    else {
        return 0;
    };
    let after = now_ms();
    let Some(engine) = resp
        .headers()
        .get(reqwest::header::DATE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_http_date_ms)
    else {
        return 0;
    };
    let local = (before + after) / 2;
    let skew = local as i64 - engine as i64;
    // Under 5 s is noise at 1 s resolution.
    if skew.abs() < 5000 {
        0
    } else {
        eprintln!("[nubi-agent] this computer's clock is {skew} ms off the engine's");
        skew
    }
}

/// `Tue, 29 Dec 2026 10:45:06 GMT` -> Unix ms.
pub fn parse_http_date_ms(s: &str) -> Option<u64> {
    let mut it = s.split_whitespace().skip(1);
    let d: i64 = it.next()?.parse().ok()?;
    let mon = it.next()?;
    let y: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|x| x.parse::<i64>().ok());
    let (h, mi, se) = (hms.next()??, hms.next()??, hms.next()??);
    let m = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|x| *x == mon)? as i64
        + 1;
    // Howard Hinnant's days_from_civil
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86400 + h * 3600 + mi * 60 + se;
    (secs >= 0).then(|| secs as u64 * 1000)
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
    // Only what is written here: a `hooks/` or `.mcp.json` that got into
    // the plugin root would load with it (round 3 L3).
    for (folder, keep) in [
        (dir.clone(), [".claude-plugin", "skills"]),
        (dir.join(".claude-plugin"), ["plugin.json", "plugin.json"]),
    ] {
        if let Ok(entries) = std::fs::read_dir(&folder) {
            for e in entries.flatten() {
                if !keep.iter().any(|k| e.file_name() == *k) {
                    let p = e.path();
                    let _ = std::fs::remove_dir_all(&p).or_else(|_| std::fs::remove_file(&p));
                }
            }
        }
    }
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

/// What `before_runtime` worked out for `service run`.
struct PreRun {
    /// service.json matched its keychain hash when PATH was chosen.
    path_trusted: bool,
}

static PRE_RUN: std::sync::OnceLock<PreRun> = std::sync::OnceLock::new();

/// `service run`, before any thread exists (durian L14): PATH for the
/// harness and a private TMPDIR. PATH comes from service.json only when its
/// hash checks out; otherwise from the login shell again, so a tampered
/// `harness_path`/`path_env` is never used (durian M8).
pub fn before_runtime(argv: &[std::ffi::OsString]) {
    let args: Vec<String> = argv
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.get(1).map(String::as_str) != Some("run") {
        return;
    }
    let Some(name) = args
        .windows(2)
        .find(|w| w[0] == "--name")
        .map(|w| w[1].clone())
        .filter(|n| config::is_valid_name(n))
    else {
        return;
    };
    let Ok(cfg) = ServiceConfig::load(&name) else {
        return;
    };
    let trusted = keychain::load(&name, cfg.secret_backend)
        .is_ok_and(|s| s.settings_hash == cfg.security_hash());
    let path = if trusted {
        signed_path(&cfg)
    } else {
        super::detect::login_path_blocking().unwrap_or_else(|| "/usr/bin:/bin".into())
    };
    std::env::set_var("PATH", path);
    // Our own temp files (the shared MCP config, per-run nonce configs)
    // under the 0700 state root, not shared /tmp (durian M3).
    if let Ok(tmp) = private_dir(&config::runtime_dir(&name)) {
        std::env::set_var("TMPDIR", tmp);
    }
    let _ = PRE_RUN.set(PreRun {
        path_trusted: trusted,
    });
}

/// The PATH service.json signs: the harness's folder, then `path_env`.
pub fn signed_path(cfg: &ServiceConfig) -> String {
    let mut path = cfg
        .harness_path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !cfg.path_env.is_empty() {
        path.push(if cfg!(windows) { ';' } else { ':' });
        path.push_str(&cfg.path_env);
    }
    super::detect::absolute_only(&path)
}

/// Create `dir` 0700 (and its parents) and check it is ours and private.
pub fn private_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(dir)?;
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        if !m.is_dir() || m.uid() != me {
            anyhow::bail!("{} is not a folder of ours", dir.display());
        }
        if m.mode() & 0o077 != 0 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(dir.to_path_buf())
}

/// One `service run` per name (durian M5): an exclusive lock held for the
/// life of the process. None = another one holds it.
#[cfg(unix)]
fn single_instance(name: &str) -> anyhow::Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let path = config::lock_path(name);
    private_dir(path.parent().unwrap_or(Path::new(".")))?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    // SAFETY: flock on a descriptor we own.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    Ok((r == 0).then_some(f))
}

/// Windows (P3): the lock file opened with no sharing for the life of the
/// process: atomic, and released by a crash (round 4 L11).
#[cfg(not(unix))]
fn single_instance(name: &str) -> anyhow::Result<Option<std::fs::File>> {
    let path = config::lock_path(name);
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    Ok(exclusive_open(&path).ok())
}

/// An error a restart cannot fix: the service stops with a status instead
/// of being restarted every 10 s (durian L10). Marked where it happens, not
/// guessed from the text (round 3 L8: a captive portal's 403 is not one).
#[derive(Debug)]
pub struct Permanent(pub String);

impl std::fmt::Display for Permanent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Permanent {}

fn permanent(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Permanent(msg.into()))
}

fn is_permanent(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Permanent>().is_some()
}

/// nubi itself refused the token: a 401, or a 403 with nubi's own JSON
/// error body. A 403 page from a proxy or captive portal is not nubi's
/// answer and is retried.
pub fn is_token_refusal(e: &anyhow::Error) -> bool {
    let s = e.to_string();
    s.starts_with("Rejected by nubi")
        && (s.contains(" 401 Unauthorized")
            || (s.contains(" 403 Forbidden") && s.contains("{\"error\"")))
}

async fn run(name: &str) -> anyhow::Result<()> {
    check_name(name)?;
    log_to_file(name);
    // Paused: exit 0 before the keychain is read (no Touch ID prompt at
    // login), so the service manager leaves it off.
    if paused_at(name).is_some() {
        eprintln!("[nubi-agent] {name} is paused (service start resumes it); this one exits");
        return Ok(());
    }
    let Some(_lock) = single_instance(name)? else {
        eprintln!("[nubi-agent] {name} is already running here; this one exits");
        return Ok(());
    };
    // The pid file from the moment the lock is held, so a reinstall finds
    // a service still waiting for its secret (round 4 L7, L8). Removed on
    // every return from here; a crash or a kill can leave it, which is why
    // readers also check the instance lock is held and the pid is a live
    // `service run --name` for this agent (round 5 L12).
    let _pid = PidFile::write(name);
    match run_locked(name).await {
        // Stopped by a reinstall: exit non-zero, so launchd (KeepAlive
        // SuccessfulExit=false) or systemd (on-failure) starts the new
        // install (round 3 M5).
        Ok(()) if std::fs::remove_file(restart_marker(name)).is_ok() => {
            anyhow::bail!("stopped for a reinstall; exiting non-zero to be started again")
        }
        Ok(()) => Ok(()),
        Err(e) if is_permanent(&e) => {
            eprintln!("[nubi-agent] stopped: {e} (fix it, then start the service again)");
            write_stopped(name, &e.to_string());
            // Exit 0: launchd (SuccessfulExit=false) and systemd
            // (Restart=on-failure) leave it stopped.
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn degraded_path(name: &str) -> PathBuf {
    config::agent_dir(name).join("degraded")
}

/// The running service could not read its settings (Keychain, hash) and
/// runs at Chat: written by it, read by `service status`, which is another
/// process and may read the Keychain fine (stg e2e F1, palm #283).
pub fn write_degraded(name: &str, why: &str) {
    let _ = std::fs::write(degraded_path(name), why);
}

pub fn clear_degraded(name: &str) {
    let _ = std::fs::remove_file(degraded_path(name));
}

pub fn read_degraded(name: &str) -> Option<String> {
    std::fs::read_to_string(degraded_path(name)).ok()
}

fn stopped_path(name: &str) -> PathBuf {
    config::agent_dir(name).join("stopped")
}

fn write_stopped(name: &str, why: &str) {
    let _ = std::fs::write(stopped_path(name), why);
}

async fn run_locked(name: &str) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(stopped_path(name));
    let _ = std::fs::remove_file(restart_marker(name));
    // Orphans of a run (a process that left its group with setsid) become
    // our children, so the stop sweep finds them (round 3 L9). Linux only.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl with plain integers.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
    let cfg = ServiceConfig::load(name)
        .map_err(|e| permanent(format!("not installed ({e}); install it again")))?;
    let path_trusted = PRE_RUN.get().is_some_and(|p| p.path_trusted);
    let secret = match load_secret(name, cfg.secret_backend).await {
        Ok(s) => s,
        // A missing secret, or a backend this OS refuses, is not fixed by
        // waiting: a locked keychain is (restart, round 4 L6).
        // A backend this OS cannot read (a hand-edited service.json) stops
        // too, instead of a restart every few minutes (round 5 L12).
        Err(e)
            if keychain::is_missing(&e)
                || cfg.secret_backend == Backend::File
                || !keychain::supported(cfg.secret_backend) =>
        {
            return Err(permanent(format!("the agent's secret is unreadable ({e})")))
        }
        Err(e) => return Err(e),
    };
    let integrity_ok = path_trusted && secret.settings_hash == cfg.security_hash();
    // A file a previous process left (e.g. the one the F1 watchdog just
    // replaced) says nothing about this one: this boot's own read decides
    // (durian #91 round 3).
    if integrity_ok {
        clear_degraded(name);
    } else {
        let why = if path_trusted {
            "service.json does not match its keychain hash"
        } else {
            "the keychain check before start failed, so its PATH is not trusted"
        };
        eprintln!("[nubi-agent] {why}: running at Chat only");
        write_degraded(name, why);
    }
    if integrity_ok && !cfg.harness_path.is_file() {
        return Err(permanent(format!(
            "Harness not found at {} (run detect again)",
            cfg.harness_path.display()
        )));
    }
    let (harness, supported) = {
        // The probe runs the CLI (version, sandbox, self-test): off the
        // async runtime.
        let c = cfg.clone();
        tokio::task::spawn_blocking(move || local_harness(&c))
            .await
            .map_err(|e| permanent(e.to_string()))?
            .map_err(permanent)?
    };
    if harness == crate::harness::HarnessKind::Claude {
        // e2e F1: the CLI the runs will use (service.json's when it checks out,
        // else the one on PATH) must take `--restricted`; an older one is
        // updated by its owner, not fixed by restarting
        let path_env = std::env::var("PATH").unwrap_or_default();
        let bin = if integrity_ok {
            Some(cfg.harness_path.clone())
        } else {
            super::detect::which("claude", &path_env)
        };
        let Some(bin) = bin else {
            return Err(permanent(
                "Harness not found: install Claude Code and log in once",
            ));
        };
        match super::detect::claude_supported(&bin, &path_env).await {
            Ok(v) => eprintln!("[nubi-agent] Claude Code {v} at {}", bin.display()),
            Err(super::detect::ClaudeRefusal::Permanent(why)) => return Err(permanent(why)),
            // durian #87 L3: a probe that couldn't run is retried by the
            // service manager; nothing runs before it passes
            Err(super::detect::ClaudeRefusal::Retry(why)) => return Err(anyhow::anyhow!(why)),
        }
    }
    let nubi = match crate::nubi::NubiClient::connect(&secret.url, &secret.token).await {
        Ok(n) => n,
        Err(e) if is_token_refusal(&e) => return Err(permanent(e.to_string())),
        Err(e) => return Err(e),
    };
    if nubi.agent_id() != secret.agent_id {
        return Err(permanent(
            "the token belongs to another agent than the one installed",
        ));
    }
    let agent_id = nubi.agent_id().to_string();
    let proxy = super::proxy::Proxy::start(&secret.mcp_url, &secret.token).await?;

    let now = now_ms();
    let last_alive = config::read_last_alive(name);
    let resumed = read_resumed_in(&config::agent_dir(name));
    let paused_since = resumed.map(|(paused_at, _)| paused_at);
    let since = config::catch_up_since(last_alive, now);
    // last-alive moves only once catch-up had its chance (durian L6): a
    // crash right after start must not shrink the next start's window. The
    // resumed note goes then too, for the same reason.
    let n2 = name.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(CATCH_UP_GRACE_SECS)).await;
        drop_resumed_in(&config::agent_dir(&n2));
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
    // TMPDIR points under the state root (before_runtime); refuse a runs
    // folder in shared /tmp or not ours (durian M3).
    if !runs_dir.starts_with(config::state_root()) {
        anyhow::bail!(
            "run state would be outside {} ({}); start through `service run`",
            config::state_root().display(),
            runs_dir.display()
        );
    }
    private_dir(&runs_dir)?;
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
    )
    .with_supported(supported);
    // G1/A3: decided once, here, from the env the CLI will actually get
    // (filtered like a run's, no extra pass-through in service mode); a
    // member's Work run must then show the key itself.
    let cli = harness.harness();
    let child_env = crate::harness::child_env(cli.as_ref(), &[]);
    let harness_auth = cli.auth_mode(&child_env);
    eprintln!("[nubi-agent] local agent {name}: CLI auth {harness_auth:?} (G1)");
    eprintln!(
        "[nubi-agent] local agent {name}: {local:?}, catching up from {}",
        utc_label(since)
    );

    let config = crate::AgentConfig {
        agent_id,
        owner: Some(secret.owner.clone()),
        stale_after_ms: Some(STALE_AFTER_MS),
        kerja_recheck_ms: None,
        offline_since_ms: paused_since.or(last_alive),
        offline_was_pause: paused_since.is_some(),
        // palm #274: after a pause the agent starts from Turn on; nothing
        // sent while it was paused runs, not even the last hour.
        stale_before_ms: resumed.map(|(_, on_at)| on_at),
        clock_skew_ms: engine_skew_ms(&secret.url).await,
        answer_since_ms: Some(since),
        answer_since_all_rooms: false,
        skip_permissions: false,
        live_sessions: false,
        mcp_url: Some(proxy.url()),
        harness,
        harness_auth,
        llm_effort: Some("medium".into()),
        // Read again before every turn (live resize, durian rv-plan-a M1).
        max_parallel_turns: cfg.parallel_turns(),
        local: Some(Arc::new(local)),
        ..Default::default()
    };
    let mut agent = crate::Agent::connect(nubi, config).await;
    let exe = std::env::current_exe().ok();
    let r = tokio::select! {
        r = agent.run() => r,
        _ = stop_signal() => Ok(()),
        why = binary_replaced(exe, BINARY_CHECK_EVERY) => {
            eprintln!("[nubi-agent] {why}: exiting to be started again");
            Err(anyhow::anyhow!(why))
        }
    };
    // Every harness run ends with the service (durian M6): launchd does not
    // kill the runs' own process groups.
    crate::harness::kill_all_runs();
    r
}

const BINARY_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(20);

/// The file at `path`, by identity (device and inode): a replaced app has a
/// new file at the same path.
#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Resolves once the binary this service runs from was removed or replaced
/// (stg e2e F1, 2027-01-01: the app was updated while the agent ran; the
/// old process then read the Keychain through a deleted binary, every read
/// failed and every turn fell to Chat while `service status` said all was
/// well). The service then exits non-zero, and launchd (KeepAlive
/// SuccessfulExit=false) or systemd (on-failure) starts the new binary from
/// the same path. Never resolves where it can't tell.
async fn binary_replaced(exe: Option<PathBuf>, every: std::time::Duration) -> String {
    #[cfg(unix)]
    if let Some(exe) = exe {
        if let Some(start) = file_identity(&exe) {
            loop {
                tokio::time::sleep(every).await;
                match file_identity(&exe) {
                    None => return format!("{} was removed (app moved or deleted)", exe.display()),
                    Some(now) if now != start => {
                        return format!("{} was replaced (app updated)", exe.display())
                    }
                    Some(_) => {}
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (exe, every);
    std::future::pending().await
}

/// K-MULTIHARNESS: the CLI `service.json` names, if this build may run it
/// as a local agent: a known harness with a tier mapping; other than Claude
/// Code only with `LOCAL_MULTI_HARNESS` on and a binary pin (D5). Also the
/// tiers to clamp turns to (None for Claude Code: its version gate is
/// checked at setup, unchanged until WS-1b).
pub fn local_harness(
    cfg: &ServiceConfig,
) -> Result<(crate::harness::HarnessKind, Option<Vec<Tier>>), String> {
    use crate::harness::HarnessKind;
    let kind = config::harness_kind(&cfg.harness)
        .ok_or_else(|| format!("unknown harness {:?} in service.json", cfg.harness))?;
    let h = kind.harness();
    if kind == HarnessKind::Claude {
        if h.local_tiers(&super::tier::LocalProbe::default()).is_none() {
            return Err(format!("{} can't run as a local agent yet", h.binary()));
        }
        return Ok((kind, None));
    }
    if !h.has_local_mapping() {
        return Err(format!("{} can't run as a local agent yet", h.binary()));
    }
    if !config::multi_harness_enabled() {
        return Err(format!(
            "{} as a local agent is not enabled (LOCAL_MULTI_HARNESS)",
            h.binary()
        ));
    }
    let Some(pin) = cfg.harness_pin.as_ref() else {
        return Err(format!(
            "{} has no pinned binary: set it up again from the desktop",
            h.binary()
        ));
    };
    // rv-ws2 round 2 L4: the pinned files are checked before anything of
    // the install runs (version, sandbox, self-test).
    let now = h.executed_binaries(&cfg.harness_path)?;
    super::pin::PinCache::default()
        .verify(pin, &now)
        .map_err(|e| format!("{}: {e}; confirm it again on the desktop", h.binary()))?;
    // The tiers this install proves: its version, native binary, sandbox
    // and self-test, probed now (rv-ws2 L4: an unknown version gets none).
    let Some(tiers) = h.local_tiers(&h.local_probe(&cfg.harness_path)) else {
        return Err(format!(
            "{} at {}: this version is not proven to hold any tier here",
            h.binary(),
            cfg.harness_path.display()
        ));
    };
    Ok((kind, Some(tiers)))
}

/// This process's pid in the pid file while it runs.
struct PidFile(PathBuf);

impl PidFile {
    fn write(name: &str) -> PidFile {
        let path = pid_path(name);
        let _ = std::fs::write(&path, std::process::id().to_string());
        write_exe(&exe_path(name), std::env::current_exe().ok().as_deref());
        PidFile(path)
    }
}

/// Records `exe` (canonical) in `file` for `service status`, or clears a
/// stale one.
fn write_exe(file: &Path, exe: Option<&Path>) {
    match exe.map(|e| std::fs::canonicalize(e).unwrap_or_else(|_| e.to_path_buf())) {
        Some(e) => {
            let _ = std::fs::write(file, e.to_string_lossy().as_bytes());
        }
        None => {
            let _ = std::fs::remove_file(file);
        }
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        // Only our own: a newer run may have written its pid since.
        if std::fs::read_to_string(&self.0)
            .is_ok_and(|p| p.trim() == std::process::id().to_string())
        {
            let _ = std::fs::remove_file(&self.0);
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_file(dir.join("exe"));
            }
        }
    }
}

/// Ctrl-C or SIGTERM (launchctl bootout, systemctl stop, uninstall).
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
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
        let out = super::super::proc::output_timeout(
            std::process::Command::new(cmd).args(args),
            None,
            super::super::proc::HELPER_TIMEOUT,
        )?;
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

    /// Whether an autostart entry this binary writes exists for `name`
    /// (launchd plist, systemd unit, XDG autostart file). The desktop's
    /// SMAppService login items live in the app bundle and are not seen
    /// here; on macOS the keychain answers for those.
    pub fn is_registered(name: &str) -> bool {
        [plist_path(name), unit_path(name), xdg_path(name)]
            .into_iter()
            .flatten()
            .any(|p| p.exists())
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
                    super::super::proc::output_timeout(
                        std::process::Command::new("id").arg("-u"),
                        None,
                        super::super::proc::HELPER_TIMEOUT,
                    )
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
            // Start it now, not only at the next logon (durian L13).
            let _ = run_cmd(
                "schtasks",
                &["/Run", "/TN", &format!("nubi-agent-{}", cfg.name)],
            );
            return Ok("task_scheduler".into());
        }
        let unit = unit_path(&cfg.name).ok_or_else(|| anyhow::anyhow!("no config dir"))?;
        std::fs::create_dir_all(unit.parent().unwrap_or(Path::new(".")))?;
        std::fs::write(&unit, systemd_unit(&cfg.name, &exe, &cfg.path_env))?;
        let unit_name = format!("nubi-agent-{}.service", cfg.name);
        if run_cmd("systemctl", &["--user", "daemon-reload"]).is_ok()
            && run_cmd("systemctl", &["--user", "enable", &unit_name]).is_ok()
            // restart, not start: a unit already running keeps its old
            // process otherwise (durian L9)
            && run_cmd("systemctl", &["--user", "restart", &unit_name]).is_ok()
        {
            return Ok("systemd".into());
        }
        let _ = std::fs::remove_file(&unit);
        let x = xdg_path(&cfg.name).ok_or_else(|| anyhow::anyhow!("no config dir"))?;
        std::fs::create_dir_all(x.parent().unwrap_or(Path::new(".")))?;
        std::fs::write(&x, xdg_desktop(&cfg.name, &exe))?;
        Ok("xdg_autostart".into())
    }

    /// `launchctl` domain of this user's GUI session.
    fn gui_domain() -> String {
        let uid = std::env::var("UID")
            .ok()
            .or_else(|| {
                super::super::proc::output_timeout(
                    std::process::Command::new("id").arg("-u"),
                    None,
                    super::super::proc::HELPER_TIMEOUT,
                )
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            })
            .unwrap_or_default();
        format!("gui/{uid}")
    }

    /// `launchctl kickstart` of a loaded job (launchd or SMAppService).
    pub fn kickstart_args(domain: &str, name: &str) -> Vec<String> {
        vec!["kickstart".into(), format!("{domain}/{}", label(name))]
    }

    pub fn systemd_start_args(name: &str) -> Vec<String> {
        vec![
            "--user".into(),
            "start".into(),
            format!("nubi-agent-{name}.service"),
        ]
    }

    pub fn schtasks_run_args(name: &str) -> Vec<String> {
        vec!["/Run".into(), "/TN".into(), format!("nubi-agent-{name}")]
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn schtasks_end_args(name: &str) -> Vec<String> {
        vec!["/End".into(), "/TN".into(), format!("nubi-agent-{name}")]
    }

    fn run_args(cmd: &str, args: &[String]) -> anyhow::Result<()> {
        let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        run_cmd(cmd, &a)
    }

    /// Windows: end the logon task's running instance (pause).
    #[cfg(windows)]
    pub fn end_task(name: &str) -> bool {
        run_args("schtasks", &schtasks_end_args(name)).is_ok()
    }

    /// Start an installed agent again (resume); returns how. macOS: kickstart
    /// the loaded job, else load our own plist; with neither (the desktop's
    /// SMAppService job not registered) `not_loaded`, for the app to
    /// register it again.
    pub fn start(name: &str) -> anyhow::Result<String> {
        if cfg!(target_os = "macos") {
            let domain = gui_domain();
            if run_args("launchctl", &kickstart_args(&domain, name)).is_ok() {
                return Ok("launchd".into());
            }
            if let Some(p) = plist_path(name).filter(|p| p.exists()) {
                run_cmd("launchctl", &["bootstrap", &domain, &p.to_string_lossy()])?;
                return Ok("launchd".into());
            }
            anyhow::bail!("not_loaded: no launchd job for {name}; register it again");
        }
        if cfg!(windows) {
            run_args("schtasks", &schtasks_run_args(name))?;
            return Ok("task_scheduler".into());
        }
        if unit_path(name).is_some_and(|p| p.exists()) {
            run_args("systemctl", &systemd_start_args(name))?;
            return Ok("systemd".into());
        }
        // xdg autostart or nothing registered: nothing supervises it.
        super::spawn_detached(name)?;
        Ok("detached".into())
    }

    /// Registered through xdg autostart only: nothing restarts a stopped
    /// service but us.
    pub fn xdg_only(name: &str) -> bool {
        xdg_path(name).is_some_and(|p| p.exists())
            && !unit_path(name).is_some_and(|p| p.exists())
            && !plist_path(name).is_some_and(|p| p.exists())
    }

    /// Stop and remove whatever was registered; true if anything was.
    pub fn unregister(name: &str) -> bool {
        let mut any = false;
        if let Some(p) = plist_path(name).filter(|p| p.exists()) {
            let uid = super::super::proc::output_timeout(
                std::process::Command::new("id").arg("-u"),
                None,
                super::super::proc::HELPER_TIMEOUT,
            )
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
    fn the_running_binary_is_recorded_canonical_and_cleared_when_unknown() {
        let dir = std::env::temp_dir().join(format!("nubi-exe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("App.app/Contents/MacOS")).unwrap();
        let bin = dir.join("App.app/Contents/MacOS/nubi-agent");
        std::fs::write(&bin, b"x").unwrap();
        let file = dir.join("exe");
        // A path with `..` is stored as the real path the app compares.
        write_exe(
            &file,
            Some(&dir.join("App.app/Contents/../Contents/MacOS/nubi-agent")),
        );
        let got = std::fs::read_to_string(&file).unwrap();
        assert_eq!(Path::new(&got), std::fs::canonicalize(&bin).unwrap());
        write_exe(&file, None);
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plist_values_are_escaped() {
        let p = launchd_plist("x", Path::new("/a&b/<c>"), "/p", Path::new("/l"));
        assert!(p.contains("/a&amp;b/&lt;c&gt;"));
    }

    #[test]
    fn http_dates_parse() {
        assert_eq!(
            parse_http_date_ms("Tue, 29 Dec 2026 10:45:00 GMT"),
            Some(1_798_541_100_000)
        );
        assert_eq!(parse_http_date_ms("garbage"), None);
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
            t2_run_code: vec![],
            secret_backend: Backend::File,
            harness_pin: None,
            max_parallel_turns: None,
            display_name: None,
            space_id: None,
            space_name: None,
        }
    }

    /// K-MULTILOCAL N5: one line, the real name in brackets, cut to 40.
    #[test]
    fn the_os_prompt_names_the_agent_on_one_line() {
        assert_eq!(prompt_agent("nubi-2", None), "\"nubi-2\"");
        assert_eq!(prompt_agent("nubi-2", Some("  \n ")), "\"nubi-2\"");
        assert_eq!(
            prompt_agent("nubi-2", Some("Alice (laptop 2)")),
            "\"Alice (laptop 2)\" (nubi-2)"
        );
        let p = prompt_agent(
            "nubi-3",
            Some("line one\nline \"two\"\r\tand a very long tail that goes on"),
        );
        assert!(
            !p.contains('\n') && !p.contains('\r') && !p.contains('\t'),
            "{p}"
        );
        assert!(p.ends_with("…\" (nubi-3)"), "{p}");
        let shown = p.trim_end_matches(" (nubi-3)").trim_matches('"');
        assert_eq!(shown.chars().count(), PROMPT_NAME_MAX, "{shown}");
        assert!(shown.starts_with("line one line 'two' and"), "{shown}");
    }

    /// Pause: the marker holds the first stop's time, survives a second
    /// stop, turns into the resumed note on start and goes on
    /// uninstall/install.
    #[test]
    fn the_pause_marker_is_written_once_and_cleared() {
        let dir = std::env::temp_dir().join(format!("nubi-pause-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(paused_at_in(&dir), None);
        assert!(!clear_paused_in(&dir));
        write_paused_in(&dir, 1_000).unwrap();
        assert_eq!(paused_at_in(&dir), Some(1_000));
        write_paused_in(&dir, 2_000).unwrap();
        assert_eq!(
            paused_at_in(&dir),
            Some(1_000),
            "second stop keeps the time"
        );
        // A marker that can't be parsed still pauses.
        std::fs::write(paused_path_in(&dir), "garbage").unwrap();
        assert_eq!(paused_at_in(&dir), Some(0));
        assert!(clear_paused_in(&dir));
        assert_eq!(paused_at_in(&dir), None);
        // start: the marker becomes the resumed note with the Turn on time
        assert!(
            !resume_paused_in(&dir, 5_000),
            "not paused: nothing to resume"
        );
        write_paused_in(&dir, 3_000).unwrap();
        assert!(resume_paused_in(&dir, 5_000));
        assert_eq!(paused_at_in(&dir), None, "resumed is not paused");
        assert_eq!(read_resumed_in(&dir), Some((3_000, 5_000)));
        // a relaunch before catch-up ends reads the same note (round 2 L1)
        assert_eq!(read_resumed_in(&dir), Some((3_000, 5_000)));
        drop_resumed_in(&dir);
        assert_eq!(read_resumed_in(&dir), None);
        // a note from 5ebc53c (pause time only) still reads
        std::fs::write(resumed_path_in(&dir), "3000").unwrap();
        assert!(matches!(read_resumed_in(&dir), Some((3_000, t)) if t > 3_000));
        // uninstall/install also drop a resumed note nobody read
        write_paused_in(&dir, 4_000).unwrap();
        assert!(resume_paused_in(&dir, 6_000));
        clear_paused_in(&dir);
        assert_eq!(read_resumed_in(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paused_is_its_own_state_not_stopped() {
        // (error, paused, stopped_error, running)
        assert_eq!(service_state(false, true, false, false), "paused");
        assert_eq!(service_state(true, true, true, false), "paused");
        assert_eq!(service_state(false, true, false, true), "running");
        assert_eq!(service_state(true, true, false, true), "error");
        assert_eq!(service_state(false, false, false, false), "stopped");
        assert_eq!(service_state(false, false, true, false), "stopped_error");
        assert_eq!(service_state(false, false, false, true), "running");
        assert_eq!(service_state(true, false, false, false), "error");
        let v = not_installed("nubi-2");
        assert!(v.get("paused_at_ms").is_some_and(|x| x.is_null()), "{v}");
    }

    #[test]
    fn start_and_stop_address_the_same_job_as_install() {
        assert_eq!(
            kickstart_args("gui/501", "nubi-2"),
            ["kickstart", "gui/501/chat.nubi.agent.nubi-2"]
        );
        assert_eq!(
            systemd_start_args("nubi-2"),
            ["--user", "start", "nubi-agent-nubi-2.service"]
        );
        assert_eq!(
            schtasks_run_args("nubi-2"),
            ["/Run", "/TN", "nubi-agent-nubi-2"]
        );
        assert_eq!(
            schtasks_end_args("nubi-2"),
            ["/End", "/TN", "nubi-agent-nubi-2"]
        );
        let create = schtasks_args("nubi-2", Path::new("C:\\n.exe"));
        assert!(create.contains(&"nubi-agent-nubi-2".to_string()));
    }

    #[test]
    fn stop_and_start_parse_as_subcommands() {
        let a = ServiceArgs::try_parse_from(["s", "stop", "--name", "nubi-2"]).unwrap();
        assert!(matches!(a.cmd, Cmd::Stop { name } if name == "nubi-2"));
        let a = ServiceArgs::try_parse_from(["s", "start", "--name", "nubi-2"]).unwrap();
        assert!(matches!(a.cmd, Cmd::Start { name } if name == "nubi-2"));
        assert!(ServiceArgs::try_parse_from(["s", "stop"]).is_err());
    }

    /// durian rv-b4 N1: an empty slot's status has the label keys too.
    #[test]
    fn an_empty_name_still_shows_the_label_keys() {
        let v = not_installed("nubi-2");
        assert_eq!(v["name"], "nubi-2");
        assert_eq!(v["state"], "not_installed");
        for k in ["display_name", "space_id", "space_name"] {
            assert!(v.get(k).is_some_and(|x| x.is_null()), "{k}: {v}");
        }
    }

    #[test]
    fn labels_are_cleaned_and_always_in_status() {
        assert_eq!(clean_label(Some(" a\nb ".into())).as_deref(), Some("ab"));
        assert_eq!(clean_label(Some(" \t".into())), None);
        assert_eq!(clean_label(None), None);
        let home = std::env::temp_dir();
        let mut c = cfg(&home);
        let mut v = serde_json::json!({"name": "laptop"});
        put_labels(&mut v, &c);
        for k in ["display_name", "space_id", "space_name"] {
            assert!(v.get(k).is_some_and(|x| x.is_null()), "{k}: {v}");
        }
        c.display_name = Some("Alice".into());
        c.space_id = Some("acme".into());
        c.space_name = Some("Acme".into());
        put_labels(&mut v, &c);
        assert_eq!(v["display_name"], "Alice");
        assert_eq!(v["space_id"], "acme");
        assert_eq!(v["space_name"], "Acme");
    }

    /// durian rv-b3 L2: a reinstall without label flags keeps the labels
    /// of the same agent; a flag given wins.
    #[test]
    fn a_reinstall_without_labels_keeps_the_old_ones() {
        let mut old = cfg(&std::env::temp_dir());
        old.display_name = Some("Alice".into());
        old.space_id = Some("acme".into());
        old.space_name = Some("Acme".into());
        let none = || Labels {
            display_name: None,
            space_id: None,
            space_name: None,
        };
        let kept = keep_labels(none(), Some(&old));
        assert_eq!(kept.display_name.as_deref(), Some("Alice"));
        assert_eq!(kept.space_id.as_deref(), Some("acme"));
        assert_eq!(kept.space_name.as_deref(), Some("Acme"));
        let given = keep_labels(
            Labels {
                display_name: Some("Bob".into()),
                ..none()
            },
            Some(&old),
        );
        assert_eq!(given.display_name.as_deref(), Some("Bob"));
        assert_eq!(given.space_name.as_deref(), Some("Acme"));
        assert!(keep_labels(none(), None).display_name.is_none());
    }

    /// K-MULTILOCAL M3/N4: an agent installed under another name is
    /// refused; a service.json an old uninstall left (no secret) is not.
    #[test]
    fn one_agent_is_installed_under_one_name() {
        let home = std::env::temp_dir().join(format!("nubi-dup-{}", uuid::Uuid::new_v4()));
        let root = home.join("agents");
        let write = |name: &str, agent: &str| {
            let mut c = cfg(&home);
            c.name = name.into();
            c.agent_id = agent.into();
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(
                root.join(name).join("service.json"),
                serde_json::to_vec(&c).unwrap(),
            )
            .unwrap();
        };
        write("nubi", "alice-pc-1");
        write("nubi-2", "alice-pc-2");
        write("nubi-3", "alice-pc-2"); // left by an old uninstall
        let installed = |n: &str, _: &ServiceConfig| n != "nubi-3";
        assert_eq!(
            installed_elsewhere(&root, "nubi-3", "alice-pc-2", installed).as_deref(),
            Some("nubi-2")
        );
        assert_eq!(
            installed_elsewhere(&root, "nubi-3", "alice-pc-1", installed).as_deref(),
            Some("nubi")
        );
        // Its own name (a reinstall) and the leftover never block
        assert_eq!(
            installed_elsewhere(&root, "nubi-2", "alice-pc-2", installed),
            None
        );
        assert_eq!(
            installed_elsewhere(&root, "nubi", "alice-pc-9", installed),
            None
        );
        // No agents folder yet
        assert_eq!(
            installed_elsewhere(&home.join("none"), "nubi", "alice-pc-1", installed),
            None
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// K-MULTIHARNESS: Claude Code starts as before; a CLI without a tier
    /// mapping, or a name nubi does not know, never starts (WS-1: none but
    /// Claude has a mapping, whatever LOCAL_MULTI_HARNESS says).
    #[test]
    fn only_a_harness_with_a_tier_mapping_starts() {
        let home = std::env::temp_dir();
        let c = cfg(&home);
        let (kind, supported) = local_harness(&c).unwrap();
        assert_eq!(kind, crate::harness::HarnessKind::Claude);
        assert!(supported.is_none(), "Claude keeps its setup-time gate");
        for name in ["codex", "opencode", "gemini", "agy", "bogus"] {
            let mut c = cfg(&home);
            c.harness = name.into();
            c.harness_pin = Some(vec![]);
            assert!(local_harness(&c).is_err(), "{name}");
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
            t2_run_code: vec![],
            t2_run_code_clear: false,
            reset_security: false,
            parallel_turns: None,
        }
    }

    #[test]
    fn parallel_turns_never_asks_and_stays_in_range() {
        let home = std::env::temp_dir().join(format!("nubi-par-{}", uuid::Uuid::new_v4()));
        let mut c = cfg(&home);
        let hash = c.security_hash();
        for n in [3u8, 1, 4] {
            let widened = apply_change(
                &mut c,
                &SetChange {
                    parallel_turns: Some(n),
                    ..none()
                },
                &home,
                None,
            )
            .unwrap();
            assert!(!widened, "no Touch ID for {n}");
            assert_eq!(c.max_parallel_turns, Some(n));
            assert_eq!(c.security_hash(), hash, "unsigned (D2)");
        }
        for bad in [0u8, 5, 9] {
            assert!(apply_change(
                &mut c,
                &SetChange {
                    parallel_turns: Some(bad),
                    ..none()
                },
                &home,
                None
            )
            .is_err());
        }
        assert_eq!(c.max_parallel_turns, Some(4));
    }

    #[test]
    fn set_parses_parallel_turns_1_to_4() {
        let parse = |v: &str| {
            ServiceArgs::try_parse_from(["service", "set", "--name", "n", "--parallel-turns", v])
        };
        for ok in ["1", "2", "3", "4"] {
            match parse(ok).unwrap().cmd {
                Cmd::Set { parallel_turns, .. } => {
                    assert_eq!(parallel_turns, Some(ok.parse().unwrap()))
                }
                _ => panic!("not set"),
            }
        }
        for bad in ["0", "5", "-1", "x"] {
            assert!(parse(bad).is_err(), "{bad}");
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
            &home,
            None
        )
        .unwrap());
        assert!(!apply_change(
            &mut c,
            &SetChange {
                max_tier: Some("T1".into()),
                ..none()
            },
            &home,
            None
        )
        .unwrap());
        assert!(apply_change(
            &mut c,
            &SetChange {
                add_workdir: Some(home.join("proj")),
                label: Some("p".into()),
                ..none()
            },
            &home,
            None
        )
        .unwrap());
        assert!(apply_change(
            &mut c,
            &SetChange {
                add_workdir: Some(home.join(".ssh")),
                label: Some("p".into()),
                ..none()
            },
            &home,
            None
        )
        .is_err());
        assert!(apply_change(
            &mut c,
            &SetChange {
                t2_allow: vec!["curl:*".into()],
                ..none()
            },
            &home,
            None
        )
        .is_err());
        assert!(apply_change(
            &mut c,
            &SetChange {
                t2_allow: vec!["git diff --output=/tmp/x".into()],
                ..none()
            },
            &home,
            None
        )
        .is_err());
        assert!(apply_change(
            &mut c,
            &SetChange {
                t2_run_code: vec!["npm test:*".into()],
                ..none()
            },
            &home,
            None
        )
        .unwrap());
        assert!(apply_change(
            &mut c,
            &SetChange {
                t2_allow: vec!["*".into()],
                ..none()
            },
            &home,
            None
        )
        .is_err());
        assert!(apply_change(
            &mut c,
            &SetChange {
                max_tier: Some("Chat".into()),
                ..none()
            },
            &home,
            None
        )
        .is_err());
    }

    #[test]
    fn reset_security_rebuilds_every_field_from_scratch() {
        let home = std::env::temp_dir().join(format!("nubi-reset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(home.join("d")).unwrap();
        let mut c = cfg(&home);
        // what a tampered file might hold
        c.max_tier = Tier::T3;
        c.workdirs.push(Workdir {
            id: "evil".into(),
            label: "e".into(),
            path: "/".into(),
        });
        c.t2_allow = vec!["curl x".into()];
        c.t2_run_code = vec!["sh evil.sh".into()];
        c.harness_path = "/tmp/evil/claude".into();
        c.path_env = ".:/tmp/evil".into();
        let wd = Workdir {
            id: "default".into(),
            label: "d".into(),
            path: home.join("d"),
        };
        let widened = apply_change(
            &mut c,
            &SetChange {
                reset_security: true,
                ..none()
            },
            &home,
            Some(ResetTo {
                default_workdir: wd.clone(),
                harness_path: "/usr/bin/claude".into(),
                harness_pin: None,
                path_env: "/usr/bin".into(),
            }),
        )
        .unwrap();
        assert!(widened, "signing a new hash asks first");
        assert_eq!(c.max_tier, Tier::T0);
        assert_eq!(c.workdirs, vec![wd]);
        assert!(c.t2_run_code.is_empty());
        assert_eq!(c.harness_path, PathBuf::from("/usr/bin/claude"));
        assert_eq!(c.path_env, "/usr/bin");
        let d = describe_security(&c);
        assert!(
            d.contains("ceiling T0") && d.contains("/usr/bin/claude"),
            "{d}"
        );
    }

    #[test]
    fn only_nubis_own_refusal_stops_the_service() {
        let e = |s: &str| anyhow::anyhow!("{s}");
        assert!(is_token_refusal(&e(
            "Rejected by nubi at u: 401 Unauthorized {\"error\":\"bad token\"}"
        )));
        assert!(is_token_refusal(&e(
            "Rejected by nubi at u: 403 Forbidden {\"error\":{\"code\":\"revoked\"}}"
        )));
        // a captive portal or proxy page
        assert!(!is_token_refusal(&e(
            "Rejected by nubi at u: 403 Forbidden <html>login</html>"
        )));
        assert!(!is_token_refusal(&e(
            "Rejected by nubi at u: 502 Bad Gateway"
        )));
        assert!(is_permanent(&permanent("x")));
        assert!(!is_permanent(&e(
            "Harness not found, 401 forbidden revoked"
        )));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_replaced_or_removed_binary_stops_the_service() {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("nubi-exe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nubi-agent");
        std::fs::write(&exe, "v1").unwrap();
        let every = Duration::from_millis(10);
        // untouched: still waiting
        let w = tokio::time::timeout(
            Duration::from_millis(100),
            binary_replaced(Some(exe.clone()), every),
        )
        .await;
        assert!(w.is_err(), "an untouched binary keeps the service running");
        // replaced the way an app update does: a new file renamed over it
        let watch = tokio::spawn(binary_replaced(Some(exe.clone()), every));
        tokio::time::sleep(Duration::from_millis(30)).await;
        let new = dir.join("nubi-agent.new");
        std::fs::write(&new, "v2").unwrap();
        std::fs::rename(&new, &exe).unwrap();
        let why = tokio::time::timeout(Duration::from_secs(2), watch)
            .await
            .unwrap()
            .unwrap();
        assert!(why.contains("replaced"), "{why}");
        // removed (the app went to the Trash)
        let watch = tokio::spawn(binary_replaced(Some(exe.clone()), every));
        tokio::time::sleep(Duration::from_millis(30)).await;
        std::fs::remove_file(&exe).unwrap();
        let why = tokio::time::timeout(Duration::from_secs(2), watch)
            .await
            .unwrap()
            .unwrap();
        assert!(why.contains("removed"), "{why}");
        // no path known: never resolves
        let w = tokio::time::timeout(Duration::from_millis(50), binary_replaced(None, every)).await;
        assert!(w.is_err());
        let _ = std::fs::remove_dir_all(&dir);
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
