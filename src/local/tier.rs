//! What a local agent may do on its owner's computer (K-LOCALAGENT §tier).
//!
//! The UI shows nubi tiers, never a CLI's raw modes. Each tier maps to
//! Claude Code flags (checked against 2.1.322 with the headless tests in
//! `tests/local_claude_headless.rs`); other CLIs map tiers through
//! [`crate::harness::Harness::tier_args`] (K-MULTIHARNESS).

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Ordered from least to most: `min` of two tiers is the safer one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Tier {
    /// The floor: chat and nubi tools for the trigger room only. Not
    /// selectable; every room that is not owner-private runs here.
    Chat,
    /// Read files in the work folder. The default.
    T0,
    /// And change files in the work folder.
    T1,
    /// And run the allowlisted shell commands: read-only git by default;
    /// commands that run code from the folder (tests) only when the owner
    /// opted in on the laptop.
    T2,
    /// Everything the owner's account can do.
    T3,
}

impl Tier {
    pub fn parse(s: &str) -> Option<Tier> {
        match s.trim().to_ascii_uppercase().as_str() {
            "CHAT" => Some(Tier::Chat),
            "T0" => Some(Tier::T0),
            "T1" => Some(Tier::T1),
            "T2" => Some(Tier::T2),
            "T3" => Some(Tier::T3),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Chat => "Chat",
            Tier::T0 => "T0",
            Tier::T1 => "T1",
            Tier::T2 => "T2",
            Tier::T3 => "T3",
        }
    }

    /// T2 runs code from the repo (`npm test`), T3 anything: both need the
    /// local ceiling raised with OS auth first.
    pub fn is_dangerous(self) -> bool {
        self >= Tier::T2
    }
}

impl std::fmt::Display for Tier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The shell commands T2 allows unless the owner changed the list on the
/// laptop: read-only git, as exact Claude Code `Bash(<command>)` rules (no
/// `:*`), so `git diff --no-index`, `--output=<path>`, `-c ...` and the like
/// are not allowed (durian M2, palm #76 (a)). `diff` and `log` always carry
/// `--no-ext-diff --no-textconv` (round 3 H1): no diff driver from any
/// config runs.
pub const DEFAULT_T2_ALLOW: &[&str] = &[
    "git status",
    "git status --short",
    "git diff --no-ext-diff --no-textconv",
    "git diff --no-ext-diff --no-textconv --stat",
    "git diff --no-ext-diff --no-textconv --cached",
    "git log --no-ext-diff --no-textconv --oneline -20",
];

/// The git subcommands a T2 command may be (durian round 3 L2): anything
/// else (`npm test`, `git grep -O`, `git submodule foreach`) runs code and
/// belongs in `t2_run_code`, labelled as such.
const T2_GIT_SUBCOMMANDS: &[&str] = &["status", "diff", "log"];

/// Every spelling of `.git` on a file system that ignores case (macOS,
/// Windows): `.GIT/config` there is the real `.git/config` (round 3 H1).
pub fn dot_git_spellings() -> Vec<String> {
    (0..8u8)
        .map(|m| {
            "git"
                .chars()
                .enumerate()
                .map(|(i, c)| {
                    if m & (1 << i) != 0 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect::<String>()
        })
        .map(|g| format!(".{g}"))
        .collect()
}

/// Files T1/T2 may never create or change: git's own folder (config and
/// hooks would turn a read-only `git status` into running code) and a
/// `.git` *file* (a `gitdir:` pointer to a planted repo), in every case
/// spelling (round 3 H1).
pub fn protected_paths() -> Vec<String> {
    let mut names = dot_git_spellings();
    if cfg!(windows) {
        // Names Windows resolves to `.git` too (round 4 L3, round 5 L4):
        // the 8.3 short names `GIT~1`..`GIT~9`, trailing dots and spaces
        // (Windows strips any run of them; up to three covered here), and
        // the NTFS stream syntax.
        for g in dot_git_spellings() {
            let bare = &g[1..];
            for n in 1..=9 {
                names.push(format!("{bare}~{n}"));
            }
            for tail in [
                ".", " ", "..", ". ", " .", "  ", "...", ".. ", ". .", ".  ", " ..", " . ", "  .",
                "   ",
            ] {
                names.push(format!("{g}{tail}"));
            }
            names.push(format!("{g}::$INDEX_ALLOCATION"));
        }
    }
    let mut out = Vec::new();
    for tool in ["Edit", "Write"] {
        for g in &names {
            out.push(format!("{tool}(**/{g})"));
            out.push(format!("{tool}(**/{g}/**)"));
        }
    }
    out
}

/// Raw git is never a T2 command (round 4 L1): Claude Code auto-allows its
/// own read-only git (`git show`, `git log -p`, `git blame`), which runs
/// textconv and filter drivers. T2 reaches git through `nubi-git` only.
pub const RAW_GIT_DENY: &str = "Bash(git:*)";

/// `<workdir>` when `<workdir>/.git` is a real folder (not a file, not a
/// symlink): only then do the T2 git rules apply (round 3 H1). A subfolder
/// of a repo, a linked worktree or a plain folder gets no git.
pub fn git_repo_root(workdir: &Path) -> Option<&Path> {
    std::fs::symlink_metadata(workdir.join(".git"))
        .is_ok_and(|m| m.file_type().is_dir())
        .then_some(workdir)
}

/// The tier a turn runs at. Above the floor only in an owner-private room
/// (X1); the remote setting is a request, clamped by the laptop's own
/// ceiling (X4), and honoured when it asks for less. No remote setting: T0.
pub fn effective(remote: Option<Tier>, max_tier: Tier, owner_private: bool) -> Tier {
    if !owner_private {
        return Tier::Chat;
    }
    remote.unwrap_or(Tier::T0).min(max_tier)
}

/// What a tier adds to a Claude Code run: its own flags, the entries
/// merged into the `--allowedTools=mcp__nubi,...` list the run already has,
/// those merged into `--disallowedTools`, and environment for the run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeTierArgs {
    pub args: Vec<String>,
    pub allowed: Vec<String>,
    pub disallowed: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Appended to the system prompt: the exact commands this turn may run
    /// (round 4 L2), so the model does not guess at forms that are refused.
    pub note: Option<String>,
}

/// Claude Code 2.1.322 flags for `tier`.
///
/// - `--restricted` on Chat..T2 (Y1): user, project and local settings are
///   ignored, so a `Bash(*)` the owner allowed for themselves never reaches
///   the agent, and the file tools stay inside the working directory.
///   Claude refuses `--restricted` with bypassPermissions, so T3 drops every
///   settings source instead (`--setting-sources ""`): at T3 nothing is
///   left for a settings file to widen.
/// - `--permission-mode dontAsk` + `--permission-prompts none` on Chat..T2:
///   whatever is not allowed is denied at once, the turn never hangs. Not
///   `acceptEdits`: headless tests showed it lets `echo x > f` through Bash
///   at T2 without the allowlist.
/// - `auto` (classifier) is never used.
/// - T2: `t2_allow` are exact git commands, run as `nubi-git ...` (see
///   [`super::gitwrap`]) and only when `repo` is set (see
///   [`git_repo_root`]); raw `git` is denied. `t2_run_code` are the owner's
///   opt-in patterns that run code from the folder (`npm test:*`); they get
///   no git pin (round 4 M1).
pub fn claude_args(
    tier: Tier,
    t2_allow: &[String],
    t2_run_code: &[String],
    repo: Option<&Path>,
) -> ClaudeTierArgs {
    let strs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let locked = |tools: &str| {
        strs(&[
            "--restricted",
            "--tools",
            tools,
            "--permission-mode",
            "dontAsk",
            "--permission-prompts",
            "none",
        ])
    };
    let mut out = match tier {
        Tier::Chat => ClaudeTierArgs {
            args: locked(""),
            ..Default::default()
        },
        Tier::T0 => ClaudeTierArgs {
            args: locked("Read,Grep,Glob"),
            ..Default::default()
        },
        Tier::T1 => ClaudeTierArgs {
            args: locked("Read,Grep,Glob,Edit,Write"),
            allowed: strs(&["Edit", "Write"]),
            disallowed: protected_paths(),
            ..Default::default()
        },
        Tier::T2 => {
            let mut allowed = strs(&["Edit", "Write"]);
            let git: Vec<String> = if repo.is_some() {
                t2_allow
                    .iter()
                    .filter(|p| is_safe_t2_command(p))
                    .filter_map(|p| p.trim().strip_prefix("git "))
                    .map(|rest| format!("{} {rest}", super::gitwrap::WRAPPER))
                    .collect()
            } else {
                Vec::new()
            };
            let code: Vec<String> = t2_run_code
                .iter()
                .filter(|p| is_safe_run_code_pattern(p))
                .map(|p| p.trim().to_string())
                .collect();
            allowed.extend(git.iter().chain(&code).map(|c| format!("Bash({c})")));
            let mut disallowed = protected_paths();
            disallowed.push(RAW_GIT_DENY.into());
            ClaudeTierArgs {
                args: locked("Read,Grep,Glob,Edit,Write,Bash"),
                allowed,
                disallowed,
                env: Vec::new(),
                note: Some(t2_note(&git, &code, repo.is_some())),
            }
        }
        Tier::T3 => ClaudeTierArgs {
            args: strs(&["--dangerously-skip-permissions", "--setting-sources", ""]),
            ..Default::default()
        },
    };
    // Auto-memory is keyed by cwd and would carry one room's turn into
    // another's: off on every local run. At Chat no CLAUDE.md either (the
    // owner's `~/.claude/CLAUDE.md` included): someone else steers that
    // turn (round 3 M2).
    out.env
        .push(("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()));
    // No hooks at any tier (round 3 L3): `--restricted` still runs a
    // plugin's own `hooks/hooks.json` (headless probe), this does not.
    out.args.push("--settings".into());
    out.args.push(NO_HOOKS.into());
    if tier == Tier::Chat {
        out.env
            .push(("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into()));
    }
    out
}

/// What a T2 turn is told about its shell (round 4 L2).
fn t2_note(git: &[String], code: &[String], repo: bool) -> String {
    let list = |v: &[String]| {
        v.iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut s = String::from("Shell commands on this computer: only these run, each exactly as written, alone (no `;`, `&&`, pipes or redirects): ");
    if git.is_empty() {
        s.push_str(if repo {
            "no git command. "
        } else {
            "no git command (the work folder is not the root of a git repository). "
        });
    } else {
        s.push_str(&format!(
            "{}. Use `nubi-git`, never `git`: plain `git` is refused. ",
            list(git)
        ));
    }
    if !code.is_empty() {
        s.push_str(&format!(
            "Commands the owner allowed that run code from the folder (`:*` means any arguments): {}. ",
            list(code)
        ));
    }
    s.push_str("Read-only commands like `cat`, `ls` or `grep` on files inside the work folder may also work. Anything else is refused; say what you needed instead of retrying.");
    s
}

/// The only settings a local run gets on the command line.
pub const NO_HOOKS: &str = r#"{"disableAllHooks":true}"#;

/// Goes into one comma-separated flag: a comma or a paren would split or
/// close the rule; control characters never belong.
fn fits_one_rule(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 200
        && !p.contains([',', '(', ')'])
        && !p.chars().any(char::is_control)
}

/// Git options that write files, read outside the folder or load config.
const UNSAFE_GIT: &[&str] = &[
    "--output",
    "--no-index",
    "--ext-diff",
    "--textconv",
    "--git-dir",
    "--work-tree",
    "--exec-path",
    "--config-env",
    "--upload-pack",
    "-c",
    "-C",
    "-o",
    "-O",
];

/// An exact T2 command: `git status|diff|log` only (L2), no wildcard, no
/// shell syntax, no git option that writes, reads outside the folder or
/// loads config; `diff` and `log` with `--no-ext-diff --no-textconv` (H1).
pub fn is_safe_t2_command(p: &str) -> bool {
    let p = p.trim();
    let words: Vec<&str> = p.split_whitespace().collect();
    let sub = words.get(1).copied().unwrap_or("");
    fits_one_rule(p)
        && !p.contains([
            '*', ':', ';', '&', '|', '>', '<', '$', '`', '\\', '\'', '"', '\n',
        ])
        && words.first() == Some(&"git")
        && T2_GIT_SUBCOMMANDS.contains(&sub)
        && (sub == "status"
            || (words.contains(&"--no-ext-diff") && words.contains(&"--no-textconv")))
        && !words.iter().any(|w| {
            UNSAFE_GIT.iter().any(|bad| {
                w == bad
                    || w.starts_with(&format!("{bad}="))
                    // `-O<file>`, `-c<k=v>`, `-C<dir>`: short options glued to a value
                    || (bad.len() == 2 && !bad.starts_with("--") && w.starts_with(bad))
            })
        })
}

/// An opt-in pattern that runs code from the folder, e.g. `npm test:*`:
/// a command prefix, never a bare wildcard.
pub fn is_safe_run_code_pattern(p: &str) -> bool {
    let p = p.trim();
    let head = p.strip_suffix(":*").unwrap_or(p);
    let first = head.split_whitespace().next().unwrap_or("");
    fits_one_rule(p)
        && !head.is_empty()
        // git is `nubi-git` only, never run-code (round 4 L1)
        && first != "git"
        && first != super::gitwrap::WRAPPER
        && !head.contains(['*', ':', ';', '&', '|', '>', '<', '$', '`'])
        && head.split_whitespace().next().is_some()
}

// ---------------------------------------------------------------------------
// K-MULTIHARNESS WS-1 (doc xxd0 v3): tiers mapped per harness through the
// `Harness` trait. Claude keeps `claude_args` exactly; other CLIs get their
// own `TierArgs` variant once their mapping is proven (WS-2..WS-4).
// ---------------------------------------------------------------------------

/// Names T1/T2 may never create or change in any CLI, at any depth of the
/// work folder (D6, H3): git's own folder or `gitdir:` file, and every
/// harness's config, hooks and MCP files a run could plant for a later run
/// to execute. Plain names, lower case: each adapter renders them into its
/// own syntax and covers every case spelling (`.GIT` on macOS/Windows),
/// e.g. with [`case_spellings`] or [`is_protected_name`]. Instruction files
/// (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`) are deliberately not here (doc
/// xxd0, Risks). Claude still uses [`protected_paths`] until WS-1b.
pub fn protected_names() -> &'static [&'static str] {
    &[
        ".git",
        "opencode.json",
        "opencode.jsonc",
        ".opencode",
        ".codex",
        ".agents",
        ".gemini",
        ".claude",
        ".mcp.json",
    ]
}

/// Whether one path component is a protected name in any case spelling.
/// rv-ws2 round 2 N4: the non-ASCII characters that case-insensitive
/// volumes (APFS, NTFS, ext4 casefold) fold to an ASCII letter: `ſ` (U+017F)
/// to `s`, the Kelvin sign `K` (U+212A) to `k`. `.mcp.jſon` is `.mcp.json`
/// there.
pub const ASCII_FOLDS: &[(char, char)] = &[('\u{17F}', 's'), ('\u{212A}', 'k')];

/// `c` with [`ASCII_FOLDS`] applied, lower-cased if ASCII.
pub fn fold_char(c: char) -> char {
    ASCII_FOLDS
        .iter()
        .find(|(u, _)| *u == c)
        .map(|(_, a)| *a)
        .unwrap_or(c.to_ascii_lowercase())
}

/// Whether one path component is a protected name in any case spelling,
/// including the non-ASCII letters a volume folds to ASCII (N4).
pub fn is_protected_name(component: &str) -> bool {
    let folded: String = component.chars().map(fold_char).collect();
    protected_names()
        .iter()
        .any(|n| n.eq_ignore_ascii_case(&folded))
}

/// Every ASCII case spelling of `name` (`.git` -> `.git`, `.Git`, ...,
/// `.GIT`), for CLIs whose rules match case-sensitively. Letters only are
/// varied; at most 2^`max_letters` names, None past that (the adapter must
/// then use a case-insensitive match instead).
pub fn case_spellings(name: &str, max_letters: u32) -> Option<Vec<String>> {
    let letters: Vec<usize> = name
        .char_indices()
        .filter(|(_, c)| c.is_ascii_alphabetic())
        .map(|(i, _)| i)
        .collect();
    if letters.len() as u32 > max_letters {
        return None;
    }
    let mut out = Vec::with_capacity(1 << letters.len());
    for m in 0u32..(1 << letters.len()) {
        let mut b = name.to_ascii_lowercase().into_bytes();
        for (bit, &i) in letters.iter().enumerate() {
            if m & (1 << bit) != 0 {
                b[i] = b[i].to_ascii_uppercase();
            }
        }
        out.push(String::from_utf8(b).unwrap_or_default());
    }
    Some(out)
}

/// The tier a turn may run at on a harness that proved only `supported`:
/// the highest supported tier at or below `want` (they need not be
/// contiguous: a CLI may prove T0 and T2 but not T1), else Chat, the floor
/// every harness with a mapping runs at.
pub fn clamp_supported(want: Tier, supported: &[Tier]) -> Tier {
    supported
        .iter()
        .copied()
        .filter(|t| *t <= want)
        .max()
        .unwrap_or(Tier::Chat)
}

/// What setup and `detect` learned about one installed CLI, for
/// [`crate::harness::Harness::local_tiers`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalProbe {
    pub version: Option<String>,
    pub logged_in: Option<bool>,
    /// The CLI's OS sandbox works here (Codex: `codex sandbox` probe).
    pub sandbox_ok: Option<bool>,
    /// [`crate::harness::Harness::self_test`] passed for this binary.
    pub self_test_ok: Option<bool>,
    /// Owner config the CLI would load that widens permissions (agy D4).
    pub owner_config_flags: Vec<String>,
    /// sha256 of the native binary that runs (Codex): D9 accepts a
    /// recorded binary, not a `--version` string (rv-ws2 L2).
    pub binary_sha256: Option<String>,
}

/// Everything a harness needs to render one turn's tier. The nonce never
/// travels here or in argv (M4): it is in a 0600 file under `run_dir`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TierCtx {
    pub workdir: std::path::PathBuf,
    /// Read-only at every tier (Codex: a profile `read` entry, never
    /// `--add-dir`).
    pub attachments: Vec<std::path::PathBuf>,
    /// `Some(workdir)` when the work folder is a git repo root
    /// ([`git_repo_root`]).
    pub repo: Option<std::path::PathBuf>,
    pub t2_allow: Vec<String>,
    /// Empty in a Work (doc ypky M2).
    pub t2_run_code: Vec<String>,
    /// The turn works on an approved intake Work.
    pub kerja: bool,
    /// The local MCP proxy URL (no token).
    pub proxy_mcp: String,
    pub run_dir: std::path::PathBuf,
    /// T2 in a repo: what `nubi-git` executes (the nubi-agent binary and
    /// git), for CLIs whose sandbox must be told to let them be read
    /// (Codex). Empty otherwise.
    pub exec_read: Vec<std::path::PathBuf>,
    /// Codex T1/T2 (rv-ws2 round 2 L10, palm #134): the turn's own scratch
    /// folder, writable and the run's TMPDIR. None elsewhere.
    pub scratch: Option<std::path::PathBuf>,
}

/// Codex tier args (WS-2, [`super::codex::codex_args`]): flags and `-c`
/// overrides after `codex exec`, env for the run, and a note appended to
/// the developer instructions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexTierArgs {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub note: Option<String>,
}

/// OpenCode tier args (WS-3, `crate::harness::opencode_local`): the
/// argv and env of `opencode run`, and the V1 permission rules, in order,
/// that its `OPENCODE_CONFIG_CONTENT` carries and the per-turn preflight
/// expects to find at the end of the agent's resolved ruleset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenCodeTierArgs {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `(permission, pattern, action)`, last match wins.
    pub rules: Vec<(String, String, String)>,
    /// Empty folders of the run's own, for `OPENCODE_CONFIG_DIR` and
    /// `XDG_CONFIG_HOME`: created by the preflight, nothing global loads.
    pub config_dirs: Vec<std::path::PathBuf>,
    /// The run's own instructions file (the tier note), written by the
    /// preflight.
    pub note_file: std::path::PathBuf,
}

/// Antigravity (`agy`) tier args (WS-4): flags plus a session-only
/// settings file (`--settings`, never saved by agy) holding the tier's
/// permission rules. Nothing writes `settings_json` to `settings_file`
/// yet: no local agy turn can run (`run_local` is Claude-only and agy has
/// no proof record). Whoever lifts that gate for agy must write it (0600,
/// under the run dir) before spawning, or agy would start without
/// `--settings` rules; only the gated headless suite writes it today
/// (durian rv-ws4 L3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgyTierArgs {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub settings_file: Option<std::path::PathBuf>,
    pub settings_json: String,
}

/// One turn's tier in a given CLI's own shape: flag lists for Claude,
/// `-c` TOML for Codex, JSON env for OpenCode, a settings file for agy. An
/// enum keeps Claude exactly [`ClaudeTierArgs`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TierArgs {
    Claude(ClaudeTierArgs),
    Codex(CodexTierArgs),
    OpenCode(OpenCodeTierArgs),
    Agy(AgyTierArgs),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow() -> Vec<String> {
        DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect()
    }

    fn repo() -> Option<&'static Path> {
        Some(Path::new("/home/u/proj"))
    }

    #[test]
    fn restricted_on_every_tier_but_t3_which_drops_all_settings() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            let a = claude_args(t, &allow(), &[], repo());
            assert!(a.args.contains(&"--restricted".into()), "{t}");
            assert!(!a.args.iter().any(|x| x.contains("skip-permissions")));
            assert_eq!(
                a.args
                    .windows(2)
                    .filter(|w| w[0] == "--permission-mode" && w[1] == "dontAsk")
                    .count(),
                1
            );
        }
        let t3 = claude_args(Tier::T3, &allow(), &[], repo());
        assert_eq!(
            t3.args,
            [
                "--dangerously-skip-permissions",
                "--setting-sources",
                "",
                "--settings",
                NO_HOOKS
            ]
        );
    }

    #[test]
    fn memory_is_off_everywhere_and_claude_mds_at_chat() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            let e = claude_args(t, &allow(), &[], repo()).env;
            assert!(e.contains(&("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into())));
            assert_eq!(
                e.contains(&("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into())),
                t == Tier::Chat,
                "{t}"
            );
        }
    }

    #[test]
    fn auto_mode_is_never_used() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            assert!(!claude_args(t, &allow(), &[], repo())
                .args
                .iter()
                .any(|a| a == "auto"));
        }
    }

    #[test]
    fn tools_per_tier() {
        let tools = |t| {
            let a = claude_args(t, &allow(), &[], repo()).args;
            let i = a.iter().position(|x| x == "--tools").unwrap();
            a[i + 1].clone()
        };
        assert_eq!(tools(Tier::Chat), "");
        assert_eq!(tools(Tier::T0), "Read,Grep,Glob");
        assert_eq!(tools(Tier::T1), "Read,Grep,Glob,Edit,Write");
        assert_eq!(tools(Tier::T2), "Read,Grep,Glob,Edit,Write,Bash");
    }

    #[test]
    fn t2_allowlist_is_exact_read_only_git_and_bad_patterns_are_dropped() {
        let pats = vec![
            "git status".to_string(),
            "npm test:*".to_string(),
            "*".to_string(),
            "git diff:*),Bash(*".to_string(),
            "git diff --no-index /dev/null /etc/passwd".to_string(),
            "git diff --output=/tmp/x".to_string(),
            "git -c core.pager=sh log".to_string(),
            "git log; curl x".to_string(),
            "git status\nx".to_string(),
            "git diff".to_string(),
            "git diff --no-ext-diff --no-textconv -O/etc/passwd".to_string(),
            "git grep -O x".to_string(),
            "git submodule foreach x".to_string(),
            "npm test".to_string(),
            "".to_string(),
            "git log --no-ext-diff --no-textconv -p".to_string(),
        ];
        let a = claude_args(Tier::T2, &pats, &[], repo());
        assert_eq!(
            a.allowed,
            [
                "Edit",
                "Write",
                "Bash(nubi-git status)",
                "Bash(nubi-git log --no-ext-diff --no-textconv -p)"
            ]
        );
        assert!(claude_args(Tier::T1, &pats, &[], repo())
            .allowed
            .iter()
            .all(|x| !x.starts_with("Bash")));
        // Every default is exact, read-only git.
        for p in DEFAULT_T2_ALLOW {
            assert!(is_safe_t2_command(p), "{p}");
            assert!(p.starts_with("git ") && !p.contains('*'), "{p}");
        }
    }

    /// round 3 H1: no repo at the work folder's root, no git at all.
    /// round 4 M1: the pin lives in `nubi-git`, never in the run's env, so
    /// run-code commands get no `GIT_*` of ours.
    #[test]
    fn git_rules_only_in_a_real_repo_through_nubi_git_and_no_git_env() {
        let none = claude_args(Tier::T2, &allow(), &[], None);
        assert_eq!(none.allowed, ["Edit", "Write"]);
        assert!(none
            .note
            .as_deref()
            .unwrap()
            .contains("not the root of a git repository"));
        let code = vec!["npm test:*".to_string()];
        let a = claude_args(Tier::T2, &allow(), &code, repo());
        assert_eq!(a.allowed.len(), 2 + DEFAULT_T2_ALLOW.len() + 1);
        for p in DEFAULT_T2_ALLOW {
            let rule = format!("Bash(nubi-git {})", p.strip_prefix("git ").unwrap());
            assert!(a.allowed.contains(&rule), "{rule}");
        }
        assert!(!a.allowed.iter().any(|r| r.starts_with("Bash(git")));
        assert!(a.disallowed.contains(&RAW_GIT_DENY.to_string()));
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            let env = claude_args(t, &allow(), &code, repo()).env;
            assert!(!env.iter().any(|(k, _)| k.starts_with("GIT_")), "{t}");
        }
        // L2: the model is told the exact commands.
        let note = a.note.unwrap();
        assert!(note.contains("`nubi-git status`") && note.contains("`npm test:*`"));
        assert!(note.contains("plain `git` is refused"));
    }

    #[test]
    fn a_git_file_or_symlink_is_not_a_repo() {
        let d = std::env::temp_dir().join(format!("nubi-tier-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join("real/.git")).unwrap();
        std::fs::create_dir_all(d.join("file")).unwrap();
        std::fs::write(d.join("file/.git"), "gitdir: ../evil\n").unwrap();
        assert!(git_repo_root(&d.join("real")).is_some());
        assert!(git_repo_root(&d.join("file")).is_none());
        assert!(git_repo_root(&d.join("plain")).is_none());
        #[cfg(unix)]
        {
            std::fs::create_dir_all(d.join("link")).unwrap();
            std::os::unix::fs::symlink(d.join("real/.git"), d.join("link/.git")).unwrap();
            assert!(git_repo_root(&d.join("link")).is_none());
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn running_code_is_a_separate_opt_in() {
        let code = vec![
            "npm test:*".to_string(),
            "*".to_string(),
            ":*".to_string(),
            "git commit:*".to_string(),
            "nubi-git log:*".to_string(),
        ];
        let a = claude_args(Tier::T2, &allow(), &code, repo());
        assert!(a.allowed.contains(&"Bash(npm test:*)".to_string()));
        assert!(!a.allowed.iter().any(|x| x == "Bash(*)" || x == "Bash(:*)"));
        assert!(!a
            .allowed
            .iter()
            .any(|x| x.ends_with(":*)") && x.contains("git")));
        assert!(claude_args(Tier::T1, &allow(), &code, repo())
            .allowed
            .iter()
            .all(|x| !x.starts_with("Bash")));
    }

    #[test]
    fn git_internals_are_protected_from_t1_up() {
        for t in [Tier::T1, Tier::T2] {
            let a = claude_args(t, &allow(), &[], repo());
            for rule in [
                "Edit(**/.git/**)",
                "Write(**/.git/**)",
                "Write(**/.git)",
                "Edit(**/.git)",
                "Write(**/.GIT/**)",
                "Write(**/.Git)",
                "Edit(**/.gIT/**)",
            ] {
                assert!(a.disallowed.contains(&rule.to_string()), "{rule}");
            }
            let per_tool = if cfg!(windows) { 8 * 5 } else { 8 };
            let raw_git = usize::from(t == Tier::T2);
            assert_eq!(a.disallowed.len(), 2 * 2 * per_tool + raw_git);
        }
    }

    #[test]
    fn effective_tier_clamps_both_ways_and_falls_to_chat_outside_owner_private() {
        assert_eq!(effective(Some(Tier::T3), Tier::T1, true), Tier::T1);
        assert_eq!(effective(Some(Tier::T0), Tier::T2, true), Tier::T0);
        assert_eq!(effective(None, Tier::T2, true), Tier::T0);
        assert_eq!(effective(Some(Tier::T3), Tier::T3, false), Tier::Chat);
        assert_eq!(effective(Some(Tier::T1), Tier::T0, true), Tier::T0);
    }

    #[test]
    fn parse_round_trips() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            assert_eq!(Tier::parse(t.as_str()), Some(t));
        }
        assert_eq!(Tier::parse("auto"), None);
    }

    /// K-MULTIHARNESS: a turn runs at the highest tier the CLI proved at
    /// or below what it would get; proven tiers need not be contiguous.
    #[test]
    fn clamp_to_supported_tiers_handles_gaps() {
        let gap = [Tier::T0, Tier::T2];
        assert_eq!(clamp_supported(Tier::T3, &gap), Tier::T2);
        assert_eq!(clamp_supported(Tier::T2, &gap), Tier::T2);
        assert_eq!(clamp_supported(Tier::T1, &gap), Tier::T0);
        assert_eq!(clamp_supported(Tier::Chat, &gap), Tier::Chat);
        assert_eq!(clamp_supported(Tier::T3, &[]), Tier::Chat);
    }

    #[test]
    fn protected_names_cover_every_harness_config_in_any_case() {
        for n in [
            ".git",
            ".GIT",
            "OpenCode.json",
            ".Codex",
            ".agents",
            ".gemini",
            ".claude",
            ".MCP.json",
            ".mcp.j\u{17F}on",
            ".MCP.J\u{17F}ON",
            ".agent\u{17F}",
        ] {
            assert!(is_protected_name(n), "{n}");
        }
        for n in ["AGENTS.md", "CLAUDE.md", "GEMINI.md", "src", ".github"] {
            assert!(!is_protected_name(n), "{n}");
        }
        let git = case_spellings(".git", 8).unwrap();
        assert_eq!(git.len(), 8);
        assert!(git.contains(&".GiT".to_string()));
        assert!(case_spellings("opencode.jsonc", 8).is_none());
    }
}
