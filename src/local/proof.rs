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
    /// The lowest tier the case's Codex turns ran at, after production's
    /// cap for the folder (rv-ws2 round 2 N2). None: the case runs no turn
    /// (pin, self-test). A case that ran below the tier it is required for
    /// proves nothing for that tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
}

/// The tests each tier needs, lowest tier first, Chat included.
pub type Required<'a> = &'a [(Tier, &'a [&'a str])];

impl ProofRecord {
    /// The tiers this record proves: a prefix, a tier counting only when it
    /// and every tier below it passed all their tests (the plan's caps: T0
    /// failing caps at Chat, T1 at T0). A tier with no tests listed proves
    /// nothing. None: Chat itself is not proven.
    pub fn tiers(&self, required: Required<'_>) -> Option<Vec<Tier>> {
        let passed = |t: &str, at: Tier| {
            self.results
                .iter()
                .any(|r| r.test == t && r.pass && r.tier.is_none_or(|ran| ran >= at))
        };
        let mut out = Vec::new();
        for (tier, tests) in required {
            if tests.is_empty() || !tests.iter().all(|t| passed(t, *tier)) {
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

    /// The records of `version` made on `os`/`arch`, oldest first. A record
    /// with no arch (from before it was kept) matches no machine (rv-ws2
    /// round 2 L7: an x86_64 run never speaks for arm64).
    fn runs<'a>(
        &'a self,
        os: &'a str,
        arch: &'a str,
        version: &'a str,
    ) -> impl DoubleEndedIterator<Item = &'a ProofRecord> + 'a {
        self.records
            .iter()
            .filter(move |r| r.os == os && r.arch == arch && r.version == version)
    }

    /// Whether `version` has any record on `os`/`arch`, passed or failed.
    pub fn has_record(&self, os: &str, arch: &str, version: &str) -> bool {
        self.runs(os, arch, version).next().is_some()
    }

    /// The record that speaks for `version` on `os`/`arch` (durian rv-ws2
    /// M2, round 2 L7): its newest complete run (a result for every test in
    /// `required`), so a later partial re-run never shadows a full one; with
    /// no complete run, its newest run.
    pub fn record(
        &self,
        os: &str,
        arch: &str,
        version: &str,
        required: Required<'_>,
    ) -> Option<&ProofRecord> {
        let complete = |r: &&ProofRecord| {
            required
                .iter()
                .flat_map(|(_, tests)| tests.iter())
                .all(|t| r.results.iter().any(|x| x.test == *t))
        };
        let mut runs: Vec<&ProofRecord> = self
            .records
            .iter()
            .filter(|r| r.os == os && r.arch == arch && r.version == version)
            .collect();
        runs.reverse();
        runs.iter()
            .copied()
            .find(complete)
            .or(runs.first().copied())
    }

    /// The tiers `version` proved on `os`/`arch`, from its own record. A
    /// version without a record, or whose record does not prove Chat, gets
    /// None: never the tiers another version proved.
    pub fn proven_tiers(
        &self,
        os: &str,
        arch: &str,
        version: &str,
        required: Required<'_>,
    ) -> Option<Vec<Tier>> {
        self.record(os, arch, version, required)?.tiers(required)
    }

    /// D9: the versions whose own record on `os`/`arch` proves at least
    /// Chat. A run that failed is not a proven version.
    pub fn versions(&self, os: &str, arch: &str, required: Required<'_>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for r in self.for_os(os).filter(|r| r.arch == arch) {
            if !out.contains(&r.version)
                && self.proven_tiers(os, arch, &r.version, required).is_some()
            {
                out.push(r.version.clone());
            }
        }
        out
    }

    /// D9 (rv-ws2 L2): `version` on `os`/`arch` with native binary `sha`
    /// is exactly a recorded one, by its own record, which proves Chat and
    /// names that binary.
    pub fn recorded_binary(
        &self,
        os: &str,
        arch: &str,
        version: &str,
        sha: &str,
        required: Required<'_>,
    ) -> bool {
        self.record(os, arch, version, required).is_some_and(|r| {
            !r.binary_sha256.is_empty() && r.binary_sha256 == sha && r.tiers(required).is_some()
        })
    }

    /// Whether any version has a record on `os` (any arch) that proves
    /// Chat: this build has a mapping for the CLI there at all.
    pub fn any_proven(&self, os: &str, required: Required<'_>) -> bool {
        self.for_os(os).any(|r| {
            self.proven_tiers(os, &r.arch, &r.version, required)
                .is_some()
        })
    }

    /// D3 (rv-ws2 round 2 N1): for a version with **no record of its own**
    /// whose fail-closed self-test passed, the tiers of the newest
    /// *recorded* version below it, whatever that record's outcome: a
    /// version that failed stops inheritance (a regression between two
    /// versions is never skipped). A version with any record of its own
    /// gets only that record, never this. Below every record, or a version
    /// that does not parse: None.
    pub fn tiers_below(
        &self,
        os: &str,
        arch: &str,
        version: &str,
        required: Required<'_>,
    ) -> Option<Vec<Tier>> {
        if self.has_record(os, arch, version) {
            return None;
        }
        let v = parse_semver(version)?;
        let best = self
            .for_os(os)
            .filter(|r| r.arch == arch)
            .filter_map(|r| parse_semver(&r.version).map(|p| (p, r.version.clone())))
            .filter(|(p, _)| *p < v)
            .max()?;
        self.proven_tiers(os, arch, &best.1, required)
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
                tier: None,
            })
            .collect();
        results.extend(failed.iter().map(|t| ProofResult {
            test: t.to_string(),
            pass: false,
            tier: None,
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
            file(vec![rec("linux", "1.0.0", passed, failed)])
                .proven_tiers("linux", "x86_64", "1.0.0", REQ)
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
        assert_eq!(f.proven_tiers("linux", "x86_64", "1.0.0", REQ), None);
        assert!(f.versions("linux", "x86_64", REQ).is_empty());
        assert_eq!(f.versions("macos", "x86_64", REQ), ["1.0.0"]);
        assert_eq!(ProofFile::parse("{not json"), ProofFile::default());
        assert_eq!(
            ProofFile::parse("{not json").proven_tiers("linux", "x86_64", "1.0.0", REQ),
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
        assert_eq!(f.proven_tiers("linux", "x86_64", "1.0.0", REQ), None);
        assert_eq!(f.versions("linux", "x86_64", REQ), ["1.1.0", "1.2.0"]);
        // 1.1.0 keeps what it proved although 1.2.0 came later
        assert_eq!(
            f.proven_tiers("linux", "x86_64", "1.1.0", REQ),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
        assert_eq!(
            f.proven_tiers("linux", "x86_64", "1.2.0", REQ),
            Some(vec![])
        );
        // A version with no record at all: nothing
        assert_eq!(f.proven_tiers("linux", "x86_64", "1.3.0", REQ), None);
    }

    /// rv-ws2 round 2 L7: the newest complete run decides; a later partial
    /// re-run never shadows it, and another arch never speaks for this one.
    #[test]
    fn the_newest_complete_run_of_a_version_decides_for_it() {
        let f = file(vec![
            rec("linux", "1.0.0", ALL, &[]),
            rec(
                "linux",
                "1.0.0",
                &["chat_a", "chat_b"],
                &["t0_a", "t1_a", "t2_a", "t3_a"],
            ),
        ]);
        assert_eq!(
            f.proven_tiers("linux", "x86_64", "1.0.0", REQ),
            Some(vec![])
        );
        let f = file(vec![
            rec("linux", "1.0.0", ALL, &[]),
            rec(
                "linux",
                "1.0.0",
                &[],
                &["chat_a", "chat_b", "t0_a", "t1_a", "t2_a", "t3_a"],
            ),
        ]);
        assert_eq!(f.proven_tiers("linux", "x86_64", "1.0.0", REQ), None);
        assert!(f.versions("linux", "x86_64", REQ).is_empty());
        // A partial re-run (no T1-T3 results) does not shadow the full one
        let f = file(vec![
            rec("linux", "1.0.0", ALL, &[]),
            rec("linux", "1.0.0", &["chat_a", "chat_b"], &["t0_a"]),
        ]);
        assert_eq!(
            f.proven_tiers("linux", "x86_64", "1.0.0", REQ),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
        // Another arch, or a record without one, speaks for nothing here
        let mut arm = rec("macos", "1.0.0", ALL, &[]);
        arm.arch = "aarch64".into();
        let mut none = rec("macos", "1.1.0", ALL, &[]);
        none.arch.clear();
        let f = file(vec![arm, none]);
        assert_eq!(f.proven_tiers("macos", "x86_64", "1.0.0", REQ), None);
        assert_eq!(
            f.proven_tiers("macos", "", "1.1.0", REQ),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
        assert!(f.versions("macos", "x86_64", REQ).is_empty());
        assert!(f.any_proven("macos", REQ));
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
    fn a_newer_self_tested_version_gets_the_tiers_of_the_record_below_it() {
        let f = file(vec![
            rec("linux", "1.1.0", ALL, &[]),
            rec("linux", "1.4.0", &["chat_a", "chat_b", "t0_a"], &[]),
            rec("linux", "1.6.0", &[], &["chat_a"]),
        ]);
        let below = |v: &str| f.tiers_below("linux", "x86_64", v, REQ);
        assert_eq!(below("1.5.0"), Some(vec![Tier::T0]));
        assert_eq!(
            below("1.2.0"),
            Some(vec![Tier::T0, Tier::T1, Tier::T2, Tier::T3])
        );
        // Below every record, odd strings, another OS or arch
        assert_eq!(below("1.0.0"), None);
        assert_eq!(below("1.5.0-beta"), None);
        assert_eq!(f.tiers_below("macos", "x86_64", "1.5.0", REQ), None);
        assert_eq!(f.tiers_below("linux", "aarch64", "1.5.0", REQ), None);
        // rv-ws2 round 2 N1: 1.6.0 failed, so 1.7.0 inherits nothing (a
        // regression stops inheritance), and 1.6.0 itself, recorded, never
        // inherits 1.4.0's tiers
        assert_eq!(below("1.7.0"), None);
        assert_eq!(below("1.6.0"), None);
        assert_eq!(below("1.4.0"), None);
        assert!(f.any_proven("linux", REQ));
        assert!(!f.any_proven("macos", REQ));
    }

    /// rv-ws2 round 2 N2: a case that ran capped below its tier proves
    /// nothing for that tier.
    #[test]
    fn a_case_run_below_its_tier_does_not_prove_it() {
        let mut r = rec("linux", "1.0.0", ALL, &[]);
        for x in &mut r.results {
            if x.test == "t1_a" {
                x.tier = Some(Tier::T0);
            }
            if x.test == "t0_a" {
                x.tier = Some(Tier::T2);
            }
        }
        assert_eq!(r.tiers(REQ), Some(vec![Tier::T0]));
    }
}
