//! CLI front-end for Arbiter.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};

use crate::audit::AuditLogger;
use crate::graph::{build_graph, format_plan, Actor, EdgeAction, ExecutionGraph};
use crate::observer::WriteObserver;
use crate::policy::{PolicyEngine, PolicyError};
use crate::scheduler::{JobResult, JobStatus, OutputCallback, PostJobHook, PreJobHook, Scheduler};
use crate::tui;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ActorArg {
    Human,
    Agent,
}

impl From<ActorArg> for Actor {
    fn from(val: ActorArg) -> Self {
        match val {
            ActorArg::Human => Actor::Human,
            ActorArg::Agent => Actor::Agent,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "arbiter",
    about = "Asynchronous terminal runner with concurrency arbitration"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Show execution plan without running
    Plan {
        /// Commands to plan
        commands: Vec<String>,
        /// File with one command per line
        #[arg(long)]
        file: Option<PathBuf>,
        /// Working directory snapshot
        #[arg(long)]
        cwd: Option<String>,
    },
    /// Plan, confirm ambiguities, and run commands
    Run {
        /// Commands to run
        commands: Vec<String>,
        /// File with one command per line
        #[arg(long)]
        file: Option<PathBuf>,
        /// Working directory snapshot
        #[arg(long)]
        cwd: Option<String>,
        /// Max concurrent jobs
        #[arg(long)]
        jobs: Option<usize>,
        /// Skip interactive confirmation
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Actor authority
        #[arg(long, value_enum, default_value_t = ActorArg::Human)]
        actor: ActorArg,
        /// Launch Ratatui TUI
        #[arg(long)]
        tui: bool,
    },
    /// Show logs for a job ID from the last run
    Logs {
        /// Job ID (e.g. j1)
        job_id: String,
    },
    /// Show status of jobs from the last run
    Status,
    /// Show recent audit log entries
    Audit {
        /// Number of entries to show
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

fn state_dir() -> PathBuf {
    if let Ok(xdg_state) = std::env::var("XDG_STATE_HOME") {
        if !xdg_state.is_empty() {
            return PathBuf::from(xdg_state).join("arbiter");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("arbiter")
}

pub fn save_last_run(
    statuses: &HashMap<String, JobStatus>,
    logs: &HashMap<String, Vec<String>>,
    state_path: Option<&Path>,
) {
    let default_target = state_dir().join("last_run.json");
    let target = state_path.unwrap_or(&default_target);
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = json!({
        "statuses": statuses,
        "logs": logs,
    });
    if let Ok(pretty) = serde_json::to_string_pretty(&payload) {
        let _ = fs::write(target, pretty);
    }
}

pub fn load_last_run(state_path: Option<&Path>) -> Value {
    let default_target = state_dir().join("last_run.json");
    let target = state_path.unwrap_or(&default_target);
    if !target.is_file() {
        return json!({"statuses": {}, "logs": {}});
    }
    fs::read_to_string(target)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({"statuses": {}, "logs": {}}))
}

fn collect_commands(file: Option<&Path>, commands: &[String]) -> Result<Vec<String>, String> {
    let mut cmds = Vec::new();
    if let Some(file_path) = file {
        let content = fs::read_to_string(file_path)
            .map_err(|e| format!("Failed to read {}: {e}", file_path.display()))?;
        for line in content.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                cmds.push(trimmed.to_string());
            }
        }
    }
    cmds.extend(commands.iter().cloned());
    if cmds.is_empty() && !io::stdin().is_terminal() {
        let stdin = io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                cmds.push(trimmed.to_string());
            }
        }
    }
    Ok(cmds)
}

fn read_prompt(prompt: &str) -> String {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut input = String::new();
    let _ = io::stdin().read_line(&mut input);
    input.trim().to_string()
}

pub fn prompt_ambiguous_edges(
    graph: &mut ExecutionGraph,
    policy: &PolicyEngine,
    audit: &AuditLogger,
    actor: Actor,
) {
    let ambig_pairs: Vec<(String, String, Vec<String>)> = graph
        .ambiguous_edges()
        .into_iter()
        .map(|e| (e.src.clone(), e.dst.clone(), e.shared_resources.clone()))
        .collect();

    for (src_id, dst_id, shared_res) in ambig_pairs {
        let a_raw = graph.node(&src_id).raw.clone();
        let b_raw = graph.node(&dst_id).raw.clone();
        println!(
            "\n⚠ Conflito de exclusão: [{src_id}] {a_raw}  ⟷  [{dst_id}] {b_raw} ({})",
            shared_res.join(", ")
        );
        println!("  [s] serial agora  [p] paralelo agora (assumo risco)");
        println!("  [A] sempre paralelo p/ este par  [S] sempre serial p/ este recurso");

        loop {
            let raw_choice = read_prompt("Escolha [s/p/A/S] (default=s): ");
            let choice = if raw_choice.is_empty() {
                "s"
            } else {
                raw_choice.as_str()
            };
            if !matches!(choice, "s" | "p" | "A" | "S") {
                println!("Opção inválida. Use s, p, A ou S.");
                continue;
            }

            let res: Result<(), PolicyError> = (|| {
                match choice {
                    "s" => {
                        policy.apply_decision(
                            graph,
                            (&a_raw, &b_raw),
                            EdgeAction::Serial,
                            actor,
                            "interactive serial",
                            false,
                            None,
                        )?;
                        audit.log_decision(
                            actor.as_str(),
                            &[a_raw.clone(), b_raw.clone()],
                            "serial",
                            "interactive serial",
                            Vec::new(),
                            false,
                            "applied",
                        );
                    }
                    "p" => {
                        let reason = if actor == Actor::Agent {
                            let r = read_prompt("Motivo para paralelo: ");
                            if r.is_empty() {
                                "interactive parallel".to_string()
                            } else {
                                r
                            }
                        } else {
                            "interactive parallel".to_string()
                        };
                        policy.apply_decision(
                            graph,
                            (&a_raw, &b_raw),
                            EdgeAction::Parallel,
                            actor,
                            &reason,
                            false,
                            None,
                        )?;
                        audit.log_decision(
                            actor.as_str(),
                            &[a_raw.clone(), b_raw.clone()],
                            "parallel",
                            &reason,
                            Vec::new(),
                            false,
                            "applied",
                        );
                    }
                    "A" => {
                        let r = read_prompt("Motivo para permitir sempre paralelo: ");
                        let reason = if r.is_empty() {
                            "human permanent allow".to_string()
                        } else {
                            r
                        };
                        policy.apply_decision(
                            graph,
                            (&a_raw, &b_raw),
                            EdgeAction::Parallel,
                            actor,
                            &reason,
                            true,
                            None,
                        )?;
                        audit.log_decision(
                            actor.as_str(),
                            &[a_raw.clone(), b_raw.clone()],
                            "parallel",
                            &reason,
                            Vec::new(),
                            true,
                            "applied",
                        );
                    }
                    "S" => {
                        policy.apply_decision(
                            graph,
                            (&a_raw, &b_raw),
                            EdgeAction::Serial,
                            actor,
                            "human permanent serial resource",
                            false,
                            None,
                        )?;
                        for res_name in &shared_res {
                            policy.persist_resource_mode(res_name, "serial", actor, false, None)?;
                        }
                        audit.log_decision(
                            actor.as_str(),
                            &[a_raw.clone(), b_raw.clone()],
                            "serial",
                            "permanent serial resource",
                            Vec::new(),
                            true,
                            "applied",
                        );
                    }
                    _ => unreachable!(),
                }
                Ok(())
            })();

            match res {
                Ok(()) => break,
                Err(exc) => {
                    println!("Erro de política: {}", exc.message);
                }
            }
        }
    }
}

pub async fn execute_batch(
    graph: &ExecutionGraph,
    _policy: &PolicyEngine,
    audit: &AuditLogger,
    jobs: Option<usize>,
    use_tui: bool,
    actor: Actor,
    emit_stdout: bool,
) -> Result<(HashMap<String, JobResult>, Vec<String>, Vec<String>), String> {
    let scheduler = Arc::new(Scheduler::new(jobs, 2.0));
    let observer = Arc::new(Mutex::new(WriteObserver::new()));

    // Spawn Ctrl+C / SIGTERM cancellation listener
    let sched_sig = scheduler.clone();
    let sig_handle = tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigint = signal(SignalKind::interrupt()).ok();
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = async {
                    if let Some(ref mut s) = sigint { s.recv().await; } else { std::future::pending::<()>().await; }
                } => {
                    sched_sig.cancel_all();
                }
                _ = async {
                    if let Some(ref mut s) = sigterm { s.recv().await; } else { std::future::pending::<()>().await; }
                } => {
                    sched_sig.cancel_all();
                }
            }
        }
    });

    let results = if use_tui {
        tui::run_tui(graph, scheduler.clone(), observer.clone()).await?
    } else {
        let on_output: Option<OutputCallback> = if emit_stdout {
            Some(Arc::new(|jid: &str, line: &str| {
                println!("[{jid}] {line}");
                let _ = io::stdout().flush();
            }))
        } else {
            None
        };
        let obs_pre = observer.clone();
        let pre_hook: PreJobHook = Arc::new(move |node| {
            obs_pre.lock().unwrap().before_job(node);
        });
        let obs_post = observer.clone();
        let post_hook: PostJobHook = Arc::new(move |node, _res| {
            obs_post.lock().unwrap().after_job(node);
        });
        scheduler
            .run(graph, on_output, None, Some(pre_hook), Some(post_hook))
            .await?
    };

    sig_handle.abort();

    {
        let st_map = scheduler.statuses.lock().unwrap();
        let lg_map = scheduler.logs.lock().unwrap();
        save_last_run(&st_map, &lg_map, None);
    }

    let obs_guard = observer.lock().unwrap();
    let mut audit_ids = Vec::new();
    for node in &graph.nodes {
        let Some(res) = results.get(&node.id) else {
            continue;
        };
        let node_edges: Vec<Value> = graph
            .edges
            .iter()
            .filter(|e| e.src == node.id || e.dst == node.id)
            .map(|e| {
                json!({
                    "src": e.src,
                    "dst": e.dst,
                    "kind": e.kind,
                    "resolved_action": e.resolved_action,
                    "decided_by": e.decided_by,
                    "reason": e.decision_reason.as_deref().unwrap_or(&e.reason),
                })
            })
            .collect();

        let outcome = if res.cancelled {
            "cancelled"
        } else if res.exit_code == 0 {
            "success"
        } else {
            "failed"
        };
        let observed = obs_guard
            .observed_writes
            .get(&node.id)
            .cloned()
            .unwrap_or_default();
        let aid = audit.log_job(
            actor.as_str(),
            &node.raw,
            &node.id,
            res.exit_code,
            &observed,
            node_edges,
            outcome,
            "",
        );
        audit_ids.push(aid);
    }

    let warnings = obs_guard.detect_collisions(graph);
    Ok((results, warnings, audit_ids))
}

pub async fn run_cli() -> i32 {
    let cli = Cli::parse();

    match cli.command {
        Commands::Plan {
            commands,
            file,
            cwd,
        } => {
            let cmds = match collect_commands(file.as_deref(), &commands) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            if cmds.is_empty() {
                eprintln!("No commands provided.");
                return 2;
            }
            let policy = PolicyEngine::new(cwd.as_deref(), None, None);
            let mut graph = match build_graph(
                &cmds,
                cwd.as_deref(),
                None,
                Actor::Human,
                Some(&policy.config.resources),
            ) {
                Ok(g) => g,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            policy.apply_saved_rules(&mut graph);
            match format_plan(&graph) {
                Ok(plan) => {
                    println!("{plan}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        Commands::Run {
            commands,
            file,
            cwd,
            jobs,
            yes,
            actor,
            tui,
        } => {
            let cmds = match collect_commands(file.as_deref(), &commands) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            if cmds.is_empty() {
                eprintln!("No commands provided.");
                return 2;
            }
            let actor: Actor = actor.into();
            let policy = PolicyEngine::new(cwd.as_deref(), None, None);
            let audit = AuditLogger::new(None);
            let mut graph = match build_graph(
                &cmds,
                cwd.as_deref(),
                None,
                actor,
                Some(&policy.config.resources),
            ) {
                Ok(g) => g,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            policy.apply_saved_rules(&mut graph);

            match format_plan(&graph) {
                Ok(plan) => println!("{plan}"),
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            }

            if !graph.ambiguous_edges().is_empty() && !yes && io::stdin().is_terminal() {
                prompt_ambiguous_edges(&mut graph, &policy, &audit, actor);
            }

            println!("\n--- Execução ---");
            let (results, warnings, _) =
                match execute_batch(&graph, &policy, &audit, jobs, tui, actor, true).await {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("{e}");
                        return 1;
                    }
                };

            println!("\n--- Resumo ---");
            let mut overall_rc = 0;
            for node in &graph.nodes {
                if let Some(res) = results.get(&node.id) {
                    let status_tag = if res.exit_code == 0 {
                        "OK".to_string()
                    } else {
                        overall_rc = 1;
                        format!("EXIT({})", res.exit_code)
                    };
                    if let Some(err) = &res.error {
                        eprintln!("[{}] spawn error: {err}", node.id);
                    }
                    println!(
                        "[{}] {} ({:.2}s) · {}",
                        node.id,
                        status_tag,
                        res.duration_s(),
                        node.raw
                    );
                }
            }
            for w in warnings {
                println!("{w}");
            }
            overall_rc
        }
        Commands::Logs { job_id } => {
            let data = load_last_run(None);
            let Some(lines) = data
                .get("logs")
                .and_then(|l| l.get(&job_id))
                .and_then(|v| v.as_array())
            else {
                eprintln!("No logs found for job {job_id}");
                return 1;
            };
            for line in lines {
                if let Some(s) = line.as_str() {
                    println!("{s}");
                }
            }
            0
        }
        Commands::Status => {
            let data = load_last_run(None);
            let Some(statuses) = data.get("statuses").and_then(|s| s.as_object()) else {
                println!("No recorded runs yet.");
                return 0;
            };
            if statuses.is_empty() {
                println!("No recorded runs yet.");
                return 0;
            }
            for (jid, st) in statuses {
                let state = st.get("state").and_then(|v| v.as_str()).unwrap_or("");
                let exit = st
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "None".to_string());
                let cmd = st.get("command").and_then(|v| v.as_str()).unwrap_or("");
                println!("[{jid}] {state:<10} exit={exit} · {cmd}");
            }
            0
        }
        Commands::Audit { limit } => {
            let audit = AuditLogger::new(None);
            let records = audit.read_records(limit);
            if records.is_empty() {
                println!("Audit log is empty.");
                return 0;
            }
            for rec in records {
                let ts = rec.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
                let id = rec.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let kind = rec.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let actor = rec.get("actor").and_then(|v| v.as_str()).unwrap_or("");
                let outcome = rec.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
                let cmd = rec.get("command").and_then(|v| v.as_str()).unwrap_or("");
                println!("{ts} [{id}] {kind} actor={actor} outcome={outcome} cmd={cmd}");
            }
            0
        }
    }
}
