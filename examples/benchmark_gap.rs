//! Benchmark de ganho de tempo e overhead de escalonamento do Arbiter.
//!
//! Execução: `cargo run --release --example benchmark_gap`

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;

use arbiter::graph::{build_graph, format_plan, Actor};
use arbiter::scheduler::{JobResult, Scheduler};
use tempfile::TempDir;

fn make_mock_bin(bin_dir: &Path) -> BTreeMap<String, String> {
    fs::create_dir_all(bin_dir).unwrap();
    let scripts = [
        ("sudo", "#!/bin/sh\nsleep 1.0\n"),
        ("cargo", "#!/bin/sh\nsleep 1.2\n"),
        ("npm", "#!/bin/sh\nsleep 0.8\n"),
    ];
    for (name, content) in scripts {
        let p = bin_dir.join(name);
        fs::write(&p, content).unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
    }

    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    let old_path = env.get("PATH").cloned().unwrap_or_default();
    env.insert(
        "PATH".to_string(),
        format!("{}:{old_path}", bin_dir.display()),
    );
    env
}

fn render_timeline(t0: Instant, results: &HashMap<String, JobResult>) {
    let total = results
        .values()
        .map(|r| r.finished_at.saturating_duration_since(t0).as_secs_f64())
        .fold(0.0_f64, f64::max);
    let width = 40usize;
    println!("\nLinha do tempo real (ms):");

    let mut keys: Vec<&String> = results.keys().collect();
    keys.sort();
    for jid in keys {
        let r = &results[jid];
        let s_s = r.started_at.saturating_duration_since(t0).as_secs_f64();
        let e_s = r.finished_at.saturating_duration_since(t0).as_secs_f64();
        let s_ms = s_s * 1000.0;
        let e_ms = e_s * 1000.0;
        let start_col = if total > 0.0 {
            ((s_s / total) * width as f64) as usize
        } else {
            0
        };
        let end_col = if total > 0.0 {
            ((e_s / total) * width as f64).max((start_col + 1) as f64) as usize
        } else {
            width
        }
        .min(width);
        let bar = format!(
            "{}{}{}",
            " ".repeat(start_col),
            "█".repeat(end_col.saturating_sub(start_col)),
            " ".repeat(width.saturating_sub(end_col))
        );
        println!(
            "  [{jid}] |{bar}| {s_ms:6.1}ms -> {e_ms:6.1}ms ({:.3}s) · {}",
            r.duration_s(),
            r.command
        );
    }
}

#[tokio::main]
async fn main() {
    let commands: Vec<String> = [
        "sudo apt update",
        "sudo apt upgrade -y",
        "cargo test",
        "npm run lint",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();

    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let env = make_mock_bin(&tmp.path().join("bin"));

    println!("=== 1. Plano gerado pelo Arbiter ===");
    let graph = build_graph(&commands, Some(&cwd), Some(&env), Actor::Human, None).unwrap();
    println!("{}", format_plan(&graph).unwrap());

    println!("\n=== 2. Execução com Arbiter (paralelo + precedência) ===");
    let t0_async = Instant::now();
    let sched = Scheduler::new(Some(4), 2.0);
    let async_results = sched.run(&graph, None, None, None, None).await.unwrap();
    let total_async = t0_async.elapsed().as_secs_f64();
    render_timeline(t0_async, &async_results);

    let gap_ms = async_results["j2"]
        .started_at
        .saturating_duration_since(async_results["j1"].finished_at)
        .as_secs_f64()
        * 1000.0;
    println!("\n  Gap de transição j1 (apt update) -> j2 (apt upgrade): {gap_ms:.2} ms");

    println!("\n=== 3. Baseline sequencial (1 por vez, estilo shell tradicional) ===");
    let t0_seq = Instant::now();
    let seq_sched = Scheduler::new(Some(1), 2.0);
    let seq_graph = build_graph(&commands, Some(&cwd), Some(&env), Actor::Human, None).unwrap();
    let seq_results = seq_sched
        .run(&seq_graph, None, None, None, None)
        .await
        .unwrap();
    let total_seq = t0_seq.elapsed().as_secs_f64();
    render_timeline(t0_seq, &seq_results);

    let saved = total_seq - total_async;
    let speedup = if total_async > 0.0 {
        total_seq / total_async
    } else {
        0.0
    };
    println!("\n=== Resumo comparativo ===");
    println!("  Sequencial : {total_seq:.3}s");
    println!("  Arbiter    : {total_async:.3}s");
    println!("  Ganho      : {saved:.3}s ({speedup:.2}x mais rápido)");
}
