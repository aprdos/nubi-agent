//! What a local agent may do on its owner's computer (K-LOCALAGENT §tier).
//!
//! The UI shows nubi tiers, never a CLI's raw modes. Each tier maps to
//! Claude Code flags (v1: Claude only), checked against 2.1.322 with the
//! headless tests in `tests/local_claude_headless.rs`.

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
    let mut out = Vec::new();
    for tool in ["Edit", "Write"] {
        for g in dot_git_spellings() {
            out.push(format!("{tool}(**/{g})"));
            out.push(format!("{tool}(**/{g}/**)"));
        }
    }
    out
}

/// Git settings forced on every T2 run, above any repo config: no
/// fsmonitor or hooks (`git status` runs `post-index-change`, Git for
/// Windows runs `#!` hooks: L1), no external diff, no attributes file
/// outside the repo, no pager. `GIT_CONFIG_NOSYSTEM` drops /etc/gitconfig.
pub const T2_GIT_CONFIG: &[(&str, &str)] = &[
    ("core.fsmonitor", "false"),
    ("core.hooksPath", "/dev/null"),
    ("core.pager", "cat"),
    ("core.attributesFile", "/dev/null"),
    ("diff.external", ""),
];

/// The env of a T2 run. With a repo (`<workdir>/.git` a real folder), git
/// is pinned to it: `GIT_DIR`, `GIT_WORK_TREE` and the ceiling, so a
/// planted `.git` file or a folder above never decides which repo (and
/// which config) git reads (round 3 H1).
pub fn t2_git_env(repo: Option<&Path>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = vec![
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_COUNT".into(), T2_GIT_CONFIG.len().to_string()),
        ("GIT_PAGER".into(), "cat".into()),
        ("PAGER".into(), "cat".into()),
    ];
    for (i, (k, v)) in T2_GIT_CONFIG.iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{i}"), k.to_string()));
        env.push((format!("GIT_CONFIG_VALUE_{i}"), v.to_string()));
    }
    if let Some(wd) = repo {
        env.push((
            "GIT_DIR".into(),
            wd.join(".git").to_string_lossy().into_owned(),
        ));
        env.push(("GIT_WORK_TREE".into(), wd.to_string_lossy().into_owned()));
        if let Some(parent) = wd.parent() {
            env.push((
                "GIT_CEILING_DIRECTORIES".into(),
                parent.to_string_lossy().into_owned(),
            ));
        }
    }
    env
}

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
/// - T2: `t2_allow` are exact commands, used only when `repo` is set (see
///   [`git_repo_root`]); `t2_run_code` are the owner's opt-in patterns that
///   run code from the folder (`npm test:*`).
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
            env: Vec::new(),
        },
        Tier::T2 => {
            let mut allowed = strs(&["Edit", "Write"]);
            if repo.is_some() {
                allowed.extend(
                    t2_allow
                        .iter()
                        .filter(|p| is_safe_t2_command(p))
                        .map(|p| format!("Bash({})", p.trim())),
                );
            }
            allowed.extend(
                t2_run_code
                    .iter()
                    .filter(|p| is_safe_run_code_pattern(p))
                    .map(|p| format!("Bash({})", p.trim())),
            );
            ClaudeTierArgs {
                args: locked("Read,Grep,Glob,Edit,Write,Bash"),
                allowed,
                disallowed: protected_paths(),
                env: t2_git_env(repo),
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
    fits_one_rule(p)
        && !head.is_empty()
        && !head.contains(['*', ':', ';', '&', '|', '>', '<', '$', '`'])
        && head.split_whitespace().next().is_some()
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
                "Bash(git status)",
                "Bash(git log --no-ext-diff --no-textconv -p)"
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
    #[test]
    fn git_rules_only_in_a_real_repo_and_git_is_pinned_to_it() {
        let none = claude_args(Tier::T2, &allow(), &[], None);
        assert_eq!(none.allowed, ["Edit", "Write"]);
        assert!(!none.env.iter().any(|(k, _)| k == "GIT_DIR"));
        let a = claude_args(Tier::T2, &allow(), &[], repo());
        assert_eq!(a.allowed.len(), 2 + DEFAULT_T2_ALLOW.len());
        let env = |k: &str| {
            a.env
                .iter()
                .find(|(x, _)| x == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        assert_eq!(env("GIT_DIR"), "/home/u/proj/.git");
        assert_eq!(env("GIT_WORK_TREE"), "/home/u/proj");
        assert_eq!(env("GIT_CEILING_DIRECTORIES"), "/home/u");
        assert_eq!(env("GIT_CONFIG_NOSYSTEM"), "1");
        let forced: Vec<(String, String)> = (0..env("GIT_CONFIG_COUNT").parse().unwrap())
            .map(|i| {
                (
                    env(&format!("GIT_CONFIG_KEY_{i}")),
                    env(&format!("GIT_CONFIG_VALUE_{i}")),
                )
            })
            .collect();
        for want in [
            ("core.hooksPath", "/dev/null"),
            ("diff.external", ""),
            ("core.attributesFile", "/dev/null"),
            ("core.fsmonitor", "false"),
        ] {
            assert!(
                forced.contains(&(want.0.to_string(), want.1.to_string())),
                "{want:?}"
            );
        }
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
        let code = vec!["npm test:*".to_string(), "*".to_string(), ":*".to_string()];
        let a = claude_args(Tier::T2, &allow(), &code, repo());
        assert!(a.allowed.contains(&"Bash(npm test:*)".to_string()));
        assert!(!a.allowed.iter().any(|x| x == "Bash(*)" || x == "Bash(:*)"));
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
            assert_eq!(a.disallowed.len(), 32);
        }
        let t2 = claude_args(Tier::T2, &allow(), &[], repo());
        assert!(t2
            .env
            .contains(&("GIT_CONFIG_KEY_0".to_string(), "core.fsmonitor".to_string())));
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
}
