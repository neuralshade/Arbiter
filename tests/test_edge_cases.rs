use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;

use arbiter::graph::{build_graph, Actor, EdgeAction, EdgeKind};
use arbiter::mcp_server::run_batch;
use arbiter::parser::parse_command;
use arbiter::policy::{load_policy, PolicyEngine};
use arbiter::resources::ResourceMode;
use arbiter::scheduler::Scheduler;
use serde_json::{json, Value};
use tempfile::TempDir;

#[test]
fn test_parser_error_cases_and_sudo_flags() {
    assert!(parse_command("").is_err());
    assert!(parse_command("   ").is_err());
    assert!(parse_command("echo \"unclosed").is_err());
    assert!(parse_command("--resources=cpu").is_err());

    let p = parse_command("sudo -u postgres -n psql -c 'select 1'").unwrap();
    assert!(p.is_sudo);
    assert_eq!(p.primary_bin, "psql");
    assert_eq!(p.args, vec!["-c", "select 1"]);

    let p_shell = parse_command("FOO=bar echo hello > out.txt --resources=cpu").unwrap();
    assert!(p_shell.uses_shell);
    assert_eq!(
        p_shell.env_overrides.get("FOO").map(String::as_str),
        Some("bar")
    );
    assert_eq!(p_shell.redirect_writes, vec!["out.txt"]);
    assert_eq!(p_shell.explicit_resources, Some(vec!["cpu".to_string()]));
}

#[test]
fn test_precedence_rules_cargo_terraform_git() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let g = build_graph(
        &[
            "cargo build".to_string(),
            "cargo test".to_string(),
            "git fetch".to_string(),
            "git merge origin/main".to_string(),
            "terraform init".to_string(),
            "terraform plan".to_string(),
            "terraform apply".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();

    let prec_edges: Vec<(&str, &str)> = g
        .edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Precedence)
        .map(|e| (e.src.as_str(), e.dst.as_str()))
        .collect();

    assert!(prec_edges.contains(&("j1", "j2")));
    assert!(prec_edges.contains(&("j3", "j4")));
    assert!(prec_edges.contains(&("j5", "j6")));
    assert!(prec_edges.contains(&("j6", "j7")));
    assert!(prec_edges.contains(&("j5", "j7")));
}

#[test]
fn test_policy_reason_required_and_resource_mode_persistence() {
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
        Actor::Agent,
        None,
    )
    .unwrap();

    let err = policy
        .apply_decision(
            &mut g,
            ("j1", "j2"),
            EdgeAction::Parallel,
            Actor::Agent,
            "   ",
            false,
            None,
        )
        .unwrap_err();
    assert_eq!(err.code, "REASON_REQUIRED");

    policy
        .persist_resource_mode(
            "custom_gpu",
            "parallel",
            Actor::Human,
            false,
            Some(&profile_path),
        )
        .unwrap();
    let reloaded = load_policy(Some(&cwd), Some(&profile_path), None);
    let spec = reloaded.resources.get("custom_gpu").unwrap();
    assert_eq!(spec.mode, ResourceMode::Parallel);
    assert!(!spec.critical);
}

#[tokio::test]
async fn test_scheduler_nonexistent_binary_and_max_jobs_limit() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let g_err = build_graph(
        &["nonexistent_binary_arbiter_xyz".to_string()],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let sched = Scheduler::new(Some(2), 1.0);
    let res = sched.run(&g_err, None, None, None, None).await.unwrap();
    assert_eq!(res["j1"].exit_code, 127);

    // max_jobs=1 must serialize even independent cpu jobs
    let g_lim = build_graph(
        &[
            "sh -c 'sleep 0.15' --resources=cpu".to_string(),
            "sh -c 'sleep 0.15' --resources=cpu".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let sched1 = Scheduler::new(Some(1), 1.0);
    let start = Instant::now();
    let res1 = sched1.run(&g_lim, None, None, None, None).await.unwrap();
    let elapsed = start.elapsed();
    assert_eq!(res1["j1"].exit_code, 0);
    assert_eq!(res1["j2"].exit_code, 0);
    assert!(elapsed.as_secs_f64() >= 0.28);
}

#[tokio::test]
async fn test_mcp_invalid_decision_returns_error() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let audit_path = tmp.path().join("audit.jsonl");

    let res = run_batch(
        &["echo ok --resources=cpu".to_string()],
        Some(&[json!({"pair": ["only_one"]})]),
        Actor::Agent,
        None,
        Some(&cwd),
        Some(&audit_path.to_string_lossy()),
        None,
    )
    .await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["error_code"], "INVALID_DECISION");
}

#[test]
fn test_arbiter_cli_and_mcp_binaries_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let state_home = tmp.path().join("state");
    let config_home = tmp.path().join("config");
    let arbiter_bin = env!("CARGO_BIN_EXE_arbiter");
    let mcp_bin = env!("CARGO_BIN_EXE_arbiter-mcp");

    // 1. CLI plan
    let plan_out = Command::new(arbiter_bin)
        .args([
            "plan",
            "echo one --resources=cpu",
            "echo two --resources=cpu",
        ])
        .env("XDG_STATE_HOME", &state_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .unwrap();
    assert!(plan_out.status.success());
    let plan_str = String::from_utf8_lossy(&plan_out.stdout);
    assert!(plan_str.contains("PLANO · 2 comandos · 2 simultâneos, 0 aguardando"));

    // 2. CLI run --yes (one ok, one failing)
    let run_out = Command::new(arbiter_bin)
        .args([
            "run",
            "--yes",
            "echo hello-cli --resources=cpu",
            "sh -c 'exit 3' --resources=cpu",
        ])
        .env("XDG_STATE_HOME", &state_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .unwrap();
    assert_eq!(run_out.status.code(), Some(1));

    // 3. CLI status, logs, audit
    let status_out = Command::new(arbiter_bin)
        .arg("status")
        .env("XDG_STATE_HOME", &state_home)
        .output()
        .unwrap();
    assert!(status_out.status.success());
    assert!(String::from_utf8_lossy(&status_out.stdout).contains("done"));

    let logs_out = Command::new(arbiter_bin)
        .args(["logs", "j1"])
        .env("XDG_STATE_HOME", &state_home)
        .output()
        .unwrap();
    assert!(logs_out.status.success());
    assert!(String::from_utf8_lossy(&logs_out.stdout).contains("hello-cli"));

    let audit_out = Command::new(arbiter_bin)
        .args(["audit", "--limit", "5"])
        .env("XDG_STATE_HOME", &state_home)
        .output()
        .unwrap();
    assert!(audit_out.status.success());
    assert!(
        String::from_utf8_lossy(&audit_out.stdout).contains("kind") || !audit_out.stdout.is_empty()
    );

    // 4. MCP stdio binary: every stdout line must be valid JSON-RPC (no [j1] pollution)
    let mut child = Command::new(mcp_bin)
        .env("XDG_STATE_HOME", &state_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "run_batch",
                    "arguments": {
                        "commands": ["echo mcp-clean-1 --resources=cpu", "echo mcp-clean-2 --resources=cpu"],
                        "cwd": tmp.path().to_string_lossy()
                    }
                }
            })
        )
        .unwrap();
        writeln!(stdin, "not-valid-json").unwrap();
    }

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stdout_str = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout_str.lines().collect();
    assert_eq!(lines.len(), 3);
    for line in &lines {
        let parsed: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("Non-JSON line on MCP stdout: {line:?} ({e})"));
        assert_eq!(parsed["jsonrpc"], "2.0");
    }
    let parsed_init: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parsed_init["id"], 1);
    let parsed_batch: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(parsed_batch["id"], 2);
    assert_eq!(parsed_batch["result"]["structuredContent"]["ok"], true);
    let parsed_err: Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(parsed_err["error"]["code"], -32700);
}
