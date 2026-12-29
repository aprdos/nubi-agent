//! What a local agent may do on its owner's computer (K-LOCALAGENT §tier).
//!
//! The UI shows nubi tiers, never a CLI's raw modes. Each tier maps to
//! Claude Code flags (v1: Claude only), checked against 2.1.322 with the
//! headless tests in `tests/local_claude_headless.rs`.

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
/// are not allowed (durian M2, palm #76 (a)).
pub const DEFAULT_T2_ALLOW: &[&str] = &[
    "git status",
    "git status --short",
    "git diff",
    "git diff --stat",
    "git diff --cached",
    "git log --oneline -20",
];

/// Files T1/T2 may never change: git's own config and hooks would turn a
/// read-only `git status` into running code.
pub const PROTECTED_PATHS: &[&str] = &["Edit(**/.git/**)", "Write(**/.git/**)"];

/// Git settings forced on every T2 run, above any repo config: no
/// fsmonitor hook, no pager.
pub const T2_GIT_ENV: &[(&str, &str)] = &[
    ("GIT_CONFIG_COUNT", "2"),
    ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
    ("GIT_CONFIG_VALUE_0", "false"),
    ("GIT_CONFIG_KEY_1", "core.pager"),
    ("GIT_CONFIG_VALUE_1", "cat"),
    ("GIT_PAGER", "cat"),
    ("PAGER", "cat"),
];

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
/// - T2: `t2_allow` are exact commands; `t2_run_code` are the owner's
///   opt-in patterns that run code from the folder (`npm test:*`).
pub fn claude_args(tier: Tier, t2_allow: &[String], t2_run_code: &[String]) -> ClaudeTierArgs {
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
    match tier {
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
            disallowed: strs(PROTECTED_PATHS),
            env: Vec::new(),
        },
        Tier::T2 => {
            let mut allowed = strs(&["Edit", "Write"]);
            allowed.extend(
                t2_allow
                    .iter()
                    .filter(|p| is_safe_t2_command(p))
                    .map(|p| format!("Bash({})", p.trim())),
            );
            allowed.extend(
                t2_run_code
                    .iter()
                    .filter(|p| is_safe_run_code_pattern(p))
                    .map(|p| format!("Bash({})", p.trim())),
            );
            ClaudeTierArgs {
                args: locked("Read,Grep,Glob,Edit,Write,Bash"),
                allowed,
                disallowed: strs(PROTECTED_PATHS),
                env: T2_GIT_ENV
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            }
        }
        Tier::T3 => ClaudeTierArgs {
            args: strs(&["--dangerously-skip-permissions", "--setting-sources", ""]),
            ..Default::default()
        },
    }
}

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
];

/// An exact T2 command: no wildcard, no shell syntax, no git option that
/// writes, reads outside the folder or loads config.
pub fn is_safe_t2_command(p: &str) -> bool {
    let p = p.trim();
    fits_one_rule(p)
        && !p.contains(['*', ':', ';', '&', '|', '>', '<', '$', '`', '\\', '\'', '"'])
        && !p.split_whitespace().any(|w| {
            UNSAFE_GIT
                .iter()
                .any(|bad| w == *bad || w.starts_with(&format!("{bad}=")))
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

    #[test]
    fn restricted_on_every_tier_but_t3_which_drops_all_settings() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            let a = claude_args(t, &allow(), &[]);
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
        let t3 = claude_args(Tier::T3, &allow(), &[]);
        assert_eq!(
            t3.args,
            ["--dangerously-skip-permissions", "--setting-sources", ""]
        );
    }

    #[test]
    fn auto_mode_is_never_used() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            assert!(!claude_args(t, &allow(), &[])
                .args
                .iter()
                .any(|a| a == "auto"));
        }
    }

    #[test]
    fn tools_per_tier() {
        let tools = |t| {
            let a = claude_args(t, &allow(), &[]).args;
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
            "".to_string(),
        ];
        let a = claude_args(Tier::T2, &pats, &[]);
        assert_eq!(a.allowed, ["Edit", "Write", "Bash(git status)"]);
        assert!(claude_args(Tier::T1, &pats, &[])
            .allowed
            .iter()
            .all(|x| !x.starts_with("Bash")));
        // Every default is exact, read-only git.
        for p in DEFAULT_T2_ALLOW {
            assert!(is_safe_t2_command(p), "{p}");
            assert!(p.starts_with("git ") && !p.contains('*'), "{p}");
        }
    }

    #[test]
    fn running_code_is_a_separate_opt_in() {
        let code = vec!["npm test:*".to_string(), "*".to_string(), ":*".to_string()];
        let a = claude_args(Tier::T2, &allow(), &code);
        assert!(a.allowed.contains(&"Bash(npm test:*)".to_string()));
        assert!(!a.allowed.iter().any(|x| x == "Bash(*)" || x == "Bash(:*)"));
        assert!(claude_args(Tier::T1, &allow(), &code)
            .allowed
            .iter()
            .all(|x| !x.starts_with("Bash")));
    }

    #[test]
    fn git_internals_are_protected_from_t1_up() {
        for t in [Tier::T1, Tier::T2] {
            let a = claude_args(t, &allow(), &[]);
            assert!(a.disallowed.contains(&"Edit(**/.git/**)".to_string()));
            assert!(a.disallowed.contains(&"Write(**/.git/**)".to_string()));
        }
        let t2 = claude_args(Tier::T2, &allow(), &[]);
        assert!(t2
            .env
            .contains(&("GIT_CONFIG_VALUE_0".to_string(), "false".to_string())));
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
