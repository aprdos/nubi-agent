//! K-MULTIHARNESS D7/D9 (doc xxd0): the headless proof records kept in the
//! repo (`tests/headless-proofs/<cli>.json`). A CLI's local tiers are only
//! the ones whose every headless test passed in its record for this OS, and
//! (without a fail-closed self-test) only the exact versions recorded.
//!
//! A record is written by the gated headless suite
//! (`NUBI_LOCAL_HEADLESS=1 NUBI_LOCAL_HEADLESS_RECORD=1`) on a real install
//! and committed with the raw `cargo test` output in the PR; a unit test
//! locks `local_tiers` to it.

use serde::{Deserialize, Serialize};

use super::tier::Tier;

/// Every proof run of one CLI, newest last.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofFile {
    pub cli: String,
    #[serde(default)]
    pub records: Vec<ProofRecord>,
}

/// One run of the headless suite: which CLI version, on which OS, from
/// which nubi-agent commit, and each test's outcome.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub version: String,
    /// `std::env::consts::OS` of the machine that ran it (`macos`, `linux`).
    pub os: String,
    pub commit: String,
    pub date: String,
    #[serde(default)]
    pub results: Vec<ProofResult>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofResult {
    pub test: String,
    pub pass: bool,
}

impl ProofFile {
    /// Parse a committed record. A file that does not parse proves nothing.
    pub fn parse(raw: &str) -> ProofFile {
        serde_json::from_str(raw).unwrap_or_default()
    }

    /// The records made on `os`.
    pub fn for_os<'a>(&'a self, os: &'a str) -> impl Iterator<Item = &'a ProofRecord> + 'a {
        self.records.iter().filter(move |r| r.os == os)
    }

    /// D9: the exact CLI versions proven on `os`.
    pub fn versions(&self, os: &str) -> Vec<String> {
        self.for_os(os).map(|r| r.version.clone()).collect()
    }

    /// The tiers proven on `os` by its newest record, given the tests each
    /// tier needs (`required`, lowest tier first, Chat included). Tiers are
    /// a prefix: a tier counts only when it and every tier below it passed
    /// all their tests (the plan's caps: T0 failing caps at Chat, T1 at T0).
    /// None: Chat itself is not proven, so the CLI is not offered at all.
    pub fn proven_tiers(&self, os: &str, required: &[(Tier, &[&str])]) -> Option<Vec<Tier>> {
        let rec = self.for_os(os).last()?;
        let passed = |t: &str| rec.results.iter().any(|r| r.test == t && r.pass);
        let mut out = Vec::new();
        for (tier, tests) in required {
            if tests.is_empty() || !tests.iter().all(|t| passed(t)) {
                break;
            }
            out.push(*tier);
        }
        match out.first() {
            Some(Tier::Chat) => Some(out.into_iter().filter(|t| *t != Tier::Chat).collect()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQ: &[(Tier, &[&str])] = &[
        (Tier::Chat, &["chat_a", "chat_b"]),
        (Tier::T0, &["t0_a"]),
        (Tier::T1, &["t1_a"]),
        (Tier::T2, &["t2_a"]),
        (Tier::T3, &["t3_a"]),
    ];

    fn file(os: &str, version: &str, passed: &[&str], failed: &[&str]) -> ProofFile {
        let mut results: Vec<ProofResult> = passed
            .iter()
            .map(|t| ProofResult {
                test: t.to_string(),
                pass: true,
            })
            .collect();
        results.extend(failed.iter().map(|t| ProofResult {
            test: t.to_string(),
            pass: false,
        }));
        ProofFile {
            cli: "x".into(),
            records: vec![ProofRecord {
                version: version.into(),
                os: os.into(),
                commit: "c".into(),
                date: "d".into(),
                results,
            }],
        }
    }

    #[test]
    fn tiers_are_the_passed_prefix_and_chat_is_required() {
        let f = file("linux", "1.0", &["chat_a", "chat_b", "t0_a", "t2_a"], &[]);
        // T1 has no pass: T2 does not count even though its test passed
        assert_eq!(f.proven_tiers("linux", REQ), Some(vec![Tier::T0]));
        let f = file("linux", "1.0", &["chat_a", "t0_a"], &["chat_b"]);
        assert_eq!(f.proven_tiers("linux", REQ), None);
        let f = file("linux", "1.0", &["chat_a", "chat_b"], &["t0_a"]);
        assert_eq!(f.proven_tiers("linux", REQ), Some(vec![]));
        let all = ["chat_a", "chat_b", "t0_a", "t1_a", "t2_a", "t3_a"];
        let f = file("linux", "1.0", &all, &[]);
        assert_eq!(
            f.proven_tiers("linux", REQ),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
    }

    #[test]
    fn another_os_or_a_broken_file_proves_nothing() {
        let all = ["chat_a", "chat_b", "t0_a", "t1_a", "t2_a", "t3_a"];
        let f = file("macos", "1.0", &all, &[]);
        assert_eq!(f.proven_tiers("linux", REQ), None);
        assert!(f.versions("linux").is_empty());
        assert_eq!(f.versions("macos"), ["1.0"]);
        assert_eq!(ProofFile::parse("{not json"), ProofFile::default());
        assert_eq!(
            ProofFile::parse("{not json").proven_tiers("linux", REQ),
            None
        );
    }

    #[test]
    fn the_newest_record_decides() {
        let all = ["chat_a", "chat_b", "t0_a", "t1_a", "t2_a", "t3_a"];
        let mut f = file("linux", "1.0", &all, &[]);
        f.records
            .push(file("linux", "1.1", &["chat_a", "chat_b"], &[]).records[0].clone());
        assert_eq!(f.proven_tiers("linux", REQ), Some(vec![]));
        assert_eq!(f.versions("linux"), ["1.0", "1.1"]);
    }
}
