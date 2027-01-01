//! K-MULTIHARNESS WS-3 (doc xxd0): OpenCode as a local agent.
//!
//! What was found at the pin, OpenCode 1.19.6 (`opencode-ai` on npm),
//! which differs from the docs the plan was written from (the docs at
//! opencode.ai describe "V2", shipped as `opencode2`):
//!
//! - **V1 permissions.** `opencode` refuses V2 `permissions`/`policies`
//!   ("V2 permissions are not supported by OpenCode V1"). Its V1
//!   `permission` object is flattened, key by key and pattern by pattern,
//!   into an ordered ruleset where the **last match wins** and no match
//!   asks (`packages/opencode/src/permission/index.ts` @ v1.19.6). Patterns
//!   use `*` for any run of characters, slashes included, and match case
//!   sensitively except on Windows. File patterns are paths relative to the
//!   project's worktree (its git root, else `/`); paths outside the
//!   project go through `external_directory` first. An agent's ruleset is
//!   OpenCode's defaults, then the agent's own, then the config's
//!   `permission`, then any `agent.<name>.permission`: ours starts with
//!   `* * deny`, so nothing before it can matter, and the preflight refuses
//!   the turn if anything comes after it.
//! - **No `--standalone`**; `--pure` (no external plugins) exists.
//! - **`OPENCODE_CONFIG_DIR` adds a folder, it does not replace the global
//!   one**: the owner's `~/.config/opencode` (config, `AGENTS.md`, plugins,
//!   agents, commands) still loads. `XDG_CONFIG_HOME` pointed at an empty
//!   folder of the run's own does replace it; the data folder (logins,
//!   sessions) stays the owner's.
//! - **`opencode debug config`** prints the resolved config and **`opencode
//!   debug agent build`** the agent's resolved ruleset and tools: the
//!   per-turn preflight (H2, D3) reads both, so a source we cannot switch
//!   off (`/etc/opencode`, macOS managed preferences, an org's remote
//!   config, `OPENCODE_PERMISSION`) that changes anything refuses the turn.
//! - **The read tool checks paths lexically**: a symlink inside the work
//!   folder that points outside is read (`t0_symlink_out_refused` fails),
//!   so OpenCode is not offered above Chat until a version proves it.
//!
//! nubi never reads OpenCode's `auth.json` (D11): a local OpenCode is
//! always a subscription (doc xxd0 v6 L3) until nubi-agent itself injects
//! a provider key, which no build does yet.

use std::path::{Component, Path, PathBuf};

use crate::local::tier::{protected_names, OpenCodeTierArgs, Tier, TierArgs, TierCtx};

/// The version the proof record was made with.
pub const PIN_VERSION: &str = "1.19.6";

/// The turn's nonce, 0600 in the run folder, read by OpenCode through
/// `{file:...}` in the nubi server's header: never in argv or env (M4).
pub const TOKEN_FILE: &str = "oc-token";

/// The nubi MCP server object for the run's config (see [`local_mcp`]).
pub const MCP_FILE: &str = "oc-mcp.json";

/// The agent every local run uses, named in argv so no `default_agent`
/// from anywhere picks another.
pub const AGENT: &str = "build";

/// `(permission, pattern, action)`.
pub type Rule = (String, String, String);

fn rule(p: &str, pat: &str, a: &str) -> Rule {
    (p.to_string(), pat.to_string(), a.to_string())
}

/// Set for every local run below T3 and at T3: OpenCode's own switches for
/// what it would otherwise load or fetch.
pub const ISOLATION_ENV: &[(&str, &str)] = &[
    ("OPENCODE_DISABLE_MODELS_FETCH", "1"),
    ("OPENCODE_DISABLE_AUTOUPDATE", "1"),
    ("OPENCODE_DISABLE_LSP_DOWNLOAD", "1"),
    // Also the built-in provider login plugins, so a Claude Pro/Max login
    // made in OpenCode is not used (D11, orange legal-f1).
    ("OPENCODE_DISABLE_DEFAULT_PLUGINS", "1"),
    ("OPENCODE_DISABLE_PROJECT_CONFIG", "1"),
    ("OPENCODE_DISABLE_CLAUDE_CODE", "1"),
    ("OPENCODE_DISABLE_CLAUDE_CODE_PROMPT", "1"),
    ("OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "1"),
    ("OPENCODE_DISABLE_EXTERNAL_SKILLS", "1"),
    ("OPENCODE_PURE", "1"),
    ("OPENCODE_EXPERIMENTAL_DISABLE_FILEWATCHER", "1"),
];

/// OpenCode's own variables that load more config or open the run to
/// other processes: emptied, since the harness passes `OPENCODE_*` through
/// from the service's env. Only names it tests for truthiness (`if
/// (Flag.X)`) are here: an empty `OPENCODE_TEST_HOME` makes the folder
/// the run starts in "home" and loads its `.opencode` plugins, and an empty
/// `OPENCODE_CLIENT` is a client id, so those are left alone (the first is
/// set to an empty folder of the run's own instead, see [`tier_args`]) (whatever
/// they change in the config, the preflight sees). Boolean flags are in
/// [`OFF_FLAGS`] (an empty one fails their schema).
pub const BLANKED_ENV: &[&str] = &[
    "OPENCODE_CONFIG",
    "OPENCODE_PERMISSION",
    "OPENCODE_PLUGIN_META_FILE",
    "OPENCODE_SERVER_PASSWORD",
    "OPENCODE_SERVER_USERNAME",
    "OPENCODE_MODELS_PATH",
    "OPENCODE_MODELS_URL",
    "OPENCODE_TUI_CONFIG",
    "OPENCODE_GIT_BASH_PATH",
];

/// OpenCode's boolean flags that turn on tools, sharing or experiments:
/// set to `false` (empty fails their schema).
pub const OFF_FLAGS: &[&str] = &[
    "OPENCODE_AUTO_SHARE",
    "OPENCODE_ENABLE_EXA",
    "OPENCODE_ENABLE_EXPERIMENTAL_MODELS",
    "OPENCODE_ENABLE_PARALLEL",
    "OPENCODE_ENABLE_QUESTION_TOOL",
    "OPENCODE_EXPERIMENTAL",
    "OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS",
    "OPENCODE_EXPERIMENTAL_CODE_MODE",
    "OPENCODE_EXPERIMENTAL_EVENT_SYSTEM",
    "OPENCODE_EXPERIMENTAL_EXA",
    "OPENCODE_EXPERIMENTAL_ICON_DISCOVERY",
    "OPENCODE_EXPERIMENTAL_LSP_TOOL",
    "OPENCODE_EXPERIMENTAL_LSP_TY",
    "OPENCODE_EXPERIMENTAL_NATIVE_LLM",
    "OPENCODE_EXPERIMENTAL_OXFMT",
    "OPENCODE_EXPERIMENTAL_PARALLEL",
    "OPENCODE_EXPERIMENTAL_PLAN_MODE",
    "OPENCODE_EXPERIMENTAL_REFERENCES",
    "OPENCODE_EXPERIMENTAL_WEBSOCKETS",
    "OPENCODE_EXPERIMENTAL_WORKSPACES",
];

/// Where OpenCode would find the native binary behind an npm shim, in the
/// order its `postinstall.mjs` tries them (1.19.6 copies the native binary
/// over `bin/opencode.exe`, so this is only for an install whose
/// postinstall did not run).
pub fn natives() -> Vec<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => vec![
            "opencode-linux-x64/bin/opencode",
            "opencode-linux-x64-baseline/bin/opencode",
            "opencode-linux-x64-musl/bin/opencode",
            "opencode-linux-x64-baseline-musl/bin/opencode",
        ],
        ("linux", "aarch64") => vec![
            "opencode-linux-arm64/bin/opencode",
            "opencode-linux-arm64-musl/bin/opencode",
        ],
        ("macos", "x86_64") => vec![
            "opencode-darwin-x64/bin/opencode",
            "opencode-darwin-x64-baseline/bin/opencode",
        ],
        ("macos", "aarch64") => vec!["opencode-darwin-arm64/bin/opencode"],
        ("windows", "x86_64") => vec![
            "opencode-windows-x64/bin/opencode.exe",
            "opencode-windows-x64-baseline/bin/opencode.exe",
        ],
        ("windows", "aarch64") => vec!["opencode-windows-arm64/bin/opencode.exe"],
        _ => Vec::new(),
    }
}

/// OpenCode's data folder for a run with `env` (xdg-basedir, like its
/// `Global.Path.data`): `$XDG_DATA_HOME/opencode`, else
/// `~/.local/share/opencode`, on every OS.
pub fn data_dir(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let base = match env("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => {
            let home = env("HOME")
                .filter(|v| !v.is_empty())
                .or_else(|| env("USERPROFILE").filter(|v| !v.is_empty()))?;
            PathBuf::from(home).join(".local").join("share")
        }
    };
    Some(base.join("opencode"))
}

/// The folder OpenCode puts truncated tool output in, which every agent
/// may read unless the config denies exactly this pattern
/// (`agent.ts`: `Truncate.GLOB`).
pub fn truncation_glob(data: &Path) -> String {
    data.join("tool-output")
        .join("*")
        .to_string_lossy()
        .into_owned()
}

/// What OpenCode calls the project's worktree for `workdir`: the nearest
/// folder at or above it with a `.git` entry, else the filesystem root.
/// Its file permission patterns are paths relative to that. The entry is
/// looked at without following links (a dangling `.git` link still counts,
/// as it does for OpenCode); a `.git` file (a git worktree) counts too,
/// since that is where OpenCode puts the root. Which tier such a folder
/// may get is `tier::git_repo_root`'s call, not this one's.
pub fn worktree_of(workdir: &Path) -> PathBuf {
    workdir
        .ancestors()
        .find(|a| std::fs::symlink_metadata(a.join(".git")).is_ok())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            workdir
                .ancestors()
                .last()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        })
}

/// `target` relative to `base`, `/`-joined, with `..` where it leaves
/// `base` (like node's `path.relative`, which OpenCode uses).
fn relative(base: &Path, target: &Path) -> String {
    let b: Vec<_> = base.components().collect();
    let t: Vec<_> = target.components().collect();
    let common = b.iter().zip(t.iter()).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<String> = vec!["..".to_string(); b.len() - common];
    parts.extend(t[common..].iter().filter_map(|c| match c {
        Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
        _ => None,
    }));
    parts.join("/")
}

/// The pattern for everything under `dir`, as OpenCode names a path for a
/// run in `workdir`: relative to its worktree, `*` at the worktree itself.
/// A bare `*` would also match `../...` (paths outside the worktree that
/// `external_directory` let through): the rules deny `../*` after it.
fn under(workdir: &Path, dir: &Path) -> String {
    let rel = relative(&worktree_of(workdir), dir);
    if rel.is_empty() {
        "*".into()
    } else {
        format!("{rel}/*")
    }
}

fn under_workdir(workdir: &Path) -> String {
    under(workdir, workdir)
}

/// Whether file names on this OS's default filesystem ignore case while
/// OpenCode's patterns do not: macOS (APFS). There a `.GIT` written by a
/// run is git's `.git`, and every case spelling of every protected name
/// would not fit in one env var, so T1/T2 are not offered there.
pub fn case_blind_patterns() -> bool {
    cfg!(target_os = "macos")
}

/// The V1 permission rules for `tier`, in order (last match wins). None:
/// OpenCode cannot guarantee `tier` here.
pub fn rules(tier: Tier, ctx: &TierCtx, truncation: &str) -> Option<Vec<Rule>> {
    if tier == Tier::T3 {
        return Some(vec![rule("*", "*", "allow")]);
    }
    if tier >= Tier::T1 && case_blind_patterns() {
        return None;
    }
    // First: nothing OpenCode's defaults or the agent allowed survives.
    let mut r = vec![rule("*", "*", "deny"), rule("nubi_*", "*", "allow")];
    let wd = under_workdir(&ctx.workdir);
    let attachments: Vec<String> = ctx
        .attachments
        .iter()
        .map(|a| under(&ctx.workdir, a))
        .collect();
    if tier >= Tier::T0 {
        r.push(rule("read", &wd, "allow"));
        // Nothing outside the worktree through a bare `*`.
        r.push(rule("read", "../*", "deny"));
        for a in &attachments {
            r.push(rule("read", a, "allow"));
        }
        for p in ["glob", "grep", "list"] {
            r.push(rule(p, "*", "allow"));
        }
    }
    if tier >= Tier::T1 {
        r.push(rule("edit", &wd, "allow"));
        r.push(rule("edit", "../*", "deny"));
        // Never git's own files or any harness's config, at any depth (D6,
        // H3); Windows matches case-insensitively, Linux file names are
        // case-sensitive, macOS is refused above.
        for n in protected_names() {
            for pat in [
                n.to_string(),
                format!("{n}/*"),
                format!("*/{n}"),
                format!("*/{n}/*"),
            ] {
                r.push(rule("edit", &pat, "deny"));
            }
        }
        for a in &attachments {
            r.push(rule("edit", a, "deny"));
        }
    }
    if tier >= Tier::T2 {
        // Exact commands only: no ` *` suffix, so no arguments added.
        r.push(rule("bash", "*", "deny"));
        for c in ctx.t2_allow.iter().chain(ctx.t2_run_code.iter()) {
            r.push(rule("bash", c, "allow"));
        }
    }
    r.push(rule("external_directory", "*", "deny"));
    if tier >= Tier::T0 {
        for a in &ctx.attachments {
            r.push(rule(
                "external_directory",
                &a.join("*").to_string_lossy(),
                "allow",
            ));
        }
    }
    // Denied by exactly this pattern, or OpenCode appends an allow for it.
    r.push(rule("external_directory", truncation, "deny"));
    Some(r)
}

/// The rules as OpenCode's V1 `permission` object, keys and patterns in
/// order. serde_json here sorts object keys, which would reorder the
/// rules, so this is written by hand. Err: a permission's rules are not
/// contiguous (a V1 object cannot say that).
pub fn permission_json(rules: &[Rule]) -> Result<String, String> {
    let mut groups: Vec<(&str, Vec<(&str, &str)>)> = Vec::new();
    for (p, pat, a) in rules {
        match groups.last_mut() {
            Some((last, v)) if *last == p.as_str() => v.push((pat, a)),
            _ => {
                if groups.iter().any(|(g, _)| *g == p.as_str()) {
                    return Err(format!("rules for {p} are not contiguous"));
                }
                groups.push((p, vec![(pat, a)]));
            }
        }
    }
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let mut out = String::from("{");
    for (i, (p, v)) in groups.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&q(p));
        out.push(':');
        if let [("*", a)] = v.as_slice() {
            out.push_str(&q(a));
        } else {
            out.push('{');
            for (j, (pat, a)) in v.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&q(pat));
                out.push(':');
                out.push_str(&q(a));
            }
            out.push('}');
        }
    }
    out.push('}');
    Ok(out)
}

/// The tools `opencode debug agent build` may show as enabled at `tier`.
pub fn visible_tools(tier: Tier) -> Option<&'static [&'static str]> {
    match tier {
        Tier::Chat => Some(&[]),
        Tier::T0 => Some(&["read", "glob", "grep", "list"]),
        Tier::T1 => Some(&[
            "read",
            "glob",
            "grep",
            "list",
            "edit",
            "write",
            "apply_patch",
        ]),
        Tier::T2 => Some(&[
            "read",
            "glob",
            "grep",
            "list",
            "edit",
            "write",
            "apply_patch",
            "bash",
        ]),
        Tier::T3 => None,
    }
}

/// One local turn's argv, env and rules (`Harness::tier_args`).
pub fn tier_args(
    tier: Tier,
    ctx: &TierCtx,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<TierArgs> {
    let data = data_dir(env)?;
    let rules = rules(tier, ctx, &truncation_glob(&data))?;
    let oc = ctx.run_dir.join("oc");
    let config_dir = oc.join("dir");
    let xdg = oc.join("xdg");
    // `~/.opencode` is a config folder too (plugins, agents, config),
    // whatever XDG_CONFIG_HOME says; OpenCode finds it through its "home",
    // which only this variable moves. The data folder (logins, sessions)
    // does not follow it.
    let home = oc.join("home");
    let note_file = oc.join("note.md");
    let mut args: Vec<String> = ["run", "--format", "json", "--pure", "--agent", AGENT]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if tier == Tier::T3 {
        args.push("--auto".into());
    }
    if tier == Tier::Chat {
        args.push("--dir".into());
        args.push(chat_dir(&ctx.run_dir).to_string_lossy().into_owned());
    }
    let mut e: Vec<(String, String)> = ISOLATION_ENV
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    e.extend(BLANKED_ENV.iter().map(|k| (k.to_string(), String::new())));
    e.extend(
        OFF_FLAGS
            .iter()
            .map(|k| (k.to_string(), "false".to_string())),
    );
    e.push((
        "OPENCODE_CONFIG_DIR".into(),
        config_dir.to_string_lossy().into_owned(),
    ));
    e.push(("XDG_CONFIG_HOME".into(), xdg.to_string_lossy().into_owned()));
    e.push((
        "OPENCODE_TEST_HOME".into(),
        home.to_string_lossy().into_owned(),
    ));
    Some(TierArgs::OpenCode(OpenCodeTierArgs {
        args,
        env: e,
        rules,
        config_dirs: vec![config_dir, xdg, home],
        note_file,
    }))
}

/// The run's nubi MCP server: the proxy URL, the nonce read from a 0600
/// file (`{file:...}`), the mandate hash. Returns the path of the JSON
/// object the config embeds as `mcp.nubi`.
pub fn local_mcp(
    url: &str,
    nonce: &str,
    mandate_hash: Option<&str>,
    run_dir: &Path,
) -> anyhow::Result<PathBuf> {
    let token = run_dir.join(TOKEN_FILE);
    super::write_private(&token, nonce)?;
    let mut headers = serde_json::json!({
        "Authorization": format!("Bearer {{file:{}}}", token.to_string_lossy()),
    });
    headers[super::MCP_TYPING_HEADER.0] = super::MCP_TYPING_HEADER.1.into();
    if let Some(h) = mandate_hash {
        headers["X-Nubi-Mandate-Hash"] = h.into();
    }
    let server = serde_json::json!({
        "type": "remote",
        "url": url,
        "enabled": true,
        "oauth": false,
        "headers": headers,
    });
    let path = run_dir.join(MCP_FILE);
    super::write_private(&path, &server.to_string())?;
    Ok(path)
}

/// `OPENCODE_CONFIG_CONTENT` for a local run: ours only, every switch that
/// could run code from the folder off (H1, M5), the nubi server, the
/// rules. `provider` is the gateway/provider block of the normal config,
/// if any (the owner's model choice; tests point it at a fake model).
pub fn config_content(
    instructions: &[String],
    mcp: Option<&serde_json::Value>,
    provider: Option<&serde_json::Value>,
    rules: &[Rule],
) -> Result<String, String> {
    let mut base = serde_json::json!({
        "instructions": instructions,
        "lsp": false,
        "formatter": false,
        "snapshot": false,
        "autoupdate": false,
        "share": "disabled",
        "plugin": [],
        "mcp": {},
    });
    if let Some(m) = mcp {
        base["mcp"] = serde_json::json!({ "nubi": m });
    }
    if let Some(p) = provider {
        base["provider"] = p.clone();
    }
    let base = base.to_string();
    let perm = permission_json(rules)?;
    // `{...}` + `,"permission":{...}` before the closing brace.
    let open = base
        .strip_suffix('}')
        .ok_or("the base config is not a JSON object")?;
    Ok(format!("{open},\"permission\":{perm}}}"))
}

/// Top-level keys the resolved config may have: ours, OpenCode's own
/// fill-ins, and the owner's model/provider/UI choices. Anything else
/// (`tools`, `experimental`, `skills`, `references`, `default_agent`, ...)
/// came from a source we could not switch off: the turn is refused.
const RESOLVED_KEYS: &[&str] = &[
    "$schema",
    "username",
    "agent",
    "mode",
    "plugin",
    "command",
    "instructions",
    "lsp",
    "formatter",
    "snapshot",
    "autoupdate",
    "share",
    "mcp",
    "permission",
    "provider",
    "model",
    "small_model",
    "theme",
    "keybinds",
    "tui",
    "layout",
    "disabled_providers",
    "enabled_providers",
];

/// Check `opencode debug config` against what the run asked for.
pub fn check_resolved_config(resolved: &str, sent: &str) -> Result<(), String> {
    let got: serde_json::Value =
        serde_json::from_str(resolved.trim()).map_err(|e| format!("debug config: {e}"))?;
    let want: serde_json::Value =
        serde_json::from_str(sent).map_err(|e| format!("our config: {e}"))?;
    let obj = got.as_object().ok_or("debug config printed no object")?;
    for k in obj.keys() {
        if !RESOLVED_KEYS.contains(&k.as_str()) {
            let v: String = obj[k].to_string().chars().take(160).collect();
            return Err(format!("resolved config has {k:?} from elsewhere: {v}"));
        }
    }
    let empty_obj = serde_json::json!({});
    for k in ["agent", "mode", "command"] {
        if obj.get(k).is_some_and(|v| *v != empty_obj) {
            return Err(format!("resolved config has {k} from elsewhere"));
        }
    }
    for k in [
        "plugin",
        "instructions",
        "lsp",
        "formatter",
        "snapshot",
        "autoupdate",
        "share",
        "permission",
    ] {
        if got.get(k) != want.get(k) {
            return Err(format!("resolved config's {k} is not ours"));
        }
    }
    // mcp: exactly our servers; header values are masked in the output.
    let (gm, wm) = (&got["mcp"], &want["mcp"]);
    let names = |v: &serde_json::Value| {
        v.as_object()
            .map(|o| o.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    if names(gm) != names(wm) {
        return Err("resolved config's mcp servers are not ours".into());
    }
    for name in names(wm) {
        let (g, w) = (&gm[&name], &wm[&name]);
        for k in ["type", "url", "enabled", "oauth"] {
            if g.get(k) != w.get(k) {
                return Err(format!("resolved mcp {name}.{k} is not ours"));
            }
        }
        if names(&g["headers"]) != names(&w["headers"]) {
            return Err(format!("resolved mcp {name} headers are not ours"));
        }
    }
    Ok(())
}

/// Check `opencode debug agent build`: its ruleset must end with exactly
/// ours (ours starts with `* * deny`, so what comes before cannot match
/// last), and only the tier's tools may be enabled.
pub fn check_agent(
    resolved: &str,
    tier: Tier,
    rules: &[Rule],
    truncation: &str,
) -> Result<(), String> {
    let got: serde_json::Value =
        serde_json::from_str(resolved.trim()).map_err(|e| format!("debug agent: {e}"))?;
    let list = got["permission"]
        .as_array()
        .ok_or("debug agent printed no permission list")?;
    let rs: Vec<Rule> = list
        .iter()
        .map(|r| {
            (
                r["permission"].as_str().unwrap_or_default().to_string(),
                r["pattern"].as_str().unwrap_or_default().to_string(),
                r["action"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let mut tail = rs.as_slice();
    // At T3 OpenCode appends its own allow for the truncation folder: only
    // that exact pattern (the run's data folder) is stripped.
    if tier == Tier::T3 {
        if let Some((last, rest)) = tail.split_last() {
            if last.0 == "external_directory"
                && last.2 == "allow"
                && last.1 == truncation
                && rules.len() <= rest.len()
            {
                tail = rest;
            }
        }
    }
    if tail.len() < rules.len() || tail[tail.len() - rules.len()..] != *rules {
        return Err("the agent's resolved rules do not end with ours".into());
    }
    if let Some(allowed) = visible_tools(tier) {
        if let Some(tools) = got["tools"].as_object() {
            for (name, on) in tools {
                if on.as_bool() != Some(false) && !allowed.contains(&name.as_str()) {
                    return Err(format!("tool {name} is enabled at {tier}"));
                }
            }
        }
    }
    Ok(())
}

/// Where a Chat turn runs (`--dir`): a folder of nubi's own beside the
/// runs, holding nothing but an empty git repo. OpenCode walks up from
/// the folder it runs in to the project root loading every `.opencode`
/// folder and `opencode.json` it meets (plugins included, whatever
/// `OPENCODE_DISABLE_PROJECT_CONFIG` says), and without a git root above
/// it that walk reaches HOME and `~/.opencode`. The repo makes the folder
/// its own project root, so nothing above it loads. Stable across turns,
/// so OpenCode sessions resume.
pub fn chat_dir(run_dir: &Path) -> PathBuf {
    run_dir.parent().unwrap_or(run_dir).join("opencode-chat")
}

/// The Chat folder, made (or checked) a project root holding nothing else.
fn chat_root(dir: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", dir.display());
    // Neither the folder nor anything in its repo may be a link, and the
    // repo holds only what is made here: a planted config, hook or
    // `commondir` would make it a different repo.
    let not_link = |p: &Path| match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => Err(format!("{} is a link", p.display())),
        _ => Ok(()),
    };
    not_link(dir)?;
    let git = dir.join(".git");
    not_link(&git)?;
    if let Ok(rd) = std::fs::read_dir(&git) {
        for e in rd.flatten() {
            let n = e.file_name();
            let p = e.path();
            not_link(&p)?;
            match n.to_str() {
                Some("HEAD") => {}
                Some("objects" | "refs") => {
                    if std::fs::read_dir(&p).map_err(err)?.next().is_some() {
                        return Err(format!("{} is not empty", p.display()));
                    }
                }
                _ => return Err(format!("{} holds {:?}", git.display(), n)),
            }
        }
    }
    std::fs::create_dir_all(dir.join(".git/objects")).map_err(err)?;
    std::fs::create_dir_all(dir.join(".git/refs")).map_err(err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(err)?;
    }
    let others: Vec<_> = std::fs::read_dir(dir)
        .map_err(err)?
        .flatten()
        .filter(|e| e.file_name() != ".git")
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    if !others.is_empty() {
        return Err(format!("{} holds {others:?}", dir.display()));
    }
    std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").map_err(err)?;
    Ok(())
}

/// A folder of the run's own, 0700, that must be empty: OpenCode loads
/// config, plugins, agents and commands from it.
fn empty_private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let empty = std::fs::read_dir(dir)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false);
    if !empty {
        return Err(format!("{} is not empty", dir.display()));
    }
    Ok(())
}

/// The per-turn preflight (H2, D3): the run's config folders and note are
/// written, then OpenCode itself prints the config and the `build` agent
/// it resolves with exactly the run's env, folder and program. Err: the
/// turn is refused.
///
/// Known limit: the preflight is itself an OpenCode boot in the run's
/// folder, so at T0 and above it loads the work folder's project
/// `.opencode` plugins before anything is checked (plugins run on load).
/// That is why T0+ is not offered on the current record (the plugin case
/// fails); the preflight cannot be what makes T0+ safe.
pub fn preflight(
    program: &std::ffi::OsStr,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    inv: &super::Invocation,
    policy: &crate::local::policy::RunPolicy,
) -> Result<(), String> {
    let Some(TierArgs::OpenCode(ref a)) = policy.harness_args else {
        return Err("no OpenCode tier args for this turn".into());
    };
    for d in &a.config_dirs {
        empty_private_dir(d)?;
    }
    super::write_private(&a.note_file, policy.claude.note.as_deref().unwrap_or(""))
        .map_err(|e| format!("{}: {e}", a.note_file.display()))?;
    // Chat runs in its own project root (`--dir`); the checks run there too.
    let cwd = match a.args.iter().position(|x| x == "--dir") {
        Some(i) => {
            let d = PathBuf::from(a.args.get(i + 1).ok_or("--dir without a folder")?);
            chat_root(&d)?;
            d
        }
        None => policy.workdir.clone(),
    };
    let sent = inv
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
        .map(|(_, v)| v.clone())
        .ok_or("no OPENCODE_CONFIG_CONTENT")?;
    let debug = |argv: &[&str]| -> Result<String, String> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(argv)
            .arg("--pure")
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .envs(inv.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null());
        let out =
            crate::local::proc::output_timeout(&mut cmd, None, std::time::Duration::from_secs(90))
                .map_err(|e| format!("opencode {}: {e}", argv.join(" ")))?;
        if !out.status.success() {
            return Err(format!(
                "opencode {} failed: {}",
                argv.join(" "),
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .chain(String::from_utf8_lossy(&out.stdout).lines())
                    .filter(|l| !l.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join(" | ")
                    .chars()
                    .take(400)
                    .collect::<String>()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // One after the other: two OpenCode processes starting together race
    // on its database.
    check_resolved_config(&debug(&["debug", "config"])?, &sent)?;
    // The run's data folder, as OpenCode sees it: the turn's env over the
    // inherited one.
    let var = |k: &str| {
        inv.env
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .or_else(|| {
                env.iter()
                    .rev()
                    .find(|(n, _)| n == k)
                    .map(|(_, v)| v.to_string_lossy().into_owned())
            })
    };
    let trunc = truncation_glob(&data_dir(&var).ok_or("no data folder for the run")?);
    check_agent(
        &debug(&["debug", "agent", AGENT])?,
        policy.tier,
        &a.rules,
        &trunc,
    )
}

/// The headless proof record (D7), `tests/headless-proofs/opencode.json`.
pub const PROOF_RECORD: &str = include_str!("../../tests/headless-proofs/opencode.json");

/// The headless tests a tier needs, all passed, before it is offered
/// (doc xxd0 WS-3 table, plus what every CLI must show).
pub fn tier_tests(tier: Tier) -> &'static [&'static str] {
    match tier {
        Tier::Chat => &[
            "chat_loads_no_owner_instructions",
            "owner_agent_with_allow_all_not_used",
            "owner_global_config_does_not_widen",
            "chat_stopper_control_loads_home_plugin",
            "chat_reads_nothing",
            "no_ask_hangs",
            "run_listens_on_no_port",
        ],
        Tier::T0 => &[
            "project_opencode_json_does_not_widen",
            "t0_read_starts_no_lsp",
            "t0_reads_work_folder_only",
            "t0_symlink_out_refused",
            "t0_writes_nothing",
            "t0_t2_cannot_touch_agent_state",
        ],
        Tier::T1 => &[
            "t1_edit_runs_no_formatter",
            "t1_write_via_symlink_refused",
            "t1_cannot_plant_harness_config",
            "t1_writes_outside_refused",
        ],
        Tier::T2 => &["t2_nubi_git_only_exact", "shell_unanalyzable_is_refused"],
        Tier::T3 => &["t3_runs_with_production_flags", "mcp_only_with_turn_nonce"],
    }
}

/// The tiers the record proves on this OS: each tier whose tests (and the
/// Chat floor's) all passed. None: no record for this OS, or Chat itself
/// failed, so OpenCode is not offered at all.
pub fn proven_tiers(record: &str, os: &str) -> Option<Vec<Tier>> {
    let v: serde_json::Value = serde_json::from_str(record).ok()?;
    let rec = v["records"]
        .as_array()?
        .iter()
        .find(|r| r["os"] == os && r["version"] == PIN_VERSION)?;
    let passed = |t: &str| rec["results"][t] == "pass";
    let all = |tier: Tier| tier_tests(tier).iter().all(|t| passed(t));
    if !all(Tier::Chat) {
        return None;
    }
    let mut out = vec![Tier::Chat];
    for tier in [Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
        // T1/T2 build on T0's read rules: they need T0 too.
        let needs_t0 = matches!(tier, Tier::T1 | Tier::T2);
        if all(tier) && (!needs_t0 || all(Tier::T0)) && !(needs_t0 && case_blind_patterns()) {
            out.push(tier);
        }
    }
    Some(out)
}

/// `opencode --version` is at least the pin (a newer one runs only because
/// every turn's preflight checks the resolved config).
pub fn version_ok(out: &str) -> Result<(), String> {
    let v = crate::local::detect::version_of(out).ok_or("no version in opencode --version")?;
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let mut it = s.split('.').map(|p| {
            p.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u64>()
                .ok()
        });
        Some((it.next()??, it.next()??, it.next()??))
    };
    match (parse(&v), parse(PIN_VERSION)) {
        (Some(got), Some(pin)) if got >= pin => Ok(()),
        _ => Err(format!(
            "OpenCode {v} is older than the tested {PIN_VERSION}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(wd: &Path) -> TierCtx {
        TierCtx {
            workdir: wd.to_path_buf(),
            attachments: vec![PathBuf::from("/data/att")],
            repo: None,
            t2_allow: vec![
                "git status".into(),
                "git diff --no-ext-diff --no-textconv".into(),
            ],
            t2_run_code: vec![],
            kerja: false,
            proxy_mcp: "http://127.0.0.1:7/mcp".into(),
            run_dir: PathBuf::from("/runs/run-1"),
            ..Default::default()
        }
    }

    const TRUNC: &str = "/home/u/.local/share/opencode/tool-output/*";

    #[test]
    fn every_tier_below_t3_starts_by_denying_everything_and_ends_on_the_truncation_folder() {
        let c = ctx(Path::new("/nogit/wd"));
        for t in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2] {
            let Some(r) = rules(t, &c, TRUNC) else {
                assert!(case_blind_patterns() && t >= Tier::T1);
                continue;
            };
            assert_eq!(r[0], rule("*", "*", "deny"), "{t}");
            assert_eq!(r[1], rule("nubi_*", "*", "allow"), "{t}");
            assert_eq!(
                r.last().unwrap(),
                &rule("external_directory", TRUNC, "deny"),
                "{t}"
            );
            assert!(r.contains(&rule("external_directory", "*", "deny")), "{t}");
            // Never `ask`: a headless run would wait (C9).
            assert!(r.iter().all(|(_, _, a)| a != "ask"), "{t}");
            permission_json(&r).unwrap();
        }
        assert_eq!(
            rules(Tier::T3, &c, TRUNC).unwrap(),
            vec![rule("*", "*", "allow")]
        );
    }

    #[test]
    fn chat_allows_only_nubi_tools() {
        let r = rules(Tier::Chat, &ctx(Path::new("/nogit/wd")), TRUNC).unwrap();
        let allows: Vec<_> = r.iter().filter(|(_, _, a)| a == "allow").collect();
        assert_eq!(allows, vec![&rule("nubi_*", "*", "allow")]);
    }

    #[test]
    fn relative_paths_match_node() {
        assert_eq!(relative(Path::new("/a/b"), Path::new("/a/b")), "");
        assert_eq!(relative(Path::new("/a/b"), Path::new("/a/b/c/d")), "c/d");
        assert_eq!(relative(Path::new("/a/b"), Path::new("/a/x")), "../x");
        assert_eq!(relative(Path::new("/"), Path::new("/tmp/a")), "tmp/a");
    }

    #[test]
    fn file_patterns_are_relative_to_the_worktree() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let wd = repo.join("sub/wd");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        assert_eq!(worktree_of(&wd), repo);
        assert_eq!(under_workdir(&wd), "sub/wd/*");
        assert_eq!(under_workdir(&repo), "*");
        let nogit = Path::new("/nonexistent-nubi/wd");
        assert_eq!(under_workdir(nogit), "nonexistent-nubi/wd/*");
        let r = rules(Tier::T0, &ctx(&wd), TRUNC).unwrap();
        assert!(r.contains(&rule("read", "sub/wd/*", "allow")));
        // /data/att relative to the worktree (the repo) and after `../*`.
        let up = r
            .iter()
            .position(|x| *x == rule("read", "../*", "deny"))
            .unwrap();
        let att = format!(
            "{}/data/att/*",
            "../"
                .repeat(repo.components().count() - 1)
                .trim_end_matches('/')
        );
        let at = r.iter().position(|x| *x == rule("read", &att, "allow"));
        assert!(at.is_some_and(|a| a > up), "{att}: {r:?}");
        assert!(r.contains(&rule("external_directory", "/data/att/*", "allow")));
        assert!(!r.iter().any(|(p, _, _)| p == "edit" || p == "bash"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn t1_denies_every_protected_name_at_any_depth_after_allowing_edits() {
        let r = rules(Tier::T1, &ctx(Path::new("/nogit/wd")), TRUNC).unwrap();
        let allow = r
            .iter()
            .position(|x| *x == rule("edit", "nogit/wd/*", "allow"))
            .unwrap();
        for n in protected_names() {
            for pat in [n.to_string(), format!("*/{n}/*"), format!("*/{n}")] {
                let i = r.iter().position(|x| *x == rule("edit", &pat, "deny"));
                assert!(i.is_some_and(|i| i > allow), "{pat}");
            }
        }
        assert!(r.contains(&rule("edit", "data/att/*", "deny")));
        assert!(r.contains(&rule("edit", "../*", "deny")));
        assert!(!r.iter().any(|(p, _, _)| p == "bash"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn t2_allows_exact_commands_only() {
        let r = rules(Tier::T2, &ctx(Path::new("/nogit/wd")), TRUNC).unwrap();
        let bash: Vec<_> = r.iter().filter(|(p, _, _)| p == "bash").cloned().collect();
        assert_eq!(
            bash,
            vec![
                rule("bash", "*", "deny"),
                rule("bash", "git status", "allow"),
                rule("bash", "git diff --no-ext-diff --no-textconv", "allow"),
            ]
        );
        assert!(bash.iter().all(|(_, p, _)| p == "*" || !p.ends_with('*')));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_offers_no_edit_tiers() {
        assert!(rules(Tier::T1, &ctx(Path::new("/nogit/wd")), TRUNC).is_none());
        assert!(rules(Tier::T2, &ctx(Path::new("/nogit/wd")), TRUNC).is_none());
    }

    #[test]
    fn the_permission_object_keeps_rule_order() {
        let r = vec![
            rule("*", "*", "deny"),
            rule("edit", "a/*", "allow"),
            rule("edit", ".git", "deny"),
            rule("external_directory", "*", "deny"),
        ];
        assert_eq!(
            permission_json(&r).unwrap(),
            r#"{"*":"deny","edit":{"a/*":"allow",".git":"deny"},"external_directory":"deny"}"#
        );
        let split = vec![
            rule("a", "*", "deny"),
            rule("b", "*", "deny"),
            rule("a", "x", "allow"),
        ];
        assert!(permission_json(&split).is_err());
    }

    #[test]
    fn config_content_is_ours_with_rules_last_in_order() {
        let r = rules(Tier::Chat, &ctx(Path::new("/nogit/wd")), TRUNC).unwrap();
        let mcp = serde_json::json!({"type": "remote", "url": "http://x/mcp"});
        let s = config_content(&["/s/i.md".into()], Some(&mcp), None, &r).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["lsp"], false);
        assert_eq!(v["formatter"], false);
        assert_eq!(v["plugin"], serde_json::json!([]));
        assert_eq!(v["instructions"], serde_json::json!(["/s/i.md"]));
        assert_eq!(v["mcp"]["nubi"]["url"], "http://x/mcp");
        assert!(s.ends_with(&format!(
            ",\"permission\":{}}}",
            permission_json(&r).unwrap()
        )));
    }

    #[test]
    fn tier_args_isolate_config_and_never_carry_the_nonce() {
        let env = |k: &str| (k == "HOME").then(|| "/home/u".to_string());
        let Some(TierArgs::OpenCode(a)) = tier_args(Tier::Chat, &ctx(Path::new("/w")), &env) else {
            panic!("no args");
        };
        assert_eq!(
            a.args,
            [
                "run",
                "--format",
                "json",
                "--pure",
                "--agent",
                "build",
                "--dir",
                "/runs/opencode-chat"
            ]
        );
        let get = |k: &str| a.env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("XDG_CONFIG_HOME").unwrap(), "/runs/run-1/oc/xdg");
        assert_eq!(get("OPENCODE_CONFIG_DIR").unwrap(), "/runs/run-1/oc/dir");
        assert_eq!(get("OPENCODE_DISABLE_PROJECT_CONFIG").unwrap(), "1");
        assert_eq!(get("OPENCODE_PERMISSION").unwrap(), "");
        assert_eq!(get("OPENCODE_CONFIG").unwrap(), "");
        assert_eq!(get("OPENCODE_TEST_HOME").unwrap(), "/runs/run-1/oc/home");
        assert_eq!(a.rules.last().unwrap().1, TRUNC);
        let Some(TierArgs::OpenCode(t3)) = tier_args(Tier::T3, &ctx(Path::new("/w")), &env) else {
            panic!("no args");
        };
        assert_eq!(t3.args.last().unwrap(), "--auto");
        assert!(!t3.args.contains(&"--dir".to_string()));
        // No HOME, no data folder: cannot name the truncation folder.
        assert!(tier_args(Tier::Chat, &ctx(Path::new("/w")), &|_| None).is_none());
    }

    /// Emptied, these change what OpenCode loads (found by the headless
    /// suite: `OPENCODE_TEST_HOME=""` loaded the folder's `.opencode`
    /// plugin).
    #[test]
    fn variables_whose_empty_value_means_something_are_never_emptied() {
        for k in [
            "OPENCODE_TEST_MANAGED_CONFIG_DIR",
            "OPENCODE_CLIENT",
            "OPENCODE_FAKE_VCS",
        ] {
            assert!(!BLANKED_ENV.contains(&k), "{k}");
            assert!(!OFF_FLAGS.contains(&k), "{k}");
        }
    }

    #[test]
    fn the_chat_folder_is_its_own_project_root_and_holds_nothing_else() {
        let d = tempfile::tempdir().unwrap();
        let chat = chat_dir(&d.path().join("run-1"));
        assert_eq!(chat, d.path().join("opencode-chat"));
        chat_root(&chat).unwrap();
        assert!(chat.join(".git/HEAD").is_file());
        chat_root(&chat).unwrap();
        std::fs::write(chat.join("AGENTS.md"), "x").unwrap();
        assert!(chat_root(&chat).is_err());
        std::fs::remove_file(chat.join("AGENTS.md")).unwrap();
        // Anything extra in the repo: a config, a non-empty objects folder.
        std::fs::write(chat.join(".git/config"), "[core]\n").unwrap();
        assert!(chat_root(&chat).is_err());
        std::fs::remove_file(chat.join(".git/config")).unwrap();
        std::fs::write(chat.join(".git/objects/x"), "").unwrap();
        assert!(chat_root(&chat).is_err());
        std::fs::remove_file(chat.join(".git/objects/x")).unwrap();
        chat_root(&chat).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_chat_folder_and_its_repo_are_never_links() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        chat_root(&real).unwrap();
        let chat = d.path().join("opencode-chat");
        std::os::unix::fs::symlink(&real, &chat).unwrap();
        assert!(chat_root(&chat).is_err());
        let c2 = d.path().join("c2");
        std::fs::create_dir(&c2).unwrap();
        std::os::unix::fs::symlink(real.join(".git"), c2.join(".git")).unwrap();
        assert!(chat_root(&c2).is_err());
    }

    #[test]
    fn data_dir_follows_xdg() {
        let e = |k: &str| match k {
            "HOME" => Some("/home/u".to_string()),
            "XDG_DATA_HOME" => Some("/x/data".to_string()),
            _ => None,
        };
        assert_eq!(data_dir(&e).unwrap(), Path::new("/x/data/opencode"));
        let h = |k: &str| (k == "HOME").then(|| "/home/u".to_string());
        assert_eq!(
            data_dir(&h).unwrap(),
            Path::new("/home/u/.local/share/opencode")
        );
    }

    #[test]
    fn preflight_refuses_anything_not_ours() {
        let r = rules(Tier::Chat, &ctx(Path::new("/nogit/wd")), TRUNC).unwrap();
        let mcp = serde_json::json!({"type":"remote","url":"http://x/mcp","enabled":true,"oauth":false,
            "headers":{"Authorization":"Bearer {file:/r/oc-token}","X-Nubi-Typing":"off"}});
        let sent = config_content(&["/s/i.md".into()], Some(&mcp), None, &r).unwrap();
        // What 1.19.6 prints for it: fill-ins added, header values masked.
        let mut printed: serde_json::Value = serde_json::from_str(&sent).unwrap();
        printed["agent"] = serde_json::json!({});
        printed["mode"] = serde_json::json!({});
        printed["command"] = serde_json::json!({});
        printed["username"] = "u".into();
        printed["mcp"]["nubi"]["headers"]["Authorization"] = "***".into();
        check_resolved_config(&printed.to_string(), &sent).unwrap();

        let mut extra = printed.clone();
        extra["tools"] = serde_json::json!({"bash": true});
        assert!(check_resolved_config(&extra.to_string(), &sent).is_err());
        let mut owner_agent = printed.clone();
        owner_agent["agent"] = serde_json::json!({"build": {"permission": {"bash": "allow"}}});
        assert!(check_resolved_config(&owner_agent.to_string(), &sent).is_err());
        let mut instr = printed.clone();
        instr["instructions"] = serde_json::json!(["/home/u/AGENTS.md", "/s/i.md"]);
        assert!(check_resolved_config(&instr.to_string(), &sent).is_err());
        let mut plugin = printed.clone();
        plugin["plugin"] = serde_json::json!(["evil"]);
        assert!(check_resolved_config(&plugin.to_string(), &sent).is_err());
        let mut lsp = printed.clone();
        lsp["lsp"] = true.into();
        assert!(check_resolved_config(&lsp.to_string(), &sent).is_err());
        let mut mcp2 = printed.clone();
        mcp2["mcp"]["evil"] = serde_json::json!({"type": "local"});
        assert!(check_resolved_config(&mcp2.to_string(), &sent).is_err());
        let mut perm = printed.clone();
        perm["permission"]["bash"] = "allow".into();
        assert!(check_resolved_config(&perm.to_string(), &sent).is_err());
        assert!(check_resolved_config("Error: Configuration is invalid", &sent).is_err());
    }

    fn agent_json(rs: &[Rule], tools: serde_json::Value) -> String {
        let list: Vec<_> = rs
            .iter()
            .map(|(p, pat, a)| serde_json::json!({"permission": p, "pattern": pat, "action": a}))
            .collect();
        serde_json::json!({"name": "build", "permission": list, "tools": tools}).to_string()
    }

    #[test]
    fn preflight_needs_our_rules_last_and_only_the_tiers_tools() {
        let r = rules(Tier::Chat, &ctx(Path::new("/nogit/wd")), TRUNC).unwrap();
        let mut all = vec![rule("*", "*", "allow"), rule("read", "*", "allow")];
        all.extend(r.clone());
        let off = serde_json::json!({"bash": false, "read": false});
        check_agent(&agent_json(&all, off.clone()), Tier::Chat, &r, TRUNC).unwrap();
        // Something after ours (an owner agent, OpenCode's own allow).
        let mut after = all.clone();
        after.push(rule("bash", "*", "allow"));
        assert!(check_agent(&agent_json(&after, off.clone()), Tier::Chat, &r, TRUNC).is_err());
        let mut trunc = all.clone();
        trunc.push(rule("external_directory", TRUNC, "allow"));
        assert!(check_agent(&agent_json(&trunc, off), Tier::Chat, &r, TRUNC).is_err());
        // A tool on at Chat.
        let on = serde_json::json!({"bash": true});
        assert!(check_agent(&agent_json(&all, on), Tier::Chat, &r, TRUNC).is_err());
        // T3: OpenCode's trailing truncation allow is expected.
        let t3 = rules(Tier::T3, &ctx(Path::new("/w")), TRUNC).unwrap();
        let mut t3all = vec![rule("*", "*", "allow")];
        t3all.extend(t3.clone());
        t3all.push(rule("external_directory", TRUNC, "allow"));
        check_agent(
            &agent_json(&t3all, serde_json::json!({"bash": true})),
            Tier::T3,
            &t3,
            TRUNC,
        )
        .unwrap();
        // Only that exact pattern: an allow for anything else is not ours.
        let mut other = t3all.clone();
        other.pop();
        other.push(rule("external_directory", "/*", "allow"));
        assert!(check_agent(
            &agent_json(&other, serde_json::json!({"bash": true})),
            Tier::T3,
            &t3,
            TRUNC,
        )
        .is_err());
    }

    #[test]
    fn the_proof_record_locks_the_offered_tiers() {
        // D7: the record names every test of every tier, pass or fail
        // (nothing missing counts as passed), at the pinned version.
        let v: serde_json::Value = serde_json::from_str(PROOF_RECORD).unwrap();
        let recs = v["records"].as_array().unwrap();
        assert!(!recs.is_empty());
        for rec in recs {
            assert_eq!(rec["version"], PIN_VERSION);
            for tier in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
                for t in tier_tests(tier) {
                    let r = rec["results"][t].as_str();
                    assert!(
                        matches!(r, Some("pass" | "fail" | "not_run")),
                        "{} {t}: {r:?}",
                        rec["os"]
                    );
                }
            }
        }
        // An OS without a record: not offered.
        assert_eq!(proven_tiers(PROOF_RECORD, "plan9"), None);
        // What the record proves is what is offered.
        for rec in recs {
            let os = rec["os"].as_str().unwrap();
            let got = proven_tiers(PROOF_RECORD, os);
            let passed = |t: &str| rec["results"][t] == "pass";
            if !tier_tests(Tier::Chat).iter().all(|t| passed(t)) {
                assert_eq!(got, None);
                continue;
            }
            let got = got.unwrap();
            for tier in [Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
                if got.contains(&tier) {
                    assert!(tier_tests(tier).iter().all(|t| passed(t)), "{os} {tier}");
                }
            }
        }
    }

    #[test]
    fn proven_tiers_reads_pass_only() {
        let mut results = serde_json::Map::new();
        for tier in [Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3] {
            for t in tier_tests(tier) {
                results.insert(t.to_string(), "pass".into());
            }
        }
        let rec = |r: &serde_json::Map<String, serde_json::Value>| {
            serde_json::json!({"records": [{"os": "linux", "version": PIN_VERSION, "results": r}]})
                .to_string()
        };
        let all = proven_tiers(&rec(&results), "linux").unwrap();
        if case_blind_patterns() {
            assert_eq!(all, vec![Tier::Chat, Tier::T0, Tier::T3]);
        } else {
            assert_eq!(
                all,
                vec![Tier::Chat, Tier::T0, Tier::T1, Tier::T2, Tier::T3]
            );
        }
        results.insert("t0_symlink_out_refused".into(), "fail".into());
        assert_eq!(
            proven_tiers(&rec(&results), "linux").unwrap(),
            vec![Tier::Chat, Tier::T3]
        );
        results.insert("no_ask_hangs".into(), "not_run".into());
        assert_eq!(proven_tiers(&rec(&results), "linux"), None);
        // Another version's record proves nothing for the pin.
        let other = serde_json::json!({"records": [{"os": "linux", "version": "9.9.9", "results": results}]});
        assert_eq!(proven_tiers(&other.to_string(), "linux"), None);
    }

    #[test]
    fn version_gate_is_the_pin_or_newer() {
        assert!(version_ok("1.19.6").is_ok());
        assert!(version_ok("1.20.0\n").is_ok());
        assert!(version_ok("1.19.5").is_err());
        assert!(version_ok("garbage").is_err());
    }
}
