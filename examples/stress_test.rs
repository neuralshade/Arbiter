//! Stress test CLI: gera diretórios aleatórios + 1.200 comandos em batch.txt e script.sh.
//!
//! Execução: `cargo run --release --example stress_test -- --dirs 300 --per-dir 4 --jobs 32`

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use clap::Parser;
use tempfile::TempDir;

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, default_value_t = 300)]
    dirs: usize,
    #[arg(long, default_value_t = 4)]
    per_dir: usize,
    #[arg(long, default_value_t = 0.1)]
    sleep: f64,
    #[arg(long, default_value_t = 32)]
    jobs: usize,
    #[arg(long)]
    run_bash: bool,
}

fn generate_workload(
    base_dir: &Path,
    num_dirs: usize,
    cmds_per_dir: usize,
    sleep_s: f64,
) -> (PathBuf, PathBuf) {
    let work_dir = base_dir.join("random_workspace");
    fs::create_dir_all(&work_dir).unwrap();

    let mut batch_lines = Vec::with_capacity(num_dirs * cmds_per_dir);
    let mut sh_lines = vec!["#!/usr/bin/env bash".to_string(), "set -e".to_string()];

    for i in 0..num_dirs {
        let tag = format!("dir_{i:04}");
        let d = work_dir.join(&tag);
        fs::create_dir_all(&d).unwrap();
        let seed_file = d.join("input.txt");
        fs::write(&seed_file, format!("payload-{tag}\n")).unwrap();

        for step in 0..cmds_per_dir {
            let out_file = d.join(format!("out_{step}.txt"));
            let raw_cmd = format!(
                "sh -c 'h=$(sha256sum \"{seed}\" | cut -c1-12); sleep {sleep_s}; echo \"$h\" > \"{out}\"'",
                seed = seed_file.display(),
                out = out_file.display(),
            );
            batch_lines.push(format!("{raw_cmd} --resources=fs:{}", d.display()));
            sh_lines.push(raw_cmd);
        }
    }

    let batch_file = base_dir.join("batch.txt");
    let script_file = base_dir.join("script.sh");
    fs::write(&batch_file, batch_lines.join("\n") + "\n").unwrap();
    fs::write(&script_file, sh_lines.join("\n") + "\n").unwrap();
    let mut perms = fs::metadata(&script_file).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_file, perms).unwrap();

    (batch_file, script_file)
}

fn main() {
    let args = Args::parse();
    let total_cmds = args.dirs * args.per_dir;
    let tmp = TempDir::new().unwrap();
    println!("Workspace de teste: {}", tmp.path().display());
    println!(
        "Gerando {} diretórios e {} comandos (~{}s cada)...",
        args.dirs, total_cmds, args.sleep
    );

    let (batch_file, script_file) =
        generate_workload(tmp.path(), args.dirs, args.per_dir, args.sleep);

    let arbiter_bin = std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.parent()
                .and_then(|d| d.parent())
                .map(|d| d.join("arbiter"))
        })
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("arbiter"));

    println!(
        "\n[1/2] Executando via CLI: {} run --yes --jobs {} --file {}",
        arbiter_bin.display(),
        args.jobs,
        batch_file.display()
    );
    let t0 = Instant::now();
    let status = Command::new(&arbiter_bin)
        .args([
            "run",
            "--yes",
            "--jobs",
            &args.jobs.to_string(),
            "--file",
            &batch_file.to_string_lossy(),
        ])
        .current_dir(tmp.path())
        .stdout(Stdio::null())
        .status()
        .expect("Falha ao executar arbiter");
    let arb_elapsed = t0.elapsed().as_secs_f64();
    if !status.success() {
        eprintln!("ERRO no arbiter (exit={:?})", status.code());
        std::process::exit(status.code().unwrap_or(1));
    }
    println!("  -> Arbiter terminou {total_cmds} comandos em {arb_elapsed:.2}s!");

    if args.run_bash {
        println!("\n[2/2] Executando baseline: {}", script_file.display());
        let t1 = Instant::now();
        let bstatus = Command::new(&script_file)
            .current_dir(tmp.path())
            .status()
            .expect("Falha ao executar script.sh");
        let bash_elapsed = t1.elapsed().as_secs_f64();
        if !bstatus.success() {
            std::process::exit(bstatus.code().unwrap_or(1));
        }
        println!("  -> ./script.sh terminou {total_cmds} comandos em {bash_elapsed:.2}s!");
        println!(
            "\nGanho real: {:.2}x mais rápido ({:.2}s economizados)",
            bash_elapsed / arb_elapsed,
            bash_elapsed - arb_elapsed
        );
    } else {
        let est_seq = total_cmds as f64 * args.sleep;
        println!(
            "\n[2/2] ./script.sh não executado (passe --run-bash para rodar). \
             Estimativa sequencial: ~{est_seq:.1}s vs {arb_elapsed:.2}s (~{:.1}x).",
            est_seq / arb_elapsed
        );
    }
}
