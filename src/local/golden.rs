//! K-MULTIHARNESS WS-1 golden test: a local agent's Claude Code invocation
//! (argv, env and its nonce MCP config) for every tier, compared with
//! `tests/fixtures/local_claude_golden.json`. The fixture was written by
//! this same test on `main` @ acd2c8f, before the `Harness::tier_args`
//! refactor (`NUBI_GOLDEN_WRITE=1`): any byte that moves fails it.

use std::path::Path;

use serde_json::{json, Value};

use super::config::ServiceConfig;
use super::policy::LocalAgent;
use crate::mock_engine::{MockEngine, MockState};
use crate::nubi::NubiClient;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/local_claude_golden.json"
);

/// Temp dirs, the proxy port, the nonce and the run folder's random name
/// change on every run: replaced by placeholders, nothing else.
fn normalise(s: &str, subs: &[(String, &str)]) -> String {
    let mut out = s.to_string();
    for (from, to) in subs {
        if !from.is_empty() {
            out = out.replace(from.as_str(), to);
        }
    }
    // run-<16 hex>
    let mut res = String::new();
    let mut rest = out.as_str();
    while let Some(i) = rest.find("run-") {
        res.push_str(&rest[..i + 4]);
        let tail = &rest[i + 4..];
        let hex = tail
            .chars()
            .take(16)
            .take_while(|c| c.is_ascii_hexdigit())
            .count();
        if hex == 16 {
            res.push_str("<RUN>");
            rest = &tail[16..];
        } else {
            rest = tail;
        }
    }
    res.push_str(rest);
    res
}

#[tokio::test]
async fn claude_local_invocation_is_byte_identical_for_every_tier() {
    let dir = std::env::temp_dir().join(format!("nubi-golden-{}", uuid::Uuid::new_v4()));
    let work = dir.join("proj");
    std::fs::create_dir_all(work.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("att")).unwrap();
    std::fs::create_dir_all(dir.join("plugin")).unwrap();
    let state = MockState {
        local_settings: Some(json!({"owner_user_id": "o", "tier": "T0"})),
        ..Default::default()
    };
    let engine = MockEngine::start(state).await;
    engine.state().room_details.insert(
        "dmroom".into(),
        json!({"members": [{"agent_id": "a"}, {"agent_id": "o"}],
               "meta": {"id": "dmroom", "is_public": false, "kind": {"type": "dm"}}}),
    );
    engine.state().room_details.insert(
        "general".into(),
        json!({"team_id": "default", "members": [],
               "meta": {"id": "general", "is_public": true, "kind": {"type": "group"}}}),
    );
    // From JSON so the same test builds before and after the refactor
    let cfg: ServiceConfig = serde_json::from_value(json!({
        "version": super::config::CONFIG_VERSION,
        "name": "golden",
        "agent_id": "a",
        "owner": "o",
        "url": engine.url,
        "harness": "claude",
        "harness_path": "/usr/bin/claude",
        "path_env": "/usr/bin:/bin",
        "max_tier": "T3",
        "workdirs": [{"id": "w", "label": "proj", "path": work}],
        "t2_allow": super::tier::DEFAULT_T2_ALLOW,
        "t2_run_code": ["npm test"],
        "secret_backend": "file",
    }))
    .unwrap();
    let proxy = super::proxy::Proxy::start("http://127.0.0.1:9/mcp", "t")
        .await
        .unwrap();
    let proxy_url = proxy.url();
    let local = LocalAgent::new(
        cfg,
        "a".into(),
        "o".into(),
        true,
        proxy,
        NubiClient::new(&engine.url, "t", "s", "a"),
        dir.join("runs"),
        Some(dir.join("plugin")),
        Some(dir.join("att")),
    )
    .without_reload();
    let base = dir.join("base.json");
    std::fs::write(
        &base,
        json!({"mcpServers": {"nubi": {"headers": {"X-Nubi-Mandate-Hash": "sha256:abc"}}}})
            .to_string(),
    )
    .unwrap();
    let exe = std::env::current_exe().unwrap();

    let mut got = serde_json::Map::new();
    engine.state().room_details.insert(
        "work-a".into(),
        super::intake::test_work("work-a", "a", "o"),
    );
    let owner = |tier: &str| json!({"owner_user_id": "o", "tier": tier});
    // A member's approved Work (K-LOCALCOLLAB): its own tier, no run-code
    // even at T2 (durian rv-ws1 L5)
    let kerja = |work_tier: &str| {
        json!({"owner_user_id": "o", "tier": "T3", "work_tier": work_tier,
               "intake_enabled": true, "intake_available": true, "intake_effective": true})
    };
    for (label, remote, room, mandate) in [
        ("Chat", owner("T3"), "general", None),
        ("T0", owner("T0"), "dmroom", None),
        ("T1", owner("T1"), "dmroom", None),
        ("T2", owner("T2"), "dmroom", None),
        ("T3", owner("T3"), "dmroom", None),
        (
            "Kerja T1",
            kerja("T1"),
            "work-a",
            Some(super::intake::TEST_MANDATE),
        ),
        (
            "Kerja T2",
            kerja("T2"),
            "work-a",
            Some(super::intake::TEST_MANDATE),
        ),
    ] {
        engine.state().local_settings = Some(remote);
        let turn = local.begin_turn(room, &base, mandate).await.unwrap();
        let mcp = std::fs::read_to_string(&turn.policy.mcp_config).unwrap();
        let nonce = serde_json::from_str::<Value>(&mcp).unwrap()["mcpServers"]["nubi"]["headers"]
            ["Authorization"]
            .as_str()
            .unwrap()
            .trim_start_matches("Bearer ")
            .to_string();
        let settings = crate::harness::Settings {
            agent_id: "a".into(),
            mcp: Some(crate::harness::McpServer {
                url: "http://localhost:8089/mcp".into(),
                token: "nubi_test_token".into(),
            }),
            workspace: Some(dir.join("ws")),
            local_run: Some(turn.policy.clone()),
            ..Default::default()
        };
        let inv = crate::harness::HarnessKind::Claude
            .harness()
            .invocation(&settings, "SYS", "hi", None);
        let subs = [
            (nonce, "<NONCE>"),
            (proxy_url.clone(), "<PROXY>"),
            (exe.to_string_lossy().into_owned(), "<EXE>"),
            (dir.to_string_lossy().into_owned(), "<DIR>"),
        ];
        let n = |s: &str| Value::String(normalise(s, &subs));
        got.insert(
            label.into(),
            json!({
                "tier": turn.policy.tier,
                "args": inv.args.iter().map(|a| n(a)).collect::<Vec<_>>(),
                "env": inv.env.iter().map(|(k, v)| json!([k, n(v)])).collect::<Vec<_>>(),
                "mcp_config": n(&mcp),
                "add_dirs": turn.policy.add_dirs.iter().map(|p| n(&p.to_string_lossy())).collect::<Vec<_>>(),
            }),
        );
        drop(turn);
    }
    let got = Value::Object(got);
    let _ = std::fs::remove_dir_all(&dir);
    if std::env::var_os("NUBI_GOLDEN_WRITE").is_some() {
        std::fs::write(FIXTURE, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
        return;
    }
    let want: Value =
        serde_json::from_str(&std::fs::read_to_string(Path::new(FIXTURE)).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_string_pretty(&got).unwrap(),
        serde_json::to_string_pretty(&want).unwrap()
    );
}
