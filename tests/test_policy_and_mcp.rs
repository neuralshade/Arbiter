use arbiter::audit::AuditLogger;
use arbiter::graph::{build_graph, Actor, EdgeAction};
use arbiter::mcp_server::{plan_commands, run_batch};
use arbiter::policy::{load_policy, PolicyEngine};
use serde_json::json;
use tempfile::TempDir;

#[test]
fn test_agent_cannot_override_precedence_or_critical_or_persist() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let profile_path = tmp.path().join("profiles.toml");
    let policy = PolicyEngine::new(Some(&cwd), Some(&profile_path), None);

    // 1. Precedence locked
    let mut g_prec = build_graph(
        &[
            "sudo apt update".to_string(),
            "sudo apt upgrade -y".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let err1 = policy
        .apply_decision(
            &mut g_prec,
            ("sudo apt update", "sudo apt upgrade -y"),
            EdgeAction::Parallel,
            Actor::Agent,
            "try parallel",
            false,
            None,
        )
        .unwrap_err();
    assert_eq!(err1.code, "PRECEDENCE_LOCKED");

    // 2. Critical resource locked for agent
    let mut g_crit = build_graph(
        &[
            "echo a --resources=dpkg".to_string(),
            "echo b --resources=dpkg".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let err2 = policy
        .apply_decision(
            &mut g_crit,
            ("j1", "j2"),
            EdgeAction::Parallel,
            Actor::Agent,
            "try critical",
            false,
            None,
        )
        .unwrap_err();
    assert_eq!(err2.code, "CRITICAL_RESOURCE_LOCKED");

    // 3. Permanent write denied for agent
    let mut g_excl = build_graph(
        &[
            "echo a --resources=fs:./dist".to_string(),
            "echo b --resources=fs:./dist".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let err3 = policy
        .apply_decision(
            &mut g_excl,
            ("j1", "j2"),
            EdgeAction::Parallel,
            Actor::Agent,
            "persist attempt",
            true,
            None,
        )
        .unwrap_err();
    assert_eq!(err3.code, "POLICY_DENIED");
}

#[test]
fn test_human_can_persist_allow_rule_and_reload() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let profile_path = tmp.path().join("profiles.toml");
    let policy = PolicyEngine::new(Some(&cwd), Some(&profile_path), None);

    let mut g = build_graph(
        &[
            "echo a --resources=fs:./dist".to_string(),
            "echo b --resources=fs:./dist".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();

    policy
        .apply_decision(
            &mut g,
            (
                "echo a --resources=fs:./dist",
                "echo b --resources=fs:./dist",
            ),
            EdgeAction::Parallel,
            Actor::Human,
            "separate outputs",
            true,
            Some(&profile_path),
        )
        .unwrap();

    assert!(profile_path.exists());
    let reloaded = load_policy(Some(&cwd), Some(&profile_path), None);
    assert_eq!(reloaded.allow.len(), 1);
    assert_eq!(reloaded.allow[0].decided_by, "human");
}

#[tokio::test]
async fn test_mcp_plan_and_run_batch() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let plan = plan_commands(
        &[
            "echo hello --resources=cpu".to_string(),
            "echo world --resources=cpu".to_string(),
        ],
        Some(&cwd),
    )
    .unwrap();
    assert_eq!(plan["graph"]["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(plan["ambiguous_edges"].as_array().unwrap().len(), 0);

    let audit_path = tmp.path().join("audit.jsonl");
    let audit_str = audit_path.to_string_lossy().into_owned();

    let denied = run_batch(
        &[
            "sudo apt update".to_string(),
            "sudo apt upgrade -y".to_string(),
        ],
        Some(&[json!({
            "pair": ["sudo apt update", "sudo apt upgrade -y"],
            "action": "parallel",
            "reason": "speedup",
        })]),
        Actor::Agent,
        None,
        Some(&cwd),
        Some(&audit_str),
        None,
    )
    .await;
    assert_eq!(denied["ok"], false);
    assert_eq!(denied["error_code"], "PRECEDENCE_LOCKED");

    let res = run_batch(
        &[
            "echo mcp1 --resources=cpu".to_string(),
            "echo mcp2 --resources=cpu".to_string(),
        ],
        None,
        Actor::Agent,
        None,
        Some(&cwd),
        Some(&audit_str),
        None,
    )
    .await;
    assert_eq!(res["ok"], true);
    assert_eq!(res["summary"]["succeeded"], 2);
    assert!(res["logs"]["j1"][0].as_str().unwrap().contains("mcp1"));

    let records = AuditLogger::new(Some(audit_path)).read_records(50);
    assert!(records.len() >= 3);
}
