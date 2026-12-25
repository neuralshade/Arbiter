//! Matriz de benchmarks (Níveis 1 a 5) comparando:
//! 1. Shell sequencial
//! 2. Paralelismo ingênuo (semáforo fixo P16)
//! 3. Arbiter (paralelo por padrão + arbitragem de recursos/precedência)
//!
//! Execução: `cargo run --release --example benchmark_matrix`

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;

use arbiter::graph::{build_graph, Actor};
use arbiter::mcp_server::run_batch;
use arbiter::scheduler::Scheduler;
use serde_json::json;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::sync::Semaphore;

fn strip_resources(cmd: &str) -> String {
    cmd.split_whitespace()
        .filter(|tok| !tok.starts_with("--resources="))
        .collect::<Vec<_>>()
        .join(" ")
}

async fn run_seq(cmds: &[String], cwd: &str, env: &BTreeMap<String, String>) -> (f64, usize) {
    let t0 = Instant::now();
    let mut fails = 0usize;
    for c in cmds {
        let clean = strip_resources(c);
        let status = Command::new("/bin/sh")
            .args(["-c", &clean])
            .current_dir(cwd)
            .env_clear()
            .envs(env)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if status.map(|s| !s.success()).unwrap_or(true) {
            fails += 1;
        }
    }
    (t0.elapsed().as_secs_f64(), fails)
}

async fn run_naive_parallel(
    cmds: &[String],
    cwd: &str,
    env: &BTreeMap<String, String>,
    jobs: usize,
) -> (f64, usize) {
    let t0 = Instant::now();
    let sem = Arc::new(Semaphore::new(jobs));
    let mut handles = Vec::with_capacity(cmds.len());

    for c in cmds {
        let clean = strip_resources(c);
        let sem = sem.clone();
        let cwd = cwd.to_string();
        let env = env.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire().await.unwrap();
            let status = Command::new("/bin/sh")
                .args(["-c", &clean])
                .current_dir(&cwd)
                .env_clear()
                .envs(&env)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            status.map(|s| s.success()).unwrap_or(false)
        }));
    }

    let mut fails = 0usize;
    for h in handles {
        if !h.await.unwrap_or(false) {
            fails += 1;
        }
    }
    (t0.elapsed().as_secs_f64(), fails)
}

#[tokio::main]
async fn main() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let env: BTreeMap<String, String> = std::env::vars().collect();

    // Nível 1: Leituras independentes
    let n1_cmds: Vec<String> = (0..40)
        .map(|i| format!("sh -c 'sleep 0.05' --resources=fs:./r_{i}"))
        .collect();
    let (t_seq, f_seq) = run_seq(&n1_cmds, &cwd, &env).await;
    let (t_naive, f_naive) = run_naive_parallel(&n1_cmds, &cwd, &env, 16).await;
    let t0 = Instant::now();
    let g1 = build_graph(&n1_cmds, Some(&cwd), Some(&env), Actor::Human, None).unwrap();
    let r1 = Scheduler::new(Some(16), 2.0)
        .run(&g1, None, None, None, None)
        .await
        .unwrap();
    let t_arb = t0.elapsed().as_secs_f64();
    let f_arb = r1.values().filter(|r| r.exit_code != 0).count();
    println!("[Nível 1 - Leitura independente (40 jobs)]");
    println!(
        "  seq: {t_seq:.2}s (falhas={f_seq}) | naive-P16: {t_naive:.2}s (falhas={f_naive}) | arbiter: {t_arb:.2}s (falhas={f_arb})"
    );

    // Nível 2: Precedência causal (cargo build -> cargo test + 16 livres)
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let cargo_mock = bin_dir.join("cargo");
    fs::write(
        &cargo_mock,
        "#!/bin/sh\n\
         if [ \"$1\" = \"build\" ]; then sleep 0.12; echo ok > .built; \
         elif [ \"$1\" = \"test\" ]; then [ -f .built ] || exit 2; sleep 0.08; fi\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&cargo_mock).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&cargo_mock, perms).unwrap();

    let mut env_cargo = env.clone();
    let old_path = env_cargo.get("PATH").cloned().unwrap_or_default();
    env_cargo.insert(
        "PATH".to_string(),
        format!("{}:{old_path}", bin_dir.display()),
    );

    let proj_dir = tmp.path().join("cargo_proj");
    fs::create_dir_all(&proj_dir).unwrap();
    let proj_cwd = proj_dir.to_string_lossy().into_owned();
    let built_marker = proj_dir.join(".built");

    let mut n2_cmds = vec!["cargo build".to_string(), "cargo test".to_string()];
    for i in 0..16 {
        n2_cmds.push(format!("sh -c 'sleep 0.1' --resources=fs:./free_{i}"));
    }

    let _ = fs::remove_file(&built_marker);
    let (t_seq, f_seq) = run_seq(&n2_cmds, &proj_cwd, &env_cargo).await;
    let _ = fs::remove_file(&built_marker);
    let (t_naive, f_naive) = run_naive_parallel(&n2_cmds, &proj_cwd, &env_cargo, 16).await;
    let _ = fs::remove_file(&built_marker);
    let t0 = Instant::now();
    let g2 = build_graph(
        &n2_cmds,
        Some(&proj_cwd),
        Some(&env_cargo),
        Actor::Human,
        None,
    )
    .unwrap();
    let r2 = Scheduler::new(Some(16), 2.0)
        .run(&g2, None, None, None, None)
        .await
        .unwrap();
    let t_arb = t0.elapsed().as_secs_f64();
    let f_arb = r2.values().filter(|r| r.exit_code != 0).count();
    println!("\n[Nível 2 - Precedência causal (cargo build -> cargo test + 16 jobs livres)]");
    println!(
        "  seq: {t_seq:.2}s (falhas={f_seq}) | naive-P16: {t_naive:.2}s (falhas={f_naive} <- QUEBROU!) | arbiter: {t_arb:.2}s (falhas={f_arb})"
    );

    // Nível 3: Conflito read-modify-write sem lock
    let counter_file = tmp.path().join("counter.txt");
    let mut n3_cmds: Vec<String> = (0..15)
        .map(|_| {
            format!(
                "sh -c 'v=$(cat {p}); sleep 0.02; echo $((v+1)) > {p}' --resources=fs:{p}",
                p = counter_file.display()
            )
        })
        .collect();
    for i in 0..15 {
        n3_cmds.push(format!("sh -c 'sleep 0.05' --resources=fs:./free_{i}"));
    }

    fs::write(&counter_file, "0").unwrap();
    let (t_seq, _) = run_seq(&n3_cmds, &cwd, &env).await;
    let c_seq: usize = fs::read_to_string(&counter_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    fs::write(&counter_file, "0").unwrap();
    let (t_naive, _) = run_naive_parallel(&n3_cmds, &cwd, &env, 16).await;
    let c_naive: usize = fs::read_to_string(&counter_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    fs::write(&counter_file, "0").unwrap();
    let t0 = Instant::now();
    let g3 = build_graph(&n3_cmds, Some(&cwd), Some(&env), Actor::Human, None).unwrap();
    Scheduler::new(Some(16), 2.0)
        .run(&g3, None, None, None, None)
        .await
        .unwrap();
    let t_arb = t0.elapsed().as_secs_f64();
    let c_arb: usize = fs::read_to_string(&counter_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    println!("\n[Nível 3 - Conflito read-modify-write (15 escritas compartilhadas + 15 livres, esperado=15)]");
    println!(
        "  seq: {t_seq:.2}s (contador={c_seq}/15) | naive-P16: {t_naive:.2}s (contador={c_naive}/15 <- CORROMPEU!) | arbiter: {t_arb:.2}s (contador={c_arb}/15)"
    );

    // Nível 4: Fallback conservador generic
    let gen_file = tmp.path().join("gen.txt");
    fs::write(&gen_file, "0").unwrap();
    let mut n4_cmds: Vec<String> = (0..10)
        .map(|_| {
            format!(
                "sh -c 'v=$(cat {p}); sleep 0.02; echo $((v+1)) > {p}'",
                p = gen_file.display()
            )
        })
        .collect();
    for i in 0..15 {
        n4_cmds.push(format!("sh -c 'sleep 0.05' --resources=fs:./free_{i}"));
    }
    let t0 = Instant::now();
    let g4 = build_graph(&n4_cmds, Some(&cwd), Some(&env), Actor::Human, None).unwrap();
    Scheduler::new(Some(16), 2.0)
        .run(&g4, None, None, None, None)
        .await
        .unwrap();
    let t_n4 = t0.elapsed().as_secs_f64();
    let c_n4: usize = fs::read_to_string(&gen_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    println!("\n[Nível 4 - Fallback conservador generic (10 desconhecidos sem --resources + 15 livres, esperado=10)]");
    println!("  arbiter: {t_n4:.2}s (contador={c_n4}/10 protegido por fs:<cwd>)");

    // Nível 5: Política de autoridade MCP
    let audit_path = tmp.path().join("audit.jsonl");
    let res_crit = run_batch(
        &[
            "echo a --resources=dpkg".to_string(),
            "echo b --resources=dpkg".to_string(),
        ],
        Some(&[json!({"pair": ["j1", "j2"], "action": "parallel", "reason": "forçar"})]),
        Actor::Agent,
        None,
        Some(&cwd),
        Some(&audit_path.to_string_lossy()),
        None,
    )
    .await;
    println!("\n[Nível 5 - Política e Observador]");
    println!(
        "  agente tentando paralelizar dpkg -> {}",
        res_crit["error_code"].as_str().unwrap_or("")
    );
}
