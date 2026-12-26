//! Precedence matching on the Deferred pipeline.
//! Add --lazy to compare the production planner, eager Indexed and lazy Indexed.
//! cargo bench --locked --features bench-internals --bench rule_matching -- --repeat 6

#[path = "support/indexed.rs"]
mod indexed;
#[path = "support/planning.rs"]
mod planning;
use indexed::{indexed, prepare_lazy, Conflicts, Matches, Table};
mod support;

use arbiter::graph::bench::build_graph_all_pairs;
use arbiter::graph::bench::{build_nodes, precedence_reason, PrecedenceRule, RULES};
use arbiter::graph::{Actor, EdgeKind, ExecutionGraph, JobNode};
use clap::Parser;
use planning::scan_precedence;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::process::Command;
use std::time::Instant;

// Both representations evaluate both predicates on every node, even if
// the other side is empty. Only the representation differs.
fn prepare<T>(
    nodes: &[JobNode],
    rules: &[PrecedenceRule],
    store: impl Fn(usize, bool) -> Option<T>,
) -> Vec<Table<T>> {
    rules
        .iter()
        .map(|&rule| {
            let column = |predicate: fn(&arbiter::parser::ParsedCommand) -> bool| {
                nodes
                    .iter()
                    .enumerate()
                    .filter_map(|(i, node)| store(i, predicate(&node.parsed)))
                    .collect()
            };
            Table {
                rule,
                src: column(rule.match_src),
                dst: column(rule.match_dst),
            }
        })
        .collect()
}

fn cached(nodes: &[JobNode], tables: &[Table<bool>]) -> Matches {
    scan_precedence(nodes, None, |a, b| {
        tables
            .iter()
            .find(|t| (!t.rule.same_cwd || a.cwd == b.cwd) && t.src[a.index] && t.dst[b.index])
            .map(|t| t.rule.name)
    })
    .0
}

#[derive(Clone, Copy)]
enum Method {
    Original,
    Deferred,
    Cached,
    Indexed,
    Lazy,
    Carry,
}
use Method::*;
impl Method {
    fn name(self) -> &'static str {
        match self {
            Original => "original",
            Deferred => "deferred",
            Cached => "cached",
            Indexed => "indexed",
            Lazy => "lazy",
            Carry => "carry",
        }
    }
}

fn commands(case: &str, n: usize) -> Vec<String> {
    (0..n)
        .map(|i| {
            let task = match case {
                "no-src" => "test",
                "no-dst" => "build",
                "few-src" => {
                    if i < 3 {
                        "build"
                    } else {
                        "test"
                    }
                }
                "few-dst" => {
                    if i < n - 3 {
                        "build"
                    } else {
                        "test"
                    }
                }
                "late-src" => {
                    if i == n - 2 {
                        "build"
                    } else {
                        "test"
                    }
                }
                "reversed" => {
                    if i < n / 2 {
                        "test"
                    } else {
                        "build"
                    }
                }
                "duplicates" => {
                    return if i < n / 2 {
                        "cargo build --resources=r:shared"
                    } else {
                        "cargo test --resources=r:shared"
                    }
                    .into()
                }
                _ => return planning::command(case, i, n),
            };
            format!("cargo {task} --resources=res{i}")
        })
        .collect()
}

const EXTRA: &[(&str, usize)] = &[
    ("no-src", 1000),
    ("no-dst", 1000),
    ("few-src", 1000),
    ("few-dst", 1000),
    ("reversed", 1000),
    ("duplicates", 128),
];

fn cases(lazy: bool) -> impl Iterator<Item = (&'static str, usize)> {
    EXTRA
        .iter()
        .chain(planning::CASES)
        .copied()
        .chain(lazy.then_some(("late-src", 1000)))
}

fn env() -> BTreeMap<String, String> {
    BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())])
}

// Each worker prints timings and then an exact, deterministic representation
// for the parent to compare. Neither serialization nor validation is timed.
fn snapshot(graph: &ExecutionGraph) -> Vec<u8> {
    let ids: BTreeMap<_, _> = graph.node_map.iter().collect();
    let nodes: Vec<_> = graph
        .nodes
        .iter()
        .map(|n| (&n.id, n.index, &n.raw))
        .collect();
    serde_json::to_vec(&(ids, nodes, &graph.edges)).unwrap()
}

fn sample(commands: &[String], method: Method) {
    if matches!(method, Original) {
        let env = env();
        let t = Instant::now();
        let graph =
            build_graph_all_pairs(commands, Some("/tmp"), Some(&env), Actor::Human, None).unwrap();
        let elapsed = t.elapsed();
        // The original planner interleaves the phases. Leave those fields blank.
        emit(&graph, &format!(",,,,{}", elapsed.as_nanos()));
        return;
    }
    let env = env();
    let start = Instant::now();
    let nodes = build_nodes(commands, Some("/tmp"), Some(&env), Actor::Human).unwrap();
    let t = Instant::now();
    let conflicts = Conflicts::discover(&nodes, matches!(method, Carry));
    let resources = t.elapsed();

    let t = Instant::now();
    let (prep, rules) = match method {
        Deferred => (
            std::time::Duration::ZERO,
            scan_precedence(&nodes, None, precedence_reason).0,
        ),
        Cached => {
            let tables = prepare(&nodes, RULES, |_, matched| Some(matched));
            (t.elapsed(), cached(&nodes, &tables))
        }
        Original => unreachable!(),
        Indexed | Lazy | Carry => {
            let tables = if matches!(method, Lazy | Carry) {
                prepare_lazy(&nodes, RULES)
            } else {
                prepare(&nodes, RULES, |i, matched| matched.then_some(i))
            };
            (t.elapsed(), indexed(&nodes, &tables))
        }
    };
    let discovery = t.elapsed() - prep;
    let t = Instant::now();
    let edges = conflicts.finish(&nodes, rules);
    let materialize = t.elapsed();
    let graph = ExecutionGraph::new(nodes, edges);
    let elapsed = start.elapsed();
    emit(
        &graph,
        &format!(
            "{},{},{},{},{}",
            resources.as_nanos(),
            prep.as_nanos(),
            discovery.as_nanos(),
            materialize.as_nanos(),
            elapsed.as_nanos()
        ),
    );
}

fn emit(graph: &ExecutionGraph, timing: &str) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|v| v.split_whitespace().next())
        .unwrap_or("");
    println!("{timing},{peak}");
    std::io::Write::write_all(&mut std::io::stdout().lock(), &snapshot(graph)).unwrap();
}

// Replay short-circuit evaluation in the parent using the truth table. This
// counts actual predicate invocations implied by each path without increments
// in the timed loops. Hits count distinct (rule, node) matches per column.
#[derive(Default)]
struct Counts {
    src_calls: usize,
    dst_calls: usize,
    visits: usize,
    nonforward: usize,
    duplicates: usize,
}

fn counts(
    nodes: &[JobNode],
    rules: &[PrecedenceRule],
    edges: usize,
    lazy: bool,
) -> ([Counts; 3], usize, usize) {
    let flags = prepare(nodes, rules, |_, hit| Some(hit));
    let ids = prepare(nodes, rules, |i, hit| hit.then_some(i));
    let n = nodes.len();
    let mut baseline = Counts {
        visits: n * (n - 1) / 2,
        ..Default::default()
    };
    let mut matches = 0;
    for (i, a) in nodes.iter().enumerate() {
        for (j, b) in nodes.iter().enumerate().skip(i + 1) {
            for t in &flags {
                if t.rule.same_cwd && a.cwd != b.cwd {
                    continue;
                }
                baseline.src_calls += 1;
                if t.src[i] {
                    baseline.dst_calls += 1;
                    if t.dst[j] {
                        matches += 1;
                        break;
                    }
                }
            }
        }
    }
    assert_eq!(matches, edges);
    let eager = || Counts {
        src_calls: n * rules.len(),
        dst_calls: n * rules.len(),
        ..Default::default()
    };
    let cache = Counts {
        visits: baseline.visits,
        ..eager()
    };
    let mut index = eager();
    let (mut src, mut dst, mut accepted) = (0, 0, 0);
    for t in ids {
        src += t.src.len();
        dst += t.dst.len();
        for i in t.src {
            let start = t.dst.partition_point(|&j| j <= i);
            index.nonforward += start;
            index.visits += t.dst.len() - start;
            accepted += t.dst[start..]
                .iter()
                .filter(|&&j| !t.rule.same_cwd || nodes[i].cwd == nodes[j].cwd)
                .count();
        }
    }
    index.duplicates = accepted - edges;
    if !lazy {
        return ([baseline, cache, index], src, dst);
    }
    let tables = prepare_lazy(nodes, rules);
    let mut delayed = Counts {
        src_calls: n * rules.len(),
        ..Default::default()
    };
    for t in &tables {
        if let Some(first) = t.src.first() {
            delayed.dst_calls += n - first - 1;
        }
        for &i in &t.src {
            let start = t.dst.partition_point(|&j| j <= i);
            delayed.nonforward += start;
            delayed.visits += t.dst.len() - start;
        }
    }
    assert_eq!(delayed.visits, index.visits);
    delayed.duplicates = index.duplicates;
    ([baseline, index, delayed], src, dst)
}

// The normal builder supplies a single cwd and today's rules do not overlap.
// Force both conditions, including the case where the earlier rule is ineligible.
fn check_priority_and_cwd() {
    let mut nodes = build_nodes(
        &["true".to_owned(), "true".to_owned(), "true".to_owned()],
        Some("/tmp"),
        Some(&env()),
        Actor::Human,
    )
    .unwrap();
    nodes[1].cwd = "/other".into();
    let first = PrecedenceRule {
        name: "first",
        same_cwd: true,
        match_src: |_| true,
        match_dst: |_| true,
    };
    let rules = [
        first,
        PrecedenceRule {
            name: "fallback",
            same_cwd: false,
            ..first
        },
    ];
    for active in [&rules[..1], &rules[..]] {
        let expected = scan_precedence(&nodes, None, |a, b| {
            active
                .iter()
                .find(|r| {
                    (!r.same_cwd || a.cwd == b.cwd)
                        && (r.match_src)(&a.parsed)
                        && (r.match_dst)(&b.parsed)
                })
                .map(|r| r.name)
        })
        .0;
        assert_eq!(
            cached(&nodes, &prepare(&nodes, active, |_, hit| Some(hit))),
            expected
        );
        assert_eq!(
            indexed(&nodes, &prepare(&nodes, active, |i, hit| hit.then_some(i))),
            expected
        );
        assert_eq!(indexed(&nodes, &prepare_lazy(&nodes, active)), expected);
        let (metrics, _, _) = counts(&nodes, active, expected.iter().map(Vec::len).sum(), false);
        assert_eq!(metrics[2].duplicates, active.len() - 1);
    }
}

#[derive(Parser)]
struct Args {
    #[arg(long, hide = true)]
    bench: bool,
    #[arg(long, default_value = "6")]
    repeat: NonZeroUsize,
    #[arg(long)]
    case: Option<String>,
    #[arg(long, hide = true)]
    worker: Option<usize>,
    /// Compare original, eager Indexed and lazy Indexed instead of experiment 5.
    #[arg(long)]
    lazy: bool,
    /// Compare original, Lazy Indexed and Lazy Indexed carrying conflict keys.
    #[arg(long, conflicts_with = "lazy")]
    carry: bool,
}

fn main() {
    let args = Args::parse();
    let lazy = args.lazy || args.carry;
    let methods = if args.carry {
        [Original, Lazy, Carry]
    } else if args.lazy {
        [Original, Indexed, Lazy]
    } else {
        [Deferred, Cached, Indexed]
    };
    if let Some(id) = args.worker {
        let (case, n) = cases(lazy).nth(id / 3).unwrap();
        sample(&commands(case, n), methods[id % 3]);
        return;
    }
    check_priority_and_cwd();
    let exe = std::env::current_exe().unwrap();
    let orders = [
        [0, 1, 2],
        [2, 1, 0],
        [1, 2, 0],
        [0, 2, 1],
        [2, 0, 1],
        [1, 0, 2],
    ];
    println!("case,jobs,trial,method,src_calls,dst_calls,src_hits,dst_hits,pair_visits,nonforward_pruned,duplicates,precedence_edges,total_edges,resource_ns,prepare_ns,discovery_ns,materialize_ns,total_ns,peak_kib");
    let mut matched = false;
    for (id, (case, n)) in cases(lazy).enumerate() {
        if args.case.as_deref().is_some_and(|name| name != case) {
            continue;
        }
        matched = true;
        let graph = build_graph_all_pairs(
            &commands(case, n),
            Some("/tmp"),
            Some(&env()),
            Actor::Human,
            None,
        )
        .unwrap();
        let expected = snapshot(&graph);
        let edges = graph
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Precedence)
            .count();
        let (metrics, src, dst) = counts(&graph.nodes, RULES, edges, lazy);
        for trial in 1..=args.repeat.get() {
            for m in orders[(trial - 1) % orders.len()] {
                let name = methods[m].name();
                let mut worker = Command::new(&exe);
                if args.lazy {
                    worker.arg("--lazy");
                } else if args.carry {
                    worker.arg("--carry");
                }
                let output = worker
                    .arg("--worker")
                    .arg((3 * id + m).to_string())
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{case} {name}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let mut parts = output.stdout.splitn(2, |&b| b == b'\n');
                let timing = std::str::from_utf8(parts.next().unwrap()).unwrap();
                assert!(
                    parts.next() == Some(expected.as_slice()),
                    "{case} {n} {name} graph mismatch"
                );
                let c = &metrics[if args.carry && m != 0 { 2 } else { m }];
                println!(
                    "{case},{n},{trial},{name},{},{},{src},{dst},{},{},{},{edges},{},{timing}",
                    c.src_calls,
                    c.dst_calls,
                    c.visits,
                    c.nonforward,
                    c.duplicates,
                    graph.edges.len()
                );
            }
        }
    }
    assert!(matched, "unknown workload");
}
