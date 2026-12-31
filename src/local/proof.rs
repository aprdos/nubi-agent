//! K-MULTIHARNESS D7/D9 (doc xxd0): the headless proof records kept in the
//! repo (`tests/headless-proofs/<cli>.json`). A CLI version's local tiers
//! are only the ones whose every headless test passed in **that version's
//! own** record for this OS, and (without a fail-closed self-test) only the
//! exact recorded binaries run.
//!
//! A record is written by the gated headless suite
//! (`NUBI_LOCAL_HEADLESS=1 NUBI_LOCAL_HEADLESS_RECORD=1`) on a real install
//! from a clean tree and committed with the raw `cargo test` output in the
//! PR; a unit test locks `local_tiers` to it.

use serde::{Deserialize, Serialize};

use super::tier::Tier;

/// Every proof run of one CLI, newest last.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofFile {
    pub cli: String,
    #[serde(default)]
    pub records: Vec<ProofRecord>,
}

/// One run of the headless suite: which CLI version (and which native
/// binary, by sha256), on which OS and arch, from which nubi-agent commit,
/// and each test's outcome.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub version: String,
    /// `std::env::consts::OS` of the machine that ran it (`macos`, `linux`).
    pub os: String,
    /// `std::env::consts::ARCH` (`aarch64`, `x86_64`); empty in records
    /// from before it was kept.
    #[serde(default)]
    pub arch: String,
    /// sha256 of the native binary the suite ran (durian rv-ws2 L2): the
    /// D9 fallback accepts this exact file, not a `--version` string. Empty
    /// in records from before it was kept, which then never count for D9.
    #[serde(default)]
    pub binary_sha256: String,
    /// The nubi-agent commit the suite ran from; the recorder refuses a
    /// tree with changes outside the proof records (rv-ws2 L6).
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

/// The tests each tier needs, lowest tier first, Chat included.
pub type Required<'a> = &'a [(Tier, &'a [&'a str])];

impl ProofRecord {
    /// The tiers this record proves: a prefix, a tier counting only when it
    /// and every tier below it passed all their tests (the plan's caps: T0
    /// failing caps at Chat, T1 at T0). A tier with no tests listed proves
    /// nothing. None: Chat itself is not proven.
    pub fn tiers(&self, required: Required<'_>) -> Option<Vec<Tier>> {
        let passed = |t: &str| self.results.iter().any(|r| r.test == t && r.pass);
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

impl ProofFile {
    /// Parse a committed record. A file that does not parse proves nothing.
    pub fn parse(raw: &str) -> ProofFile {
        serde_json::from_str(raw).unwrap_or_default()
    }

    /// The records made on `os` (any arch).
    pub fn for_os<'a>(&'a self, os: &'a str) -> impl Iterator<Item = &'a ProofRecord> + 'a {
        self.records.iter().filter(move |r| r.os == os)
    }

    /// The newest record of `version` on `os`: the only one that speaks for
    /// it (durian rv-ws2 M2). Older runs of the same version are history.
    pub fn record(&self, os: &str, version: &str) -> Option<&ProofRecord> {
        self.records
            .iter()
            .rfind(|r| r.os == os && r.version == version)
    }

    /// The tiers `version` proved on `os`, from its own newest record. A
    /// version without a record, or whose record does not prove Chat, gets
    /// None: never the tiers another version proved.
    pub fn proven_tiers(
        &self,
        os: &str,
        version: &str,
        required: Required<'_>,
    ) -> Option<Vec<Tier>> {
        self.record(os, version)?.tiers(required)
    }

    /// D9: the versions whose own newest record on `os` proves at least
    /// Chat. A run that failed is not a recorded version.
    pub fn versions(&self, os: &str, required: Required<'_>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for r in self.for_os(os) {
            if !out.contains(&r.version) && self.proven_tiers(os, &r.version, required).is_some() {
                out.push(r.version.clone());
            }
        }
        out
    }

    /// D9 (rv-ws2 L2): `version` on `os`/`arch` with native binary `sha`
    /// is exactly a recorded one, by its own newest record, which proves
    /// Chat and names that binary.
    pub fn recorded_binary(
        &self,
        os: &str,
        arch: &str,
        version: &str,
        sha: &str,
        required: Required<'_>,
    ) -> bool {
        self.record(os, version).is_some_and(|r| {
            !r.binary_sha256.is_empty()
                && r.binary_sha256 == sha
                && r.arch == arch
                && r.tiers(required).is_some()
        })
    }

    /// Whether any version has a record on `os` that proves Chat: this
    /// build has a mapping for the CLI there at all.
    pub fn any_proven(&self, os: &str, required: Required<'_>) -> bool {
        !self.versions(os, required).is_empty()
    }

    /// D3: for a version above every proof whose fail-closed self-test
    /// passed, the tiers of the newest proven version below it. A version
    /// older than every proof, or one that does not parse, gets None.
    pub fn tiers_below(
        &self,
        os: &str,
        version: &str,
        required: Required<'_>,
    ) -> Option<Vec<Tier>> {
        let v = parse_semver(version)?;
        let best = self
            .versions(os, required)
            .into_iter()
            .filter_map(|r| parse_semver(&r).map(|p| (p, r)))
            .filter(|(p, _)| *p < v)
            .max()?;
        self.proven_tiers(os, &best.1, required)
    }
}

/// `0.180.0` -> (0, 180, 0). Pre-release or build suffixes do not parse:
/// such a version is never "above" a proof.
pub fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((a, b, c))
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

    const ALL: &[&str] = &["chat_a", "chat_b", "t0_a", "t1_a", "t2_a", "t3_a"];

    fn rec(os: &str, version: &str, passed: &[&str], failed: &[&str]) -> ProofRecord {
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
        ProofRecord {
            version: version.into(),
            os: os.into(),
            arch: "x86_64".into(),
            binary_sha256: format!("sha-{version}"),
            commit: "c".into(),
            date: "d".into(),
            results,
        }
    }

    fn file(records: Vec<ProofRecord>) -> ProofFile {
        ProofFile {
            cli: "x".into(),
            records,
        }
    }

    #[test]
    fn tiers_are_the_passed_prefix_and_chat_is_required() {
        let t = |passed: &[&str], failed: &[&str]| {
            file(vec![rec("linux", "1.0.0", passed, failed)]).proven_tiers("linux", "1.0.0", REQ)
        };
        // T1 has no pass: T2 does not count even though its test passed
        assert_eq!(
            t(&["chat_a", "chat_b", "t0_a", "t2_a"], &[]),
            Some(vec![Tier::T0])
        );
        assert_eq!(t(&["chat_a", "t0_a"], &["chat_b"]), None);
        assert_eq!(t(&["chat_a", "chat_b"], &["t0_a"]), Some(vec![]));
        assert_eq!(
            t(ALL, &[]),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
    }

    #[test]
    fn another_os_or_a_broken_file_proves_nothing() {
        let f = file(vec![rec("macos", "1.0.0", ALL, &[])]);
        assert_eq!(f.proven_tiers("linux", "1.0.0", REQ), None);
        assert!(f.versions("linux", REQ).is_empty());
        assert_eq!(f.versions("macos", REQ), ["1.0.0"]);
        assert_eq!(ProofFile::parse("{not json"), ProofFile::default());
        assert_eq!(
            ProofFile::parse("{not json").proven_tiers("linux", "1.0.0", REQ),
            None
        );
    }

    /// durian rv-ws2 M2: tiers and versions come from one record per
    /// version. A failed or older version never gets the tiers a newer one
    /// proved, and a newer partial run caps nothing but itself.
    #[test]
    fn each_version_speaks_only_for_itself() {
        let f = file(vec![
            rec("linux", "1.0.0", &["chat_a"], &["chat_b"]),
            rec("linux", "1.1.0", ALL, &[]),
            rec("linux", "1.2.0", &["chat_a", "chat_b"], &["t0_a"]),
        ]);
        // 1.0.0 failed Chat: not a recorded version, no tiers
        assert_eq!(f.proven_tiers("linux", "1.0.0", REQ), None);
        assert_eq!(f.versions("linux", REQ), ["1.1.0", "1.2.0"]);
        // 1.1.0 keeps what it proved although 1.2.0 came later
        assert_eq!(
            f.proven_tiers("linux", "1.1.0", REQ),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
        assert_eq!(f.proven_tiers("linux", "1.2.0", REQ), Some(vec![]));
        // A version with no record at all: nothing
        assert_eq!(f.proven_tiers("linux", "1.3.0", REQ), None);
    }

    #[test]
    fn the_newest_run_of_a_version_decides_for_it() {
        let f = file(vec![
            rec("linux", "1.0.0", ALL, &[]),
            rec("linux", "1.0.0", &["chat_a", "chat_b"], &["t0_a"]),
        ]);
        assert_eq!(f.proven_tiers("linux", "1.0.0", REQ), Some(vec![]));
        let f = file(vec![
            rec("linux", "1.0.0", ALL, &[]),
            rec("linux", "1.0.0", &[], &["chat_a"]),
        ]);
        assert_eq!(f.proven_tiers("linux", "1.0.0", REQ), None);
        assert!(f.versions("linux", REQ).is_empty());
    }

    #[test]
    fn d9_accepts_the_recorded_binary_only() {
        let mut old = rec("linux", "0.9.0", ALL, &[]);
        old.binary_sha256.clear();
        let f = file(vec![rec("linux", "1.0.0", ALL, &[]), old]);
        assert!(f.recorded_binary("linux", "x86_64", "1.0.0", "sha-1.0.0", REQ));
        assert!(!f.recorded_binary("linux", "x86_64", "1.0.0", "other", REQ));
        assert!(!f.recorded_binary("linux", "aarch64", "1.0.0", "sha-1.0.0", REQ));
        assert!(!f.recorded_binary("macos", "x86_64", "1.0.0", "sha-1.0.0", REQ));
        // A record without a sha never counts for D9
        assert!(!f.recorded_binary("linux", "x86_64", "0.9.0", "", REQ));
    }

    #[test]
    fn a_newer_self_tested_version_gets_the_tiers_of_the_proof_below_it() {
        let f = file(vec![
            rec("linux", "1.1.0", ALL, &[]),
            rec("linux", "1.4.0", &["chat_a", "chat_b", "t0_a"], &[]),
            rec("linux", "1.6.0", &[], &["chat_a"]),
        ]);
        assert_eq!(f.tiers_below("linux", "1.5.0", REQ), Some(vec![Tier::T0]));
        assert_eq!(
            f.tiers_below("linux", "1.2.0", REQ),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
        // Below every proof, a failed one doesn't count, odd strings
        assert_eq!(f.tiers_below("linux", "1.0.0", REQ), None);
        assert_eq!(f.tiers_below("linux", "1.7.0", REQ), Some(vec![Tier::T0]));
        assert_eq!(f.tiers_below("linux", "1.5.0-beta", REQ), None);
        assert_eq!(f.tiers_below("macos", "1.5.0", REQ), None);
        assert!(f.any_proven("linux", REQ));
        assert!(!f.any_proven("macos", REQ));
    }
}
