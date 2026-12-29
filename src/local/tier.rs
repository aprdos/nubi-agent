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
    /// And run the allowlisted shell commands (tests, git).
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
/// laptop, as Claude Code `Bash(<pattern>)` rules.
pub const DEFAULT_T2_ALLOW: &[&str] = &[
    "git status:*",
    "git diff:*",
    "git log:*",
    "npm test:*",
    "cargo test:*",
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

/// What a tier adds to a Claude Code run: its own flags, and the entries
/// merged into the `--allowedTools=mcp__nubi,...` list the run already has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeTierArgs {
    pub args: Vec<String>,
    pub allowed: Vec<String>,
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
pub fn claude_args(tier: Tier, t2_allow: &[String]) -> ClaudeTierArgs {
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
            allowed: Vec::new(),
        },
        Tier::T0 => ClaudeTierArgs {
            args: locked("Read,Grep,Glob"),
            allowed: Vec::new(),
        },
        Tier::T1 => ClaudeTierArgs {
            args: locked("Read,Grep,Glob,Edit,Write"),
            allowed: strs(&["Edit", "Write"]),
        },
        Tier::T2 => {
            let mut allowed = strs(&["Edit", "Write"]);
            allowed.extend(
                t2_allow
                    .iter()
                    .filter(|p| is_safe_bash_pattern(p))
                    .map(|p| format!("Bash({p})")),
            );
            ClaudeTierArgs {
                args: locked("Read,Grep,Glob,Edit,Write,Bash"),
                allowed,
            }
        }
        Tier::T3 => ClaudeTierArgs {
            args: strs(&["--dangerously-skip-permissions", "--setting-sources", ""]),
            allowed: Vec::new(),
        },
    }
}

/// A T2 pattern goes into one comma-separated flag: a comma or a paren
/// would split or close the rule, a lone `*` allows every command.
pub fn is_safe_bash_pattern(p: &str) -> bool {
    let p = p.trim();
    !p.is_empty()
        && p.len() <= 200
        && !p.contains([',', '(', ')', '\n', '\r', '\0'])
        && p != "*"
        && p != ":*"
        && !p.starts_with('*')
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
            let a = claude_args(t, &allow());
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
        let t3 = claude_args(Tier::T3, &allow());
        assert_eq!(
            t3.args,
            ["--dangerously-skip-permissions", "--setting-sources", ""]
        );
    }

    #[test]
    fn auto_mode_is_never_used() {
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            assert!(!claude_args(t, &allow()).args.iter().any(|a| a == "auto"));
        }
    }

    #[test]
    fn tools_per_tier() {
        let tools = |t| {
            let a = claude_args(t, &allow()).args;
            let i = a.iter().position(|x| x == "--tools").unwrap();
            a[i + 1].clone()
        };
        assert_eq!(tools(Tier::Chat), "");
        assert_eq!(tools(Tier::T0), "Read,Grep,Glob");
        assert_eq!(tools(Tier::T1), "Read,Grep,Glob,Edit,Write");
        assert_eq!(tools(Tier::T2), "Read,Grep,Glob,Edit,Write,Bash");
    }

    #[test]
    fn t2_allowlist_becomes_bash_rules_and_bad_patterns_are_dropped() {
        let pats = vec![
            "npm test:*".to_string(),
            "*".to_string(),
            "git diff:*),Bash(*".to_string(),
            "".to_string(),
        ];
        let a = claude_args(Tier::T2, &pats);
        assert_eq!(a.allowed, ["Edit", "Write", "Bash(npm test:*)"]);
        assert!(claude_args(Tier::T1, &pats)
            .allowed
            .iter()
            .all(|x| !x.starts_with("Bash")));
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
