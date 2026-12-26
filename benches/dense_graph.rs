//! Complete forward graphs with known edges, using the real owned Edge layout.
//! cargo bench --locked --features bench-internals --bench dense_graph -- --repeat 6
//! Linux RSS figures include allocator overhead. Each row runs in a fresh process.

#[path = "support/indexed.rs"]
mod indexed;
#[allow(dead_code)]
#[path = "support/planning.rs"]
mod planning;
mod support;
use arbiter::graph::bench::build_graph_all_pairs;
use arbiter::graph::bench::{build_nodes, materialize_precedence, PrecedenceRule, RULES};
use arbiter::graph::{Actor, Edge, EdgeAction, EdgeKind, ExecutionGraph};
use clap::Parser;
use std::{collections::BTreeMap, num::NonZeroUsize, process::Command, time::Instant};

#[derive(Parser)]
struct Args {
    #[arg(long, hide = true)]
    bench: bool,
    #[arg(long, default_value = "6")]
    repeat: NonZeroUsize,
    /// Increase only with enough free memory for the full graph.
    #[arg(long,default_value_t=1000,value_parser=clap::value_parser!(u32).range(2..=2000))]
    jobs: u32,
    #[arg(long, hide = true)]
    worker: Option<usize>,
}

const CASES: &[(&str, &str)] = &[
    ("precedence", "known"),
    ("precedence", "lazy"),
    ("precedence", "carry"),
    ("resource", "known"),
    ("resource", "lazy"),
    ("resource", "carry"),
    ("resource", "original"),
    ("resource4", "known"),
    ("resource4", "lazy"),
    ("resource4", "carry"),
    ("resource4", "original"),
    ("cargo-shared", "known"),
    ("cargo-shared", "lazy"),
    ("cargo-shared", "carry"),
    ("cargo-shared", "original"),
];
const RULE: &str = "cargo build → cargo test";

fn kib(file: &str, key: &str) -> Option<usize> {
    std::fs::read_to_string(file)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}
fn rss() -> Option<usize> {
    kib("/proc/self/smaps_rollup", "Rss:").or_else(|| kib("/proc/self/status", "VmRSS:"))
}
fn field(n: Option<usize>) -> String {
    n.map(|x| x.to_string()).unwrap_or_default()
}

fn sample(n: usize, case: &str, method: &str) {
    let keys = match case {
        "precedence" => vec![],
        "resource" | "cargo-shared" => vec!["shared".to_owned()],
        "resource4" => ["a", "b", "c", "d"].map(String::from).to_vec(),
        _ => unreachable!(),
    };
    let precedence = case == "precedence";
    let mixed = case == "cargo-shared";
    let mandatory = |i: usize, j: usize| precedence || (mixed && i < n / 2 && j >= n / 2);
    let reason = format!("shared resource: {}", keys.join(", "));
    let commands = if precedence {
        vec!["true --resources=cpu".to_owned(); n]
    } else if mixed {
        (0..n)
            .map(|i| format!("{} --resources=shared", planning::command(case, i, n)))
            .collect()
    } else {
        let name = match case {
            "resource" => "dense",
            "resource4" => "dense4",
            _ => case,
        };
        (0..n).map(|i| planning::command(name, i, n)).collect()
    };
    // No built-in rule covers all pairs. Keep the normal rule scan and
    // append a synthetic match with the same metadata as the direct case.
    let mut rules = RULES.to_vec();
    if precedence {
        rules.push(PrecedenceRule {
            name: RULE,
            same_cwd: true,
            match_src: |p| p.primary_bin == "true",
            match_dst: |p| p.primary_bin == "true",
        });
    }
    let env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
    let count = n * (n - 1) / 2;
    let before = rss();
    let start = Instant::now();
    let (graph, edge_time) = if method == "original" {
        (
            build_graph_all_pairs(&commands, Some("/tmp"), Some(&env), Actor::Human, None).unwrap(),
            None,
        )
    } else if matches!(method, "lazy" | "carry") {
        let nodes = build_nodes(&commands, Some("/tmp"), Some(&env), Actor::Human).unwrap();
        let conflicts = indexed::Conflicts::discover(&nodes, method == "carry");
        let matches = indexed::indexed(&nodes, &indexed::prepare_lazy(&nodes, &rules));
        let edges = conflicts.finish(&nodes, matches);
        (ExecutionGraph::new(nodes, edges), None)
    } else {
        assert_eq!(method, "known");
        let nodes = build_nodes(&commands, Some("/tmp"), Some(&env), Actor::Human).unwrap();
        let t = Instant::now();
        let mut edges = Vec::with_capacity(count);
        for (i, a) in nodes.iter().enumerate() {
            for b in &nodes[i + 1..] {
                edges.push(if mandatory(i, b.index) {
                    materialize_precedence(a, b, RULE)
                } else {
                    Edge {
                        src: a.id.clone(),
                        dst: b.id.clone(),
                        kind: EdgeKind::Exclusion,
                        reason: reason.clone(),
                        shared_resources: keys.clone(),
                        overridable: true,
                        resolved_action: None,
                        decided_by: None,
                        decision_reason: None,
                    }
                });
            }
        }
        let ns = t.elapsed().as_nanos();
        (ExecutionGraph::new(nodes, edges), Some(ns))
    };
    let total = start.elapsed();
    let live = rss();
    let peak = kib("/proc/self/status", "VmHWM:");
    let growth = live.zip(before).map(|(a, b)| a.saturating_sub(b));
    // Check order, metadata and the exact edge count after both measurements.
    assert_eq!(graph.node_map.len(), n);
    assert_eq!(graph.edges.len(), count);
    let mut iter = graph.edges.iter();
    for (i, a) in graph.nodes.iter().enumerate() {
        for b in &graph.nodes[i + 1..] {
            let edge = iter.next().unwrap();
            assert_eq!((&edge.src, &edge.dst), (&a.id, &b.id));
            let precedence = mandatory(i, b.index);
            let kind = if precedence {
                EdgeKind::Precedence
            } else {
                EdgeKind::Exclusion
            };
            assert_eq!(edge.kind, kind);
            assert_eq!(edge.reason, if precedence { RULE } else { &reason });
            if precedence {
                assert!(edge.shared_resources.is_empty());
            } else {
                assert_eq!(edge.shared_resources, keys);
            }
            assert_eq!(edge.overridable, !precedence);
            assert_eq!(
                edge.resolved_action,
                precedence.then_some(EdgeAction::Serial)
            );
            assert!(edge.decided_by.is_none() && edge.decision_reason.is_none());
        }
    }
    println!(
        "{case},{method},{n},{count},{},{},{},{},{},{},{},{}",
        std::mem::size_of::<Edge>(),
        graph.edges.capacity(),
        edge_time.map(|t| t.to_string()).unwrap_or_default(),
        total.as_nanos(),
        field(before),
        field(live),
        field(growth),
        field(peak)
    );
}

fn main() {
    let args = Args::parse();
    if let Some(id) = args.worker {
        let (case, method) = CASES[id];
        sample(args.jobs as usize, case, method);
        return;
    }
    let exe = std::env::current_exe().unwrap();
    println!("trial,case,method,jobs,edges,edge_size,capacity,edge_ns,total_ns,before_kib,live_kib,growth_kib,peak_kib");
    for trial in 0..args.repeat.get() {
        // Rotate each case independently so every method runs first equally often.
        let mut start = 0;
        for group in CASES.chunk_by(|a, b| a.0 == b.0) {
            for pos in 0..group.len() {
                let id = start + (pos + trial) % group.len();
                let out = Command::new(&exe)
                    .args([
                        "--jobs",
                        &args.jobs.to_string(),
                        "--worker",
                        &id.to_string(),
                    ])
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{:?} failed: {} {}",
                    CASES[id],
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                );
                print!("{},{}", trial + 1, String::from_utf8(out.stdout).unwrap());
            }
            start += group.len();
        }
    }
}
