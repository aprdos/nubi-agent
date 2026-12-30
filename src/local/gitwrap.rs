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
/// outside every folder the run may write). `exe` is this binary.
pub fn install(bin: &Path, exe: &Path, workdir: &Path, deny: &[PathBuf]) -> std::io::Result<()> {
    let q = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"));
    let mut line = format!("exec {} {SUBCOMMAND} --workdir {}", q(exe), q(workdir));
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
    let mut deny = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match (args[i].as_str(), args.get(i + 1)) {
            ("--workdir", Some(v)) => {
                workdir = Some(PathBuf::from(v));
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
    let Some(workdir) = workdir else {
        eprintln!("{WRAPPER}: no work folder");
        return 2;
    };
    match run(&workdir, &deny, &args[i..]) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{WRAPPER}: {e}");
            2
        }
    }
}

fn run(workdir: &Path, deny: &[PathBuf], git_args: &[String]) -> anyhow::Result<i32> {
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
        Command::new("git")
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
    for name in drivers(
        &entries,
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
    for name in drivers(&entries, "diff.", &["textconv", "command"]) {
        config.push((format!("diff.{name}.textconv"), "cat".into()));
        config.push((format!("diff.{name}.command"), String::new()));
    }

    let mut cmd = Command::new("git");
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
            key: key.to_ascii_lowercase(),
            value: value.to_string(),
        });
    }
    entries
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
fn resolve(path: &Path) -> PathBuf {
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
        let file = resolve(&file);
        if writable(&file, wd, deny) {
            return Some(file);
        }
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
    let target = match (v.strip_prefix("~/"), home) {
        (Some(rest), Some(h)) => h.join(rest),
        _ if Path::new(v).is_absolute() => PathBuf::from(v),
        _ => file.parent().unwrap_or(Path::new("/")).join(v),
    };
    Some(resolve(&target))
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
        assert_eq!(e[1].key, "filter.x.clean");
        assert_eq!(e[1].value, "rm -rf /");
        assert_eq!(drivers(&e, "filter.", &["clean"]), ["x"]);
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
            Path::new("/home/o'brien/proj"),
            &[PathBuf::from("/a")],
        )
        .unwrap();
        let s = std::fs::read_to_string(d.join(WRAPPER)).unwrap();
        assert_eq!(
            s,
            "#!/bin/sh\nexec '/opt/nubi agent/nubi-agent' t2-git --workdir '/home/o'\\''brien/proj' --deny '/a' -- \"$@\"\n"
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
        std::fs::write(wd.join(".gitattributes"), "* filter=x diff=y\n").unwrap();
        let marker = d.join("RAN");
        let cmd = format!("touch {}; cat", marker.display());
        git(&["config", "filter.x.clean", &cmd]);
        git(&["config", "diff.y.textconv", &cmd]);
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
        assert!(drivers(&entries, "filter.", &["clean"]).contains(&"x".to_string()));
        let mut cmd = Command::new("git");
        cmd.current_dir(&wd).env("HOME", &d);
        for (k, v) in [
            ("filter.x.clean", ""),
            ("filter.x.smudge", ""),
            ("filter.x.process", ""),
            ("diff.y.textconv", "cat"),
        ] {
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
