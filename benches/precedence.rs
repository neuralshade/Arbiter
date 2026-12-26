//! Compare the production planner with resource-first construction.
//! cargo bench --features bench-internals --bench precedence -- --repeat 8

mod support;
use arbiter::graph::bench::build_graph_all_pairs;
use arbiter::graph::bench::{
    build_nodes, exclusion_edge, materialize_precedence, precedence_edge, precedence_reason,
};
use arbiter::graph::{Actor, EdgeKind, ExecutionGraph};
#[path = "support/planning.rs"]
mod planning;
use clap::Parser;
use planning::{candidates, command, merge, scan_precedence, CASES};
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

#[derive(Parser)]
struct Args {
    #[arg(long, hide = true)]
    bench: bool,
    #[arg(long, default_value = "4")]
    repeat: NonZeroUsize,
    #[arg(long)]
    case: Option<String>,
}

#[derive(Clone, Copy)]
enum Mode {
    Skip,
    Replace,
    Deferred,
}

#[derive(Default)]
struct Timing {
    total: Duration,
    resources: Duration,
    precedence: Duration,
    candidates: usize,
    checked: usize,
    replaced: usize,
    merge: Duration,
}

type Env = BTreeMap<String, String>;

fn resource_first(commands: &[String], env: &Env, mode: Mode) -> (ExecutionGraph, Timing) {
    let start = Instant::now();
    let nodes = build_nodes(commands, Some("/tmp"), Some(env), Actor::Human).unwrap();
    let t = Instant::now();
    let (ids, candidates) = candidates(&nodes);
    let (edges, replaced, checked, resources, precedence, merge_time) = match mode {
        Mode::Deferred => {
            // Store only numeric destinations. The rule match is a borrowed static
            // reason. Neither phase creates an Edge or clones any resource names.
            let excluded = ids
                .into_iter()
                .map(|row| row.into_iter().map(|j| (j, ())).collect())
                .collect();
            let resources = t.elapsed();
            let t = Instant::now();
            let (rules, checked) = scan_precedence(&nodes, None, precedence_reason);
            let precedence = t.elapsed();
            let t = Instant::now();
            let (edges, replaced) = merge(
                excluded,
                rules,
                |i, j, ()| {
                    exclusion_edge(&nodes[i], &nodes[j], None).expect("invalid resource candidate")
                },
                |i, j, reason| materialize_precedence(&nodes[i], &nodes[j], reason),
            );
            (edges, replaced, checked, resources, precedence, t.elapsed())
        }
        Mode::Skip | Mode::Replace => {
            let excluded = ids
                .into_iter()
                .enumerate()
                .map(|(i, row)| {
                    row.into_iter()
                        .filter_map(|j| {
                            exclusion_edge(&nodes[i], &nodes[j], None).map(|edge| (j, edge))
                        })
                        .collect()
                })
                .collect();
            let resources = t.elapsed();
            let t = Instant::now();
            let skip = matches!(mode, Mode::Skip).then_some(&excluded);
            let (rules, checked) = scan_precedence(&nodes, skip, precedence_edge);
            let precedence = t.elapsed();
            let t = Instant::now();
            let (edges, replaced) = merge(excluded, rules, |_, _, edge| edge, |_, _, edge| edge);
            (edges, replaced, checked, resources, precedence, t.elapsed())
        }
    };
    let graph = ExecutionGraph::new(nodes, edges);
    (
        graph,
        Timing {
            total: start.elapsed(),
            resources,
            precedence,
            candidates,
            checked,
            replaced,
            merge: merge_time,
        },
    )
}

fn production(commands: &[String], env: &Env) -> (ExecutionGraph, Timing) {
    let t = Instant::now();
    let graph =
        build_graph_all_pairs(commands, Some("/tmp"), Some(env), Actor::Human, None).unwrap();
    (
        graph,
        Timing {
            total: t.elapsed(),
            ..Timing::default()
        },
    )
}

// Skip can change overlapping edges. Replace and Deferred must reproduce every field.
// Compare all fields of every ordered edge, outside the timers.
fn validate(
    normal: &ExecutionGraph,
    experiment: &ExecutionGraph,
    restored: &ExecutionGraph,
    deferred: &ExecutionGraph,
) -> usize {
    assert_eq!(normal.node_map, deferred.node_map);
    assert_eq!(normal.edges.len(), deferred.edges.len());
    assert_eq!(normal.node_map, restored.node_map);
    assert_eq!(normal.edges.len(), restored.edges.len());
    assert_eq!(normal.node_map, experiment.node_map);
    assert_eq!(normal.edges.len(), experiment.edges.len());
    let mut changed = 0;
    for (idx, ((edge, actual), recovered)) in normal
        .edges
        .iter()
        .zip(&experiment.edges)
        .zip(&restored.edges)
        .enumerate()
    {
        let expected = serde_json::to_value(edge).unwrap();
        assert_eq!(expected, serde_json::to_value(recovered).unwrap());
        assert_eq!(
            expected,
            serde_json::to_value(&deferred.edges[idx]).unwrap()
        );
        let replacement = if edge.kind == EdgeKind::Precedence {
            exclusion_edge(normal.node(&edge.src), normal.node(&edge.dst), None)
        } else {
            None
        };
        changed += usize::from(replacement.is_some());
        let expected = replacement.as_ref().unwrap_or(edge);
        assert_eq!(
            serde_json::to_value(expected).unwrap(),
            serde_json::to_value(actual).unwrap()
        );
    }
    changed
}

fn run(case: &str, n: usize, repeat: usize) {
    let commands: Vec<_> = (0..n).map(|i| command(case, i, n)).collect();
    let env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
    let pairs = n * (n - 1) / 2;
    // Each planner runs once in each position per block. Each ordered pair
    // of planners occurs once in adjacent positions.
    let orders = [[0, 1, 3, 2], [1, 2, 0, 3], [2, 3, 1, 0], [3, 0, 2, 1]];
    for trial in 1..=repeat {
        let mut runs = orders[(trial - 1) % 4].map(|id| {
            let result = match id {
                0 => production(&commands, &env),
                1 => resource_first(&commands, &env, Mode::Skip),
                2 => resource_first(&commands, &env, Mode::Replace),
                _ => resource_first(&commands, &env, Mode::Deferred),
            };
            (id, result)
        });
        runs.sort_by_key(|(id, _)| *id);
        let [(_, (normal, baseline)), (_, (experiment, t)), (_, (restored, r)), (_, (deferred, d))] =
            runs;
        let changed = validate(&normal, &experiment, &restored, &deferred);
        assert_eq!(d.checked, pairs);
        assert_eq!(d.replaced, changed);
        assert_eq!(d.candidates, r.candidates);
        assert_eq!(t.replaced, 0);
        assert_eq!(r.checked, pairs);
        assert_eq!(r.replaced, changed);
        assert_eq!(r.candidates, t.candidates);
        let rules = experiment
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Precedence)
            .count();
        let conflicts = experiment.edges.len() - rules;
        assert_eq!(t.checked + conflicts, pairs);
        match case {
            "cargo-disjoint" | "cargo-readers" => assert_eq!((rules, changed), (n * n / 4, 0)),
            "cargo-partial" => assert_eq!((rules, changed), (n * n / 4 - n / 2, n / 2)),
            "cargo-shared" => assert_eq!((rules, changed), (0, n * n / 4)),
            _ => {}
        }
        println!(
            "{case},{n},{trial},{pairs},{},{conflicts},{},{rules},{changed},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            t.candidates,
            t.checked,
            baseline.total.as_nanos(),
            t.resources.as_nanos(),
            t.precedence.as_nanos(),
            t.total.as_nanos(),
            r.checked,
            r.replaced,
            r.resources.as_nanos(),
            r.precedence.as_nanos(),
            r.total.as_nanos(),
            r.merge.as_nanos(),
            d.resources.as_nanos(),
            d.precedence.as_nanos(),
            d.merge.as_nanos(),
            d.total.as_nanos(),
            restored.edges.len() + r.replaced,
            deferred.edges.len()
        );
    }
}

fn main() {
    let args = Args::parse();
    println!("case,jobs,trial,pairs,candidates,conflicts,precedence_checks,precedence_edges,changed,baseline_ns,resource_ns,precedence_ns,total_ns,replace_checks,replaced,replace_resource_ns,replace_precedence_ns,replace_total_ns,replace_merge_ns,deferred_candidates_ns,deferred_rules_ns,deferred_merge_ns,deferred_total_ns,replace_edges_built,deferred_edges_built");
    let mut matched = false;
    for &(case, n) in CASES {
        if args.case.as_deref().is_some_and(|filter| filter != case) {
            continue;
        }
        matched = true;
        run(case, n, args.repeat.get());
    }
    assert!(matched, "unknown workload");
}
