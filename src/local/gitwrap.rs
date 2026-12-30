//! `nubi-git`: the only way a T2 run reaches git (durian round 4 M1, M2).
//!
//! A T2 run's allowlist names `nubi-git status`, never `git status`; raw
//! `git` is denied outright (Claude Code would otherwise auto-allow its own
//! read-only git commands, `git show` and `git log -p` included, which run
//! textconv and filter drivers: round 4 L1). `nubi-git` is a small script
//! in the run's own folder, put first on the run's PATH, that calls
//! `nubi-agent t2-git`. That command, and nothing the run controls:
//!
//! - checks the command is one T2 allows (`git status|diff|log`, no option
//!   that writes, reads outside the folder or loads config);
//! - pins git to the work folder's own repo (`GIT_DIR`, `GIT_WORK_TREE`),
//!   drops every `GIT_*` the run had, and skips /etc/gitconfig and
//!   /etc/gitattributes;
//! - refuses to run when any config git would read, or any file an
//!   `include.path`/`includeIf` names (present or not), lies inside the
//!   work folder (outside `.git/`) or the attachments folder: a T1 write
//!   there would otherwise define a filter that runs code (M2);
//! - forces hooks, fsmonitor, the pager, signatures and submodules off, and
//!   empties every filter driver and textconv the config names;
//! - always adds `--no-ext-diff --no-textconv` to `diff` and `log`.
//!
//! The pin and the forced config live only in this process: commands that
//! run code (`t2_run_code`, e.g. `npm test`) get none of it, so a test
//! fixture's own `git init && git commit` works in its own temp repo and
//! never touches the owner's (M1).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::tier::{git_repo_root, is_safe_t2_command};

/// The command name a T2 run uses for git.
pub const WRAPPER: &str = "nubi-git";

/// The `nubi-agent` subcommand behind it.
pub const SUBCOMMAND: &str = "t2-git";

/// Where git should read nothing from.
fn null_path() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

/// Settings forced above any config (round 3 H1, round 4 M2/L3).
fn forced() -> Vec<(String, String)> {
    [
        ("core.fsmonitor", "false"),
        ("core.hooksPath", null_path()),
        ("core.attributesFile", null_path()),
        ("core.pager", "cat"),
        ("log.showSignature", "false"),
        ("submodule.recurse", "false"),
        ("gc.auto", "0"),
        ("maintenance.auto", "false"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// Write the `nubi-git` script into `bin` (a folder of the run's own,
/// outside every folder the run may write). `exe` is this binary, `git`
/// the absolute git found by [`find_git`] (round 5 L5).
pub fn install(
    bin: &Path,
    exe: &Path,
    git: &Path,
    workdir: &Path,
    deny: &[PathBuf],
) -> std::io::Result<()> {
    let q = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"));
    let mut line = format!(
        "exec {} {SUBCOMMAND} --git {} --workdir {}",
        q(exe),
        q(git),
        q(workdir)
    );
    for d in deny {
        line.push_str(&format!(" --deny {}", q(d)));
    }
    let script = format!("#!/bin/sh\n{line} -- \"$@\"\n");
    let path = bin.join(WRAPPER);
    // read-only once written: replace, never write through
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500))?;
    }
    Ok(())
}

/// The git binary for `nubi-git`, as an absolute path: the first `git` on
/// `path` (the signed PATH) in a folder outside `writable` (the work
/// folder, attachments, the run's own folders). The wrapper never looks
/// git up on the run's PATH, where a `git` planted in the work folder
/// would run outside every forced setting (round 5 L5).
pub fn find_git(path: &str, writable: &[PathBuf]) -> Option<PathBuf> {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| resolve(&d))
        .filter(|d| !writable.iter().any(|w| under(d, &resolve(w))))
        .map(|d| d.join(name))
        .find(|g| is_executable(g))
}

fn is_executable(p: &Path) -> bool {
    let Ok(m) = std::fs::metadata(p) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        m.is_file()
    }
}

/// This binary, for the `nubi-git` script. After an update replaced it by
/// rename, Linux names the running file `<path> (deleted)`: the new binary
/// at `<path>` is the one to call (round 5 L7).
pub fn self_exe() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let s = exe.to_string_lossy();
    match s.strip_suffix(" (deleted)") {
        None => Ok(exe),
        Some(orig) if is_executable(Path::new(orig)) => Ok(PathBuf::from(orig)),
        Some(_) => Err(std::io::Error::other(
            "nubi-agent was removed or replaced while running; restart the service",
        )),
    }
}

/// `bin` first, then `path`.
pub fn path_with(bin: &Path, path: &str) -> String {
    let mut parts = vec![bin.to_path_buf()];
    parts.extend(std::env::split_paths(path));
    std::env::join_paths(parts)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

/// `nubi-agent t2-git --workdir <dir> [--deny <dir>]... -- <git args>`.
pub fn main(args: &[OsString]) -> i32 {
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut workdir = None;
    let mut git = None;
    let mut deny = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match (args[i].as_str(), args.get(i + 1)) {
            ("--workdir", Some(v)) => {
                workdir = Some(PathBuf::from(v));
                i += 2;
            }
            ("--git", Some(v)) => {
                git = Some(PathBuf::from(v));
                i += 2;
            }
            ("--deny", Some(v)) => {
                deny.push(PathBuf::from(v));
                i += 2;
            }
            ("--", _) => {
                i += 1;
                break;
            }
            _ => {
                eprintln!("{WRAPPER}: bad arguments");
                return 2;
            }
        }
    }
    let (Some(workdir), Some(git)) = (workdir, git) else {
        eprintln!("{WRAPPER}: no work folder or git");
        return 2;
    };
    if !git.is_absolute() {
        eprintln!("{WRAPPER}: git must be an absolute path");
        return 2;
    }
    match run(&git, &workdir, &deny, &args[i..]) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{WRAPPER}: {e}");
            2
        }
    }
}

fn run(git: &Path, workdir: &Path, deny: &[PathBuf], git_args: &[String]) -> anyhow::Result<i32> {
    let line = format!("git {}", git_args.join(" "));
    if git_args.iter().any(|a| a.contains(char::is_whitespace)) || !is_safe_t2_command(&line) {
        anyhow::bail!(
            "not allowed. Only `{WRAPPER} status`, `{WRAPPER} diff` and `{WRAPPER} log` run here, \
             with no option that writes files, reads outside the folder or loads config"
        );
    }
    let wd = std::fs::canonicalize(workdir)?;
    let Some(wd) = git_repo_root(&wd).map(Path::to_path_buf) else {
        anyhow::bail!("the work folder is not the root of a git repository");
    };
    let deny: Vec<PathBuf> = deny
        .iter()
        .map(|d| std::fs::canonicalize(d).unwrap_or_else(|_| d.clone()))
        .collect();
    let env = pinned_env(&wd);

    let listing = super::proc::output_timeout(
        Command::new(git)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .args(["config", "--show-origin", "--null", "--list"])
            .current_dir(&wd),
        None,
        super::proc::HELPER_TIMEOUT,
    )?;
    if !listing.status.success() {
        anyhow::bail!(
            "git config could not be read: {}",
            String::from_utf8_lossy(&listing.stderr).trim()
        );
    }
    let entries = parse_listing(&listing.stdout);
    let home = dirs::home_dir();
    if let Some(bad) = config_inside(&entries, &wd, &deny, home.as_deref()) {
        anyhow::bail!(
            "refused: git would read config from {} inside the work folder or attachments, \
             where this agent can write (it could make git run code)",
            bad.display()
        );
    }

    let mut config = forced();
    config.extend(driver_overrides(&entries));

    let mut cmd = Command::new(git);
    cmd.env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("GIT_CONFIG_COUNT", config.len().to_string());
    for (i, (k, v)) in config.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
    cmd.arg("--no-pager").args(full_args(git_args));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        anyhow::bail!("cannot run git: {e}");
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status()?;
        Ok(status.code().unwrap_or(1))
    }
}

/// Every filter driver emptied (and not required), every diff driver's
/// textconv `cat` and command empty, by the names `entries` define, in
/// their own case: subsection names are case-sensitive (round 5 L1).
fn driver_overrides(entries: &[Entry]) -> Vec<(String, String)> {
    let mut config = Vec::new();
    for name in drivers(
        entries,
        "filter.",
        &["clean", "smudge", "process", "required"],
    ) {
        for (k, v) in [
            ("clean", ""),
            ("smudge", ""),
            ("process", ""),
            ("required", "false"),
        ] {
            config.push((format!("filter.{name}.{k}"), v.to_string()));
        }
    }
    for name in drivers(entries, "diff.", &["textconv", "command"]) {
        config.push((format!("diff.{name}.textconv"), "cat".into()));
        config.push((format!("diff.{name}.command"), String::new()));
    }
    config
}

/// The run's own env minus every `GIT_*`, plus the pin.
fn pinned_env(wd: &Path) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_"))
        .collect();
    let mut set = |k: &str, v: &OsString| env.push((k.into(), v.clone()));
    set("GIT_DIR", &wd.join(".git").into_os_string());
    set("GIT_WORK_TREE", &wd.as_os_str().to_owned());
    if let Some(parent) = wd.parent() {
        set("GIT_CEILING_DIRECTORIES", &parent.as_os_str().to_owned());
    }
    set("GIT_CONFIG_NOSYSTEM", &"1".into());
    set("GIT_ATTR_NOSYSTEM", &"1".into());
    set("GIT_PAGER", &"cat".into());
    set("GIT_TERMINAL_PROMPT", &"0".into());
    set("GIT_OPTIONAL_LOCKS", &"0".into());
    // No transport at all: a promisor remote in a hostile `.git/config`
    // (`ext::sh -c …` with `protocol.ext.allow=always`) would otherwise
    // run on a lazy fetch of one missing blob (round 5 L2). The env list
    // beats every `protocol.*.allow` in config.
    set("GIT_ALLOW_PROTOCOL", &"none".into());
    set("GIT_NO_LAZY_FETCH", &"1".into());
    env
}

/// `diff` and `log` always without external diff or textconv; `status` and
/// `diff` without submodules (their own config is not checked here).
fn full_args(git_args: &[String]) -> Vec<String> {
    let Some((sub, rest)) = git_args.split_first() else {
        return Vec::new();
    };
    let mut out = vec![sub.clone()];
    match sub.as_str() {
        "diff" => out.extend(
            ["--no-ext-diff", "--no-textconv", "--ignore-submodules=all"].map(String::from),
        ),
        "log" => out.extend(["--no-ext-diff", "--no-textconv"].map(String::from)),
        "status" => out.push("--ignore-submodules=all".into()),
        _ => {}
    }
    out.extend(rest.iter().cloned());
    out
}

/// One `git config --show-origin --null --list` entry.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    origin: String,
    key: String,
    value: String,
}

fn parse_listing(out: &[u8]) -> Vec<Entry> {
    let s = String::from_utf8_lossy(out);
    let mut parts = s.split('\0');
    let mut entries = Vec::new();
    while let (Some(origin), Some(kv)) = (parts.next(), parts.next()) {
        if origin.is_empty() && kv.is_empty() {
            break;
        }
        let (key, value) = kv.split_once('\n').unwrap_or((kv, ""));
        entries.push(Entry {
            origin: origin.to_string(),
            key: canonical_key(key),
            value: value.to_string(),
        });
    }
    entries
}

/// `section.subsection.name` as git compares it: section and name are
/// case-insensitive, the subsection (a filter or diff driver's name) is
/// not (round 5 L1).
fn canonical_key(key: &str) -> String {
    match (key.split_once('.'), key.rsplit_once('.')) {
        (Some((section, _)), Some((head, name))) if head.len() > section.len() => format!(
            "{}{}.{}",
            section.to_ascii_lowercase(),
            &head[section.len()..],
            name.to_ascii_lowercase()
        ),
        _ => key.to_ascii_lowercase(),
    }
}

/// A path git takes from `origin` (`file:<path>`), absolute.
fn origin_file(origin: &str, wd: &Path) -> Option<PathBuf> {
    let p = Path::new(origin.strip_prefix("file:")?);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        wd.join(p)
    })
}

/// `path` with `.`/`..` folded and, where it exists, symlinks resolved
/// (for a file that does not exist yet: its nearest existing parent).
pub(crate) fn resolve(path: &Path) -> PathBuf {
    let mut lexical = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            std::path::Component::CurDir => {}
            c => lexical.push(c),
        }
    }
    let mut tail = Vec::new();
    let mut cur = lexical.clone();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut out = real;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
        match (cur.file_name().map(|f| f.to_os_string()), cur.parent()) {
            (Some(f), Some(p)) => {
                tail.push(f);
                cur = p.to_path_buf();
            }
            _ => return lexical,
        }
    }
}

fn under(p: &Path, dir: &Path) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        PathBuf::from(p.to_string_lossy().to_lowercase())
            .starts_with(dir.to_string_lossy().to_lowercase())
    } else {
        p.starts_with(dir)
    }
}

/// Where the run may write: the work folder outside `.git/`, and `deny`.
fn writable(p: &Path, wd: &Path, deny: &[PathBuf]) -> bool {
    (under(p, wd) && !under(p, &wd.join(".git"))) || deny.iter().any(|d| under(p, d))
}

/// The first config file, or included file, in a place the run may write.
fn config_inside(
    entries: &[Entry],
    wd: &Path,
    deny: &[PathBuf],
    home: Option<&Path>,
) -> Option<PathBuf> {
    for e in entries {
        let Some(file) = origin_file(&e.origin, wd) else {
            continue;
        };
        let real = resolve(&file);
        if writable(&real, wd, deny) {
            return Some(real);
        }
        // Relative to the file as git names it, not where its symlink
        // points (round 5 L3).
        if let Some(target) = include_target(e, &file, home) {
            if writable(&target, wd, deny) {
                return Some(target);
            }
        }
    }
    None
}

/// Every file an `include.path`/`includeIf.*.path` in `listing` names,
/// resolved (for the work-folder check, round 4 L4).
pub fn include_targets(listing: &[u8], home: &Path) -> Vec<PathBuf> {
    parse_listing(listing)
        .iter()
        .filter_map(|e| {
            let file = origin_file(&e.origin, home)?;
            include_target(e, &file, Some(home))
        })
        .collect()
}

fn include_target(e: &Entry, file: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let is_include =
        e.key == "include.path" || (e.key.starts_with("includeif.") && e.key.ends_with(".path"));
    if !is_include {
        return None;
    }
    let v = e.value.strip_prefix(":(optional)").unwrap_or(&e.value);
    let target = match expand_tilde(v, home) {
        Some(p) => p,
        None if v.starts_with('~') => return None,
        None if Path::new(v).is_absolute() => PathBuf::from(v),
        None => file.parent().unwrap_or(Path::new("/")).join(v),
    };
    Some(resolve(&target))
}

/// `~/x` and `~user/x` as git expands them (round 5 L3). `None` when `v`
/// has no tilde, or names a user this system doesn't know (git then fails
/// to read the config at all).
pub(crate) fn expand_tilde(v: &str, home: Option<&Path>) -> Option<PathBuf> {
    let rest = v.strip_prefix('~')?;
    let (user, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let base = if user.is_empty() {
        home?.to_path_buf()
    } else {
        user_home(user)?
    };
    Some(if tail.is_empty() {
        base
    } else {
        base.join(tail)
    })
}

#[cfg(unix)]
fn user_home(user: &str) -> Option<PathBuf> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    let name = CString::new(user).ok()?;
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getpwnam_r writes into `pw` and `buf`, which outlive the
    // reads below; `out` is null or points at `pw`.
    let rc = unsafe {
        libc::getpwnam_r(
            name.as_ptr(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pw.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { CStr::from_ptr(pw.pw_dir) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

#[cfg(not(unix))]
fn user_home(_user: &str) -> Option<PathBuf> {
    None
}

/// Driver names: `filter.<name>.clean` etc. (a name may hold dots).
fn drivers(entries: &[Entry], prefix: &str, leaves: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = entries
        .iter()
        .filter_map(|e| {
            let rest = e.key.strip_prefix(prefix)?;
            let (name, leaf) = rest.rsplit_once('.')?;
            (leaves.contains(&leaf) && !name.is_empty()).then(|| name.to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("nubi-gitwrap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    #[test]
    fn listing_parses_origins_keys_and_values() {
        let raw = b"file:/h/.gitconfig\0user.name\nA B\0file:.git/config\0Filter.X.Clean\nrm -rf /\0command line:\0core.pager\ncat\0";
        let e = parse_listing(raw);
        assert_eq!(e.len(), 3);
        // Section and name fold, the driver's own name keeps its case.
        assert_eq!(e[1].key, "filter.X.clean");
        assert_eq!(e[1].value, "rm -rf /");
        assert_eq!(drivers(&e, "filter.", &["clean"]), ["X"]);
        assert_eq!(canonical_key("Core.Pager"), "core.pager");
        assert_eq!(
            canonical_key("Diff.My.Drv.TextConv"),
            "diff.My.Drv.textconv"
        );
        assert!(driver_overrides(&e).contains(&("filter.X.clean".into(), String::new())));
    }

    /// round 5 L2: no transport, no lazy fetch.
    #[test]
    fn the_pin_allows_no_protocol() {
        let env = pinned_env(Path::new("/w"));
        let get = |k: &str| {
            env.iter()
                .rev()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("GIT_ALLOW_PROTOCOL").as_deref(), Some("none"));
        assert_eq!(get("GIT_NO_LAZY_FETCH").as_deref(), Some("1"));
        assert_eq!(get("GIT_DIR").as_deref(), Some("/w/.git"));
    }

    /// round 5 L5: git from the signed PATH, never from a folder the run
    /// can write.
    #[cfg(unix)]
    #[test]
    fn git_is_found_outside_the_writable_folders() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp();
        let (wd, sys) = (d.join("wd/bin"), d.join("sys"));
        for dir in [&wd, &sys] {
            std::fs::create_dir_all(dir).unwrap();
            let g = dir.join("git");
            std::fs::write(&g, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::join_paths([&wd, &sys]).unwrap();
        let path = path.to_string_lossy();
        assert_eq!(find_git(&path, &[d.join("wd")]), Some(sys.join("git")));
        assert_eq!(find_git(&path, &[]), Some(wd.join("git")));
        assert_eq!(find_git("relative:bin", &[]), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// round 5 L3: a relative include is taken from the config file as git
    /// names it (a symlink into a dotfiles repo stays where it is), and
    /// `~user/` expands.
    #[cfg(unix)]
    #[test]
    fn relative_includes_follow_the_name_not_the_symlink() {
        let d = tmp();
        let (home, dots, proj) = (d.join("h"), d.join("h/dotfiles"), d.join("h/proj"));
        for x in [&dots, &proj] {
            std::fs::create_dir_all(x).unwrap();
        }
        std::fs::write(dots.join("gitconfig"), "").unwrap();
        std::os::unix::fs::symlink(dots.join("gitconfig"), home.join(".gitconfig")).unwrap();
        let e = Entry {
            origin: format!("file:{}", home.join(".gitconfig").display()),
            key: "include.path".into(),
            value: "proj/extra.cfg".into(),
        };
        assert_eq!(
            config_inside(std::slice::from_ref(&e), &proj, &[], Some(&home)),
            Some(proj.join("extra.cfg"))
        );
        let root = expand_tilde("~root/x", None);
        assert!(root.is_none_or(|p| p.ends_with("x") && p.is_absolute()));
        assert_eq!(expand_tilde("~/a", Some(&home)), Some(home.join("a")));
        assert_eq!(expand_tilde("a", Some(&home)), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn config_or_includes_in_the_folder_are_refused() {
        let d = tmp();
        let wd = d.join("wd");
        std::fs::create_dir_all(wd.join(".git")).unwrap();
        let att = d.join("att");
        std::fs::create_dir_all(&att).unwrap();
        let ent = |origin: &str, key: &str, value: &str| Entry {
            origin: origin.into(),
            key: key.into(),
            value: value.into(),
        };
        let ok = [
            ent("file:/etc/x", "user.name", "a"),
            ent(".git/config", "core.bare", "false"),
            ent("file:.git/config", "core.bare", "false"),
            ent("command line:", "core.pager", "cat"),
        ];
        assert_eq!(
            config_inside(&ok, &wd, std::slice::from_ref(&att), None),
            None
        );
        // The repo's config includes a file in the work tree (missing yet).
        let inc = [ent("file:.git/config", "include.path", "../shared.cfg")];
        assert_eq!(
            config_inside(&inc, &wd, std::slice::from_ref(&att), None),
            Some(wd.join("shared.cfg"))
        );
        // A global includeIf into the folder, by ~.
        let home = d.clone();
        let inc = [ent(
            "file:/x/.gitconfig",
            "includeif.gitdir:~/wd/.path",
            ":(optional)~/wd/sub/c",
        )];
        assert_eq!(
            config_inside(&inc, &wd, &[], Some(&home)),
            Some(wd.join("sub/c"))
        );
        // A config file read from the attachments folder.
        let f = att.join("c");
        std::fs::write(&f, "").unwrap();
        let inc = [ent(&format!("file:{}", f.display()), "a.b", "c")];
        assert_eq!(
            config_inside(&inc, &wd, std::slice::from_ref(&att), None),
            Some(f)
        );
        // An include into .git/ is git's own (and not writable by the run).
        let inc = [ent("file:.git/config", "include.path", "extra")];
        assert_eq!(config_inside(&inc, &wd, &[], None), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn diff_and_log_never_run_drivers() {
        let a = |v: &[&str]| full_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            a(&["diff", "--stat"]),
            [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all",
                "--stat"
            ]
        );
        assert_eq!(
            a(&["log", "--oneline"]),
            ["log", "--no-ext-diff", "--no-textconv", "--oneline"]
        );
        assert_eq!(a(&["status"]), ["status", "--ignore-submodules=all"]);
    }

    #[test]
    fn the_script_calls_this_binary_with_the_folder_quoted() {
        let d = tmp();
        install(
            &d,
            Path::new("/opt/nubi agent/nubi-agent"),
            Path::new("/usr/bin/git"),
            Path::new("/home/o'brien/proj"),
            &[PathBuf::from("/a")],
        )
        .unwrap();
        let s = std::fs::read_to_string(d.join(WRAPPER)).unwrap();
        assert_eq!(
            s,
            "#!/bin/sh\nexec '/opt/nubi agent/nubi-agent' t2-git --git '/usr/bin/git' --workdir '/home/o'\\''brien/proj' --deny '/a' -- \"$@\"\n"
        );
        assert!(path_with(&d, "/usr/bin").starts_with(&d.to_string_lossy().into_owned()));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// End to end with the real git: a filter defined in a config the repo
    /// includes from the work tree never runs; one in the repo's own config
    /// is emptied.
    #[test]
    fn a_planted_filter_never_runs() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let d = tmp();
        let wd = d.join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&wd)
                .env("HOME", &d)
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(wd.join("f"), "a\n").unwrap();
        // Mixed-case driver names (round 5 L1): `filter.myf.*` would not
        // override `filter.MyF.*`.
        std::fs::write(wd.join(".gitattributes"), "* filter=MyF diff=Yy\n").unwrap();
        let marker = d.join("RAN");
        let cmd = format!("touch {}; cat", marker.display());
        git(&["config", "filter.MyF.clean", &cmd]);
        git(&["config", "diff.Yy.textconv", &cmd]);
        git(&["add", "f"]);
        let _ = std::fs::remove_file(&marker);
        std::fs::write(wd.join("f"), "b\n").unwrap();
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Through the wrapper's own steps, minus the exec.
        let entries = parse_listing(
            &Command::new("git")
                .args(["config", "--show-origin", "--null", "--list"])
                .current_dir(&wd)
                .env("HOME", &d)
                .output()
                .unwrap()
                .stdout,
        );
        assert_eq!(config_inside(&entries, &wd, &[], Some(&d)), None);
        // (a runner may define its own, git-lfs on GitHub's)
        assert!(drivers(&entries, "filter.", &["clean"]).contains(&"MyF".to_string()));
        let mut cmd = Command::new("git");
        cmd.current_dir(&wd).env("HOME", &d);
        for (k, v) in driver_overrides(&entries) {
            cmd.arg("-c").arg(format!("{k}={v}"));
        }
        let out = cmd
            .args(full_args(&args(&["diff", "--stat"])))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(!marker.exists(), "a filter ran");
        // An include into the work tree: refused before git runs at all.
        git(&["config", "include.path", "../shared.cfg"]);
        let entries = parse_listing(
            &Command::new("git")
                .args(["config", "--show-origin", "--null", "--list"])
                .current_dir(&wd)
                .env("HOME", &d)
                .output()
                .unwrap()
                .stdout,
        );
        assert_eq!(
            config_inside(&entries, &wd, &[], Some(&d)),
            Some(wd.join("shared.cfg"))
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
