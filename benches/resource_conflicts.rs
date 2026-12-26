//! Isolate exclusion construction on already classified nodes. The regular
//! planner runs only as an untimed oracle. Neither timed path tests precedence.
//!
//! cargo bench --bench resource_conflicts -- --repeat 5 > conflicts.csv

use arbiter::graph::{build_graph, Actor, Edge, EdgeKind, JobNode};
use arbiter::resources::is_parallel_resource;
use clap::Parser;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::time::Instant;

#[derive(Parser)]
struct Args {
    #[arg(long, hide = true)]
    bench: bool,
    #[arg(long, default_value = "3")]
    repeat: NonZeroUsize,
    /// Select one workload, e.g. pairs or dense.
    #[arg(long)]
    case: Option<String>,
}

const CASES: &[(&str, usize)] = &[
    ("pairs", 8),
    ("pairs", 32),
    ("independent", 1000),
    ("pairs", 1000),
    ("hot", 1000),
    ("readers", 1000),
    ("mixed", 1000),
    ("overlap", 1000),
    ("dense", 250),
    ("dense4", 250),
    ("independent", 10000),
    ("pairs", 10000),
];

mod support;
use support::command;

// Preserve the exclusion logic of build_graph at 033a393 for both variants.
// Only candidate selection differs. These fixtures have no profile overrides.
fn check_pair(a: &JobNode, b: &JobNode, edges: &mut Vec<Edge>) {
    let mut conflict_set = BTreeSet::new();
    for r in a.serializes_on.intersection(&b.serializes_on) {
        conflict_set.insert(r.clone());
    }
    for r in a.writes.intersection(&b.writes) {
        conflict_set.insert(r.clone());
    }
    for r in a.writes.intersection(&b.reads) {
        conflict_set.insert(r.clone());
    }
    for r in a.reads.intersection(&b.writes) {
        conflict_set.insert(r.clone());
    }
    let shared_resources: Vec<String> = conflict_set
        .into_iter()
        .filter(|r| !is_parallel_resource(r, None))
        .collect();
    if !shared_resources.is_empty() {
        edges.push(Edge {
            src: a.id.clone(),
            dst: b.id.clone(),
            kind: EdgeKind::Exclusion,
            reason: format!("shared resource: {}", shared_resources.join(", ")),
            shared_resources,
            overridable: true,
            resolved_action: None,
            decided_by: None,
            decision_reason: None,
        });
    }
}

struct Sample {
    visits: usize,
    candidates: usize,
    edges: Vec<Edge>,
}

fn all_pairs(nodes: &[JobNode]) -> Sample {
    let mut edges = Vec::new();
    for (i, a) in nodes.iter().enumerate() {
        for b in &nodes[i + 1..] {
            check_pair(a, b, &mut edges);
        }
    }
    let pairs = nodes.len() * nodes.len().saturating_sub(1) / 2;
    Sample {
        visits: pairs,
        candidates: pairs,
        edges,
    }
}

// A resource may occur in more than one access set of the same node.
fn resources(node: &JobNode) -> impl Iterator<Item = &String> {
    node.serializes_on
        .iter()
        .chain(node.writes.difference(&node.serializes_on))
        .chain(
            node.reads
                .iter()
                .filter(|r| !node.serializes_on.contains(*r) && !node.writes.contains(*r)),
        )
}

fn indexed(nodes: &[JobNode]) -> Sample {
    let mut users: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        for resource in resources(node) {
            users.entry(resource).or_default().push(i);
        }
    }

    let mut sample = Sample {
        visits: 0,
        candidates: 0,
        edges: Vec::new(),
    };
    let mut later = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        later.clear();
        for resource in resources(node) {
            let ids = &users[resource.as_str()];
            let start = ids.partition_point(|&j| j <= i);
            later.extend_from_slice(&ids[start..]);
        }
        sample.visits += later.len();
        // Retain the original (src, dst) ordering even with multiple shared keys.
        later.sort_unstable();
        later.dedup();
        sample.candidates += later.len();
        for &j in &later {
            check_pair(node, &nodes[j], &mut sample.edges);
        }
    }
    sample
}

fn run(case: &str, n: usize, repeat: usize) {
    let commands: Vec<_> = (0..n).map(|i| command(case, i)).collect();
    let graph = build_graph(
        &commands,
        Some("/tmp"),
        Some(&BTreeMap::new()),
        Actor::Human,
        None,
    )
    .unwrap();
    assert!(
        graph.edges.iter().all(|e| e.kind == EdgeKind::Exclusion),
        "precedence would affect {case}"
    );
    let refs: usize = graph.nodes.iter().map(|node| resources(node).count()).sum();
    let expected = serde_json::to_vec(&graph.edges).unwrap();

    // Warm up both paths once, then alternate their order in each pair of trials.
    for trial in 0..=repeat {
        for use_index in [trial % 2 == 0, trial % 2 != 0] {
            let (name, build): (&str, fn(&[JobNode]) -> Sample) = if use_index {
                ("indexed", indexed)
            } else {
                ("all_pairs", all_pairs)
            };
            let start = Instant::now();
            let sample = build(&graph.nodes);
            let ns = start.elapsed().as_nanos();
            assert!(
                serde_json::to_vec(&sample.edges).unwrap() == expected,
                "{name} changed ordered edges for {case} ({n} jobs)"
            );
            if trial != 0 {
                println!(
                    "{case},{n},{refs},{trial},{name},{},{},{},{ns}",
                    sample.visits,
                    sample.candidates,
                    sample.edges.len()
                );
            }
        }
    }
}

fn main() {
    let args = Args::parse();
    println!("case,jobs,resource_refs,trial,method,pair_visits,unique_candidates,edges,elapsed_ns");
    let mut matched = false;
    for &(case, n) in CASES {
        if args
            .case
            .as_deref()
            .is_some_and(|selected| selected != case)
        {
            continue;
        }
        matched = true;
        run(case, n, args.repeat.get());
    }
    assert!(matched, "unknown workload");
}
