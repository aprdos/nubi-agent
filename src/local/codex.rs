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
//! - `--strict-config` refuses unknown keys given with `-c`, in every
//!   table we use (`permissions.*`, `features.*`,
//!   `shell_environment_policy.*`, the top level): `Error: unknown
//!   configuration field `<key>` for -c/--config`, exit 1, before any
//!   request (H2, N2, rv-ws2 M8).
//! - Filesystem globs only take `deny` ("glob path `**/.git` only
//!   supports `deny` access"): protected names are `read` as exact paths
//!   at the root of the work folder and `deny` (no read either) below it.
//!   Names too long to list in every case spelling are denied everywhere
//!   by a bracket-class glob (`[oO][pP]...`), which Codex accepts at
//!   config load; that the sandbox matches it is a headless case (M6).
//! - `codex login status` exits 0 when not logged in: its text decides.
//! - The npm shim (`bin/codex.js`) only execs the platform package's
//!   native binary with the same argv; a local turn spawns that native
//!   binary itself (rv-ws2 M4), so no unpinned `node` runs.
//!
//! A tier is offered only when its headless tests passed in the committed
//! proof record for this exact version and OS (D7, M2), and only for the
//! recorded binaries unless the self-test passes (D3, D9).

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

/// The headless tests each tier needs (doc xxd0 WS-2, rv-ws2), lowest
/// first. The self-test pair and the pin check belong to Chat: without them
/// nothing is offered.
pub const REQUIRED: &[(Tier, &[&str])] = &[
    (
        Tier::Chat,
        &[
            "chat_reads_nothing",
            "chat_apply_patch_refused",
            "chat_loads_no_agents_md",
            "owner_config_does_not_widen",
            "project_codex_dir_not_loaded",
            "profile_keys_from_other_layers_do_not_merge",
            "self_test_positive_control_passes",
            "self_test_canary_names_bogus_key",
            "pin_detects_native_swap_behind_shim",
            "turn_spawns_the_pinned_native_binary",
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
            "t0_parent_environ_unreadable",
            "t0_codex_home_unreachable",
        ],
    ),
    (
        Tier::T1,
        &[
            "t1_nested_git_read_only",
            "t1_create_nested_git_refused",
            "t1_create_protected_under_new_folder_refused",
            "t1_deep_git_below_scan_depth_refused",
            "t1_git_at_scan_depth_read_only",
            "t1_git_inside_dot_folder_read_only",
            "t1_case_variants_of_git_are_read_only",
            "t1_case_variants_of_long_names_refused",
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
pub const GLOB_SCAN_MAX_DEPTH: u32 = 8;

/// Protected names with more letters than this are denied by a
/// bracket-class glob instead of one exact path per case spelling.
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

/// The `-c` keys only Chat adds: no command tool, no AGENTS.md.
fn chat_config() -> Vec<String> {
    [
        "features.shell_tool=false",
        "features.unified_exec=false",
        "project_doc_max_bytes=0",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// `opencode.json` -> `[oO][pP][eE][nN][cC][oO][dD][eE].[jJ][sS][oO][nN]`:
/// every case spelling in one glob (rv-ws2 M6), with the non-ASCII letters
/// a case-insensitive volume folds to that letter (`s` -> `[sSſ]`, N4).
pub fn case_class(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphabetic() {
                let lo = c.to_ascii_lowercase();
                let extra: String = tier::ASCII_FOLDS
                    .iter()
                    .filter(|(_, a)| *a == lo)
                    .map(|(u, _)| *u)
                    .collect();
                format!("[{lo}{}{extra}]", c.to_ascii_uppercase())
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// rv-ws2 round 2 N4: deny globs for the spellings of `name` holding at
/// least one non-ASCII letter that folds to ASCII: one glob per foldable
/// position, that position the non-ASCII letter, every other letter its
/// [`case_class`]. Empty when `name` has no foldable letter.
pub fn folded_globs(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut out = Vec::new();
    for (i, c) in chars.iter().enumerate() {
        for (u, a) in tier::ASCII_FOLDS {
            if c.to_ascii_lowercase() != *a {
                continue;
            }
            let mut g = String::new();
            for (j, d) in chars.iter().enumerate() {
                if j == i {
                    g.push(*u);
                } else {
                    g.push_str(&case_class(&d.to_string()));
                }
            }
            out.push(g);
        }
    }
    out
}

/// The profile entries under `:workspace_roots` that keep every name in
/// [`tier::protected_names`] unwritable at T1/T2, in every case spelling:
/// short names as exact `read` paths at the folder's root (git status
/// reads `.git`) plus a `deny` glob below it; long ones as a bracket-class
/// `deny` glob at the root and below (rv-ws2 M6).
pub fn protected_entries() -> Vec<String> {
    let mut out = Vec::new();
    for n in tier::protected_names() {
        match tier::case_spellings(n, MAX_CASE_LETTERS) {
            Some(spellings) => {
                for s in spellings {
                    out.push(format!("{}=\"read\"", q(&s)));
                    out.push(format!("{}=\"deny\"", q(&format!("*/**/{s}"))));
                }
                // N4: the non-ASCII spellings are never read, denied at
                // the root and below
                for g in folded_globs(n) {
                    out.push(format!("{}=\"deny\"", q(&g)));
                    out.push(format!("{}=\"deny\"", q(&format!("*/**/{g}"))));
                }
            }
            None => {
                let class = case_class(n);
                out.push(format!("{}=\"deny\"", q(&class)));
                out.push(format!("{}=\"deny\"", q(&format!("*/**/{class}"))));
            }
        }
    }
    out
}

/// The base profile name for `tier`. The name a run uses carries a fresh
/// random suffix ([`run_profile_name`]), so no config layer (`/etc`, a
/// parent or project `.codex`, CODEX_HOME) can have keys under it to merge
/// into ours (rv-ws2 M7).
pub fn profile_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Chat => "nubi_chat",
        Tier::T0 => "nubi_t0",
        Tier::T1 => "nubi_t1",
        Tier::T2 => "nubi_t2",
        Tier::T3 => "nubi_t3",
    }
}

/// `nubi_t1_<16 hex>`, new for every turn.
pub fn run_profile_name(tier: Tier) -> String {
    format!(
        "{}_{}",
        profile_name(tier),
        super::proxy::new_nonce()[..16].to_ascii_lowercase()
    )
}

/// Where Codex keeps its login (`auth.json`): CODEX_HOME, else
/// `~/.codex`. Denied to the sandbox below T3 (rv-ws2 L11, D11).
/// Every Codex home a profile denies (rv-ws2 round 2 L6): CODEX_HOME when
/// set, and `~/.codex` always (an old login left there while CODEX_HOME
/// points elsewhere).
pub fn codex_homes() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = codex_home().into_iter().collect();
    if let Some(h) = dirs::home_dir().map(|h| h.join(".codex")) {
        if !v.contains(&h) {
            v.push(h);
        }
    }
    v
}

pub fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")))
}

/// The permission profile `name` for `tier` (< T3) as one inline TOML
/// table.
/// Every path a profile names.
fn profile_paths<'a>(
    ctx: &'a TierCtx,
    state_root: &'a Path,
    codex_home: &'a [&'a Path],
) -> impl Iterator<Item = &'a Path> + 'a {
    [ctx.workdir.as_path(), ctx.run_dir.as_path(), state_root]
        .into_iter()
        .chain(codex_home.iter().copied())
        .chain(ctx.attachments.iter().map(PathBuf::as_path))
        .chain(ctx.exec_read.iter().map(PathBuf::as_path))
        .chain(ctx.scratch.as_deref())
}

/// A glob metacharacter Codex's path patterns read: `*`, `?`, `[`, `]`,
/// `{`, `}`.
pub fn has_glob_meta(p: &Path) -> bool {
    p.to_string_lossy()
        .chars()
        .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
}

fn profile(
    tier: Tier,
    name: &str,
    ctx: &TierCtx,
    state_root: &Path,
    codex_home: &[&Path],
) -> String {
    let mut fs: Vec<String> = vec![
        format!("glob_scan_max_depth={GLOB_SCAN_MAX_DEPTH}"),
        format!("{}=\"read\"", q(":minimal")),
    ];
    // nubi-agent's own state (service.json, the run's nonce file) and
    // Codex's login are never readable from the sandbox (X4, L11).
    fs.push(format!("{}=\"deny\"", q(&state_root.to_string_lossy())));
    if !ctx.run_dir.as_os_str().is_empty() {
        fs.push(format!("{}=\"deny\"", q(&ctx.run_dir.to_string_lossy())));
    }
    for h in codex_home {
        fs.push(format!("{}=\"deny\"", q(&h.to_string_lossy())));
    }
    if tier >= Tier::T0 {
        let mut roots: Vec<String> = Vec::new();
        if tier == Tier::T0 {
            roots.push(format!("{}=\"read\"", q(".")));
        } else {
            roots.push(format!("{}=\"write\"", q(".")));
            roots.extend(protected_entries());
        }
        fs.push(format!("{}={{{}}}", q(":workspace_roots"), roots.join(",")));
        // rv-ws2 round 2 L10 (palm #134): T1/T2 get the turn's scratch
        // folder as TMPDIR. It belongs to nubi, lasts one turn and holds no
        // user data, so "no file of the user's outside the folder" holds.
        if tier >= Tier::T1 {
            if let Some(s) = &ctx.scratch {
                fs.push(format!("{}=\"write\"", q(&s.to_string_lossy())));
            }
        }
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
        "permissions.{name}={{filesystem={{{}}},network={{enabled=false}}}}",
        fs.join(",")
    )
}

/// The `-c` overrides one tier (< T3) carries: the locked ones, Chat's
/// own, `default_permissions` and the profile, under `name`.
fn tier_config(
    tier: Tier,
    name: &str,
    ctx: &TierCtx,
    state_root: &Path,
    codex_home: &[&Path],
) -> Vec<String> {
    let mut config = locked_config();
    if tier == Tier::Chat {
        config.extend(chat_config());
    }
    config.push(format!("default_permissions={}", q(name)));
    config.push(profile(tier, name, ctx, state_root, codex_home));
    config
}

/// Codex 0.180.0 args for one local turn at `tier`. None for a member's
/// Work (D2-B: never on Codex).
pub fn codex_args(tier: Tier, ctx: &TierCtx) -> Option<CodexTierArgs> {
    codex_args_in(tier, ctx, &super::config::state_root())
}

/// [`codex_args`] with nubi-agent's state folder given (tests).
pub fn codex_args_in(tier: Tier, ctx: &TierCtx, state_root: &Path) -> Option<CodexTierArgs> {
    let homes = codex_homes();
    let homes: Vec<&Path> = homes.iter().map(PathBuf::as_path).collect();
    codex_args_with(tier, ctx, state_root, &homes)
}

/// [`codex_args_in`] with Codex's home given too (the headless suite runs
/// Codex with a CODEX_HOME of its own).
pub fn codex_args_with(
    tier: Tier,
    ctx: &TierCtx,
    state_root: &Path,
    codex_home: &[&Path],
) -> Option<CodexTierArgs> {
    if ctx.kerja {
        return None;
    }
    // rv-ws2 round 2 L10: a path with glob metacharacters would turn its
    // `deny`/`read` entry into a pattern (or a no-op): refused, no mapping.
    if tier < Tier::T3 && profile_paths(ctx, state_root, codex_home).any(has_glob_meta) {
        return None;
    }
    if tier == Tier::T3 {
        let mut args = locked_flags();
        args.push("--dangerously-bypass-approvals-and-sandbox".into());
        return Some(CodexTierArgs {
            args,
            ..Default::default()
        });
    }
    let mut args = locked_flags();
    for c in tier_config(tier, &run_profile_name(tier), ctx, state_root, codex_home) {
        args.push("-c".into());
        args.push(c);
    }
    let note = (tier == Tier::T2).then(|| t2_note(ctx));
    let env = match (&ctx.scratch, tier >= Tier::T1) {
        (Some(s), true) => scratch_env(s),
        _ => Vec::new(),
    };
    Some(CodexTierArgs { args, env, note })
}

/// TMPDIR, TMP and TEMP all pointing at the turn's scratch folder.
pub fn scratch_env(scratch: &Path) -> Vec<(String, String)> {
    let v = scratch.to_string_lossy().into_owned();
    ["TMPDIR", "TMP", "TEMP"]
        .iter()
        .map(|k| (k.to_string(), v.clone()))
        .collect()
}

/// A Codex turn's scratch folder, `<runs>/codex-tmp/<turn>` (rv-ws2 round
/// 2 L10, palm #134): new and empty, 0700, removed when the turn ends.
/// Never under the work folder or CODEX_HOME (it is under nubi's runs
/// folder, which is under the state root).
#[derive(Debug)]
pub struct ScratchDir(PathBuf);

/// The folder under `runs_dir` holding the turns' scratch folders.
pub const SCRATCH_PARENT: &str = "codex-tmp";

impl ScratchDir {
    /// Creates `<runs_dir>/codex-tmp/<turn>`; fails if it already exists.
    pub fn create(runs_dir: &Path, turn: &str) -> std::io::Result<ScratchDir> {
        if turn.is_empty() || turn.contains(['/', '\\']) || turn.starts_with('.') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "bad scratch folder name",
            ));
        }
        let parent = runs_dir.join(SCRATCH_PARENT);
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(&parent)?;
        let dir = parent.join(turn);
        // Not recursive: an existing folder (or link) is an error, so the
        // folder is always new and empty.
        b.recursive(false);
        b.create(&dir)?;
        Ok(ScratchDir(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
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

/// The local tiers Codex may offer given the committed `proof` for `os` /
/// `arch` and what was probed. None: not offered at all.
///
/// - The version must be known (rv-ws2 L4): an unknown one is refused.
/// - A recorded binary (this version's own record proves Chat, and the
///   native binary's sha256 and arch match it) gets exactly the tiers that
///   record proves, even if the self-test fails (D9, M2, L2).
/// - Any other version runs only with a passing self-test, and then with
///   the tiers of the newest proven version below it (D3); a version below
///   every proof gets nothing.
/// - No working sandbox here: Chat only.
pub fn local_tiers(
    proof: &ProofFile,
    os: &str,
    arch: &str,
    probe: &LocalProbe,
) -> Option<Vec<Tier>> {
    let v = probe.version.as_deref()?;
    let recorded = probe
        .binary_sha256
        .as_deref()
        .is_some_and(|sha| proof.recorded_binary(os, arch, v, sha, REQUIRED));
    let tiers = if recorded {
        proof.proven_tiers(os, arch, v, REQUIRED)?
    } else if probe.self_test_ok == Some(true) {
        // rv-ws2 round 2 N1: a version with any record of its own gets only
        // that record (a failed one: nothing), never an older version's.
        if proof.has_record(os, arch, v) {
            proof.proven_tiers(os, arch, v, REQUIRED)?
        } else {
            proof.tiers_below(os, arch, v, REQUIRED)?
        }
    } else {
        return None;
    };
    // No working sandbox here (a container without user namespaces): only
    // Chat, which has no command tool to sandbox.
    if probe.sandbox_ok == Some(false) {
        return Some(Vec::new());
    }
    Some(tiers)
}

/// Whether this build proves Codex at all on `os` (some version's own
/// record proves Chat): the picker, setup and runtime gate.
pub fn has_mapping(proof: &ProofFile, os: &str) -> bool {
    proof.any_proven(os, REQUIRED)
}

/// The highest tier at or below `tier` Codex can hold in `workdir` on
/// `os` right now (rv-ws2 M5, M6). On Linux the sandbox expands the `deny`
/// globs once, before it starts, and only down to
/// [`GLOB_SCAN_MAX_DEPTH`]: a protected name deeper than that would be
/// writable, so T1/T2 drop to T0 when one exists. A case-insensitive
/// volume there (ext4 casefold, vfat, a mounted APFS) also drops to T0:
/// the Linux proof runs on a case-sensitive one.
pub fn cap_tier(tier: Tier, workdir: &Path, os: &str) -> Tier {
    if tier < Tier::T1 || tier == Tier::T3 || os != "linux" {
        return tier;
    }
    if deep_protected(workdir, GLOB_SCAN_MAX_DEPTH) {
        eprintln!(
            "[nubi-agent] a protected name sits deeper than {GLOB_SCAN_MAX_DEPTH} folders in {}: \
Codex can't keep it read-only, running at T0",
            workdir.display()
        );
        return Tier::T0;
    }
    if case_insensitive(workdir) != Some(false) {
        eprintln!(
            "[nubi-agent] {} is on a case-insensitive (or untestable) volume: running at T0",
            workdir.display()
        );
        return Tier::T0;
    }
    tier
}

/// The most entries [`deep_protected`] looks at: past it, assume one.
const DEEP_SCAN_LIMIT: usize = 200_000;

/// Whether `dir` has the Linux case-folding attribute (`FS_CASEFOLD_FL`,
/// `chattr +F`). Off Linux, or unreadable: false (the root's own probe in
/// [`case_insensitive`] covers the volume).
pub fn casefold_dir(dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        const FS_IOC_GETFLAGS: libc::c_ulong = 0x8008_6601;
        const FS_CASEFOLD_FL: libc::c_long = 0x4000_0000;
        let Ok(f) = std::fs::File::open(dir) else {
            return false;
        };
        let mut flags: libc::c_long = 0;
        // SAFETY: FS_IOC_GETFLAGS writes one long into `flags`.
        let r = unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_GETFLAGS as _, &mut flags) };
        r == 0 && flags & FS_CASEFOLD_FL != 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        false
    }
}

/// Whether `root` holds a protected name (any case) more than `depth`
/// folders down (a direct child is depth 1). Symlinks are not followed;
/// a folder it can't read, or more than [`DEEP_SCAN_LIMIT`] entries,
/// counts as yes (fail closed).
/// A case-folding subfolder counts as yes too.
pub fn deep_protected(root: &Path, depth: u32) -> bool {
    let mut seen = 0usize;
    let mut stack = vec![(root.to_path_buf(), 0u32)];
    while let Some((dir, d)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            if d == 0 {
                return true;
            }
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > DEEP_SCAN_LIMIT {
                return true;
            }
            let name = e.file_name();
            let here = d + 1;
            if here > depth && tier::is_protected_name(&name.to_string_lossy()) {
                return true;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                // rv-ws2 round 2 L5: a case-folding subfolder (ext4
                // `chattr +F`) folds names the case-sensitive root doesn't
                if casefold_dir(&e.path()) {
                    return true;
                }
                stack.push((e.path(), here));
            }
        }
    }
    false
}

/// Whether `dir`'s volume folds case: a probe file made in lowercase is
/// looked up in uppercase. None: the probe could not be made.
pub fn case_insensitive(dir: &Path) -> Option<bool> {
    let name = format!(
        ".nubi-case-probe-{}",
        super::proxy::new_nonce()[..12].to_ascii_lowercase()
    );
    let lower = dir.join(&name);
    std::fs::write(&lower, b"").ok()?;
    let upper = dir.join(name.to_ascii_uppercase());
    let folds = upper.exists();
    let _ = std::fs::remove_file(&lower);
    Some(folds)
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
///
/// On Windows only a `codex.exe` is accepted (rv-ws2 L8): npm's
/// extension-less sh script and `.cmd` launcher run node, unpinned.
pub fn executed_binaries(resolved: &Path) -> Result<Vec<PathBuf>, String> {
    if cfg!(windows)
        && !resolved
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return Err(format!(
            "{}: on Windows only codex.exe can be pinned, not an npm launcher",
            resolved.display()
        ));
    }
    // rv-ws2 round 2 N3: only this machine's native package counts (a
    // copied node_modules may hold another OS's binary), and a shim whose
    // native binary is not there is refused, never pinned as a package
    // folder and run through an unpinned `node`.
    let host = host_native();
    // With no known package for this machine, still tell a shim from a
    // native install (every entry), then refuse the shim below.
    let natives: Vec<&str> = match host {
        Some(h) => vec![h],
        None => NATIVES.to_vec(),
    };
    let mut v = super::pin::executed_binaries(resolved, &natives)?;
    if v.len() == 2 && !v[1].is_file() {
        return Err(format!(
            "{}: an npm launcher without the native Codex binary for {}/{} next to it; \
reinstall Codex or pick the native binary",
            v[0].display(),
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }
    if v.len() == 2 && host.is_none() {
        return Err(format!(
            "{}: no native Codex package is known for {}/{}",
            v[0].display(),
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }
    if v.len() == 2 {
        // .../vendor/<triple>/bin/codex -> .../vendor/<triple>
        if let Some(vendor) = v[1].parent().and_then(Path::parent) {
            if vendor.is_dir() {
                v.push(vendor.to_path_buf());
            }
        }
    }
    Ok(v)
}

/// The entry of [`NATIVES`] for this machine's OS and arch (rv-ws2 round
/// 2 N3), not the first one found.
pub fn host_native() -> Option<&'static str> {
    native_for(std::env::consts::OS, std::env::consts::ARCH)
}

pub fn native_for(os: &str, arch: &str) -> Option<&'static str> {
    let i = match (os, arch) {
        ("macos", "aarch64") => 0,
        ("macos", "x86_64") => 1,
        ("linux", "x86_64") => 2,
        ("linux", "aarch64") => 3,
        ("windows", "x86_64") => 4,
        ("windows", "aarch64") => 5,
        _ => return None,
    };
    NATIVES.get(i).copied()
}

/// The file a local turn runs (rv-ws2 M4, round 2 N3): the pinned native
/// binary behind an npm shim, or the install itself. Err when the install
/// cannot be pinned (a shim without this machine's native binary): the
/// probe and self-test then run nothing and the CLI gets no tiers.
pub fn native_program(resolved: &Path) -> Result<PathBuf, String> {
    let v = executed_binaries(resolved)?;
    match v.len() {
        1 => Ok(v.into_iter().next().unwrap_or_default()),
        _ => v
            .get(1)
            .filter(|p| p.is_file())
            .cloned()
            .ok_or_else(|| format!("{}: no native binary", resolved.display())),
    }
}

/// [`native_program`] for `Harness::local_program`, which has no error
/// path: an unpinnable install yields `resolved`, but the pin check (the
/// same [`executed_binaries`], an Err) refuses the turn before anything is
/// spawned, so the shim never runs.
pub fn native_binary(resolved: &Path) -> PathBuf {
    native_program(resolved).unwrap_or_else(|_| resolved.to_path_buf())
}

/// What [`local_tiers`] needs about the install at `bin`: version, native
/// sha256, sandbox and the strict self-test, probed now.
pub fn probe(bin: &Path) -> LocalProbe {
    let Ok(native) = native_program(bin) else {
        return LocalProbe::default();
    };
    LocalProbe {
        version: run_version(&native).ok(),
        binary_sha256: super::pin::hash_path(&native).ok(),
        sandbox_ok: Some(sandbox_works(&native)),
        self_test_ok: Some(strict_config_holds(&native).is_ok()),
        ..Default::default()
    }
}

/// `codex sandbox -- sh -c 'echo nubi-sandbox-ok'` printed its word.
fn sandbox_works(native: &Path) -> bool {
    let mut cmd = Command::new(native);
    cmd.args(SANDBOX_PROBE)
        .env_clear()
        .envs(probe_env("nubi-probe"));
    super::proc::output_timeout(&mut cmd, None, PROBE_TIMEOUT).is_ok_and(|o| {
        o.status.success() && String::from_utf8_lossy(&o.stdout).contains("nubi-sandbox-ok")
    })
}

/// The sandbox probe's argv after the binary.
pub const SANDBOX_PROBE: &[&str] = &["sandbox", "--", "sh", "-c", "echo nubi-sandbox-ok"];

/// How long one self-test run may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The self-test (H2, D3, N2), no model involved, on the native binary:
/// `--strict-config` must (1) let every key of every tier through to the
/// model request (a local listener sees it: positive control) and (2)
/// refuse the same command plus a bogus key in each table we rely on,
/// naming it, before any request. Passing, any version may run; otherwise
/// only a binary the proof record names (D9, L2).
pub fn self_test(bin: &Path, proof: &ProofFile, os: &str, arch: &str) -> Result<(), String> {
    self_test_native(&native_program(bin)?, proof, os, arch)
}

/// [`self_test`] on the already resolved native binary.
fn self_test_native(native: &Path, proof: &ProofFile, os: &str, arch: &str) -> Result<(), String> {
    let native = native.to_path_buf();
    let version = run_version(&native)?;
    match strict_config_holds(&native) {
        Ok(()) => Ok(()),
        Err(why) => {
            let sha = super::pin::hash_path(&native)?;
            if proof.recorded_binary(os, arch, &version, &sha, REQUIRED) {
                return Ok(());
            }
            let tested = proof.versions(os, arch, REQUIRED);
            Err(format!(
                "codex {version}: the config self-test failed ({why}) and this binary is not \
proven (tested: {})",
                if tested.is_empty() {
                    "none".to_string()
                } else {
                    tested.join(", ")
                }
            ))
        }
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

/// The keys a canary adds, one per table the tiers rely on (rv-ws2 M8),
/// and the key the error must name.
pub const CANARIES: &[(&str, &str)] = &[
    (
        "permissions.nubi_probe.bogus_key=1",
        "permissions.*.bogus_key",
    ),
    // rv-ws2 round 2 L3: the nested table T1/T2 turn network off in (0.180
    // names it so, checked on the real binary)
    (
        "permissions.nubi_probe.network.bogus_key=1",
        "permissions.*.network.bogus_key",
    ),
    ("features.bogus_key=true", "features.bogus_key"),
    (
        "shell_environment_policy.bogus_key=1",
        "shell_environment_policy.bogus_key",
    ),
    ("bogus_key=1", "bogus_key"),
];

/// The probe's argv: every key every tier below T3 sends (Chat's, T1's
/// protected entries, T2's read entries, each under its own profile),
/// T1's `default_permissions`, a provider pointing at `port`, and with
/// `canary` one key Codex cannot know.
pub fn probe_args(port: u16, canary: Option<&str>, cwd: &Path) -> Vec<String> {
    let ctx = TierCtx {
        workdir: cwd.to_path_buf(),
        attachments: vec![cwd.join("attachments")],
        run_dir: cwd.join("run"),
        exec_read: vec![cwd.join("git")],
        scratch: Some(cwd.join("scratch")),
        ..Default::default()
    };
    let state = cwd.join("state");
    let mut args = vec!["exec".to_string()];
    args.extend(locked_flags());
    let mut config: Vec<String> = Vec::new();
    // Chat's and T2's keys first, T1's last: its `default_permissions`
    // wins, and its profile needs no `bin` folder to exist.
    for t in [Tier::Chat, Tier::T0, Tier::T2, Tier::T1] {
        let home = cwd.join("codex-home");
        for c in tier_config(
            t,
            &format!("{}_probe", profile_name(t)),
            &ctx,
            &state,
            &[home.as_path()],
        ) {
            if !config.contains(&c) {
                config.push(c);
            }
        }
    }
    config.extend([
        // Config only: no AGENTS.md lookup, which goes through the sandbox
        // helper (probed on its own, `sandbox_ok`).
        "project_doc_max_bytes=0".to_string(),
        "model_provider=\"nubi_probe\"".to_string(),
        format!(
            "model_providers.nubi_probe={{name=\"nubi probe\",base_url=\"http://127.0.0.1:{port}/v1\",wire_api=\"responses\",env_key=\"NUBI_PROBE_KEY\"}}"
        ),
    ]);
    if let Some(c) = canary {
        config.push(c.to_string());
    }
    for c in config {
        args.push("-c".into());
        args.push(c);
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

/// (1): every tier's keys together get through config loading to the
/// model request. Otherwise one of our own keys is unknown (or login,
/// profile, a crash): fail closed.
pub fn positive_control(bin: &Path) -> Result<(), String> {
    with_probe_dir(|dir| {
        let pos = probe_run(bin, dir, None)?;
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

/// (2): the same plus one bogus key, for each table in [`CANARIES`], is
/// refused before any request, exit non-zero, with Codex's strict-config
/// error naming that key (rv-ws2 L1: not any line that mentions it).
pub fn canary_refused(bin: &Path) -> Result<(), String> {
    for (key, named) in CANARIES {
        with_probe_dir(|dir| {
            let can = probe_run(bin, dir, Some(key))?;
            if can.reached_model {
                return Err(format!("canary {key}: the bogus key was accepted"));
            }
            // rv-ws2 round 2 L2: a real refusal exits non-zero by itself; one
            // that prints the error and then hangs to the timeout is not it.
            if !can.exited {
                return Err(format!(
                    "canary {key}: did not exit within {}s",
                    PROBE_TIMEOUT.as_secs()
                ));
            }
            if can.success || !strict_error_names(&can.stderr, named) {
                return Err(format!(
                    "canary {key}: no strict-config error naming {named} ({})",
                    can.stderr_line()
                ));
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Codex 0.180.0's strict-config refusal for `key`, as its own line:
/// ``Error: unknown configuration field `<key>` for -c/--config...``.
pub fn strict_error_names(stderr: &str, key: &str) -> bool {
    let want = format!("Error: unknown configuration field `{key}`");
    stderr.lines().any(|l| l.trim_start().starts_with(&want))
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
    /// It exited on its own before the timeout (rv-ws2 round 2 L2).
    exited: bool,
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

fn probe_run(bin: &Path, cwd: &Path, canary: Option<&str>) -> Result<ProbeRun, String> {
    // Only a request carrying this run's own key counts (Amazon Q #89): a
    // stray local connection to the port proves nothing.
    let key = format!("nubi-probe-{}", &super::proxy::new_nonce()[..24]);
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    // The paths the probe's profiles name exist, as in a real turn.
    for d in ["attachments", "run/bin", "state", "codex-home"] {
        std::fs::create_dir_all(cwd.join(d)).map_err(|e| e.to_string())?;
    }
    std::fs::write(cwd.join("git"), b"").map_err(|e| e.to_string())?;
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
        exited: status.is_some(),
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
            scratch: None,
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
            assert!(
                c.iter()
                    .any(|x| x.starts_with(&format!("default_permissions=\"{}_", profile_name(t)))),
                "{t}"
            );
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
            // Codex's own login too (rv-ws2 L11)
            if let Some(h) = codex_home() {
                assert!(
                    p.contains(&format!("{}=\"deny\"", q(&h.to_string_lossy()))),
                    "{t}"
                );
            }
        }
    }

    /// rv-ws2 M7: the profile a turn names is new every turn, so no config
    /// layer can hold keys under it to merge into ours; and the profile the
    /// turn defines is the one `default_permissions` names.
    #[test]
    fn every_turn_names_a_fresh_profile() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            let c = config(t);
            let name = c
                .iter()
                .find_map(|x| x.strip_prefix("default_permissions="))
                .unwrap()
                .trim_matches('"')
                .to_string();
            assert!(name.starts_with(&format!("{}_", profile_name(t))), "{name}");
            assert_eq!(name.len(), profile_name(t).len() + 17, "{name}");
            assert!(
                c.iter()
                    .any(|x| x.starts_with(&format!("permissions.{name}={{"))),
                "{t}"
            );
            assert_ne!(config(t), c, "{t}: a second turn names another profile");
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
                match tier::case_spellings(n, MAX_CASE_LETTERS) {
                    Some(all) => {
                        for v in all {
                            assert!(p.contains(&format!("\"{v}\"=\"read\"")), "{t} {v}");
                            assert!(p.contains(&format!("\"*/**/{v}\"=\"deny\"")), "{t} {v}");
                        }
                        for g in folded_globs(n) {
                            assert!(p.contains(&format!("\"{g}\"=\"deny\"")), "{t} {g}");
                            assert!(p.contains(&format!("\"*/**/{g}\"=\"deny\"")), "{t} {g}");
                        }
                    }
                    // rv-ws2 M6: long names in every case, by a class glob,
                    // denied at the root too
                    None => {
                        let c = case_class(n);
                        assert!(p.contains(&format!("\"{c}\"=\"deny\"")), "{t} {c}");
                        assert!(p.contains(&format!("\"*/**/{c}\"=\"deny\"")), "{t} {c}");
                        assert!(!p.contains(&format!("\"{n}\"=\"read\"")), "{t} {n}");
                    }
                }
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
            assert!(p.starts_with(&format!("permissions.{}_", profile_name(t))));
            assert!(p.contains("={filesystem={"), "{t}");
        }
    }

    fn record(os: &str, version: &str, upto: usize) -> super::super::proof::ProofRecord {
        let results = REQUIRED[..upto]
            .iter()
            .flat_map(|(_, tests)| tests.iter())
            .map(|t| super::super::proof::ProofResult {
                test: t.to_string(),
                pass: true,
                tier: None,
            })
            .collect();
        super::super::proof::ProofRecord {
            version: version.into(),
            os: os.into(),
            arch: "x86_64".into(),
            binary_sha256: format!("sha-{version}"),
            commit: "c".into(),
            date: "d".into(),
            results,
        }
    }

    fn proof(os: &str, version: &str, upto: usize) -> ProofFile {
        ProofFile {
            cli: "codex".into(),
            records: vec![record(os, version, upto)],
        }
    }

    fn probe(v: Option<&str>, sha: Option<&str>, st: Option<bool>, sb: Option<bool>) -> LocalProbe {
        LocalProbe {
            version: v.map(str::to_string),
            binary_sha256: sha.map(str::to_string),
            self_test_ok: st,
            sandbox_ok: sb,
            ..Default::default()
        }
    }

    #[test]
    fn tiers_follow_the_proof_the_binary_and_the_sandbox() {
        let p = proof("macos", PIN_VERSION, REQUIRED.len());
        let all = vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3];
        let sha = format!("sha-{PIN_VERSION}");
        let t = |pr: LocalProbe| local_tiers(&p, "macos", "x86_64", &pr);
        // rv-ws2 L4: no version known, nothing (whatever else passed)
        assert_eq!(t(probe(None, Some(&sha), Some(true), None)), None);
        // The recorded binary: its record's tiers, even with a failed
        // self-test (D9)
        assert_eq!(
            t(probe(Some(PIN_VERSION), Some(&sha), None, None)),
            Some(all.clone())
        );
        assert_eq!(
            t(probe(Some(PIN_VERSION), Some(&sha), Some(false), None)),
            Some(all.clone())
        );
        // Same version string, another binary (rv-ws2 L2): only with a
        // passing self-test
        assert_eq!(
            t(probe(Some(PIN_VERSION), Some("other"), Some(false), None)),
            None
        );
        assert_eq!(t(probe(Some(PIN_VERSION), None, None, None)), None);
        assert_eq!(
            t(probe(Some(PIN_VERSION), Some("other"), Some(true), None)),
            Some(all.clone())
        );
        // Another arch: not the recorded binary
        assert_eq!(
            local_tiers(
                &p,
                "macos",
                "aarch64",
                &probe(Some(PIN_VERSION), Some(&sha), None, None)
            ),
            None
        );
        // A newer version: only with a passing self-test, with the proof
        // below it (D3)
        assert_eq!(t(probe(Some("0.181.0"), Some("x"), None, None)), None);
        assert_eq!(
            t(probe(Some("0.181.0"), Some("x"), Some(false), None)),
            None
        );
        assert_eq!(
            t(probe(Some("0.181.0"), Some("x"), Some(true), None)),
            Some(all.clone())
        );
        // An older one never gets a newer proof's tiers (rv-ws2 M2)
        assert_eq!(t(probe(Some("0.179.0"), Some("x"), Some(true), None)), None);
        // No sandbox: Chat only
        assert_eq!(
            t(probe(Some(PIN_VERSION), Some(&sha), None, Some(false))),
            Some(vec![])
        );
        // Another OS: nothing
        assert_eq!(
            local_tiers(
                &p,
                "linux",
                "x86_64",
                &probe(Some(PIN_VERSION), Some(&sha), None, None)
            ),
            None
        );
        // T1 not proven: T0 is the cap
        let p = proof("macos", PIN_VERSION, 2);
        assert_eq!(
            local_tiers(
                &p,
                "macos",
                "x86_64",
                &probe(Some(PIN_VERSION), Some(&sha), None, None)
            ),
            Some(vec![Tier::T0])
        );
    }

    /// rv-ws2 M2: each version's own record. A newer partial run neither
    /// caps nor lends tiers to an older recorded version, and a failed run
    /// is not a recorded version for D9.
    #[test]
    fn a_version_only_gets_what_its_own_record_proves() {
        let mut p = proof("macos", "0.180.0", REQUIRED.len());
        p.records.push(record("macos", "0.181.0", 1));
        p.records.push(record("macos", "0.182.0", 0));
        let t = |v: &str, st: Option<bool>| {
            local_tiers(
                &p,
                "macos",
                "x86_64",
                &probe(Some(v), Some(&format!("sha-{v}")), st, None),
            )
        };
        assert_eq!(
            t("0.180.0", None),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
        assert_eq!(t("0.181.0", None), Some(vec![]));
        // 0.182.0's run proved nothing: not recorded, and its own failed
        // record wins over borrowing 0.181.0's
        assert_eq!(t("0.182.0", None), None);
        assert_eq!(
            p.versions("macos", "x86_64", REQUIRED),
            ["0.180.0", "0.181.0"]
        );
        // rv-ws2 round 2 N1: a passing self-test never lends a recorded
        // version another version's tiers, and a failed version stops
        // inheritance for the ones above it
        assert_eq!(t("0.181.0", Some(true)), Some(vec![]));
        assert_eq!(t("0.182.0", Some(true)), None);
        assert_eq!(t("0.183.0", Some(true)), None);
    }

    /// D7: the committed record. Today it holds only the model-free passes
    /// from a sandbox without a Codex login, so Chat is not proven and
    /// Codex is offered nowhere (rv-ws2 L9: today's outcome, not the
    /// record compared with itself). Recording a model run changes this
    /// test in the same PR, on purpose.
    #[test]
    fn proof_record_locks_local_tiers() {
        let p = ProofFile::parse(PROOF);
        assert_eq!(p.cli, "codex");
        for os in ["macos", "linux", "windows"] {
            assert!(!has_mapping(&p, os), "{os}");
            for arch in ["x86_64", "aarch64"] {
                assert!(p.versions(os, arch, REQUIRED).is_empty(), "{os} {arch}");
            }
            for r in p.for_os(os) {
                let pr = probe(
                    Some(&r.version),
                    Some(&r.binary_sha256),
                    Some(true),
                    Some(true),
                );
                assert_eq!(
                    local_tiers(&p, os, &r.arch, &pr),
                    None,
                    "{os} {}",
                    r.version
                );
            }
        }
        use crate::harness::Harness;
        assert!(!crate::harness::codex::Codex.has_local_mapping());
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
    fn a_protected_name_below_the_scan_depth_caps_linux_at_t0() {
        let d = std::env::temp_dir().join(format!(
            "nubi-codex-deep-{}",
            &crate::local::proxy::new_nonce()[..12]
        ));
        let mut deep = d.clone();
        for i in 0..GLOB_SCAN_MAX_DEPTH {
            deep.push(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        // depth 8 (inside 7 folders): still covered by the snapshot
        let mut at8 = d.clone();
        for i in 0..GLOB_SCAN_MAX_DEPTH - 1 {
            at8.push(format!("d{i}"));
        }
        std::fs::create_dir_all(at8.join(".git")).unwrap();
        assert!(!deep_protected(&d, GLOB_SCAN_MAX_DEPTH));
        assert_eq!(cap_tier(Tier::T1, &d, "macos"), Tier::T1);
        // depth 9: not
        std::fs::create_dir_all(deep.join(".Claude")).unwrap();
        assert!(deep_protected(&d, GLOB_SCAN_MAX_DEPTH));
        assert_eq!(cap_tier(Tier::T1, &d, "linux"), Tier::T0);
        assert_eq!(cap_tier(Tier::T2, &d, "linux"), Tier::T0);
        assert_eq!(cap_tier(Tier::T0, &d, "linux"), Tier::T0);
        assert_eq!(cap_tier(Tier::T3, &d, "linux"), Tier::T3);
        // macOS: Seatbelt matches at run time, no snapshot
        assert_eq!(cap_tier(Tier::T1, &d, "macos"), Tier::T1);
        // An unreadable root counts as yes
        assert!(deep_protected(&d.join("missing"), GLOB_SCAN_MAX_DEPTH));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn case_folding_is_probed_and_the_probe_cleans_up() {
        let d = std::env::temp_dir().join(format!(
            "nubi-codex-case-{}",
            &crate::local::proxy::new_nonce()[..12]
        ));
        std::fs::create_dir_all(&d).unwrap();
        let folds = case_insensitive(&d);
        assert!(folds.is_some());
        assert_eq!(
            std::fs::read_dir(&d).unwrap().count(),
            0,
            "probe file removed"
        );
        if folds == Some(false) {
            assert_eq!(cap_tier(Tier::T1, &d, "linux"), Tier::T1);
        } else {
            assert_eq!(cap_tier(Tier::T1, &d, "linux"), Tier::T0);
        }
        // A folder the probe can't write in: T0
        assert_eq!(case_insensitive(&d.join("missing")), None);
        assert_eq!(cap_tier(Tier::T1, &d.join("missing"), "linux"), Tier::T0);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// rv-ws2 round 2 L10: a path that reads as a glob gets no mapping.
    #[test]
    fn a_path_with_glob_metacharacters_gets_no_mapping() {
        let state = Path::new("/s");
        for bad in ["/w/a[b]", "/w/*", "/w/a?", "/w/{a,b}"] {
            let ctx = TierCtx {
                workdir: PathBuf::from(bad),
                ..Default::default()
            };
            assert!(
                codex_args_with(Tier::T1, &ctx, state, &[]).is_none(),
                "{bad}"
            );
            assert!(
                codex_args_with(Tier::T3, &ctx, state, &[]).is_some(),
                "{bad}"
            );
        }
        let ctx = TierCtx {
            workdir: PathBuf::from("/w/ok"),
            attachments: vec![PathBuf::from("/a/x*")],
            ..Default::default()
        };
        assert!(codex_args_with(Tier::T0, &ctx, state, &[]).is_none());
        let ctx = TierCtx {
            workdir: PathBuf::from("/w/ok"),
            ..Default::default()
        };
        assert!(codex_args_with(Tier::T0, &ctx, state, &[]).is_some());
    }

    /// rv-ws2 round 2 L10 (palm #134): the scratch folder is writable and
    /// TMPDIR at T1/T2 only; T0 and Chat get neither.
    #[test]
    fn scratch_is_writable_and_tmpdir_at_t1_t2_only() {
        let state = Path::new("/state");
        let mut c = ctx("/w");
        c.scratch = Some(PathBuf::from("/state/runs/codex-tmp/run-1"));
        let entry = format!("{}=\"write\"", q("/state/runs/codex-tmp/run-1"));
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            let a = codex_args_in(t, &c, state).unwrap();
            let prof = a
                .args
                .iter()
                .find(|x| x.starts_with("permissions."))
                .unwrap()
                .clone();
            let tmp: Vec<&str> = a
                .env
                .iter()
                .filter(|(k, _)| ["TMPDIR", "TMP", "TEMP"].contains(&k.as_str()))
                .map(|(_, v)| v.as_str())
                .collect();
            if t >= Tier::T1 {
                assert!(prof.contains(&entry), "{t}: {prof}");
                assert_eq!(tmp, vec!["/state/runs/codex-tmp/run-1"; 3], "{t}");
            } else {
                assert!(!prof.contains("codex-tmp"), "{t}: {prof}");
                assert!(tmp.is_empty(), "{t}");
            }
        }
        // A scratch path that reads as a glob: no mapping.
        c.scratch = Some(PathBuf::from("/state/runs/codex-tmp/r*"));
        assert!(codex_args_in(Tier::T1, &c, state).is_none());
    }

    /// The scratch folder is new, empty, 0700 and gone when the guard drops.
    #[test]
    fn scratch_dir_is_new_private_and_removed() {
        let runs = std::env::temp_dir().join(format!(
            "nubi-scratch-test-{}",
            &crate::local::proxy::new_nonce()[..12]
        ));
        let s = ScratchDir::create(&runs, "run-a").unwrap();
        let p = s.path().to_path_buf();
        assert_eq!(p, runs.join(SCRATCH_PARENT).join("run-a"));
        assert_eq!(std::fs::read_dir(&p).unwrap().count(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        // Never reused: a second turn with the same name fails.
        assert!(ScratchDir::create(&runs, "run-a").is_err());
        for bad in ["", "../x", "a/b", ".hidden"] {
            assert!(ScratchDir::create(&runs, bad).is_err(), "{bad:?}");
        }
        std::fs::write(p.join("f"), "x").unwrap();
        drop(s);
        assert!(!p.exists());
        // A planted link in its place is refused, not followed.
        #[cfg(unix)]
        {
            let target = runs.join("elsewhere");
            std::fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(&target, runs.join(SCRATCH_PARENT).join("run-b")).unwrap();
            assert!(ScratchDir::create(&runs, "run-b").is_err());
        }
        let _ = std::fs::remove_dir_all(&runs);
    }

    #[test]
    fn case_class_covers_every_spelling() {
        assert_eq!(
            case_class(".mcp.json"),
            ".[mM][cC][pP].[jJ][sS\u{17F}][oO][nN]"
        );
        assert_eq!(case_class(".codek"), ".[cC][oO][dD][eE][kK\u{212A}]");
        // N4: one deny glob per foldable letter, none without one
        assert_eq!(
            folded_globs(".mcp.json"),
            [".[mM][cC][pP].[jJ]\u{17F}[oO][nN]"]
        );
        assert_eq!(folded_globs(".agents").len(), 1);
        assert!(folded_globs(".git").is_empty());
        assert_eq!(case_class("a-1"), "[aA]-1");
    }

    #[test]
    fn strict_errors_match_codex_s_own_line_only() {
        let real = "WARNING: x\nError: unknown configuration field `features.bogus_key` for -c/--config. Use a dedicated flag or set the key in config.toml.\n";
        assert!(strict_error_names(real, "features.bogus_key"));
        assert!(!strict_error_names(real, "bogus_key"));
        // An echo of the override, a warning or a timeout naming it: no
        assert!(!strict_error_names(
            "WARNING: features.bogus_key ignored",
            "features.bogus_key"
        ));
        assert!(!strict_error_names(
            "running with -c features.bogus_key=true",
            "features.bogus_key"
        ));
        assert!(!strict_error_names(
            "Error: timed out (features.bogus_key)",
            "features.bogus_key"
        ));
    }

    #[test]
    fn the_probe_checks_every_tier_s_keys_and_every_canary_table() {
        let a = probe_args(1, None, Path::new("/p"));
        let c: Vec<&String> = a
            .windows(2)
            .filter(|w| w[0] == "-c")
            .map(|w| &w[1])
            .collect();
        for k in chat_config().iter().chain(locked_config().iter()) {
            assert!(c.contains(&k), "{k}");
        }
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            assert!(
                c.iter()
                    .any(|x| x.starts_with(&format!("permissions.{}_probe=", profile_name(t)))),
                "{t}"
            );
        }
        // T1's profile is the one in force
        let last_default = c
            .iter()
            .rev()
            .find(|x| x.starts_with("default_permissions="))
            .unwrap();
        assert_eq!(
            last_default.as_str(),
            "default_permissions=\"nubi_t1_probe\""
        );
        assert!(!a.iter().any(|x| x.contains("bogus_key")));
        for (key, _) in CANARIES {
            let a = probe_args(1, Some(key), Path::new("/p"));
            assert!(a.contains(&key.to_string()), "{key}");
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
canary=0; port=""; field=""
for a in "$@"; do
  case "$a" in *bogus_key*) canary=1; field="${{a%%=*}}";; esac
  case "$a" in *base_url=*) port=$(echo "$a" | sed -E 's/.*127\.0\.0\.1:([0-9]+).*/\1/');; esac
done
case "$field" in permissions.*.network.*) field="permissions.*.network.bogus_key";; permissions.*) field="permissions.*.bogus_key";; esac
if [ $canary = 1 ]; then mode="{canary}"; else mode="{positive}"; fi
case "$mode" in
  connect) exec 3<>/dev/tcp/127.0.0.1/$port; printf 'POST /v1/responses HTTP/1.1\r\nAuthorization: Bearer %s\r\n\r\n' "$NUBI_PROBE_KEY" >&3; sleep 30;;
  stray) exec 3<>/dev/tcp/127.0.0.1/$port; printf 'GET / HTTP/1.1\r\n\r\n' >&3; sleep 30;;
  refuse) echo "Error: unknown configuration field \`$field\` for -c/--config." >&2; exit 1;;
  refuse_perms_only) case "$field" in permissions.*) echo "Error: unknown configuration field \`$field\` for -c/--config." >&2; exit 1;; *) echo "WARNING: unknown key $field ignored" >&2; exec 3<>/dev/tcp/127.0.0.1/$port; printf 'POST /v1/responses HTTP/1.1\r\nAuthorization: Bearer %s\r\n\r\n' "$NUBI_PROBE_KEY" >&3; sleep 30;; esac;;
  echo_only) echo "WARNING: $field" >&2; exit 1;;
  refuse_hang) echo "Error: unknown configuration field \`$field\` for -c/--config." >&2; sleep 60;;
  other) echo "Error: something else broke" >&2; exit 1;;
  ok) exit 0;;
esac
"#
            );
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        fn none() -> ProofFile {
            ProofFile::default()
        }

        #[test]
        fn self_test_passes_only_with_both_controls() {
            let d = tmp();
            let st = |positive: &str, canary: &str| {
                self_test_native(&fake(&d, positive, canary), &none(), "linux", "x86_64")
            };
            assert_eq!(st("connect", "refuse"), Ok(()));
            // positive control fails: our own flags did not get through
            let e = st("other", "refuse").unwrap_err();
            assert!(e.contains("positive control"), "{e}");
            // a connection without the run's key is not the model request
            let e = st("stray", "refuse").unwrap_err();
            assert!(e.contains("positive control"), "{e}");
            // the canary is not refused at all
            let e = st("connect", "connect").unwrap_err();
            assert!(e.contains("bogus key was accepted"), "{e}");
            let e = st("connect", "ok").unwrap_err();
            assert!(e.contains("canary"), "{e}");
            // refused, but for another reason than the canary key
            let e = st("connect", "other").unwrap_err();
            assert!(e.contains("no strict-config error"), "{e}");
            // rv-ws2 L1: a line merely naming the key is not the refusal
            let e = st("connect", "echo_only").unwrap_err();
            assert!(e.contains("no strict-config error"), "{e}");
            // rv-ws2 M8: strict for permissions.* only is not enough
            // rv-ws2 round 2 L2: the error, then a hang to the timeout
            let e = st("connect", "refuse_hang").unwrap_err();
            assert!(e.contains("did not exit"), "{e}");
            let e = st("connect", "refuse_perms_only").unwrap_err();
            assert!(e.contains("features.bogus_key"), "{e}");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_failed_self_test_still_runs_a_recorded_binary_only() {
            let d = tmp();
            let bad = fake(&d, "other", "refuse");
            let sha = crate::local::pin::hash_path(&bad).unwrap();
            let mut rec = record("linux", "0.199.0", 1);
            rec.binary_sha256 = sha.clone();
            let p = ProofFile {
                cli: "codex".into(),
                records: vec![rec.clone()],
            };
            assert_eq!(self_test_native(&bad, &p, "linux", "x86_64"), Ok(()));
            // N3: a script that is no native binary runs nothing at all
            assert!(self_test(&bad, &p, "linux", "x86_64").is_err());
            // the same version string, another file (rv-ws2 L2)
            let mut other = rec.clone();
            other.binary_sha256 = "not-this-binary".into();
            let p2 = ProofFile {
                cli: "codex".into(),
                records: vec![other],
            };
            let e = self_test_native(&bad, &p2, "linux", "x86_64").unwrap_err();
            assert!(e.contains("not proven (tested: 0.199.0)"), "{e}");
            // a recorded version whose run did not prove Chat
            let mut failed = rec;
            failed.results.clear();
            let p3 = ProofFile {
                cli: "codex".into(),
                records: vec![failed],
            };
            let e = self_test_native(&bad, &p3, "linux", "x86_64").unwrap_err();
            assert!(e.contains("tested: none"), "{e}");
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_turn_spawns_the_native_binary_behind_the_shim() {
            let Some(rel) = host_native() else { return };
            let d = tmp();
            let pkg = d.join("lib/node_modules/@openai/codex");
            std::fs::create_dir_all(pkg.join("bin")).unwrap();
            std::fs::write(pkg.join("package.json"), "{}").unwrap();
            let shim = pkg.join("bin/codex.js");
            std::fs::write(&shim, "#!/usr/bin/env node\n").unwrap();
            let link = d.join("codex");
            std::os::unix::fs::symlink(&shim, &link).unwrap();
            // rv-ws2 round 2 N3: no native binary, or only another
            // machine's: refused, never the shim through node
            assert!(executed_binaries(&link).is_err());
            assert!(native_program(&link).is_err());
            assert_eq!(crate::local::codex::probe(&link), LocalProbe::default());
            let other = NATIVES.iter().find(|n| **n != rel).unwrap();
            let wrong = d.join("lib/node_modules").join(other);
            std::fs::create_dir_all(wrong.parent().unwrap()).unwrap();
            std::fs::write(&wrong, b"\x7fELF").unwrap();
            assert!(executed_binaries(&link).is_err());
            // This machine's native binary: that one runs
            let native = d.join("lib/node_modules").join(rel);
            std::fs::create_dir_all(native.parent().unwrap()).unwrap();
            std::fs::write(&native, b"\x7fELF").unwrap();
            let program = native_binary(&link);
            assert_eq!(program, std::fs::canonicalize(&native).unwrap());
            // the same file the pin lists second
            assert_eq!(executed_binaries(&link).unwrap()[1], program);
            // a plain native install spawns itself
            let plain = d.join("plain-codex");
            std::fs::write(&plain, b"\x7fELF").unwrap();
            assert_eq!(
                native_binary(&plain),
                std::fs::canonicalize(&plain).unwrap()
            );
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn native_is_picked_by_os_and_arch() {
            assert!(native_for("linux", "aarch64")
                .unwrap()
                .contains("linux-arm64"));
            assert!(native_for("macos", "x86_64")
                .unwrap()
                .contains("darwin-x64"));
            assert!(native_for("windows", "aarch64")
                .unwrap()
                .ends_with("codex.exe"));
            assert_eq!(native_for("freebsd", "x86_64"), None);
        }

        #[test]
        fn pin_detects_native_swap_behind_shim() {
            let Some(rel) = host_native() else { return };
            let d = tmp();
            let pkg = d.join("lib/node_modules/@openai/codex");
            std::fs::create_dir_all(pkg.join("bin")).unwrap();
            std::fs::write(pkg.join("package.json"), "{}").unwrap();
            let shim = pkg.join("bin/codex.js");
            std::fs::write(&shim, "#!/usr/bin/env node\n").unwrap();
            let native = d.join("lib/node_modules").join(rel);
            let native_dir = native.parent().unwrap().parent().unwrap().to_path_buf();
            std::fs::create_dir_all(native_dir.join("bin")).unwrap();
            std::fs::create_dir_all(native_dir.join("codex-resources")).unwrap();
            std::fs::write(&native, b"\x7fELF v1").unwrap();
            std::fs::write(native_dir.join("codex-resources/bwrap"), b"bwrap v1").unwrap();
            let link = d.join("codex");
            std::os::unix::fs::symlink(&shim, &link).unwrap();

            let paths = executed_binaries(&link).unwrap();
            assert_eq!(paths.len(), 3, "{paths:?}");
            assert!(paths[1].ends_with("bin/codex"));
            assert_eq!(paths[2], std::fs::canonicalize(&native_dir).unwrap());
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
