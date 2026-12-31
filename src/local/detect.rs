//! `nubi-agent detect`: which coding CLIs this laptop has, their versions
//! and whether they are logged in (v3 D8, v5 X8). Never reads or prints a
//! credential: login is the CLI's own status command, else whether a
//! credential file or keychain item exists (attributes only, no prompt).

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::ValueEnum;
use serde::Serialize;

use crate::harness::HarnessKind;

use super::tier::Tier;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize, PartialEq)]
pub struct HarnessReport {
    pub id: String,
    pub found: bool,
    pub selectable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<&'static str>,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    /// true / false, or null when it could not be told.
    pub logged_in: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_check: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tiers: Vec<Tier>,
    /// Whether this install is offered as a local agent at all (rv-ws2
    /// L5). `tiers: []` with `offered: true` is Chat only; `offered: false`
    /// is not offered (version, binary or self-test not proven).
    pub offered: bool,
    /// The CLI's OS sandbox works on this computer (Codex); null when the
    /// CLI has none or it was not checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_ok: Option<bool>,
    /// The CLI's model-free config self-test (D3/N2) itself passed; null
    /// when not run. A recorded binary may still be offered when it fails
    /// (D9): `offered` says so, not this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_test_ok: Option<bool>,
    /// G1: `subscription` (only the owner may trigger it) or `api_key`,
    /// never from a credential file. A **hint** only (durian rv-ws1 L7):
    /// told from the env of whatever ran `detect` (the desktop), filtered
    /// the way a run's is. The service decides for itself at start from its
    /// own env (logged as "CLI auth ... (G1)"), and a member's Work run
    /// must still show the key on the real invocation; only that counts.
    pub auth_mode: super::auth::AuthMode,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub harnesses: Vec<HarnessReport>,
    /// `login_shell` when PATH came from the user's login shell, else
    /// `process`.
    pub path_source: &'static str,
}

/// The user's login-shell PATH: what a terminal sees, unlike launchd or a
/// systemd unit (H3). Falls back to this process's PATH. The shell runs in
/// its own session ([`login_path_blocking`]): from a background terminal
/// job or a pty it would otherwise stop on SIGTTIN (round 5 L9).
pub async fn login_path() -> (String, &'static str) {
    if let Ok(Some(p)) = tokio::task::spawn_blocking(login_path_blocking).await {
        return (p, "login_shell");
    }
    (
        absolute_only(&std::env::var("PATH").unwrap_or_default()),
        "process",
    )
}

/// [`login_path`] without a runtime, for `service run` before it starts
/// one. None when the shell gives nothing usable.
pub fn login_path_blocking() -> Option<String> {
    #[cfg(unix)]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let out = super::proc::output_timeout(
            std::process::Command::new(&shell).args(["-lic", LOGIN_PATH_SCRIPT]),
            None,
            PROBE_TIMEOUT,
        )
        .ok()?;
        parse_login_path(&out.stdout)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(unix)]
const LOGIN_PATH_SCRIPT: &str = "printf '__NUBI_PATH__%s__NUBI_END__' \"$PATH\"";

#[cfg(unix)]
fn parse_login_path(stdout: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(stdout);
    s.split("__NUBI_PATH__")
        .nth(1)
        .and_then(|r| r.split("__NUBI_END__").next())
        .map(absolute_only)
        .filter(|p| !p.trim().is_empty())
}

/// Only absolute entries (durian L4): `.` or `node_modules/.bin` on PATH
/// would run whatever a cloned repo puts there when the harness's cwd is
/// the work folder.
pub fn absolute_only(path: &str) -> String {
    let kept: Vec<std::path::PathBuf> = std::env::split_paths(path)
        .filter(|p| p.is_absolute())
        .collect();
    std::env::join_paths(kept)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// First executable `bin` on `path`.
pub fn which(bin: &str, path: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let cand = dir.join(bin);
        if is_executable(&cand) {
            return Some(cand);
        }
        #[cfg(windows)]
        for ext in ["exe", "cmd", "bat"] {
            let c = cand.with_extension(ext);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

async fn run_probe(bin: &Path, args: &[&str], path_env: &str) -> Result<(bool, String), String> {
    let mut cmd = tokio::process::Command::new(bin);
    let cmd = super::proc::no_window_async(&mut cmd)
        .args(args)
        .env("PATH", path_env)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(PROBE_TIMEOUT, cmd).await {
        Ok(Ok(out)) => Ok((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )),
        Ok(Err(e)) => Err(format!("cannot run: {e}")),
        Err(_) => Err(format!("timed out after {}s", PROBE_TIMEOUT.as_secs())),
    }
}

/// `2.1.322 (Claude Code)` -> `2.1.322`: the first token with a digit.
pub fn version_of(out: &str) -> Option<String> {
    out.split_whitespace()
        .find(|t| {
            t.chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() || c == 'v')
        })
        .map(|t| t.trim_start_matches('v').to_string())
        .filter(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))
}

/// Where a CLI keeps its login, relative to home, when it has no status
/// command. Existence only.
fn credential_files(kind: HarnessKind) -> &'static [&'static str] {
    match kind {
        HarnessKind::Codex => &[".codex/auth.json"],
        HarnessKind::Gemini => &[".gemini/oauth_creds.json"],
        HarnessKind::Opencode => &[".local/share/opencode/auth.json"],
        _ => &[],
    }
}

/// The oldest Claude Code the local agent runs with: the version the tier
/// mapping was tested on, the first with `--restricted` and `dontAsk`.
pub const MIN_CLAUDE: (u64, u64, u64) = (2, 1, 322);

/// `2.1.358` -> `(2, 1, 358)`; a missing patch reads as 0.
fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.').map(|p| {
        p.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<u64>()
            .ok()
    });
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

/// The tiers a Claude Code version supports: all four from [`MIN_CLAUDE`];
/// none for an older or unreadable version (Chat only until it passes the
/// headless acceptance).
pub fn claude_tiers(version: Option<&str>) -> Vec<Tier> {
    match version.and_then(parse_version) {
        Some(v) if v >= MIN_CLAUDE => vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3],
        _ => Vec::new(),
    }
}

/// The service refuses to start on a Claude Code it cannot drive (e2e F1):
/// every run passes `--restricted`, which an older CLI rejects only once a
/// request is already being worked on. `out` is what `claude --version`
/// printed; `Err` is the message to stop with. An unreadable version is
/// refused too (fail closed).
pub fn check_claude_version(out: Result<&str, &str>) -> Result<String, String> {
    let (a, b, c) = MIN_CLAUDE;
    let update =
        "update it (npm i -g @anthropic-ai/claude-code@latest) and start the service again";
    let out = out.map_err(|e| {
        format!("cannot read the Claude Code version ({e}); nubi-agent needs {a}.{b}.{c} or newer: {update}")
    })?;
    let Some(v) = version_of(out) else {
        return Err(format!(
            "cannot read the Claude Code version from {:?}; nubi-agent needs {a}.{b}.{c} or newer: {update}",
            out.trim().chars().take(80).collect::<String>()
        ));
    };
    match parse_version(&v) {
        Some(n) if n >= MIN_CLAUDE => Ok(v),
        Some(_) => Err(format!(
            "Claude Code {v} is too old: nubi-agent needs {a}.{b}.{c} or newer; {update}"
        )),
        None => Err(format!(
            "cannot read the Claude Code version {v:?}; nubi-agent needs {a}.{b}.{c} or newer: {update}"
        )),
    }
}

/// Why the service may not start on the installed Claude Code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeRefusal {
    /// Too old, or a version it printed but that can't be read: only its
    /// owner can fix that, restarting won't.
    Permanent(String),
    /// `claude --version` could not run, timed out or failed (a slow boot,
    /// a PATH not there yet): worth another try by launchd/systemd. Still
    /// fail closed, nothing runs until the check passes (durian #87 L3).
    Retry(String),
}

impl ClaudeRefusal {
    pub fn message(&self) -> &str {
        match self {
            ClaudeRefusal::Permanent(m) | ClaudeRefusal::Retry(m) => m,
        }
    }
}

/// [`check_claude_version`] on the CLI at `bin`.
pub async fn claude_supported(bin: &Path, path_env: &str) -> Result<String, ClaudeRefusal> {
    let retry = |why: &str| ClaudeRefusal::Retry(check_claude_version(Err(why)).unwrap_err());
    match run_probe(bin, &["--version"], path_env).await {
        Ok((true, out)) => check_claude_version(Ok(&out)).map_err(ClaudeRefusal::Permanent),
        Ok((false, _)) => Err(retry("`claude --version` failed")),
        Err(e) => Err(retry(&e)),
    }
}

async fn probe(kind: HarnessKind, path_env: &str, home: Option<&Path>) -> HarnessReport {
    let id = kind
        .to_possible_value()
        .map(|v| v.get_name().to_string())
        .unwrap_or_default();
    let harness = kind.harness();
    // K-MULTIHARNESS: a CLI is offered only with a proven tier mapping, and
    // (other than Claude Code) only with the rollout flag on.
    let mapped = harness.has_local_mapping();
    let selectable =
        mapped && (kind == HarnessKind::Claude || super::config::multi_harness_enabled());
    let mut r = HarnessReport {
        id,
        found: false,
        selectable,
        status: (!selectable).then_some("segera"),
        path: None,
        version: None,
        logged_in: None,
        login_check: None,
        error: None,
        tiers: Vec::new(),
        offered: false,
        sandbox_ok: None,
        self_test_ok: None,
        auth_mode: harness.auth_mode(&crate::harness::child_env(harness.as_ref(), &[])),
    };
    let Some(path) = which(harness.binary(), path_env) else {
        return r;
    };
    r.found = true;
    match run_probe(&path, &["--version"], path_env).await {
        Ok((_, out)) => r.version = version_of(&out),
        Err(e) => r.error = Some(e),
    }
    if let Some(argv) = harness.login_probe() {
        r.login_check = Some(format!("{} {}", harness.binary(), argv.join(" ")));
        match run_probe(&path, argv, path_env).await {
            Ok((ok, out)) => {
                r.logged_in = harness.login_state(ok, &out);
            }
            Err(e) => {
                r.error.get_or_insert(e);
            }
        }
        if kind == HarnessKind::Claude && r.logged_in != Some(true) {
            // Claude Code's subscription login lives in the keychain on
            // macOS: an attribute-only query, never the secret.
            if let Some(true) = super::keychain::item_exists("Claude Code-credentials") {
                r.logged_in = Some(true);
                r.login_check = Some("keychain item present".into());
            }
        }
    }
    // No status command, or one whose answer could not be read (Codex
    // exits 0 either way): whether the CLI's login file exists, never
    // what is in it (D11).
    if let (None, Some(home)) = (r.logged_in, home) {
        let files = credential_files(kind);
        if !files.is_empty() {
            let present = files.iter().any(|f| home.join(f).exists());
            r.logged_in = Some(present);
            r.login_check = Some(if present {
                "credential file present".into()
            } else {
                "credential file absent".into()
            });
        }
    }
    if selectable {
        let probe = if kind == HarnessKind::Claude {
            // Claude Code's version gate stays as it was until WS-1b.
            super::tier::LocalProbe {
                version: r.version.clone(),
                logged_in: r.logged_in,
                ..Default::default()
            }
        } else {
            // Version, native binary, sandbox and the config self-test
            // alone (D3/N2), as the service probes them at start.
            let bin = path.clone();
            let mut p = tokio::task::spawn_blocking(move || {
                let h = kind.harness();
                let mut p = h.local_probe(&bin);
                if p.self_test_ok.is_none() {
                    p.self_test_ok = Some(h.config_self_test(&bin).is_ok());
                }
                p
            })
            .await
            .unwrap_or_default();
            p.logged_in = r.logged_in;
            r.sandbox_ok = p.sandbox_ok;
            r.self_test_ok = p.self_test_ok;
            p
        };
        let tiers = harness.local_tiers(&probe);
        r.offered = tiers.is_some();
        r.tiers = tiers.unwrap_or_default();
    }
    r.path = Some(path);
    r
}

/// Every harness in the registry, probed side by side.
pub async fn detect_with(path_env: &str, path_source: &'static str, home: Option<&Path>) -> Report {
    let probes = HarnessKind::value_variants()
        .iter()
        .map(|k| probe(*k, path_env, home));
    Report {
        harnesses: futures::future::join_all(probes).await,
        path_source,
    }
}

pub async fn detect() -> Report {
    let (path, source) = login_path().await;
    detect_with(&path, source, dirs::home_dir().as_deref()).await
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn stub(dir: &Path, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("nubi-detect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn an_old_or_unreadable_claude_is_refused() {
        assert_eq!(
            check_claude_version(Ok("2.1.358 (Claude Code)\n")),
            Ok("2.1.358".into())
        );
        assert_eq!(check_claude_version(Ok("2.1.322")), Ok("2.1.322".into()));
        assert!(check_claude_version(Ok("3.0")).is_ok());
        let old = check_claude_version(Ok("2.1.137 (Claude Code)")).unwrap_err();
        assert!(
            old.contains("2.1.137 is too old") && old.contains("2.1.322"),
            "{old}"
        );
        for bad in [Ok("Claude Code"), Ok(""), Err("cannot run: no such file")] {
            let e = check_claude_version(bad).unwrap_err();
            assert!(e.contains("cannot read the Claude Code version"), "{e}");
        }
    }

    #[tokio::test]
    async fn the_probe_checks_the_installed_cli() {
        let d = tmp();
        stub(&d, "claude", r#"echo "2.1.137 (Claude Code)""#);
        let path = d.to_string_lossy().into_owned();
        let e = claude_supported(&d.join("claude"), &path)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, ClaudeRefusal::Permanent(m) if m.contains("too old")),
            "{e:?}"
        );
        stub(&d, "claude", r#"echo "Claude Code""#);
        assert!(matches!(
            claude_supported(&d.join("claude"), &path).await,
            Err(ClaudeRefusal::Permanent(_))
        ));
        stub(&d, "claude", r#"echo "2.1.358 (Claude Code)""#);
        assert_eq!(
            claude_supported(&d.join("claude"), &path).await,
            Ok("2.1.358".into())
        );
        // durian #87 L3: a CLI that fails or can't run is tried again
        stub(&d, "claude", "exit 1");
        assert!(matches!(
            claude_supported(&d.join("claude"), &path).await,
            Err(ClaudeRefusal::Retry(_))
        ));
        let e = claude_supported(&d.join("missing"), &path)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, ClaudeRefusal::Retry(m) if m.contains("cannot read the Claude Code version")),
            "{e:?}"
        );
    }

    fn find<'a>(r: &'a Report, id: &str) -> &'a HarnessReport {
        r.harnesses.iter().find(|h| h.id == id).unwrap()
    }

    #[tokio::test]
    async fn nothing_installed_reports_every_harness_not_found() {
        let bin = tmp();
        let r = detect_with(bin.to_str().unwrap(), "process", Some(&bin)).await;
        assert_eq!(r.harnesses.len(), HarnessKind::value_variants().len());
        assert!(r.harnesses.iter().all(|h| !h.found));
        assert!(find(&r, "claude").selectable);
        assert_eq!(find(&r, "codex").status, Some("segera"));
    }

    #[tokio::test]
    async fn installed_logged_out_and_logged_in() {
        let bin = tmp();
        stub(
            &bin,
            "claude",
            r#"case "$1" in --version) echo "2.1.322 (Claude Code)";; auth) echo '{"loggedIn": false}'; exit 1;; esac"#,
        );
        let r = detect_with(bin.to_str().unwrap(), "login_shell", Some(&bin)).await;
        let c = find(&r, "claude");
        assert!(c.found && c.selectable);
        assert_eq!(c.path.as_deref(), Some(bin.join("claude").as_path()));
        assert_eq!(c.version.as_deref(), Some("2.1.322"));
        assert_eq!(c.logged_in, Some(false));
        assert_eq!(c.tiers, [Tier::T0, Tier::T1, Tier::T2, Tier::T3]);
        assert_eq!(r.path_source, "login_shell");

        stub(
            &bin,
            "claude",
            r#"case "$1" in --version) echo "2.1.322 (Claude Code)";; auth) echo '{"loggedIn": true, "authMethod": "claude.ai"}';; esac"#,
        );
        let r = detect_with(bin.to_str().unwrap(), "login_shell", Some(&bin)).await;
        assert_eq!(find(&r, "claude").logged_in, Some(true));
    }

    #[tokio::test]
    async fn several_clis_only_claude_selectable_and_secrets_never_printed() {
        let bin = tmp();
        stub(
            &bin,
            "claude",
            r#"case "$1" in --version) echo 2.1.400;; auth) echo '{"loggedIn": true}';; esac"#,
        );
        stub(&bin, "codex", "echo codex-cli 0.50.0");
        stub(&bin, "gemini", "echo 0.9.1");
        std::fs::create_dir_all(bin.join(".codex")).unwrap();
        std::fs::write(
            bin.join(".codex/auth.json"),
            r#"{"token":"sk-FAKE-SECRET-123"}"#,
        )
        .unwrap();
        let r = detect_with(bin.to_str().unwrap(), "process", Some(&bin)).await;
        let codex = find(&r, "codex");
        assert!(codex.found && !codex.selectable && codex.tiers.is_empty());
        assert_eq!(codex.version.as_deref(), Some("0.50.0"));
        assert_eq!(codex.logged_in, Some(true));
        assert_eq!(find(&r, "gemini").logged_in, Some(false));
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("sk-FAKE-SECRET-123"));
    }

    #[tokio::test]
    async fn a_hanging_cli_times_out_and_the_rest_are_still_reported() {
        let bin = tmp();
        stub(&bin, "claude", "exec /bin/sleep 30");
        stub(&bin, "gemini", "echo 0.9.1");
        let t = std::time::Instant::now();
        let r = detect_with(bin.to_str().unwrap(), "process", Some(&bin)).await;
        assert!(t.elapsed() < Duration::from_secs(15));
        let c = find(&r, "claude");
        assert!(c.found && c.version.is_none() && c.error.is_some());
        assert!(c.tiers.is_empty());
        assert_eq!(find(&r, "gemini").version.as_deref(), Some("0.9.1"));
    }

    #[test]
    fn old_or_unknown_claude_gets_no_tiers() {
        assert!(claude_tiers(Some("2.1.200")).is_empty());
        assert!(claude_tiers(None).is_empty());
        assert_eq!(claude_tiers(Some("2.2.0")).len(), 4);
    }

    /// Credential files are checked by existence only: one nobody can read
    /// still counts as present, and its content never reaches the report.
    #[tokio::test]
    async fn credential_files_are_never_opened() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tmp();
        stub(&bin, "codex", "echo codex-cli 0.180.0");
        std::fs::create_dir_all(bin.join(".codex")).unwrap();
        let auth = bin.join(".codex/auth.json");
        std::fs::write(&auth, r#"{"token":"sk-UNREADABLE"}"#).unwrap();
        std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = detect_with(bin.to_str().unwrap(), "process", Some(&bin)).await;
        let codex = find(&r, "codex");
        assert_eq!(codex.logged_in, Some(true));
        assert_eq!(
            codex.login_check.as_deref(),
            Some("credential file present")
        );
        assert!(!serde_json::to_string(&r).unwrap().contains("sk-UNREADABLE"));
    }

    /// K-MULTIHARNESS: every CLI says which tiers it supports and how it
    /// pays; one without a mapping is "segera" with no tiers.
    #[tokio::test]
    async fn every_harness_reports_tiers_status_and_auth_mode() {
        let bin = tmp();
        stub(
            &bin,
            "claude",
            r#"case "$1" in --version) echo 2.1.322;; auth) echo '{"loggedIn": true}';; esac"#,
        );
        stub(&bin, "opencode", "echo 1.19.6");
        let r = detect_with(bin.to_str().unwrap(), "process", Some(&bin)).await;
        let json = serde_json::to_value(&r).unwrap();
        for h in json["harnesses"].as_array().unwrap() {
            assert!(h["tiers"].is_array(), "{h}");
            assert!(h["auth_mode"].is_string(), "{h}");
        }
        let c = find(&r, "claude");
        assert!(c.selectable && c.status.is_none());
        assert_eq!(c.tiers, [Tier::T0, Tier::T1, Tier::T2, Tier::T3]);
        let oc = find(&r, "opencode");
        assert!(oc.found && !oc.selectable && oc.tiers.is_empty());
        assert_eq!(oc.status, Some("segera"));
    }

    #[test]
    fn relative_path_entries_are_dropped() {
        let p = absolute_only("/usr/bin:.:node_modules/.bin::/opt/x/bin");
        assert_eq!(p, "/usr/bin:/opt/x/bin");
    }
}
