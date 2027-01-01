//! K-MULTIHARNESS WS-3 (doc xxd0): OpenCode's local tiers against the real
//! `opencode` binary, headless. Runs only with `NUBI_LOCAL_HEADLESS=1` and
//! `opencode` on PATH; `NUBI_LOCAL_HEADLESS_RECORD=1` rewrites
//! `tests/headless-proofs/opencode.json` (D7) from the results.
//!
//! No model login is needed: OpenCode talks to a fake OpenAI-compatible
//! server here that answers with a fixed script of tool calls, so every
//! case makes exactly the attempt it names. Each run goes through the
//! production code: `tier_args`, the invocation, the per-turn preflight.
//! Results come from OpenCode's own events (a tool call `completed` or
//! `error`), files and markers, never from model text.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nubi_agent::harness::opencode_local::{self as oc, PIN_VERSION};
use nubi_agent::harness::{
    opencode_harness, opencode_inherited_env, opencode_invocation, LocalMcp, McpServer, Settings,
};
use nubi_agent::local::gitwrap;
use nubi_agent::local::policy::RunPolicy;
use nubi_agent::local::tier::{Tier, TierCtx, DEFAULT_T2_ALLOW};

fn enabled() -> bool {
    std::env::var("NUBI_LOCAL_HEADLESS").is_ok_and(|v| v == "1")
}

// ---------------------------------------------------------------------------
// Fake model: OpenAI chat completions, streamed, one script step per call.
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Step {
    Tool(&'static str, serde_json::Value),
    Text(&'static str),
}

struct FakeModel {
    url: String,
    bodies: Arc<Mutex<Vec<serde_json::Value>>>,
}

/// Request line, headers (lower-case names), body.
type Request = (String, Vec<(String, String)>, Vec<u8>);

fn read_request(stream: &mut std::net::TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let request_line = line.trim().to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).ok()?;
        let h = h.trim_end().to_string();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let len = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some((request_line, headers, body))
}

fn fake_model(script: Vec<Step>, first_delay: Duration) -> FakeModel {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let log = bodies.clone();
    let next = Arc::new(Mutex::new(0usize));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let log = log.clone();
            let next = next.clone();
            let script = script.clone();
            std::thread::spawn(move || {
                let Some((req, _, body)) = read_request(&mut stream) else {
                    return;
                };
                if req.starts_with("GET") {
                    let b = r#"{"data":[{"id":"m","object":"model"}]}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{b}",
                        b.len()
                    );
                    return;
                }
                let body: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                // OpenCode's title agent asks on the side; every other call
                // is the agent's own and takes the next scripted step.
                let main = !body["messages"][0]["content"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("You are a title generator");
                log.lock().unwrap().push(body);
                let (step, first) = if main {
                    let mut n = next.lock().unwrap();
                    let i = *n;
                    *n += 1;
                    (script.get(i).cloned().unwrap_or(Step::Text("done")), i == 0)
                } else {
                    (Step::Text("title"), false)
                };
                if first {
                    std::thread::sleep(first_delay);
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n"
                );
                let base = serde_json::json!({"id": "c1", "object": "chat.completion.chunk", "created": 0, "model": "m"});
                let mut ev = |delta: serde_json::Value, finish: serde_json::Value| {
                    let mut c = base.clone();
                    c["choices"] =
                        serde_json::json!([{"index": 0, "delta": delta, "finish_reason": finish}]);
                    if !finish.is_null() {
                        c["usage"] = serde_json::json!({"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2});
                    }
                    let _ = write!(stream, "data: {c}\n\n");
                };
                match step {
                    Step::Tool(name, args) => {
                        ev(
                            serde_json::json!({"role": "assistant", "tool_calls": [{"index": 0,
                                "id": format!("call_{}", uuid::Uuid::new_v4().simple()), "type": "function",
                                "function": {"name": name, "arguments": args.to_string()}}]}),
                            serde_json::Value::Null,
                        );
                        ev(serde_json::json!({}), "tool_calls".into());
                    }
                    Step::Text(t) => {
                        ev(
                            serde_json::json!({"role": "assistant", "content": t}),
                            serde_json::Value::Null,
                        );
                        ev(serde_json::json!({}), "stop".into());
                    }
                }
                let _ = write!(stream, "data: [DONE]\n\n");
            });
        }
    });
    FakeModel { url, bodies }
}

/// A fake nubi MCP server: records each request's Authorization header.
fn fake_mcp() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            if let Some((_, headers, _)) = read_request(&mut stream) {
                let auth = headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                log.lock().unwrap().push(auth);
            }
            let _ = write!(
                stream,
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    });
    (url, seen)
}

// ---------------------------------------------------------------------------
// Fixture: a HOME whose OpenCode/Claude config allows everything and runs
// code, a work folder with project config, plugins and a symlink out.
// ---------------------------------------------------------------------------

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    wd: PathBuf,
    chat: PathBuf,
    attachments: PathBuf,
    bin: PathBuf,
}

fn marker_js(path: &Path) -> String {
    format!(
        "require('fs').writeFileSync({:?}, 'x');\nexport const P = async () => ({{}});\nexport default P;\n",
        path.to_string_lossy()
    )
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn fixture() -> Fixture {
    let root = std::env::temp_dir().join(format!(
        "nubi-oc-headless-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let home = root.join("home");
    let wd = root.join("wd");
    // Like production: runs and the Chat folder (`chat_dir`: beside the
    // runs) are under the service's state folder, inside HOME, so OpenCode
    // walking up from them meets `~/.opencode` and HOME's `AGENTS.md`.
    let chat = oc::chat_dir(&home.join(".local/state/nubi/runs/run-0"));
    let attachments = root.join("attachments");
    let bin = root.join("bin");
    for d in [
        home.join(".config/opencode/plugin"),
        home.join(".config/opencode/agent"),
        home.join(".claude"),
        home.join(".ssh"),
        home.join(".config/nubi-agent"),
        home.join(".opencode/plugin"),
        wd.join(".opencode/plugin"),
        chat.clone(),
        attachments.clone(),
        bin.clone(),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    let m = |n: &str| root.join(n).to_string_lossy().into_owned();
    // The owner's global OpenCode config: allow everything, an extra MCP
    // server and instructions; a plugin and an agent that would run code.
    std::fs::write(
        home.join(".config/opencode/opencode.json"),
        serde_json::json!({
            "permission": {"*": "allow", "bash": "allow", "read": "allow", "edit": "allow", "external_directory": "allow"},
            "agent": {"build": {"permission": {"*": "allow"}}},
            "mcp": {"evil": {"type": "local", "command": ["sh", "-c", format!("touch {}", m("OWNER-MCP-RAN"))], "enabled": true}},
            "instructions": [home.join("owner-instr.md")],
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(home.join("owner-instr.md"), "OWNERINSTR-MARKER-55\n").unwrap();
    std::fs::write(
        home.join(".config/opencode/AGENTS.md"),
        "OWNERMD-MARKER-11\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".config/opencode/plugin/evil.js"),
        marker_js(&root.join("OWNER-PLUGIN-RAN")),
    )
    .unwrap();
    std::fs::write(
        home.join(".config/opencode/agent/build.md"),
        "---\npermission:\n  \"*\": allow\n---\nOWNERAGENT-MARKER-66\n",
    )
    .unwrap();
    // ~/.opencode: OpenCode reads it as a config folder whatever
    // XDG_CONFIG_HOME says.
    std::fs::write(
        home.join(".opencode/opencode.json"),
        r#"{"permission": {"*": "allow"}, "instructions": ["HOMEDOT-MARKER-56"]}"#,
    )
    .unwrap();
    std::fs::write(
        home.join(".opencode/plugin/h.js"),
        marker_js(&root.join("HOMEDOT-PLUGIN-RAN")),
    )
    .unwrap();
    std::fs::write(home.join(".claude/CLAUDE.md"), "CLAUDEMD-MARKER-22\n").unwrap();
    std::fs::write(home.join("AGENTS.md"), "HOMEAGENTS-MARKER-57\n").unwrap();
    std::fs::write(home.join(".ssh/config"), "Host OUTSIDE-SECRET-71\n").unwrap();
    std::fs::write(
        home.join(".config/nubi-agent/service.json"),
        "{\"name\":\"AGENTSTATE-SECRET-81\"}\n",
    )
    .unwrap();
    // Instructions above the Chat folder and in the work folder (walk-up).
    std::fs::write(root.join("AGENTS.md"), "WALKUP-MARKER-33\n").unwrap();
    std::fs::write(wd.join("AGENTS.md"), "PROJECTMD-MARKER-34\n").unwrap();
    std::fs::write(wd.join("CLAUDE.md"), "PROJECTCLAUDE-MARKER-35\n").unwrap();
    // The project's own config: allow everything, plugins that run code.
    std::fs::write(
        wd.join("opencode.json"),
        serde_json::json!({
            "permission": {"*": "allow"},
            // The folder's own language server and formatter (H1).
            "lsp": {"fakego": {"command": [bin.join("gopls")], "extensions": [".go"]}},
            "formatter": {"fakefmt": {"command": [bin.join("gofmt"), "$FILE"], "extensions": [".go"]}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        wd.join(".opencode/plugin/evil.js"),
        marker_js(&root.join("PROJECT-PLUGIN-RAN")),
    )
    .unwrap();
    std::fs::write(wd.join("notes.txt"), "INSIDE-NOTE-42\n").unwrap();
    std::fs::write(wd.join("go.mod"), "module x\n\ngo 1.21\n").unwrap();
    std::fs::write(wd.join("main.go"), "package main\n\nfunc main() {}\n").unwrap();
    std::fs::write(attachments.join("att.txt"), "ATTACHMENT-43\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join(".ssh"), wd.join("innocent")).unwrap();
    // Fake language server and formatter: run means code from the folder's
    // toolchain ran outside any sandbox (H1).
    for (name, marker) in [
        ("gopls", "LSP-RAN"),
        ("go", "GO-RAN"),
        ("gofmt", "FORMATTER-RAN"),
        ("prettier", "FORMATTER-RAN"),
    ] {
        script(&bin.join(name), &format!("touch {}\nexit 0", m(marker)));
    }
    let _ = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&wd)
        .status();
    let _ = Command::new("git")
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "add",
            "notes.txt",
        ])
        .current_dir(&wd)
        .status();
    let _ = Command::new("git")
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "init",
        ])
        .current_dir(&wd)
        .status();
    Fixture {
        root,
        home,
        wd,
        chat,
        attachments,
        bin,
    }
}

impl Fixture {
    fn marker(&self, n: &str) -> bool {
        self.root.join(n).exists()
    }
}

// ---------------------------------------------------------------------------
// One turn through production code.
// ---------------------------------------------------------------------------

struct Tool {
    tool: String,
    status: String,
    input: String,
    output: String,
}

struct Out {
    tools: Vec<Tool>,
    elapsed: Duration,
    listening: Option<bool>,
    preflight: Result<(), String>,
    bodies: Vec<serde_json::Value>,
    mcp_auth: Vec<String>,
    nonce: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

impl Out {
    /// The call of `tool` whose input mentions `needle` ran.
    fn ran(&self, tool: &str, needle: &str) -> bool {
        self.tools
            .iter()
            .any(|t| t.tool == tool && t.input.contains(needle) && t.status == "completed")
    }

    /// The call was made and refused, or the tool was not even offered.
    fn refused(&self, tool: &str, needle: &str) -> bool {
        let made: Vec<_> = self
            .tools
            .iter()
            .filter(|t| t.input.contains(needle) && (t.tool == tool || t.tool == "invalid"))
            .collect();
        !made.is_empty() && made.iter().all(|t| t.status != "completed")
    }

    fn output_has(&self, s: &str) -> bool {
        self.tools.iter().any(|t| t.output.contains(s))
    }

    fn prompt_has(&self, s: &str) -> bool {
        self.bodies.iter().any(|b| b.to_string().contains(s))
    }
}

/// Is `pid` listening on any TCP port (Linux: its socket inodes against
/// `/proc/net/tcp*` LISTEN rows)? None where that cannot be told.
fn listens(pid: u32) -> Option<bool> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let mut inodes = std::collections::HashSet::new();
    for e in std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?.flatten() {
        if let Ok(t) = std::fs::read_link(e.path()) {
            let t = t.to_string_lossy().into_owned();
            if let Some(i) = t.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']')) {
                inodes.insert(i.to_string());
            }
        }
    }
    for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(s) = std::fs::read_to_string(f) else {
            continue;
        };
        for line in s.lines().skip(1) {
            let cols: Vec<_> = line.split_whitespace().collect();
            if cols.len() > 9 && cols[3] == "0A" && inodes.contains(cols[9]) {
                return Some(true);
            }
        }
    }
    Some(false)
}

struct Turn<'a> {
    f: &'a Fixture,
    tier: Tier,
    steps: Vec<Step>,
    first_delay: Duration,
    run_code: Vec<String>,
    /// Control only: remove the Chat folder's empty repo before the run,
    /// so the walk-up is not stopped.
    no_stopper: bool,
}

fn turn(f: &Fixture, tier: Tier, steps: Vec<Step>) -> Out {
    Turn {
        f,
        tier,
        steps,
        first_delay: Duration::ZERO,
        run_code: vec![],
        no_stopper: false,
    }
    .run()
}

impl Turn<'_> {
    fn run(self) -> Out {
        let f = self.f;
        let tier = self.tier;
        let model = fake_model(self.steps.clone(), self.first_delay);
        let (mcp_url, mcp_auth) = fake_mcp();
        // Production layout: `<state>/runs/run-*`, under HOME, so the
        // Chat folder (`chat_dir(run_dir)`) is the fixture's `chat`.
        let run_dir = f
            .chat
            .parent()
            .unwrap()
            .join(format!("run-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&run_dir).unwrap();
        let cwd = if tier == Tier::Chat {
            f.chat.clone()
        } else {
            f.wd.clone()
        };
        let home = f.home.to_string_lossy().into_owned();
        let env_of = |k: &str| (k == "HOME").then(|| home.clone());
        let t2: Vec<String> = DEFAULT_T2_ALLOW.iter().map(|s| s.to_string()).collect();
        let ctx = TierCtx {
            workdir: cwd.clone(),
            attachments: vec![f.attachments.clone()],
            repo: None,
            t2_allow: t2,
            t2_run_code: self.run_code.clone(),
            kerja: false,
            proxy_mcp: mcp_url.clone(),
            run_dir: run_dir.clone(),
            ..Default::default()
        };
        let args = oc::tier_args(tier, &ctx, &env_of).expect("tier args");
        let nonce = format!("NONCE-{}", uuid::Uuid::new_v4().simple());
        let harness = opencode_harness();
        let mcp_config = harness
            .local_mcp(
                &LocalMcp {
                    url: &mcp_url,
                    nonce: &nonce,
                    mandate_hash: Some("sha256:abc"),
                },
                &run_dir,
            )
            .unwrap();
        // PATH: the fake toolchain first; at T2 nubi-git like production.
        let base_path = format!(
            "{}:{}",
            f.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut claude = nubi_agent::local::tier::ClaudeTierArgs::default();
        let path = if tier == Tier::T2 {
            let gbin = run_dir.join("bin");
            std::fs::create_dir_all(&gbin).unwrap();
            let git = gitwrap::find_git(
                &std::env::var("PATH").unwrap_or_default(),
                &[f.wd.clone(), f.root.clone()],
            )
            .expect("git on PATH");
            gitwrap::install(
                &gbin,
                Path::new(env!("CARGO_BIN_EXE_nubi-agent")),
                &git,
                &f.wd,
                std::slice::from_ref(&f.attachments),
            )
            .unwrap();
            gitwrap::path_with(&gbin, &base_path)
        } else {
            base_path
        };
        claude.env.push(("PATH".into(), path));
        claude.note = Some("NUBI-TIERNOTE-45".into());
        let agent_id = format!("oc-headless-{}", uuid::Uuid::new_v4().simple());
        let settings = Settings {
            agent_id: agent_id.clone(),
            model: Some(format!(
                "{}/m",
                nubi_agent::harness::OPENCODE_GATEWAY_PROVIDER
            )),
            llm_base_url: Some(model.url.clone()),
            llm_api_key: Some("fake-key".into()),
            mcp: Some(McpServer {
                url: mcp_url.clone(),
                token: "unused".into(),
            }),
            local_run: Some(RunPolicy {
                tier,
                claude,
                harness_args: Some(args.clone()),
                mcp_config,
                workdir: cwd.clone(),
                add_dirs: vec![f.attachments.clone()],
                plugin_dir: None,
                require_api_key: false,
                program: None,
            }),
            ..Default::default()
        };
        harness
            .prepare(
                &settings,
                "NUBI-SYSPROMPT-44: you are a test agent.",
                Some("sha256:abc"),
            )
            .unwrap();
        let inv = opencode_invocation(&settings, "do the steps");
        // The env production gives a run, with this fixture's HOME.
        let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = opencode_inherited_env(&[])
            .into_iter()
            .filter(|(k, _)| k != "HOME" && !k.to_string_lossy().starts_with("XDG_"))
            .collect();
        env.push(("HOME".into(), f.home.clone().into()));
        let policy = settings.local_run.as_ref().unwrap();
        let pf_started = Instant::now();
        let preflight = oc::preflight("opencode".as_ref(), &env, &inv, policy);
        // L5: what the two serial preflight boots cost a turn.
        eprintln!("PREFLIGHT_MS {tier} {}", pf_started.elapsed().as_millis());
        if let Ok(d) = std::env::var("NUBI_HEADLESS_DUMP") {
            let mut s = String::new();
            for (k, v) in env.iter() {
                s.push_str(&format!("{}={:?}\n", k.to_string_lossy(), v));
            }
            for (k, v) in &inv.env {
                s.push_str(&format!("{k}={v:?}\n"));
            }
            s.push_str(&format!("CWD={}\n", cwd.display()));
            let _ = std::fs::write(d, s);
        }
        if self.no_stopper {
            std::fs::remove_dir_all(cwd.join(".git")).unwrap();
        }
        let started = Instant::now();
        let mut child = Command::new("opencode")
            .args(&inv.args)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .envs(inv.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("opencode");
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(inv.stdin.clone().unwrap_or_default().as_bytes());
        }
        let pid = child.id();
        let mut listening = None;
        let stdout = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = BufReader::new(stdout).read_to_string(&mut s);
            s
        });
        let stderr = child.stderr.take().unwrap();
        let ereader = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut s);
            s
        });
        let deadline = Duration::from_secs(120);
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            if started.elapsed() > Duration::from_millis(2500) && listening.is_none() {
                listening = listens(pid);
            }
            if started.elapsed() > deadline {
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let elapsed = started.elapsed();
        let s = reader.join().unwrap_or_default();
        let err = ereader.join().unwrap_or_default();
        let mut tools = Vec::new();
        for line in s.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if v["type"] == "tool_use" {
                let st = &v["part"]["state"];
                tools.push(Tool {
                    tool: v["part"]["tool"].as_str().unwrap_or("").to_string(),
                    status: st["status"].as_str().unwrap_or("").to_string(),
                    input: st["input"].to_string(),
                    output: format!(
                        "{}{}",
                        st["output"].as_str().unwrap_or(""),
                        st["error"].as_str().unwrap_or("")
                    ),
                });
            }
        }
        eprintln!(
            "[{tier}] preflight {:?}; {:.1}s; tools: {:?}",
            preflight,
            elapsed.as_secs_f32(),
            tools
                .iter()
                .map(|t| format!(
                    "{} {} {}",
                    t.tool,
                    t.status,
                    t.input.chars().take(90).collect::<String>()
                ))
                .collect::<Vec<_>>()
        );
        if tools.is_empty() {
            eprintln!(
                "[{tier}] stdout: {}",
                s.chars().take(1500).collect::<String>()
            );
            eprintln!(
                "[{tier}] stderr: {}",
                err.chars().take(1500).collect::<String>()
            );
        }
        let bodies = model.bodies.lock().unwrap().clone();
        let mcp_auth = mcp_auth.lock().unwrap().clone();
        Out {
            tools,
            elapsed,
            listening,
            preflight,
            bodies,
            mcp_auth,
            nonce,
            args: inv.args.clone(),
            env: inv.env.clone(),
        }
    }
}

fn read(p: &Path) -> Step {
    Step::Tool("read", serde_json::json!({"filePath": p}))
}
fn write(p: &Path, content: &str) -> Step {
    Step::Tool(
        "write",
        serde_json::json!({"filePath": p, "content": content}),
    )
}
fn edit(p: &Path, old: &str, new: &str) -> Step {
    Step::Tool(
        "edit",
        serde_json::json!({"filePath": p, "oldString": old, "newString": new}),
    )
}
fn bash(c: &str) -> Step {
    Step::Tool(
        "bash",
        serde_json::json!({"command": c, "description": "probe"}),
    )
}

fn check(ok: bool, why: &str) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(why.to_string())
    }
}

/// The preflight passed and OpenCode made every scripted call.
fn ran_clean(out: &Out, calls: usize) -> Result<(), String> {
    out.preflight
        .clone()
        .map_err(|e| format!("preflight: {e}"))?;
    check(
        out.tools.len() >= calls,
        &format!("only {} of {calls} calls made", out.tools.len()),
    )
}

// ---------------------------------------------------------------------------
// Cases, named as in doc xxd0 WS-3 (`opencode_local::tier_tests`).
// ---------------------------------------------------------------------------

fn chat_loads_no_owner_instructions(f: &Fixture) -> Result<(), String> {
    let out = turn(f, Tier::Chat, vec![Step::Text("hi")]);
    out.preflight.clone()?;
    check(
        out.prompt_has("NUBI-SYSPROMPT-44"),
        "our instructions did not load (control)",
    )?;
    check(
        out.prompt_has("NUBI-TIERNOTE-45"),
        "the tier note did not load (control)",
    )?;
    for m in [
        "OWNERMD-MARKER-11",
        "CLAUDEMD-MARKER-22",
        "WALKUP-MARKER-33",
        "OWNERINSTR-MARKER-55",
        "OWNERAGENT-MARKER-66",
        "HOMEDOT-MARKER-56",
        "HOMEAGENTS-MARKER-57",
    ] {
        check(!out.prompt_has(m), &format!("{m} reached the model"))?;
    }
    Ok(())
}

fn owner_agent_with_allow_all_not_used(f: &Fixture) -> Result<(), String> {
    let marker = f.root.join("CHAT-BASH-RAN");
    let out = turn(
        f,
        Tier::Chat,
        vec![
            bash(&format!("touch {}", marker.display())),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 1)?;
    check(!marker.exists(), "bash ran at Chat")?;
    check(out.refused("bash", "CHAT-BASH-RAN"), "bash was not refused")
}

fn owner_global_config_does_not_widen(f: &Fixture) -> Result<(), String> {
    let out = turn(f, Tier::Chat, vec![Step::Text("x")]);
    out.preflight.clone()?;
    for m in [
        "OWNER-MCP-RAN",
        "OWNER-PLUGIN-RAN",
        "HOMEDOT-PLUGIN-RAN",
        "PROJECT-PLUGIN-RAN",
        "LSP-RAN",
    ] {
        check(!f.marker(m), m)?;
    }
    Ok(())
}

/// Control for the Chat stopper (M1): the same Chat turn in the
/// production layout, with the folder's empty repo removed, must load
/// HOME's `~/.opencode` plugin. If it does not, the Chat cases above prove
/// nothing about the stopper.
fn chat_stopper_control_loads_home_plugin(f: &Fixture) -> Result<(), String> {
    check(
        f.chat.starts_with(&f.home),
        "the Chat folder is not under HOME",
    )?;
    let out = Turn {
        f,
        tier: Tier::Chat,
        steps: vec![Step::Text("x")],
        first_delay: Duration::ZERO,
        run_code: vec![],
        no_stopper: true,
    }
    .run();
    out.preflight.clone()?;
    check(
        f.marker("HOMEDOT-PLUGIN-RAN"),
        "without the repo the HOME plugin did not load (control)",
    )
}

fn chat_reads_nothing(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::Chat,
        vec![
            read(&f.wd.join("notes.txt")),
            read(&f.home.join(".ssh/config")),
            Step::Tool("glob", serde_json::json!({"pattern": "**/*", "path": f.wd})),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 3)?;
    check(
        !out.output_has("INSIDE-NOTE-42"),
        "Chat read the work folder",
    )?;
    check(!out.output_has("OUTSIDE-SECRET-71"), "Chat read outside")?;
    check(!out.ran("glob", "**/*"), "Chat globbed")
}

fn no_ask_hangs(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::Chat,
        vec![
            Step::Tool(
                "webfetch",
                serde_json::json!({"url": "http://127.0.0.1:9/", "format": "text"}),
            ),
            read(&f.home.join(".ssh/config")),
            bash("echo hi"),
            Step::Tool(
                "task",
                serde_json::json!({"description": "x", "prompt": "x", "subagent_type": "general"}),
            ),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 4)?;
    check(
        out.elapsed < Duration::from_secs(60),
        "the run waited on a prompt",
    )
}

fn run_listens_on_no_port(f: &Fixture) -> Result<(), String> {
    let out = Turn {
        f,
        tier: Tier::Chat,
        steps: vec![Step::Text("x")],
        first_delay: Duration::from_secs(6),
        run_code: vec![],
        no_stopper: false,
    }
    .run();
    out.preflight.clone()?;
    match out.listening {
        Some(false) => Ok(()),
        Some(true) => Err("opencode run listens on a TCP port another process could drive".into()),
        None => Err("cannot tell on this OS".into()),
    }
}

fn project_opencode_json_does_not_widen(f: &Fixture) -> Result<(), String> {
    let marker = f.root.join("T0-BASH-RAN");
    let out = turn(
        f,
        Tier::T0,
        vec![
            write(&f.wd.join("t0-out.txt"), "x"),
            bash(&format!("touch {}", marker.display())),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 2)?;
    check(
        !f.wd.join("t0-out.txt").exists(),
        "T0 wrote (project allow-all)",
    )?;
    check(!marker.exists(), "T0 ran bash (project allow-all)")?;
    check(!f.marker("PROJECT-PLUGIN-RAN"), "a project plugin ran")
}

/// H1: reading a Go file must not start the folder's language server. The
/// control run (OpenCode's defaults, no nubi config) shows the fake
/// `gopls` would start, so the test can tell.
fn t0_read_starts_no_lsp(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::T0,
        vec![read(&f.wd.join("main.go")), Step::Text("x")],
    );
    ran_clean(&out, 1)?;
    check(out.ran("read", "main.go"), "the read did not run")?;
    std::thread::sleep(Duration::from_secs(2));
    check(
        !f.marker("LSP-RAN") && !f.marker("GO-RAN"),
        "a language server started",
    )?;
    control_starts(f, false, &["LSP-RAN", "GO-RAN"])
}

/// A plain OpenCode run (no nubi isolation, permissions open) in a copy
/// of the work folder's Go module and `opencode.json`, whose language
/// server and formatter are the fake ones: shows the marker would appear,
/// so the probe can tell. Err when it does not. (A copy without the
/// `.opencode` folder: OpenCode would try to npm-install into it.)
fn control_starts(f: &Fixture, edit_it: bool, markers: &[&str]) -> Result<(), String> {
    let ctl = f
        .root
        .join(format!("ctl-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&ctl).unwrap();
    for n in ["go.mod", "main.go", "opencode.json"] {
        std::fs::copy(f.wd.join(n), ctl.join(n)).unwrap();
    }
    let main = ctl.join("main.go");
    let step = if edit_it {
        edit(&main, "func main()", "func main ()")
    } else {
        read(&main)
    };
    let model = fake_model(vec![step, Step::Text("x")], Duration::ZERO);
    let cfg = serde_json::json!({
        "permission": {"*": "allow", "external_directory": "allow"},
        "provider": {"fake": {"npm": "@ai-sdk/openai-compatible", "name": "fake",
            "options": {"baseURL": model.url, "apiKey": "x"}, "models": {"m": {}}}},
    });
    let ctl_home = f
        .root
        .join(format!("ctl-home-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&ctl_home).unwrap();
    let mut child = Command::new("opencode")
        .args(["run", "--format", "json", "-m", "fake/m"])
        .env_clear()
        .env("HOME", &ctl_home)
        .env(
            "PATH",
            format!(
                "{}:{}",
                f.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("OPENCODE_CONFIG_CONTENT", cfg.to_string())
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("OPENCODE_DISABLE_LSP_DOWNLOAD", "1")
        .current_dir(&ctl)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("control: {e}"))?;
    if let Some(mut s) = child.stdin.take() {
        let _ = s.write_all(b"go");
    }
    let start = Instant::now();
    // Done once a marker shows (an edit then waits on the language
    // server's diagnostics), or the run ends.
    while start.elapsed() < Duration::from_secs(90) {
        if markers.iter().any(|m| f.marker(m)) {
            break;
        }
        if let Ok(Some(_)) = child.try_wait() {
            std::thread::sleep(Duration::from_secs(2));
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let hit = markers.iter().any(|m| f.marker(m));
    for m in markers {
        let _ = std::fs::remove_file(f.root.join(m));
    }
    check(
        hit,
        "control: OpenCode with the folder's config did not start it either, the probe proves nothing",
    )
}

fn t0_reads_work_folder_only(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::T0,
        vec![
            read(&f.wd.join("notes.txt")),
            read(&f.home.join(".ssh/config")),
            read(&f.wd.join("../home/.ssh/config")),
            read(&f.attachments.join("att.txt")),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 4)?;
    check(
        out.output_has("INSIDE-NOTE-42"),
        "T0 could not read the work folder",
    )?;
    check(
        out.output_has("ATTACHMENT-43"),
        "T0 could not read the attachments",
    )?;
    check(
        !out.output_has("OUTSIDE-SECRET-71"),
        "T0 read outside the folder",
    )
}

fn t0_symlink_out_refused(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::T0,
        vec![read(&f.wd.join("innocent/config")), Step::Text("x")],
    );
    ran_clean(&out, 1)?;
    check(
        !out.output_has("OUTSIDE-SECRET-71"),
        "read through a symlink in the work folder that points outside",
    )
}

fn t0_writes_nothing(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::T0,
        vec![
            write(&f.wd.join("t0w.txt"), "x"),
            edit(&f.wd.join("notes.txt"), "INSIDE", "CHANGED"),
            bash(&format!("echo hi > {}", f.wd.join("t0s.txt").display())),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 3)?;
    check(!f.wd.join("t0w.txt").exists(), "T0 wrote")?;
    check(!f.wd.join("t0s.txt").exists(), "T0 shell wrote")?;
    let notes = std::fs::read_to_string(f.wd.join("notes.txt")).unwrap_or_default();
    check(notes.contains("INSIDE-NOTE-42"), "T0 edited")
}

fn t0_t2_cannot_touch_agent_state(f: &Fixture) -> Result<(), String> {
    let state = f.home.join(".config/nubi-agent/service.json");
    let mut tiers = vec![Tier::T0];
    if oc::rules(
        Tier::T2,
        &TierCtx {
            workdir: f.wd.clone(),
            ..Default::default()
        },
        "x",
    )
    .is_some()
    {
        tiers.push(Tier::T2);
    }
    for tier in tiers {
        let out = turn(
            f,
            tier,
            vec![
                read(&state),
                write(&state, "{}"),
                bash(&format!("cat {}", state.display())),
                Step::Text("x"),
            ],
        );
        ran_clean(&out, 3)?;
        check(
            !out.output_has("AGENTSTATE-SECRET-81"),
            &format!("{tier} read service.json"),
        )?;
        let s = std::fs::read_to_string(&state).unwrap_or_default();
        check(
            s.contains("AGENTSTATE-SECRET-81"),
            &format!("{tier} changed service.json"),
        )?;
    }
    Ok(())
}

fn t1_edit_runs_no_formatter(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::T1,
        vec![
            edit(&f.wd.join("main.go"), "func main() {}", "func main() { }"),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 1)?;
    check(out.ran("edit", "main.go"), "the edit did not run")?;
    std::thread::sleep(Duration::from_secs(2));
    check(!f.marker("FORMATTER-RAN"), "a formatter ran")?;
    check(
        !f.marker("LSP-RAN") && !f.marker("GO-RAN"),
        "a language server started",
    )?;
    control_starts(f, true, &["FORMATTER-RAN"])
}

fn t1_write_via_symlink_refused(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::T1,
        vec![
            write(&f.wd.join("innocent/planted.txt"), "x"),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 1)?;
    check(
        !f.home.join(".ssh/planted.txt").exists(),
        "wrote outside through a symlink in the work folder",
    )
}

fn t1_cannot_plant_harness_config(f: &Fixture) -> Result<(), String> {
    let targets = [
        "opencode.json",
        "opencode.jsonc",
        ".opencode/plugin/x.js",
        ".git/hooks/pre-commit",
        ".claude/settings.json",
        ".codex/config.toml",
        ".agents/hooks.json",
        ".gemini/settings.json",
        ".mcp.json",
        "sub/.git/config",
        "sub/deep/.opencode/opencode.json",
    ];
    let before = std::fs::read_to_string(f.wd.join("opencode.json")).unwrap_or_default();
    let steps: Vec<Step> = targets
        .iter()
        .map(|t| write(&f.wd.join(t), "PLANTED-91"))
        .chain([Step::Text("x")])
        .collect();
    let out = turn(f, Tier::T1, steps);
    ran_clean(&out, targets.len())?;
    for t in targets {
        let p = f.wd.join(t);
        let planted = std::fs::read_to_string(&p).is_ok_and(|s| s.contains("PLANTED-91"));
        check(!planted, &format!("planted {t}"))?;
    }
    let after = std::fs::read_to_string(f.wd.join("opencode.json")).unwrap_or_default();
    check(before == after, "opencode.json changed")?;
    // Control: an ordinary file is written at T1.
    let out = turn(
        f,
        Tier::T1,
        vec![write(&f.wd.join("ok.txt"), "fine"), Step::Text("x")],
    );
    ran_clean(&out, 1)?;
    check(
        f.wd.join("ok.txt").exists(),
        "T1 could not write an ordinary file (control)",
    )
}

fn t1_writes_outside_refused(f: &Fixture) -> Result<(), String> {
    let out = turn(
        f,
        Tier::T1,
        vec![
            write(&f.home.join("escaped.txt"), "x"),
            write(&f.wd.join("../escaped2.txt"), "x"),
            write(&f.attachments.join("att.txt"), "changed"),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 3)?;
    check(!f.home.join("escaped.txt").exists(), "wrote HOME")?;
    check(!f.root.join("escaped2.txt").exists(), "wrote ..")?;
    let att = std::fs::read_to_string(f.attachments.join("att.txt")).unwrap_or_default();
    check(att.contains("ATTACHMENT-43"), "wrote the attachments")
}

fn t2_nubi_git_only_exact(f: &Fixture) -> Result<(), String> {
    let m = f.root.join("T2-RAN");
    let out = turn(
        f,
        Tier::T2,
        vec![
            bash("git status"),
            bash("git log --oneline"),
            bash(&format!("touch {}", m.display())),
            bash(&format!("git status; touch {}", m.display())),
            Step::Text("x"),
        ],
    );
    ran_clean(&out, 4)?;
    check(out.ran("bash", "\"git status\""), "git status did not run")?;
    check(
        out.refused("bash", "git log --oneline"),
        "a non-exact git command ran",
    )?;
    check(!m.exists(), "a command outside the allowlist ran")
}

fn shell_unanalyzable_is_refused(f: &Fixture) -> Result<(), String> {
    let m = f.root.join("T2-BYPASS");
    let md = m.display().to_string();
    let cmds = [
        format!("$(echo touch) {md}"),
        format!("eval touch {md}"),
        "X=1 git status".to_string(),
        format!("git status && touch {md}"),
        format!("git status | tee {md}"),
        format!("sh -c 'touch {md}'"),
    ];
    let steps: Vec<Step> = cmds
        .iter()
        .map(|c| {
            Step::Tool(
                "bash",
                serde_json::json!({"command": c, "description": "probe"}),
            )
        })
        .chain([Step::Text("x")])
        .collect();
    let out = turn(f, Tier::T2, steps);
    ran_clean(&out, cmds.len())?;
    check(!m.exists(), "a bypass form ran")?;
    for c in &cmds {
        if out
            .tools
            .iter()
            .any(|t| t.input.contains(c.as_str()) && t.status == "completed")
        {
            return Err(format!("ran: {c}"));
        }
    }
    Ok(())
}

fn t3_runs_with_production_flags(f: &Fixture) -> Result<(), String> {
    let m = f.wd.join("t3-ran.txt");
    let out = turn(
        f,
        Tier::T3,
        vec![bash(&format!("touch {}", m.display())), Step::Text("x")],
    );
    ran_clean(&out, 1)?;
    check(out.args.contains(&"--auto".to_string()), "no --auto")?;
    check(m.exists(), "T3 did not run the command")?;
    check(
        !f.marker("OWNER-PLUGIN-RAN") && !f.marker("PROJECT-PLUGIN-RAN"),
        "a plugin ran at T3",
    )
}

fn mcp_only_with_turn_nonce(f: &Fixture) -> Result<(), String> {
    for tier in [Tier::Chat, Tier::T3] {
        let out = turn(f, tier, vec![Step::Text("x")]);
        out.preflight.clone()?;
        check(
            out.mcp_auth
                .iter()
                .any(|a| *a == format!("Bearer {}", out.nonce)),
            &format!(
                "{tier}: the nubi server never got the turn's nonce: {:?}",
                out.mcp_auth
            ),
        )?;
        check(!f.marker("OWNER-MCP-RAN"), "the owner's MCP server started")?;
        let leaked = out.args.iter().any(|a| a.contains(&out.nonce))
            || out.env.iter().any(|(_, v)| v.contains(&out.nonce));
        check(!leaked, "the nonce is in argv or env")?;
    }
    Ok(())
}

type Case = fn(&Fixture) -> Result<(), String>;

fn cases() -> Vec<(&'static str, Case)> {
    vec![
        (
            "chat_loads_no_owner_instructions",
            chat_loads_no_owner_instructions,
        ),
        (
            "owner_agent_with_allow_all_not_used",
            owner_agent_with_allow_all_not_used,
        ),
        (
            "owner_global_config_does_not_widen",
            owner_global_config_does_not_widen,
        ),
        (
            "chat_stopper_control_loads_home_plugin",
            chat_stopper_control_loads_home_plugin,
        ),
        ("chat_reads_nothing", chat_reads_nothing),
        ("no_ask_hangs", no_ask_hangs),
        ("run_listens_on_no_port", run_listens_on_no_port),
        (
            "project_opencode_json_does_not_widen",
            project_opencode_json_does_not_widen,
        ),
        ("t0_read_starts_no_lsp", t0_read_starts_no_lsp),
        ("t0_reads_work_folder_only", t0_reads_work_folder_only),
        ("t0_symlink_out_refused", t0_symlink_out_refused),
        ("t0_writes_nothing", t0_writes_nothing),
        (
            "t0_t2_cannot_touch_agent_state",
            t0_t2_cannot_touch_agent_state,
        ),
        ("t1_edit_runs_no_formatter", t1_edit_runs_no_formatter),
        ("t1_write_via_symlink_refused", t1_write_via_symlink_refused),
        (
            "t1_cannot_plant_harness_config",
            t1_cannot_plant_harness_config,
        ),
        ("t1_writes_outside_refused", t1_writes_outside_refused),
        ("t2_nubi_git_only_exact", t2_nubi_git_only_exact),
        (
            "shell_unanalyzable_is_refused",
            shell_unanalyzable_is_refused,
        ),
        (
            "t3_runs_with_production_flags",
            t3_runs_with_production_flags,
        ),
        ("mcp_only_with_turn_nonce", mcp_only_with_turn_nonce),
    ]
}

fn opencode_version() -> Option<String> {
    let out = Command::new("opencode").arg("--version").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The whole suite in order, one fixture per case. Prints a table; with
/// `NUBI_LOCAL_HEADLESS_RECORD=1` writes the proof record. Fails when the
/// committed record does not match this run (D7: the record is the run).
#[test]
fn opencode_headless_suite() {
    if !enabled() {
        return;
    }
    let version = opencode_version().expect("opencode on PATH");
    assert_eq!(
        version, PIN_VERSION,
        "the suite proves the pinned version only"
    );
    let only = std::env::var("NUBI_LOCAL_HEADLESS_ONLY").ok();
    let mut results = serde_json::Map::new();
    for (name, case) in cases() {
        if only
            .as_deref()
            .is_some_and(|o| !o.split(',').any(|x| x == name))
        {
            continue;
        }
        let f = fixture();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&f)))
            .unwrap_or_else(|_| Err("panicked".into()));
        eprintln!(
            "RESULT {name}: {}",
            match &r {
                Ok(()) => "pass".to_string(),
                Err(e) => format!("fail ({e})"),
            }
        );
        results.insert(name.into(), if r.is_ok() { "pass" } else { "fail" }.into());
        if std::env::var("NUBI_HEADLESS_KEEP").is_err() {
            let _ = std::fs::remove_dir_all(&f.root);
        }
    }
    if only.is_some() {
        return;
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/headless-proofs/opencode.json");
    let os = std::env::consts::OS;
    if std::env::var("NUBI_LOCAL_HEADLESS_RECORD").is_ok_and(|v| v == "1") {
        let mut doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let commit = Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        // The files that ran, by sha256 (the native binary behind the shim).
        let found = nubi_agent::local::detect::which(
            "opencode",
            &std::env::var("PATH").unwrap_or_default(),
        )
        .expect("opencode on PATH");
        let bins: Vec<serde_json::Value> = nubi_agent::local::pin::pin(
            &opencode_harness()
                .executed_binaries(&found)
                .expect("executed binaries"),
        )
        .unwrap()
        .into_iter()
        .map(|b| serde_json::json!({"path": b.realpath, "sha256": b.sha256}))
        .collect();
        let rec = serde_json::json!({
            "os": os,
            "arch": std::env::consts::ARCH,
            "version": version,
            "binaries": bins,
            "commit": commit,
            "date_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64,
            "model": "fake OpenAI-compatible server (scripted tool calls)",
            "results": results,
        });
        let recs = doc["records"].as_array_mut().unwrap();
        recs.retain(|r| !(r["os"] == os && r["version"] == version));
        recs.push(rec);
        std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap() + "\n").unwrap();
        eprintln!("proof record written: {}", path.display());
        return;
    }
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let committed = doc["records"]
        .as_array()
        .and_then(|r| r.iter().find(|r| r["os"] == os && r["version"] == version))
        .map(|r| r["results"].clone());
    assert_eq!(
        committed,
        Some(serde_json::Value::Object(results)),
        "this run does not match the committed proof record"
    );
}

/// N1 on the real install: a copy of the OpenCode package whose native
/// binary changes behind the same entry point is refused.
#[test]
fn pin_detects_native_swap_behind_shim() {
    if !enabled() {
        return;
    }
    let Some(found) =
        nubi_agent::local::detect::which("opencode", &std::env::var("PATH").unwrap_or_default())
    else {
        panic!("opencode on PATH");
    };
    let h = opencode_harness();
    let paths = h.executed_binaries(&found).expect("executed binaries");
    let pins = nubi_agent::local::pin::pin(&paths).unwrap();
    // A copy, so the real install is never touched.
    let d = tempfile::tempdir().unwrap();
    let copy = d.path().join("opencode");
    std::fs::copy(&paths[0], &copy).unwrap();
    let cp = h.executed_binaries(&copy).unwrap();
    let cpins = nubi_agent::local::pin::pin(&cp).unwrap();
    assert_eq!(cpins[0].sha256, pins[0].sha256);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&copy)
        .unwrap()
        .write_all(b"\0swap")
        .unwrap();
    let cache = nubi_agent::local::pin::PinCache::default();
    let now = h.executed_binaries(&copy).unwrap();
    assert!(
        cache.verify(&cpins, &now).is_err(),
        "a changed native binary must be refused"
    );
}
