//! K-MULTIHARNESS D5/N1: pin the files a local agent's CLI actually runs.
//!
//! What runs is not the `claude`/`codex` path found on PATH: that is often
//! a symlink into a versioned install, or an npm shim (a node script) that
//! spawns a native binary from its package. The pin is the realpath of the
//! resolved binary plus, behind a shim, the realpath of the native binary
//! (or, when it cannot be found, the whole package folder). It is stored in
//! `service.json` at setup, signed with it, and checked before every turn:
//! another list of paths, or another sha256, refuses the turn until the
//! owner confirms the CLI again on the desktop. Never re-pinned by the
//! service itself (D5: a swapped CLI would pass unnoticed).

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One executed file (or package folder) and its sha256 at setup.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinnedBin {
    pub realpath: PathBuf,
    pub sha256: String,
}

/// The files that execute when `resolved` runs (N1). `natives`: where an
/// npm shim's native binary may sit, relative to a `node_modules` folder
/// (e.g. `@openai/codex-linux-x64/bin/codex`); empty for a CLI that is its
/// own binary. Err: the realpath, or the package of a shim, cannot be
/// told, so the CLI is not selectable.
pub fn executed_binaries(resolved: &Path, natives: &[&str]) -> Result<Vec<PathBuf>, String> {
    let real = std::fs::canonicalize(resolved)
        .map_err(|e| format!("cannot resolve {}: {e}", resolved.display()))?;
    if !real.is_file() {
        return Err(format!("{} is not a file", real.display()));
    }
    if natives.is_empty() || !is_script(&real) {
        return Ok(vec![real]);
    }
    let pkg = package_root(&real)
        .ok_or_else(|| format!("{} is a script outside any npm package", real.display()))?;
    let mut roots = vec![pkg.join("node_modules")];
    roots.extend(
        pkg.ancestors()
            .skip(1)
            .find(|a| a.file_name().is_some_and(|n| n == "node_modules"))
            .map(Path::to_path_buf),
    );
    for rel in natives {
        for root in &roots {
            let cand = root.join(rel);
            if cand.is_file() {
                let native = std::fs::canonicalize(&cand)
                    .map_err(|e| format!("cannot resolve {}: {e}", cand.display()))?;
                return Ok(vec![real, native]);
            }
        }
    }
    // The native binary was not where expected: the whole package instead
    // (deterministic order), so an update still changes the pin.
    Ok(vec![real, pkg])
}

/// A `#!` script (an npm shim), not a native binary.
pub(crate) fn is_script(p: &Path) -> bool {
    let mut head = [0u8; 2];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut head))
        .map(|_| &head == b"#!")
        .unwrap_or(false)
}

/// The nearest folder above `p` with a `package.json`, at most 6 levels up.
fn package_root(p: &Path) -> Option<PathBuf> {
    p.ancestors()
        .skip(1)
        .take(6)
        .find(|a| a.join("package.json").is_file())
        .map(Path::to_path_buf)
}

/// sha256 of a file, or of a folder: every entry's relative path, kind and
/// content (symlinks by their target, never followed), sorted.
pub fn hash_path(p: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if meta.is_dir() {
        let mut entries = Vec::new();
        walk(p, p, &mut entries)?;
        entries.sort();
        let mut h = Sha256::new();
        for e in entries {
            h.update(e.as_bytes());
            h.update(b"\n");
        }
        Ok(hex::encode(h.finalize()))
    } else {
        hash_file(p)
    }
}

fn hash_file(p: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(hex::encode(h.finalize()))
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for e in rd {
        let e = e.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = e.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let ft = e
            .file_type()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if ft.is_symlink() {
            let t = std::fs::read_link(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            out.push(format!("{rel}\0l\0{}", t.to_string_lossy()));
        } else if ft.is_dir() {
            out.push(format!("{rel}\0d"));
            walk(root, &path, out)?;
        } else {
            out.push(format!("{rel}\0f\0{}", hash_file(&path)?));
        }
    }
    Ok(())
}

/// Pin `paths` (from [`executed_binaries`]) now: setup / desktop confirm.
pub fn pin(paths: &[PathBuf]) -> Result<Vec<PinnedBin>, String> {
    paths
        .iter()
        .map(|p| {
            Ok(PinnedBin {
                realpath: p.clone(),
                sha256: hash_path(p)?,
            })
        })
        .collect()
}

/// What changes when a file changes, without reading it: size, mtime and
/// (unix) ctime, which `touch -r` cannot set back (a folder: entry count,
/// total size, newest mtime and ctime).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    count: u64,
    mtime: Option<SystemTime>,
    ctime: i128,
}

impl Stamp {
    /// Changed less than [`RACY`] ago (mtime or ctime).
    fn racy(&self) -> bool {
        let now = SystemTime::now();
        let recent = |t: SystemTime| now.duration_since(t).map_or(true, |d| d < RACY);
        let ctime = std::time::UNIX_EPOCH
            + std::time::Duration::from_nanos(u64::try_from(self.ctime).unwrap_or(0));
        self.mtime.is_none_or(recent) || (self.ctime > 0 && recent(ctime))
    }
}

/// How old a file's last change must be before its stamp alone vouches
/// for it.
const RACY: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(unix)]
fn ctime_of(m: &std::fs::Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec())
}

#[cfg(not(unix))]
fn ctime_of(_: &std::fs::Metadata) -> i128 {
    0
}

fn stamp(p: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(p).ok()?;
    if !meta.is_dir() {
        return Some(Stamp {
            len: meta.len(),
            count: 1,
            mtime: meta.modified().ok(),
            ctime: ctime_of(&meta),
        });
    }
    let mut s = Stamp {
        len: 0,
        count: 0,
        mtime: meta.modified().ok(),
        ctime: ctime_of(&meta),
    };
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let m = e.path().symlink_metadata().ok()?;
            s.count += 1;
            s.len += m.len();
            s.mtime = s.mtime.max(m.modified().ok());
            s.ctime = s.ctime.max(ctime_of(&m));
            if m.is_dir() {
                stack.push(e.path());
            }
        }
    }
    Some(s)
}

/// The sha256 of each pinned path at the last [`PinCache::verify`] that
/// matched, keyed by its [`Stamp`]: a turn hashes a file again only when
/// its size, mtime or ctime moved (unix; elsewhere every turn).
#[derive(Debug, Default)]
pub struct PinCache(Mutex<HashMap<PathBuf, Stamp>>, Mutex<Option<Failed>>);

/// A failed self-test, kept for [`FAILED_TTL`] (rv-ws2 round 2 L1): the
/// pinned files' stamps it ran on, when, and why.
#[derive(Debug)]
struct Failed(Vec<Option<Stamp>>, std::time::Instant, String);

/// How long a failed self-test answers for the same files without running
/// again, so queued turns don't each wait out five probe runs. A cached
/// failure only ever refuses.
pub const FAILED_TTL: std::time::Duration = std::time::Duration::from_secs(120);

impl PinCache {
    /// Ok when `current` (this turn's [`executed_binaries`]) is exactly the
    /// pinned list and every file still has its pinned sha256, with
    /// whether any had to be hashed again. Err says what changed; the turn
    /// is refused. No self-test: [`Self::check`] is what a turn uses.
    pub fn verify(&self, pins: &[PinnedBin], current: &[PathBuf]) -> Result<bool, String> {
        let mut rehashed = false;
        self.check(pins, current, || {
            rehashed = true;
            Ok(())
        })?;
        Ok(rehashed)
    }

    /// [`Self::verify`], and when any file had to be hashed again, the
    /// CLI's `self_test` too. The new stamps are kept only once the
    /// self-test passed, all under one lock (durian rv-ws2 M1): a failed
    /// self-test is never skipped by the next turn, and a turn that comes
    /// in while it runs waits for its outcome instead of running on the
    /// stamps it would leave.
    pub fn check(
        &self,
        pins: &[PinnedBin],
        current: &[PathBuf],
        self_test: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let pinned: Vec<&Path> = pins.iter().map(|p| p.realpath.as_path()).collect();
        let now: Vec<&Path> = current.iter().map(PathBuf::as_path).collect();
        if pinned != now {
            return Err(format!(
                "the CLI now runs {}, not the pinned {}",
                list(&now),
                list(&pinned)
            ));
        }
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut fresh: Vec<(PathBuf, Stamp)> = Vec::new();
        let mut rehashed = false;
        for pin in pins {
            // Off unix there is no ctime, and mtime can be set back
            // (`SetFileTime`): a same-size swap would pass on its stamp, so
            // every turn hashes again there (durian rv-ws1 L4).
            let st = stamp(&pin.realpath).filter(|_| cfg!(unix));
            if st.is_some() && cache.get(&pin.realpath) == st.as_ref() {
                continue;
            }
            cache.remove(&pin.realpath);
            rehashed = true;
            let sha = hash_path(&pin.realpath)?;
            if sha != pin.sha256 {
                return Err(format!(
                    "{} changed since it was pinned",
                    pin.realpath.display()
                ));
            }
            // A file changed in the last moments can change again within
            // the same timestamp tick, size unchanged: not trusted by its
            // stamp until it is older than that (git's "racy clean").
            if let Some(st) = st.filter(|s| !s.racy()) {
                fresh.push((pin.realpath.clone(), st));
            }
        }
        if rehashed {
            let stamps: Vec<Option<Stamp>> = pins.iter().map(|p| stamp(&p.realpath)).collect();
            let mut failed = self.1.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(Failed(s, at, why)) = failed.as_ref() {
                if *s == stamps && at.elapsed() < FAILED_TTL {
                    return Err(why.clone());
                }
            }
            if let Err(why) = self_test() {
                *failed = Some(Failed(stamps, std::time::Instant::now(), why.clone()));
                return Err(why);
            }
            *failed = None;
        }
        cache.extend(fresh);
        Ok(())
    }
}

fn list(p: &[&Path]) -> String {
    p.iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("nubi-pin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(d).unwrap()
    }

    fn exe(p: &Path, body: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `bin/codex` -> npm shim in `lib/node_modules/@openai/codex`, native
    /// binary in the sibling platform package.
    fn npm_install(d: &Path) -> (PathBuf, PathBuf) {
        let pkg = d.join("lib/node_modules/@openai/codex");
        exe(
            &pkg.join("bin/codex.js"),
            b"#!/usr/bin/env node\nrequire('x')\n",
        );
        std::fs::write(pkg.join("package.json"), "{}").unwrap();
        let native = d.join("lib/node_modules/@openai/codex-linux-x64/bin/codex");
        exe(&native, b"\x7fELF native v1");
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let link = d.join("bin/codex");
        std::os::unix::fs::symlink(pkg.join("bin/codex.js"), &link).unwrap();
        (link, native)
    }

    const NATIVES: &[&str] = &["@openai/codex-linux-x64/bin/codex"];

    #[test]
    fn pin_detects_native_swap_behind_shim() {
        let d = tmp();
        let (link, native) = npm_install(&d);
        let paths = executed_binaries(&link, NATIVES).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[1], native);
        let pins = pin(&paths).unwrap();
        let cache = PinCache::default();
        cache.verify(&pins, &paths).unwrap();
        // Same shim, same path, new native contents of the same size
        exe(&native, b"\x7fELF native v2");
        let now = executed_binaries(&link, NATIVES).unwrap();
        assert_eq!(now, paths, "the shim did not move");
        let err = cache.verify(&pins, &now).unwrap_err();
        assert!(err.contains("changed since it was pinned"), "{err}");
    }

    #[test]
    fn pin_detects_symlink_retarget() {
        let d = tmp();
        let v1 = d.join("versions/2.1.322");
        let v2 = d.join("versions/2.1.400");
        exe(&v1, b"\x7fELF claude 1");
        exe(&v2, b"\x7fELF claude 2");
        let link = d.join("claude");
        std::os::unix::fs::symlink(&v1, &link).unwrap();
        let paths = executed_binaries(&link, &[]).unwrap();
        assert_eq!(paths, vec![v1.clone()]);
        let pins = pin(&paths).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&v2, &link).unwrap();
        let now = executed_binaries(&link, &[]).unwrap();
        let err = PinCache::default().verify(&pins, &now).unwrap_err();
        assert!(err.contains("not the pinned"), "{err}");
    }

    #[test]
    fn pin_unresolvable_native_not_selectable() {
        let d = tmp();
        // A shim with no package around it
        let shim = d.join("codex");
        exe(&shim, b"#!/usr/bin/env node\n");
        assert!(executed_binaries(&shim, NATIVES).is_err());
        // A binary that does not exist
        assert!(executed_binaries(&d.join("missing"), &[]).is_err());
    }

    #[test]
    fn missing_native_falls_back_to_the_package_folder() {
        let d = tmp();
        let (link, native) = npm_install(&d);
        std::fs::remove_file(&native).unwrap();
        let paths = executed_binaries(&link, NATIVES).unwrap();
        let pkg = d.join("lib/node_modules/@openai/codex");
        assert_eq!(paths[1], pkg);
        let pins = pin(&paths).unwrap();
        let cache = PinCache::default();
        cache.verify(&pins, &paths).unwrap();
        std::fs::write(pkg.join("extra.js"), "planted").unwrap();
        assert!(cache.verify(&pins, &paths).is_err());
    }

    #[test]
    fn an_unchanged_pin_passes_and_is_not_rehashed() {
        let d = tmp();
        let bin = d.join("claude");
        exe(&bin, b"\x7fELF same");
        let paths = executed_binaries(&bin, &[]).unwrap();
        let pins = pin(&paths).unwrap();
        let cache = PinCache::default();
        assert!(cache.verify(&pins, &paths).unwrap(), "first turn hashes");
        assert!(cache.verify(&pins, &paths).unwrap(), "just written: racy");
        std::thread::sleep(RACY + std::time::Duration::from_millis(100));
        assert!(cache.verify(&pins, &paths).unwrap(), "old enough: stamped");
        assert!(
            !cache.verify(&pins, &paths).unwrap(),
            "then the stamp is enough"
        );
        assert!(cache.0.lock().unwrap().contains_key(&paths[0]));
    }

    /// durian rv-ws2 M1: a self-test that failed leaves no stamps, so the
    /// next turn hashes and runs the self-test again instead of passing on
    /// stamps stored before the self-test ran.
    #[test]
    fn a_failed_self_test_is_never_skipped_by_the_next_turn() {
        let d = tmp();
        let bin = d.join("codex");
        exe(&bin, b"\x7fELF same");
        let paths = executed_binaries(&bin, &[]).unwrap();
        let pins = pin(&paths).unwrap();
        std::thread::sleep(RACY + std::time::Duration::from_millis(100));
        let cache = PinCache::default();
        let mut runs = 0;
        for _ in 0..3 {
            let r = cache.check(&pins, &paths, || {
                runs += 1;
                Err("self-test failed".into())
            });
            assert_eq!(r, Err("self-test failed".to_string()));
        }
        // rv-ws2 round 2 L1: the failure answers for the same files for a
        // while, without five probe runs per queued turn
        assert_eq!(runs, 1, "a failed verdict is cached");
        assert!(cache.0.lock().unwrap().is_empty(), "no stamp kept");
        // Past the TTL the self-test runs again, and a failure still holds
        let expire = |c: &PinCache| {
            let mut f = c.1.lock().unwrap();
            let f = f.as_mut().unwrap();
            f.1 = f.1.checked_sub(FAILED_TTL).unwrap();
        };
        expire(&cache);
        let mut again = 0;
        let r = cache.check(&pins, &paths, || {
            again += 1;
            Err("still failing".into())
        });
        assert_eq!((again, r), (1, Err("still failing".to_string())));
        expire(&cache);
        // Once it passes, the stamp is kept and the next turn skips it
        cache.check(&pins, &paths, || Ok(())).unwrap();
        cache
            .check(&pins, &paths, || panic!("stamped: no self-test"))
            .unwrap();
    }
}
