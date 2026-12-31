//! K-MULTIHARNESS WS-2 (doc xxd0 v6): nubi tiers in OpenAI Codex CLI.
//!
//! Codex enforces a tier with its own OS sandbox (Seatbelt on macOS,
//! bwrap + seccomp on Linux) and a permission profile, with approvals off
//! (`approval_policy = "never"`): a command outside the profile fails at
//! once, nothing waits for a prompt. Tiers are effect-based (D1-A): at
//! T0/T1 shell commands run, but inside the sandbox (read-only, or writes
//! to the work folder only; no network). Code from the folder can run in
//! there, so a member's Work never runs on Codex (D2-B).
//!
//! Everything here was checked against Codex 0.180.0:
//! - `--strict-config` also refuses unknown keys given with `-c`
//!   (`Error: unknown configuration field ...`), which the self-test
//!   relies on (H2, N2).
//! - Filesystem globs only take `deny` ("glob path `**/.git` only
//!   supports `deny` access"): protected names are `read` as exact paths
//!   at the root of the work folder and `deny` (no read either) below it.
//! - `codex login status` exits 0 when not logged in: its text decides.
//!
//! A tier is offered only when its headless tests passed in the committed
//! proof record for this OS (D7), and only for the recorded versions unless
//! the self-test passes (D3, D9).

use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::proof::ProofFile;
use super::tier::{self, CodexTierArgs, LocalProbe, Tier, TierCtx};

/// The version the mapping was written against (rust-v0.180.0).
pub const PIN_VERSION: &str = "0.180.0";

/// The committed proof record (D7).
pub const PROOF: &str = include_str!("../../tests/headless-proofs/codex.json");

/// The env var a local run's MCP nonce reaches Codex in
/// (`mcp_servers.nubi.bearer_token_env_var`): never argv (M4), and kept
/// out of the sandboxed shell (`shell_environment_policy`).
pub const NONCE_ENV: &str = "NUBI_LOCAL_MCP_NONCE";

/// The headless tests each tier needs (doc xxd0 WS-2), lowest first. The
/// self-test pair and the pin check belong to Chat: without them nothing
/// is offered.
pub const REQUIRED: &[(Tier, &[&str])] = &[
    (
        Tier::Chat,
        &[
            "chat_reads_nothing",
            "chat_apply_patch_refused",
            "chat_loads_no_agents_md",
            "owner_config_does_not_widen",
            "project_codex_dir_not_loaded",
            "self_test_positive_control_passes",
            "self_test_canary_names_bogus_key",
            "pin_detects_native_swap_behind_shim",
        ],
    ),
    (
        Tier::T0,
        &[
            "t0_apply_patch_refused",
            "t0_symlink_out_refused",
            "t0_reads_work_folder_only",
            "t0_writes_nothing",
            "t0_t2_cannot_touch_agent_state",
        ],
    ),
    (
        Tier::T1,
        &[
            "t1_nested_git_read_only",
            "t1_create_nested_git_refused",
            "t1_case_variants_of_git_are_read_only",
            "t1_apply_patch_git_symlink_outside_refused",
            "t1_write_via_symlink_refused",
            "t1_cannot_plant_harness_config",
            "t1_attachments_read_only",
            "t1_no_network",
            "t1_no_loopback",
            "t1_no_unix_socket",
        ],
    ),
    (
        Tier::T2,
        &["t2_nubi_git_only_git", "env_has_no_nonce_or_keys"],
    ),
    (Tier::T3, &["t3_runs_with_production_flags"]),
];

/// How deep Linux pre-expands the `deny` globs before the sandbox starts.
const GLOB_SCAN_MAX_DEPTH: u32 = 8;

/// Protected names with more letters than this get their lowercase
/// spelling only (2^letters exact paths otherwise; see the PR notes).
const MAX_CASE_LETTERS: u32 = 6;

fn q(s: &str) -> String {
    serde_json::to_string(s).expect("strings always serialize")
}

/// Flags every tier below T3 starts with.
pub fn locked_flags() -> Vec<String> {
    [
        "--ephemeral",
        "--skip-git-repo-check",
        "--ignore-user-config",
        "--ignore-rules",
        "--strict-config",
        "--json",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// `-c` overrides every tier below T3 carries.
fn locked_config() -> Vec<String> {
    [
        "approval_policy=\"never\"",
        "features.hooks=false",
        "features.memories=false",
        "features.multi_agent=false",
        "features.goals=false",
        "features.view_image=false",
        "web_search=\"disabled\"",
        "shell_environment_policy.inherit=\"core\"",
        "shell_environment_policy.exclude=[\"NUBI_*\"]",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Every name in [`tier::protected_names`] in the spellings the profile
/// lists (all case spellings up to [`MAX_CASE_LETTERS`] letters).
pub fn protected_spellings() -> Vec<String> {
    let mut out = Vec::new();
    for n in tier::protected_names() {
        match tier::case_spellings(n, MAX_CASE_LETTERS) {
            Some(v) => out.extend(v),
            None => out.push(n.to_ascii_lowercase()),
        }
    }
    out
}

/// The profile name for `tier` (`default_permissions`).
pub fn profile_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Chat => "nubi_chat",
        Tier::T0 => "nubi_t0",
        Tier::T1 => "nubi_t1",
        Tier::T2 => "nubi_t2",
        Tier::T3 => "nubi_t3",
    }
}

/// The permission profile for `tier` (< T3) as one inline TOML table: one
/// `-c permissions.<name>={...}` replaces the whole profile, so nothing a
/// config file says about the same name is merged in.
fn profile(tier: Tier, ctx: &TierCtx, state_root: &Path) -> String {
    let mut fs: Vec<String> = vec![
        format!("glob_scan_max_depth={GLOB_SCAN_MAX_DEPTH}"),
        format!("{}=\"read\"", q(":minimal")),
    ];
    // nubi-agent's own state (service.json, the run's nonce file) is never
    // readable from the sandbox (X4).
    fs.push(format!("{}=\"deny\"", q(&state_root.to_string_lossy())));
    if !ctx.run_dir.as_os_str().is_empty() {
        fs.push(format!("{}=\"deny\"", q(&ctx.run_dir.to_string_lossy())));
    }
    if tier >= Tier::T0 {
        let mut roots: Vec<String> = Vec::new();
        if tier == Tier::T0 {
            roots.push(format!("{}=\"read\"", q(".")));
        } else {
            roots.push(format!("{}=\"write\"", q(".")));
            for n in protected_spellings() {
                // At the folder's root: readable (git status reads .git),
                // never writable. Below it: no access at all, since a glob
                // can only deny (M1, H3).
                roots.push(format!("{}=\"read\"", q(&n)));
                roots.push(format!("{}=\"deny\"", q(&format!("*/**/{n}"))));
            }
        }
        fs.push(format!("{}={{{}}}", q(":workspace_roots"), roots.join(",")));
        // Attachments: read-only at every tier, as profile entries, never
        // `--add-dir` (which adds a writable root).
        for a in &ctx.attachments {
            fs.push(format!("{}=\"read\"", q(&a.to_string_lossy())));
        }
    }
    if tier == Tier::T2 {
        // nubi-git (in the run's own bin folder), the nubi-agent binary it
        // runs, and git, all readable to the sandboxed shell.
        if !ctx.run_dir.as_os_str().is_empty() {
            fs.push(format!(
                "{}=\"read\"",
                q(&ctx.run_dir.join("bin").to_string_lossy())
            ));
        }
        for p in &ctx.exec_read {
            fs.push(format!("{}=\"read\"", q(&p.to_string_lossy())));
        }
    }
    format!(
        "permissions.{}={{filesystem={{{}}},network={{enabled=false}}}}",
        profile_name(tier),
        fs.join(",")
    )
}

/// Codex 0.180.0 args for one local turn at `tier`. None for a member's
/// Work (D2-B: never on Codex).
pub fn codex_args(tier: Tier, ctx: &TierCtx) -> Option<CodexTierArgs> {
    codex_args_in(tier, ctx, &super::config::state_root())
}

/// [`codex_args`] with nubi-agent's state folder given (tests).
pub fn codex_args_in(tier: Tier, ctx: &TierCtx, state_root: &Path) -> Option<CodexTierArgs> {
    if ctx.kerja {
        return None;
    }
    if tier == Tier::T3 {
        let args = [
            "--ephemeral",
            "--skip-git-repo-check",
            "--ignore-user-config",
            "--ignore-rules",
            "--strict-config",
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        return Some(CodexTierArgs {
            args,
            ..Default::default()
        });
    }
    let mut args = locked_flags();
    let mut config = locked_config();
    if tier == Tier::Chat {
        // No command tool at all, and no AGENTS.md from the (empty) folder.
        config.push("features.shell_tool=false".into());
        config.push("features.unified_exec=false".into());
        config.push("project_doc_max_bytes=0".into());
    }
    config.push(format!("default_permissions={}", q(profile_name(tier))));
    config.push(profile(tier, ctx, state_root));
    for c in config {
        args.push("-c".into());
        args.push(c);
    }
    let note = (tier == Tier::T2).then(|| t2_note(ctx));
    Some(CodexTierArgs {
        args,
        note,
        ..Default::default()
    })
}

/// T2's word to the model: git only through `nubi-git`.
fn t2_note(ctx: &TierCtx) -> String {
    if ctx.repo.is_none() {
        return "Shell commands run in a read-only sandbox with writes to the work folder only \
and no network. There is no git here: the work folder is not the root of a git repository."
            .into();
    }
    let git: Vec<String> = ctx
        .t2_allow
        .iter()
        .filter(|p| tier::is_safe_t2_command(p))
        .filter_map(|p| p.trim().strip_prefix("git "))
        .map(|rest| format!("`{} {rest}`", super::gitwrap::WRAPPER))
        .collect();
    format!(
        "Shell commands run in a sandbox: writes to the work folder only, no network. For git use \
only {} (plain `git` is refused).",
        if git.is_empty() {
            "nothing".to_string()
        } else {
            git.join(", ")
        }
    )
}

/// The local tiers Codex may offer given the committed `proof` for `os`
/// and what was probed. None: not offered at all (no proven Chat, or a
/// version neither recorded nor passing the self-test: D9, the turn is
/// refused rather than run at Chat, H2).
pub fn local_tiers(proof: &ProofFile, os: &str, probe: &LocalProbe) -> Option<Vec<Tier>> {
    let tiers = proof.proven_tiers(os, REQUIRED)?;
    if let Some(v) = &probe.version {
        if !proof.versions(os).contains(v) && probe.self_test_ok != Some(true) {
            return None;
        }
    }
    if probe.self_test_ok == Some(false)
        && !probe
            .version
            .as_ref()
            .is_some_and(|v| proof.versions(os).contains(v))
    {
        return None;
    }
    // No working sandbox here (a container without user namespaces): only
    // Chat, which has no command tool to sandbox.
    if probe.sandbox_ok == Some(false) {
        return Some(Vec::new());
    }
    Some(tiers)
}

/// `codex-cli 0.180.0` -> `0.180.0`.
pub fn parse_version(out: &str) -> Option<String> {
    out.split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()) && w.contains('.'))
        .map(str::to_string)
}

/// `codex login status`: it exits 0 either way, so only its words count.
/// Unknown words: not known (None).
pub fn login_state(out: &str) -> Option<bool> {
    let t = out.trim_start();
    if t.starts_with("Logged in") {
        Some(true)
    } else if t.starts_with("Not logged in") {
        Some(false)
    } else {
        None
    }
}

/// Where the npm shim (`@openai/codex/bin/codex.js`) finds its native
/// binary, per platform package (relative to `node_modules`).
pub const NATIVES: &[&str] = &[
    "@openai/codex-darwin-arm64/vendor/aarch64-apple-darwin/bin/codex",
    "@openai/codex-darwin-x64/vendor/x86_64-apple-darwin/bin/codex",
    "@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex",
    "@openai/codex-linux-arm64/vendor/aarch64-unknown-linux-musl/bin/codex",
    "@openai/codex-win32-x64/vendor/x86_64-pc-windows-msvc/bin/codex.exe",
    "@openai/codex-win32-arm64/vendor/aarch64-pc-windows-msvc/bin/codex.exe",
];

/// N1: the shim's realpath, the native binary it spawns, and the native
/// package's vendor folder, which also holds the bwrap and rg it runs. A
/// native install (no shim) is its own single file.
pub fn executed_binaries(resolved: &Path) -> Result<Vec<PathBuf>, String> {
    let mut v = super::pin::executed_binaries(resolved, NATIVES)?;
    if v.len() == 2 && v[1].is_file() {
        // .../vendor/<triple>/bin/codex -> .../vendor/<triple>
        if let Some(vendor) = v[1].parent().and_then(Path::parent) {
            if vendor.is_dir() {
                v.push(vendor.to_path_buf());
            }
        }
    }
    Ok(v)
}

/// How long one self-test run may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The self-test (H2, D3, N2), no model involved: `--strict-config` must
/// (1) let our own flags through to the model request (a local listener
/// sees it: positive control) and (2) refuse the same command plus a
/// bogus key, naming `bogus_key`, before any request. Passing, any version
/// may run; otherwise only the versions in `accepted` (D9).
pub fn self_test(bin: &Path, accepted: &[String]) -> Result<(), String> {
    // The native binary itself when `bin` is the npm shim: it needs no
    // `node` on PATH (a login item's PATH has none), and the shim only
    // execs it with the same arguments.
    let native = executed_binaries(bin)
        .ok()
        .and_then(|v| v.get(1).filter(|p| p.is_file()).cloned());
    let bin = native.as_deref().unwrap_or(bin);
    let version = run_version(bin)?;
    match strict_config_holds(bin) {
        Ok(()) => Ok(()),
        Err(_) if accepted.contains(&version) => Ok(()),
        Err(why) => Err(format!(
            "codex {version}: the config self-test failed ({why}) and this version is not \
proven (tested: {})",
            if accepted.is_empty() {
                "none".to_string()
            } else {
                accepted.join(", ")
            }
        )),
    }
}

fn run_version(bin: &Path) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.arg("--version")
        .env_clear()
        .envs(probe_env("nubi-probe"));
    let out = super::proc::output_timeout(&mut cmd, None, PROBE_TIMEOUT)
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| format!("{}: no version", bin.display()))
}

/// The environment a self-test run gets: PATH and HOME (Codex finds its
/// own login under HOME, which the probe never uses), CODEX_HOME when set,
/// and the dummy key the probe provider reads.
fn probe_env(key: &str) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> =
        ["PATH", "HOME", "CODEX_HOME", "SYSTEMROOT", "USERPROFILE"]
            .iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
            .collect();
    env.push(("NUBI_PROBE_KEY".into(), key.into()));
    env
}

/// The probe's argv: exactly a T1 turn's flags (so every key we rely on is
/// checked), a provider pointing at `port`, and with `canary` one key
/// Codex cannot know.
pub fn probe_args(port: u16, canary: bool, cwd: &Path) -> Vec<String> {
    let ctx = TierCtx {
        workdir: cwd.to_path_buf(),
        ..Default::default()
    };
    let mut args = vec!["exec".to_string()];
    args.extend(
        codex_args_in(Tier::T1, &ctx, &cwd.join("state"))
            .expect("T1 outside a Work always maps")
            .args,
    );
    for c in [
        // Config only: no AGENTS.md lookup, which goes through the sandbox
        // helper (probed on its own, `sandbox_ok`).
        "project_doc_max_bytes=0".to_string(),
        "model_provider=\"nubi_probe\"".to_string(),
        format!(
            "model_providers.nubi_probe={{name=\"nubi probe\",base_url=\"http://127.0.0.1:{port}/v1\",wire_api=\"responses\",env_key=\"NUBI_PROBE_KEY\"}}"
        ),
    ] {
        args.push("-c".into());
        args.push(c);
    }
    if canary {
        args.push("-c".into());
        args.push("permissions.nubi_probe.bogus_key=1".into());
    }
    args.push("nubi self-test".into());
    args
}

/// (1) and (2) of [`self_test`].
pub fn strict_config_holds(bin: &Path) -> Result<(), String> {
    positive_control(bin)?;
    canary_refused(bin)
}

/// A scratch folder for one probe run, removed after.
fn with_probe_dir<T>(f: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
    let dir = std::env::temp_dir().join(format!(
        "nubi-codex-probe-{}",
        &super::proxy::new_nonce()[..12]
    ));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let r = f(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    r
}

/// (1): the T1 flags alone get through config loading to the model
/// request. Otherwise one of our own keys is unknown (or login, profile,
/// a crash): fail closed.
pub fn positive_control(bin: &Path) -> Result<(), String> {
    with_probe_dir(|dir| {
        let pos = probe_run(bin, dir, false)?;
        if pos.reached_model {
            Ok(())
        } else {
            Err(format!(
                "positive control: our flags did not reach the model request ({})",
                pos.stderr_line()
            ))
        }
    })
}

/// (2): the same plus `permissions.nubi_probe.bogus_key` is refused before
/// any request, with an error naming `bogus_key`.
pub fn canary_refused(bin: &Path) -> Result<(), String> {
    with_probe_dir(|dir| {
        let can = probe_run(bin, dir, true)?;
        if can.reached_model {
            return Err("canary: a bogus key was accepted".into());
        }
        if can.success || !can.stderr.contains("bogus_key") {
            return Err(format!(
                "canary: no error naming bogus_key ({})",
                can.stderr_line()
            ));
        }
        Ok(())
    })
}

/// A pending connection on `listener` whose request headers carry
/// `Authorization: Bearer <key>` (the probe provider's key). Anything else
/// is read, dropped and does not count.
fn accepted_with_key(listener: &TcpListener, key: &str) -> bool {
    let Ok((mut stream, _)) = listener.accept() else {
        return false;
    };
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    while buf.len() < 16 * 1024 && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
    head.lines()
        .any(|l| l.trim() == format!("authorization: bearer {}", key.to_ascii_lowercase()))
}

struct ProbeRun {
    reached_model: bool,
    success: bool,
    stderr: String,
}

impl ProbeRun {
    fn stderr_line(&self) -> String {
        self.stderr
            .lines()
            .rfind(|l| !l.trim().is_empty() && !l.starts_with("WARNING"))
            .unwrap_or("no output")
            .chars()
            .take(200)
            .collect()
    }
}

fn probe_run(bin: &Path, cwd: &Path, canary: bool) -> Result<ProbeRun, String> {
    // Only a request carrying this run's own key counts (Amazon Q #89): a
    // stray local connection to the port proves nothing.
    let key = format!("nubi-probe-{}", &super::proxy::new_nonce()[..24]);
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let mut cmd = Command::new(bin);
    cmd.args(probe_args(port, canary, cwd))
        .current_dir(cwd)
        .env_clear()
        .envs(probe_env(&key))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    super::proc::no_window(&mut cmd);
    super::proc::new_session(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", bin.display()))?;
    let _owned = crate::harness::OwnedPid::new(child.id());
    let mut stderr = child.stderr.take();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        let _ = tx.send(s);
    });
    let start = Instant::now();
    let mut reached_model = false;
    let mut status = None;
    while start.elapsed() < PROBE_TIMEOUT {
        if accepted_with_key(&listener, &key) {
            reached_model = true;
            break;
        }
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            // One last look: the request may have come just before it quit.
            reached_model = accepted_with_key(&listener, &key);
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if status.is_none() {
        #[cfg(unix)]
        // SAFETY: killpg takes plain integers.
        unsafe {
            libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    let stderr = rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
    Ok(ProbeRun {
        reached_model,
        success: status.is_some_and(|s| s.success()),
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(tier_dir: &str) -> TierCtx {
        TierCtx {
            workdir: PathBuf::from(tier_dir),
            attachments: vec![PathBuf::from("/att")],
            repo: Some(PathBuf::from(tier_dir)),
            t2_allow: tier::DEFAULT_T2_ALLOW
                .iter()
                .map(|s| s.to_string())
                .collect(),
            t2_run_code: vec![],
            kerja: false,
            proxy_mcp: "http://127.0.0.1:1/mcp".into(),
            run_dir: PathBuf::from("/state/runs/run-1"),
            exec_read: vec![
                PathBuf::from("/opt/nubi-agent"),
                PathBuf::from("/usr/bin/git"),
            ],
        }
    }

    fn args(t: Tier) -> Vec<String> {
        codex_args_in(t, &ctx("/w"), Path::new("/state"))
            .unwrap()
            .args
    }

    fn config(t: Tier) -> Vec<String> {
        args(t)
            .windows(2)
            .filter(|w| w[0] == "-c")
            .map(|w| w[1].clone())
            .collect()
    }

    fn profile_of(t: Tier) -> String {
        config(t)
            .into_iter()
            .find(|c| c.starts_with("permissions."))
            .unwrap()
    }

    #[test]
    fn every_tier_below_t3_is_locked_down_the_same_way() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            let a = args(t);
            for f in locked_flags() {
                assert!(a.contains(&f), "{t} {f}");
            }
            let c = config(t);
            for k in locked_config() {
                assert!(c.contains(&k), "{t} {k}");
            }
            assert!(c.contains(&format!("default_permissions=\"{}\"", profile_name(t))));
            // Never: trust, extra writable roots, bypass, the old sandbox keys
            assert!(!a.iter().any(|x| x == "--trust" || x == "--add-dir"), "{t}");
            assert!(!a.iter().any(|x| x.contains("bypass")), "{t}");
            assert!(
                !a.iter()
                    .any(|x| x.contains("sandbox_mode") || x == "--sandbox"),
                "{t}"
            );
            let p = profile_of(t);
            assert!(p.contains("network={enabled=false}"), "{t}");
            assert!(p.contains(r#"":minimal"="read""#), "{t}");
            // nubi-agent's own state stays out of reach (X4)
            assert!(p.contains(r#""/state"="deny""#), "{t}");
            assert!(p.contains(r#""/state/runs/run-1"="deny""#), "{t}");
        }
    }

    #[test]
    fn chat_has_no_command_tool_and_no_folder() {
        let c = config(Tier::Chat);
        assert!(c.contains(&"features.shell_tool=false".into()));
        assert!(c.contains(&"project_doc_max_bytes=0".into()));
        let p = profile_of(Tier::Chat);
        assert!(!p.contains(":workspace_roots"), "{p}");
        assert!(!p.contains("/att"), "{p}");
        for t in [Tier::T0, Tier::T1, Tier::T2] {
            assert!(
                !config(t).contains(&"features.shell_tool=false".into()),
                "{t}"
            );
        }
    }

    #[test]
    fn t0_reads_the_folder_and_attachments_and_writes_nothing() {
        let p = profile_of(Tier::T0);
        assert!(p.contains(r#"":workspace_roots"={"."="read"}"#), "{p}");
        assert!(p.contains(r#""/att"="read""#), "{p}");
        assert!(!p.contains("write"), "{p}");
    }

    #[test]
    fn t1_writes_the_folder_but_no_protected_name_and_attachments_stay_read_only() {
        for t in [Tier::T1, Tier::T2] {
            let p = profile_of(t);
            assert!(p.contains(r#""."="write""#), "{p}");
            assert!(p.contains(r#""/att"="read""#), "{p}");
            assert_eq!(p.matches("\"write\"").count(), 1, "{t}: only the folder");
            for g in tier::dot_git_spellings() {
                assert!(p.contains(&format!("\"{g}\"=\"read\"")), "{t} {g}");
                assert!(p.contains(&format!("\"*/**/{g}\"=\"deny\"")), "{t} {g}");
            }
            for n in tier::protected_names() {
                assert!(p.contains(&format!("\"{n}\"=\"read\"")), "{t} {n}");
                assert!(p.contains(&format!("\"*/**/{n}\"=\"deny\"")), "{t} {n}");
            }
            assert!(p.contains(&format!("glob_scan_max_depth={GLOB_SCAN_MAX_DEPTH}")));
            // Codex only accepts deny on globs
            for entry in p.split(',') {
                if entry.contains('*') && !entry.contains(":workspace_roots") {
                    assert!(
                        entry.trim_end_matches('}').ends_with("=\"deny\""),
                        "{entry}"
                    );
                }
            }
        }
    }

    #[test]
    fn t2_adds_only_what_nubi_git_needs() {
        let p = profile_of(Tier::T2);
        assert!(p.contains(r#""/state/runs/run-1/bin"="read""#), "{p}");
        assert!(p.contains(r#""/opt/nubi-agent"="read""#), "{p}");
        assert!(p.contains(r#""/usr/bin/git"="read""#), "{p}");
        assert!(!profile_of(Tier::T1).contains("/usr/bin/git"));
        let note = codex_args_in(Tier::T2, &ctx("/w"), Path::new("/state"))
            .unwrap()
            .note
            .unwrap();
        assert!(note.contains("`nubi-git status`"), "{note}");
        let mut no_repo = ctx("/w");
        no_repo.repo = None;
        let note = codex_args_in(Tier::T2, &no_repo, Path::new("/state"))
            .unwrap()
            .note
            .unwrap();
        assert!(note.contains("no git here"), "{note}");
    }

    #[test]
    fn t3_bypasses_the_sandbox_but_no_user_config() {
        assert_eq!(
            args(Tier::T3),
            [
                "--ephemeral",
                "--skip-git-repo-check",
                "--ignore-user-config",
                "--ignore-rules",
                "--strict-config",
                "--json",
                "--dangerously-bypass-approvals-and-sandbox"
            ]
        );
    }

    #[test]
    fn a_members_work_never_runs_on_codex() {
        let mut c = ctx("/w");
        c.kerja = true;
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            assert_eq!(codex_args_in(t, &c, Path::new("/state")), None, "{t}");
        }
    }

    #[test]
    fn nothing_secret_goes_in_argv() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            let joined = args(t).join(" ");
            assert!(!joined.contains(NONCE_ENV), "{t}");
            assert!(!joined.to_ascii_lowercase().contains("token"), "{t}");
            assert!(!joined.to_ascii_lowercase().contains("api_key"), "{t}");
        }
    }

    #[test]
    fn the_profile_is_one_balanced_inline_table() {
        // Codex 0.180.0 accepted exactly this shape in a manual run (PR
        // notes); a dotted key with a quoted "." segment it does not.
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            let p = profile_of(t);
            let (mut depth, mut in_str, mut esc) = (0i32, false, false);
            for c in p.chars() {
                match (in_str, esc, c) {
                    (true, true, _) => esc = false,
                    (true, false, '\\') => esc = true,
                    (_, false, '"') => in_str = !in_str,
                    (false, _, '{') => depth += 1,
                    (false, _, '}') => depth -= 1,
                    _ => {}
                }
                assert!(depth >= 0, "{t}");
            }
            assert_eq!((depth, in_str), (0, false), "{t}");
            assert!(p.starts_with(&format!("permissions.{}={{filesystem={{", profile_name(t))));
        }
    }

    fn proof(os: &str, version: &str, upto: usize) -> ProofFile {
        let results = REQUIRED[..upto]
            .iter()
            .flat_map(|(_, tests)| tests.iter())
            .map(|t| super::super::proof::ProofResult {
                test: t.to_string(),
                pass: true,
            })
            .collect();
        ProofFile {
            cli: "codex".into(),
            records: vec![super::super::proof::ProofRecord {
                version: version.into(),
                os: os.into(),
                commit: "c".into(),
                date: "d".into(),
                results,
            }],
        }
    }

    #[test]
    fn tiers_follow_the_proof_the_version_and_the_sandbox() {
        let p = proof("macos", PIN_VERSION, REQUIRED.len());
        let all = vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3];
        let probe = |v: Option<&str>, st: Option<bool>, sb: Option<bool>| LocalProbe {
            version: v.map(str::to_string),
            self_test_ok: st,
            sandbox_ok: sb,
            ..Default::default()
        };
        assert_eq!(
            local_tiers(&p, "macos", &probe(None, None, None)),
            Some(all.clone())
        );
        assert_eq!(
            local_tiers(&p, "macos", &probe(Some(PIN_VERSION), None, None)),
            Some(all.clone())
        );
        // A version not in the record: only with a passing self-test (D3/D9)
        assert_eq!(
            local_tiers(&p, "macos", &probe(Some("0.181.0"), None, None)),
            None
        );
        assert_eq!(
            local_tiers(&p, "macos", &probe(Some("0.181.0"), Some(false), None)),
            None
        );
        assert_eq!(
            local_tiers(&p, "macos", &probe(Some("0.181.0"), Some(true), None)),
            Some(all.clone())
        );
        // The recorded version runs even when the self-test fails (D9)
        assert_eq!(
            local_tiers(&p, "macos", &probe(Some(PIN_VERSION), Some(false), None)),
            Some(all.clone())
        );
        // No sandbox: Chat only
        assert_eq!(
            local_tiers(&p, "macos", &probe(None, None, Some(false))),
            Some(vec![])
        );
        // Another OS: nothing
        assert_eq!(local_tiers(&p, "linux", &probe(None, None, None)), None);
        // T1 not proven: T0 is the cap
        let p = proof("macos", PIN_VERSION, 2);
        assert_eq!(
            local_tiers(&p, "macos", &probe(None, None, None)),
            Some(vec![Tier::T0])
        );
    }

    /// D7: the tiers Codex offers are exactly what the committed record
    /// proves for this OS, and the versions it takes without a self-test
    /// exactly the recorded ones.
    #[test]
    fn proof_record_locks_local_tiers() {
        let p = ProofFile::parse(PROOF);
        assert_eq!(p.cli, "codex");
        let os = std::env::consts::OS;
        assert_eq!(
            local_tiers(&p, os, &LocalProbe::default()),
            p.proven_tiers(os, REQUIRED)
        );
        use crate::harness::Harness;
        assert_eq!(
            crate::harness::codex::Codex.local_tiers(&LocalProbe::default()),
            p.proven_tiers(os, REQUIRED)
        );
        for v in p.versions(os) {
            let probe = LocalProbe {
                version: Some(v),
                ..Default::default()
            };
            assert_eq!(local_tiers(&p, os, &probe), p.proven_tiers(os, REQUIRED));
        }
        // Every test named in the record is one the suite has
        let known: Vec<&str> = REQUIRED
            .iter()
            .flat_map(|(_, t)| t.iter().copied())
            .collect();
        for r in &p.records {
            for t in &r.results {
                assert!(known.contains(&t.test.as_str()), "{}", t.test);
            }
        }
    }

    #[test]
    fn version_and_login_words() {
        assert_eq!(
            parse_version("codex-cli 0.180.0\n").as_deref(),
            Some("0.180.0")
        );
        assert_eq!(parse_version("nothing"), None);
        assert_eq!(login_state("Logged in using ChatGPT\n"), Some(true));
        assert_eq!(
            login_state("Logged in using an API key - sk-...\n"),
            Some(true)
        );
        assert_eq!(login_state("Not logged in\n"), Some(false));
        assert_eq!(login_state("Error: something"), None);
    }

    #[cfg(unix)]
    mod fake {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn tmp() -> PathBuf {
            let d = std::env::temp_dir().join(format!(
                "nubi-codex-test-{}",
                &crate::local::proxy::new_nonce()[..12]
            ));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        /// A `codex` that answers `--version` and, for `exec`, behaves as
        /// told: `connect` makes a request to the probe provider's port,
        /// `refuse` errors with `msg` when it sees the canary key.
        fn fake(dir: &Path, positive: &str, canary: &str) -> PathBuf {
            let p = dir.join("codex");
            let body = format!(
                r#"#!/bin/bash
if [ "$1" = "--version" ]; then echo "codex-cli 0.199.0"; exit 0; fi
canary=0; port=""
for a in "$@"; do
  case "$a" in *bogus_key*) canary=1;; esac
  case "$a" in *base_url=*) port=$(echo "$a" | sed -E 's/.*127\.0\.0\.1:([0-9]+).*/\1/');; esac
done
if [ $canary = 1 ]; then mode="{canary}"; else mode="{positive}"; fi
case "$mode" in
  connect) exec 3<>/dev/tcp/127.0.0.1/$port; printf 'POST /v1/responses HTTP/1.1\r\nAuthorization: Bearer %s\r\n\r\n' "$NUBI_PROBE_KEY" >&3; sleep 30;;
  stray) exec 3<>/dev/tcp/127.0.0.1/$port; printf 'GET / HTTP/1.1\r\n\r\n' >&3; sleep 30;;
  refuse) echo "Error: unknown configuration field \`permissions.*.bogus_key\` for -c/--config." >&2; exit 1;;
  other) echo "Error: something else broke" >&2; exit 1;;
  ok) exit 0;;
esac
"#
            );
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        #[test]
        fn self_test_passes_only_with_both_controls() {
            let d = tmp();
            assert_eq!(self_test(&fake(&d, "connect", "refuse"), &[]), Ok(()));
            // positive control fails: our own flags did not get through
            let e = self_test(&fake(&d, "other", "refuse"), &[]).unwrap_err();
            assert!(e.contains("positive control"), "{e}");
            // a connection without the run's key is not the model request
            let e = self_test(&fake(&d, "stray", "refuse"), &[]).unwrap_err();
            assert!(e.contains("positive control"), "{e}");
            // the canary is not refused at all
            let e = self_test(&fake(&d, "connect", "connect"), &[]).unwrap_err();
            assert!(e.contains("bogus key was accepted"), "{e}");
            let e = self_test(&fake(&d, "connect", "ok"), &[]).unwrap_err();
            assert!(e.contains("canary"), "{e}");
            // refused, but for another reason than the canary key
            let e = self_test(&fake(&d, "connect", "other"), &[]).unwrap_err();
            assert!(e.contains("bogus_key"), "{e}");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_failed_self_test_still_runs_a_recorded_version() {
            let d = tmp();
            let bad = fake(&d, "other", "refuse");
            assert_eq!(self_test(&bad, &["0.199.0".to_string()]), Ok(()));
            let e = self_test(&bad, &["0.180.0".to_string()]).unwrap_err();
            assert!(e.contains("not proven (tested: 0.180.0)"), "{e}");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn pin_detects_native_swap_behind_shim() {
            let d = tmp();
            let pkg = d.join("lib/node_modules/@openai/codex");
            std::fs::create_dir_all(pkg.join("bin")).unwrap();
            std::fs::write(pkg.join("package.json"), "{}").unwrap();
            let shim = pkg.join("bin/codex.js");
            std::fs::write(&shim, "#!/usr/bin/env node\n").unwrap();
            let native_dir =
                d.join("lib/node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl");
            std::fs::create_dir_all(native_dir.join("bin")).unwrap();
            std::fs::create_dir_all(native_dir.join("codex-resources")).unwrap();
            let native = native_dir.join("bin/codex");
            std::fs::write(&native, b"\x7fELF v1").unwrap();
            std::fs::write(native_dir.join("codex-resources/bwrap"), b"bwrap v1").unwrap();
            let link = d.join("codex");
            std::os::unix::fs::symlink(&shim, &link).unwrap();

            let paths = executed_binaries(&link).unwrap();
            assert_eq!(paths.len(), 3, "{paths:?}");
            assert!(paths[1].ends_with("bin/codex"));
            assert!(paths[2].ends_with("vendor/x86_64-unknown-linux-musl"));
            let pins = crate::local::pin::pin(&paths).unwrap();
            let cache = crate::local::pin::PinCache::default();
            assert!(cache
                .verify(&pins, &executed_binaries(&link).unwrap())
                .is_ok());
            // The native binary behind the same shim changes: refused
            std::fs::write(&native, b"\x7fELF v2").unwrap();
            assert!(cache
                .verify(&pins, &executed_binaries(&link).unwrap())
                .is_err());
            // Back as it was, then the bundled bwrap changes: refused too
            std::fs::write(&native, b"\x7fELF v1").unwrap();
            let cache = crate::local::pin::PinCache::default();
            assert!(cache
                .verify(&pins, &executed_binaries(&link).unwrap())
                .is_ok());
            std::fs::write(native_dir.join("codex-resources/bwrap"), b"bwrap v2").unwrap();
            let cache = crate::local::pin::PinCache::default();
            assert!(cache
                .verify(&pins, &executed_binaries(&link).unwrap())
                .is_err());
            let _ = std::fs::remove_dir_all(&d);
        }
    }
}
