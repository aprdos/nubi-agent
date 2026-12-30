//! The folders a local agent may work in (X5): an allowlist kept on the
//! laptop, picked in the desktop app. Remote settings only name an id.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workdir {
    pub id: String,
    pub label: String,
    pub path: PathBuf,
}

/// Top-level system folders an agent never works in.
const SYSTEM_DIRS: &[&str] = &[
    "/System",
    "/usr",
    "/etc",
    "/bin",
    "/sbin",
    "/boot",
    "/dev",
    "/proc",
    "/sys",
    "/Library",
    "/private/etc",
    "C:\\Windows",
    "C:\\Program Files",
    "C:\\Program Files (x86)",
];

/// Folders under the home directory that hold credentials or nubi's own
/// state, relative to `home`.
const SECRET_DIRS: &[&str] = &[
    ".nubi-agents",
    ".ssh",
    ".aws",
    ".config",
    ".gnupg",
    ".claude",
    ".kube",
    ".docker",
    "Library/Keychains",
    "Library/Application Support",
    // Started at login or on PATH: a file written there runs later as the
    // owner (round 3 L4).
    "Library/LaunchAgents",
    ".local/share",
    ".local/bin",
    ".local/state/nubi",
    // Windows: Startup (AppData\Roaming\Microsoft\Windows\Start Menu\
    // Programs\Startup) and every app's own settings (round 4 L4).
    "AppData",
];

/// Files the login shell and git read at start. When one is a symlink into
/// a dotfiles repo, that repo's folder is off limits too (round 3 L4).
const SOURCED_DOTFILES: &[&str] = &[
    ".zshrc",
    ".zshenv",
    ".zprofile",
    ".zlogin",
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".profile",
    ".gitconfig",
];

/// The folders that sourced dotfiles link into (not the home folder).
fn dotfile_repos(home: &Path) -> Vec<PathBuf> {
    SOURCED_DOTFILES
        .iter()
        .map(|f| home.join(f))
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .filter_map(|t| t.parent().map(Path::to_path_buf))
        .filter(|d| !under(home, d))
        .collect()
}

/// Where zsh reads its startup files: `$ZDOTDIR` from the environment or
/// set in `~/.zshenv`, when it is not the home folder (round 5 L4).
fn zdotdir(home: &Path, vars: &[(String, String)]) -> Option<PathBuf> {
    let v = vars
        .iter()
        .rev()
        .find(|(k, _)| k == "ZDOTDIR")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var("ZDOTDIR").ok())?;
    let p = expand(&v, home, vars)?;
    (p != home).then_some(p)
}

/// `NAME=value` and `export NAME=value` lines, in order, quotes dropped.
fn assignments(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            let l = l.strip_prefix("export ").unwrap_or(l).trim();
            let (k, v) = l.split_once('=')?;
            let ok = !k.is_empty()
                && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !k.starts_with(|c: char| c.is_ascii_digit());
            ok.then(|| {
                (
                    k.to_string(),
                    unquote(v.split_whitespace().next().unwrap_or("")),
                )
            })
        })
        .collect()
}

fn unquote(t: &str) -> String {
    t.trim_matches(|c| c == '"' || c == '\'').to_string()
}

/// A sourced path with `~`, `~user`, `$HOME` and variables the dotfiles
/// assign expanded; `None` when a variable is unknown.
fn expand(t: &str, home: &Path, vars: &[(String, String)]) -> Option<PathBuf> {
    let t = unquote(t);
    if let Some(p) = super::gitwrap::expand_tilde(&t, Some(home)) {
        return Some(p);
    }
    let p = PathBuf::from(expand_vars(&t, home, vars, 4)?);
    if let Some(p) = super::gitwrap::expand_tilde(&p.to_string_lossy(), Some(home)) {
        return Some(p);
    }
    Some(if p.is_absolute() { p } else { home.join(p) })
}

/// `$NAME` and `${NAME}` replaced, values expanded in turn (`depth` deep).
fn expand_vars(t: &str, home: &Path, vars: &[(String, String)], depth: u8) -> Option<String> {
    let mut out = String::new();
    let mut rest = t;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, next) = if let Some(b) = after.strip_prefix('{') {
            let end = b.find('}')?;
            (&b[..end], &b[end + 1..])
        } else {
            let end = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..end], &after[end..])
        };
        let value = if name == "HOME" {
            home.to_string_lossy().into_owned()
        } else {
            let v = &vars.iter().rev().find(|(k, _)| k == name)?.1;
            if depth == 0 {
                return None;
            }
            expand_vars(v, home, vars, depth - 1)?
        };
        out.push_str(&value);
        rest = next;
    }
    out.push_str(rest);
    Some(out)
}

/// Files the dotfiles source: a work folder holding one would hand the
/// next login shell a file the agent wrote (round 4 L4). A line-by-line
/// reading, not a shell: it catches `source f`, `. f`, the same after
/// `&&`, `||`, `;` or `then` (`[ -f f ] && . f`), and `$VAR` paths whose
/// variable the dotfiles set (round 5 L4). A path it cannot expand is
/// skipped.
fn sourced_files(home: &Path) -> Vec<PathBuf> {
    let read = |dir: &Path| -> Vec<String> {
        SOURCED_DOTFILES
            .iter()
            .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
            .collect()
    };
    let mut texts = read(home);
    let mut vars: Vec<(String, String)> = texts.iter().flat_map(|t| assignments(t)).collect();
    let mut out = Vec::new();
    if let Some(z) = zdotdir(home, &vars) {
        let more = read(&z);
        vars.extend(more.iter().flat_map(|t| assignments(t)));
        texts.extend(more);
        out.push(z);
    }
    for text in &texts {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let words: Vec<&str> = line
                .split(|c: char| c.is_whitespace() || c == ';')
                .filter(|w| !w.is_empty())
                .collect();
            for (i, w) in words.iter().enumerate() {
                let starts = i == 0 || matches!(words[i - 1], "&&" | "||" | "then" | "do" | "{");
                if !starts || !matches!(*w, "source" | ".") {
                    continue;
                }
                if let Some(p) = words.get(i + 1).and_then(|t| expand(t, home, &vars)) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// Files the owner's global git config includes (`include.path`,
/// `includeIf.*.path`): git reads them in every repo (round 4 L4).
fn git_includes(home: &Path) -> Vec<PathBuf> {
    let Ok(out) = super::proc::output_timeout(
        std::process::Command::new("git")
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("HOME", home)
            .args(["config", "--global", "--show-origin", "--null", "--list"]),
        None,
        super::proc::HELPER_TIMEOUT,
    ) else {
        return Vec::new();
    };
    super::gitwrap::include_targets(&out.stdout, home)
}

/// A path as compared here: Windows' verbatim `\\?\` prefix dropped, and
/// lowercase where the file system usually ignores case (macOS, Windows),
/// so `~/.SSH` is `~/.ssh` (durian L5).
fn key(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    let s = s
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!(r"\\{r}"))
        .or_else(|| s.strip_prefix(r"\\?\").map(str::to_string))
        .unwrap_or_else(|| s.into_owned());
    if cfg!(any(target_os = "macos", windows)) {
        PathBuf::from(s.to_lowercase())
    } else {
        PathBuf::from(s)
    }
}

fn under(a: &Path, b: &Path) -> bool {
    key(a).starts_with(key(b))
}

/// Resolve `path` (symlinks included) and check it may be a work folder.
/// `extra_forbidden` are nubi's own dirs (state, config, the secret file).
pub fn validate(path: &Path, home: &Path, extra_forbidden: &[PathBuf]) -> Result<PathBuf, String> {
    let real = std::fs::canonicalize(path)
        .map_err(|e| format!("{} cannot be resolved: {e}", path.display()))?;
    if !real.is_dir() {
        return Err(format!("{} is not a folder", real.display()));
    }
    let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    if real.parent().is_none() {
        return Err("the root folder cannot be a work folder".into());
    }
    if key(&real) == key(&home) {
        return Err("the home folder itself cannot be a work folder".into());
    }
    if under(&home, &real) {
        return Err(format!("{} contains the home folder", real.display()));
    }
    for sys in SYSTEM_DIRS {
        if under(&real, Path::new(sys)) {
            return Err(format!("{} is a system folder", real.display()));
        }
    }
    let mut forbidden: Vec<PathBuf> = SECRET_DIRS.iter().map(|d| home.join(d)).collect();
    forbidden.extend(dotfile_repos(&home));
    forbidden.extend(sourced_files(&home));
    forbidden.extend(git_includes(&home));
    forbidden.extend(extra_forbidden.iter().cloned());
    for f in forbidden {
        // Resolved even when it does not exist yet (round 5 L3).
        let f = super::gitwrap::resolve(&f);
        if under(&real, &f) || under(&f, &real) {
            return Err(format!(
                "{} holds credentials or nubi's own files ({})",
                real.display(),
                f.display()
            ));
        }
    }
    Ok(real)
}

/// Pick the folder for a turn: the remote id when the laptop knows it, else
/// the first (the default). Never a path from the server.
pub fn pick<'a>(workdirs: &'a [Workdir], remote_id: Option<&str>) -> Option<&'a Workdir> {
    remote_id
        .and_then(|id| workdirs.iter().find(|w| w.id == id))
        .or_else(|| workdirs.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("nubi-wd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(d).unwrap()
    }

    #[test]
    fn refuses_root_home_its_ancestors_and_secret_dirs() {
        let home = tmp();
        for d in [".ssh", ".nubi-agents/x", "proj"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        assert!(validate(Path::new("/"), &home, &[]).is_err());
        assert!(validate(&home, &home, &[]).is_err());
        assert!(validate(home.parent().unwrap(), &home, &[]).is_err());
        assert!(validate(&home.join(".ssh"), &home, &[]).is_err());
        assert!(validate(&home.join(".nubi-agents/x"), &home, &[]).is_err());
        assert!(validate(Path::new("/etc"), &home, &[]).is_err());
        assert_eq!(
            validate(&home.join("proj"), &home, &[]).unwrap(),
            home.join("proj")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_judged_by_where_it_points() {
        let home = tmp();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::os::unix::fs::symlink(home.join(".ssh"), home.join("innocent")).unwrap();
        assert!(validate(&home.join("innocent"), &home, &[]).is_err());
        std::os::unix::fs::symlink(&home, home.join("loop")).ok();
        assert!(validate(&home.join("loop"), &home, &[]).is_err());
    }

    /// round 4 L4: a folder a dotfile sources from, or the global git
    /// config includes from, and Windows' AppData.
    #[test]
    fn sourced_and_included_folders_are_refused() {
        let home = tmp();
        for d in ["aliases", "gitshared", "AppData/Roaming/x", "proj"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::write(
            home.join(".zshrc"),
            "export X=1\nsource ~/aliases/a.sh\n. \"$HOME/aliases/b.sh\"\n",
        )
        .unwrap();
        assert!(validate(&home.join("aliases"), &home, &[]).is_err());
        assert!(validate(&home.join("AppData/Roaming/x"), &home, &[]).is_err());
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
        {
            std::fs::write(
                home.join(".gitconfig"),
                "[includeIf \"gitdir:~/proj/\"]\n\tpath = gitshared/c\n",
            )
            .unwrap();
            assert!(validate(&home.join("gitshared"), &home, &[]).is_err());
        }
        assert!(validate(&home.join("proj"), &home, &[]).is_ok());
    }

    /// round 5 L4: guarded and variable sourcing, and `$ZDOTDIR`.
    #[test]
    fn guarded_variable_and_zdotdir_sourcing_is_refused() {
        let home = tmp();
        for d in ["g", "v", "zd", "zs", "proj"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::write(
            home.join(".bashrc"),
            "# . ~/proj/never\n[ -f ~/g/a ] && . ~/g/a\nexport TOOLS=\"$HOME/v\"\nsource \"$TOOLS/b.sh\"\nsource \"$UNKNOWN/c\"\n",
        )
        .unwrap();
        std::fs::write(home.join(".zshenv"), "ZDOTDIR=~/zd\n").unwrap();
        std::fs::write(home.join("zd/.zshrc"), "if true; then source ~/zs/x; fi\n").unwrap();
        assert!(validate(&home.join("g"), &home, &[]).is_err());
        assert!(validate(&home.join("v"), &home, &[]).is_err());
        assert!(validate(&home.join("zd"), &home, &[]).is_err());
        assert!(validate(&home.join("zs"), &home, &[]).is_err());
        assert!(validate(&home.join("proj"), &home, &[]).is_ok());
    }

    #[test]
    fn login_and_dotfile_folders_are_refused() {
        let home = tmp();
        for d in [
            "Library/LaunchAgents",
            ".local/share/x",
            ".local/bin",
            "dotfiles",
            "proj",
        ] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        assert!(validate(&home.join("Library/LaunchAgents"), &home, &[]).is_err());
        assert!(validate(&home.join(".local/share/x"), &home, &[]).is_err());
        assert!(validate(&home.join(".local/bin"), &home, &[]).is_err());
        #[cfg(unix)]
        {
            std::fs::write(home.join("dotfiles/zshrc"), "").unwrap();
            std::os::unix::fs::symlink(home.join("dotfiles/zshrc"), home.join(".zshrc")).unwrap();
            assert!(validate(&home.join("dotfiles"), &home, &[]).is_err());
        }
        assert!(validate(&home.join("proj"), &home, &[]).is_ok());
    }

    #[test]
    fn a_folder_holding_nubi_state_is_refused() {
        let home = tmp();
        let proj = home.join("proj");
        std::fs::create_dir_all(proj.join("state")).unwrap();
        assert!(validate(&proj, &home, &[proj.join("state")]).is_err());
    }

    #[test]
    fn an_unknown_remote_id_gets_the_default() {
        let w = |id: &str| Workdir {
            id: id.into(),
            label: id.into(),
            path: PathBuf::from(format!("/x/{id}")),
        };
        let all = [w("default"), w("repo")];
        assert_eq!(pick(&all, Some("repo")).unwrap().id, "repo");
        assert_eq!(pick(&all, Some("/etc")).unwrap().id, "default");
        assert_eq!(pick(&all, None).unwrap().id, "default");
    }

    #[test]
    fn verbatim_windows_prefixes_are_dropped() {
        assert_eq!(
            key(Path::new(r"\\?\C:\Windows\System32"))
                .to_string_lossy()
                .to_lowercase(),
            r"c:\windows\system32"
        );
    }
}
