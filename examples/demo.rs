//! Demonstração dos critérios de aceitação do Arbiter.
//!
//! Execução: `cargo run --release --example demo`

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use arbiter::audit::AuditLogger;
use arbiter::graph::{build_graph, format_plan, Actor, EdgeAction};
use arbiter::mcp_server::run_batch;
use arbiter::policy::{load_policy, PolicyEngine};
use arbiter::scheduler::Scheduler;
use serde_json::json;
use tempfile::TempDir;

#[tokio::main]
async fn main() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let audit_path = tmp.path().join("audit.jsonl");
    let profile_path = tmp.path().join("profiles.toml");

    println!("=== 1 & 2. Plano para apt update / apt upgrade / cargo test / npm run lint ===");
    let batch: Vec<String> = [
        "sudo apt update",
        "sudo apt upgrade -y",
        "cargo test",
        "npm run lint",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let graph = build_graph(&batch, Some(&cwd), None, Actor::Human, None).unwrap();
    println!("{}", format_plan(&graph).unwrap());

    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    for name in ["sudo", "cargo", "npm"] {
        let script = bin_dir.join(name);
        fs::write(
            &script,
            "#!/bin/sh\necho \"start $0 $*\"\nsleep 0.25\necho \"end $0 $*\"\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }

    let mut env_mocks: BTreeMap<String, String> = std::env::vars().collect();
    let old_path = env_mocks.get("PATH").cloned().unwrap_or_default();
    env_mocks.insert(
        "PATH".to_string(),
        format!("{}:{old_path}", bin_dir.display()),
    );

    let mock_graph = build_graph(&batch, Some(&cwd), Some(&env_mocks), Actor::Human, None).unwrap();
    let results = Scheduler::new(Some(4), 2.0)
        .run(&mock_graph, None, None, None, None)
        .await
        .unwrap();

    assert!(results["j1"].started_at < results["j3"].finished_at);
    assert!(results["j3"].started_at < results["j4"].finished_at);
    assert!(results["j2"].started_at + Duration::from_millis(20) >= results["j1"].finished_at);
    println!("OK: apt update, cargo test e npm run lint rodaram em paralelo; apt upgrade aguardou apt update.");

    println!("\n=== 3. Política de autoridade (agente vs precedência e escrita permanente) ===");
    let denied_prec = run_batch(
        &[
            "sudo apt update".to_string(),
            "sudo apt upgrade -y".to_string(),
        ],
        Some(&[json!({
            "pair": ["sudo apt update", "sudo apt upgrade -y"],
            "action": "parallel",
            "reason": "tentando acelerar"
        })]),
        Actor::Agent,
        None,
        Some(&cwd),
        Some(&audit_path.to_string_lossy()),
        Some(&profile_path.to_string_lossy()),
    )
    .await;
    assert_eq!(denied_prec["error_code"], "PRECEDENCE_LOCKED");
    println!("OK: agente recebeu {}", denied_prec["error_code"]);

    let denied_perm = run_batch(
        &[
            "echo a --resources=fs:./dist".to_string(),
            "echo b --resources=fs:./dist".to_string(),
        ],
        Some(&[json!({
            "pair": ["echo a --resources=fs:./dist", "echo b --resources=fs:./dist"],
            "action": "parallel",
            "reason": "persistir regra",
            "permanent": true
        })]),
        Actor::Agent,
        None,
        Some(&cwd),
        Some(&audit_path.to_string_lossy()),
        Some(&profile_path.to_string_lossy()),
    )
    .await;
    assert_eq!(denied_perm["error_code"], "POLICY_DENIED");
    println!(
        "OK: agente recebeu {} ao tentar gravar [[allow]] permanente.",
        denied_perm["error_code"]
    );

    println!("\n=== 4. Persistência [[allow]] por actor=human em profiles.toml ===");
    let mut excl_graph = build_graph(
        &[
            "echo build-a --resources=fs:./dist".to_string(),
            "echo build-b --resources=fs:./dist".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let policy = PolicyEngine::new(Some(&cwd), Some(&profile_path), None);
    let audit = AuditLogger::new(Some(audit_path.clone()));
    policy
        .apply_decision(
            &mut excl_graph,
            ("j1", "j2"),
            EdgeAction::Parallel,
            Actor::Human,
            "saídas distintas dentro de ./dist",
            true,
            Some(&profile_path),
        )
        .unwrap();
    audit.log_decision(
        "human",
        &[
            "echo build-a --resources=fs:./dist".to_string(),
            "echo build-b --resources=fs:./dist".to_string(),
        ],
        "parallel",
        "saídas distintas dentro de ./dist",
        Vec::new(),
        true,
        "applied",
    );
    let reloaded = load_policy(Some(&cwd), Some(&profile_path), None);
    assert_eq!(reloaded.allow.len(), 1);
    println!("OK: perfil permanente [[allow]] gravado por actor=human.");

    println!("\n=== 5. Audit log registra decisões e motivos ===");
    let records = audit.read_records(20);
    assert!(records
        .iter()
        .any(|r| r["kind"] == "decision" && r["actor"] == "human"));
    println!(
        "OK: {} registros no audit log ({}).",
        records.len(),
        audit_path.display()
    );

    println!("\n=== 6. Cancelamento mata árvore de processos (setsid + killpg) ===");
    let pid_file = tmp.path().join("child.pid");
    let kill_cmd = format!(
        "sh -c 'sleep 30 & echo $! > {}; wait' --resources=cpu",
        pid_file.display()
    );
    let kill_graph = build_graph(&[kill_cmd], Some(&cwd), None, Actor::Human, None).unwrap();
    let kill_sched = Arc::new(Scheduler::new(Some(2), 0.3));
    let ks = kill_sched.clone();
    let handle = tokio::spawn(async move { ks.run(&kill_graph, None, None, None, None).await });
    for _ in 0..40 {
        if pid_file.exists()
            && !fs::read_to_string(&pid_file)
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let child_pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kill_sched.cancel_all();
    let res = handle.await.unwrap().unwrap();
    assert!(res["j1"].cancelled);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rc = unsafe { libc::kill(child_pid, 0) };
    assert_eq!(rc, -1);
    println!("OK: processo filho {child_pid} encerrado com a árvore.");
}
