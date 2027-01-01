//! K-MULTIHARNESS G1 (doc xxd0 v4, orange #22/#26, palm #24/#27): a CLI
//! logged in with the owner's personal subscription (Claude Pro/Max,
//! ChatGPT, Google AI, ...) may only work for the owner. A member's request
//! running on it would make the owner's account available to someone else,
//! which every one of those terms forbids. With an API key the owner may
//! let members' work through (K-LOCALCOLLAB).
//!
//! nubi never reads, copies or proxies a CLI's credentials to tell which:
//! only the environment the CLI will be started with, and anything that
//! cannot be told counts as a subscription (fail closed).

use serde::{Deserialize, Serialize};

/// How the CLI pays for its model calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// The owner's personal plan, or not known: only the owner triggers.
    #[default]
    Subscription,
    /// An API key billed to its owner: members' work may run on it.
    ApiKey,
}

/// What a member hears when their request is not taken because of G1.
pub const SUBSCRIPTION_NOTE: &str = "My owner's CLI runs on their personal subscription, so \
only they can give me work. To take work from members, my owner can switch me to an API key.";

/// What the room hears when a member's (Work) turn was stopped because the
/// run itself did not show an API key (A3 tripwire).
pub const API_KEY_NOT_PROVEN_NOTE: &str = "I stopped this run: my owner's CLI did not start on \
an API key, and work from members may only run on one. My owner can check the key on their laptop.";

/// A run stopped because the CLI did not show the API key its auth mode
/// promised (A3: proven on the invocation, not only from the env). Never
/// retried like a failed run.
#[derive(Debug)]
pub struct ApiKeyNotProven(pub String);

impl std::fmt::Display for ApiKeyNotProven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ApiKeyNotProven {}

/// G1, the one gate: a turn (or an intake Work) runs on the owner's CLI
/// only if the owner triggered it, or the CLI is on an API key.
pub fn admits(mode: AuthMode, by_owner: bool) -> bool {
    by_owner || mode == AuthMode::ApiKey
}

/// Claude Code (`claude -p`): an API key only when the run gets a non-empty
/// `ANTHROPIC_API_KEY` and no subscription OAuth token
/// (`CLAUDE_CODE_OAUTH_TOKEN`) beside it. The subscription login in the
/// keychain or `~/.claude` is never looked at; without the key Claude Code
/// uses it, so that is a subscription.
pub fn claude_auth_mode(env: &dyn Fn(&str) -> Option<String>) -> AuthMode {
    let set = |k: &str| env(k).is_some_and(|v| !v.trim().is_empty());
    if set("ANTHROPIC_API_KEY") && !set("CLAUDE_CODE_OAUTH_TOKEN") {
        AuthMode::ApiKey
    } else {
        AuthMode::Subscription
    }
}

/// The process environment, unfiltered (tests and `detect`'s hint; a
/// running service decides from [`crate::harness::child_env`] instead).
pub fn process_env(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::HarnessKind;
    use clap::ValueEnum;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn only_the_owner_triggers_a_subscription_and_members_need_an_api_key() {
        assert!(admits(AuthMode::Subscription, true));
        assert!(!admits(AuthMode::Subscription, false));
        assert!(admits(AuthMode::ApiKey, true));
        assert!(admits(AuthMode::ApiKey, false));
    }

    #[test]
    fn claude_is_an_api_key_only_when_provably_so() {
        assert_eq!(claude_auth_mode(&env(&[])), AuthMode::Subscription);
        assert_eq!(
            claude_auth_mode(&env(&[("ANTHROPIC_API_KEY", "  ")])),
            AuthMode::Subscription
        );
        assert_eq!(
            claude_auth_mode(&env(&[
                ("ANTHROPIC_API_KEY", "k"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "t")
            ])),
            AuthMode::Subscription
        );
        assert_eq!(
            claude_auth_mode(&env(&[("ANTHROPIC_API_KEY", "k")])),
            AuthMode::ApiKey
        );
    }

    #[test]
    fn oauth_token_env_beats_api_key_is_subscription() {
        assert_eq!(
            claude_auth_mode(&env(&[
                ("ANTHROPIC_API_KEY", "k"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "t")
            ])),
            AuthMode::Subscription
        );
    }

    /// doc xxd0 v6 A3: an `apiKeyHelper` in the owner's settings is never
    /// counted (local tiers run with `--restricted` / `--setting-sources
    /// ""`, so it may never load), and nothing reads the file to find out.
    #[test]
    fn apikeyhelper_in_unloaded_settings_is_subscription() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude/settings.json"),
            r#"{"apiKeyHelper": "echo sk-ant-xyz"}"#,
        )
        .unwrap();
        let h = home.path().to_string_lossy().into_owned();
        let e = move |k: &str| (k == "HOME").then(|| h.clone());
        assert_eq!(claude_auth_mode(&e), AuthMode::Subscription);
    }

    /// Anything not proven, in any CLI: subscription.
    #[test]
    fn unknown_auth_is_subscription() {
        assert_eq!(AuthMode::default(), AuthMode::Subscription);
        let junk = env(&[("ANTHROPIC_AUTH_TOKEN", "x"), ("OPENAI_API_KEY", "k")]);
        for kind in HarnessKind::value_variants() {
            if *kind != HarnessKind::Claude {
                assert_eq!(kind.harness().auth_mode(&junk), AuthMode::Subscription);
            }
        }
        assert_eq!(claude_auth_mode(&junk), AuthMode::Subscription);
    }

    /// Every harness, Claude included: with nothing that proves a key, a
    /// member's turn is refused and the owner's runs.
    #[test]
    fn every_harness_defaults_to_subscription_and_gates_members() {
        let none = env(&[]);
        for kind in HarnessKind::value_variants() {
            let mode = kind.harness().auth_mode(&none);
            assert_eq!(mode, AuthMode::Subscription, "{kind:?}");
            assert!(!admits(mode, false), "{kind:?}: member refused");
            assert!(admits(mode, true), "{kind:?}: owner runs");
        }
        // Only Claude knows its API-key env so far; other CLIs stay
        // subscription even with one set until their mapping proves it.
        let key = env(&[("ANTHROPIC_API_KEY", "k"), ("OPENAI_API_KEY", "k")]);
        for kind in HarnessKind::value_variants() {
            let mode = kind.harness().auth_mode(&key);
            let want = if *kind == HarnessKind::Claude {
                AuthMode::ApiKey
            } else {
                AuthMode::Subscription
            };
            assert_eq!(mode, want, "{kind:?}");
        }
    }
}
