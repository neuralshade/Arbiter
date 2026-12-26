//! Compare the original planner with the public production entry point.
//! Each worker builds one graph, then serializes it outside the timed section.
use arbiter::graph::{bench::build_graph_all_pairs, build_graph, Actor, ExecutionGraph};
use clap::Parser;
use std::{collections::BTreeMap, num::NonZeroUsize, process::Command, time::Instant};

const CASES: &[(&str, usize)] = &[
    ("pairs", 2),
    ("pairs", 5),
    ("pairs", 10),
    ("pairs", 25),
    ("pairs", 50),
    ("no-src", 1000),
    ("no-dst", 1000),
    ("few-src", 1000),
    ("few-dst", 1000),
    ("late-src", 1000),
    ("reversed", 1000),
    ("duplicates", 128),
    ("independent", 1000),
    ("pairs", 1000),
    ("hot", 1000),
    ("readers", 1000),
    ("mixed", 1000),
    ("overlap", 1000),
    ("dense", 250),
    ("dense4", 250),
    ("cargo-disjoint", 250),
    ("cargo-readers", 250),
    ("cargo-partial", 250),
    ("cargo-shared", 250),
    ("profiles", 120),
    ("pairs", 10000),
];

fn resource_command(case: &str, i: usize) -> String {
    let key = i / 2;
    let resources = match case {
        "independent" => format!("res{i}"),
        "pairs" => format!("res{key}"),
        "hot" if i < 100 => "hot".into(),
        "hot" => format!("res{i}"),
        "readers" => "r:shared".into(),
        "mixed" if i % 100 == 0 => "w:shared".into(),
        "mixed" => "r:shared".into(),
        "overlap" => format!("w:a{key},r:b{},w:b{},w:c{}", i / 4, i / 4, i / 8),
        "dense" => "shared".into(),
        "dense4" => "a,b,c,d".into(),
        _ => unreachable!(),
    };
    format!("true --resources={resources}")
}

fn command(case: &str, i: usize, n: usize) -> String {
    let build = match case {
        "no-src" => false,
        "no-dst" => true,
        "few-src" => i < 3,
        "few-dst" => i < n - 3,
        "late-src" => i == n - 2,
        "reversed" => i >= n / 2,
        _ => i < n / 2,
    };
    let task = if build { "cargo build" } else { "cargo test" };
    match case {
        "no-src" | "no-dst" | "few-src" | "few-dst" | "late-src" | "reversed"
        | "cargo-disjoint" => format!("{task} --resources=res{i}"),
        "cargo-readers" | "duplicates" => format!("{task} --resources=r:shared"),
        "cargo-partial" => format!("{task} --resources=res{}", i % (n / 2)),
        "cargo-shared" => task.to_owned(),
        "profiles" => {
            let cmds = [
                "apt update",
                "apt install tool",
                "git fetch",
                "git merge",
                "terraform init",
                "terraform plan",
                "terraform apply",
                "npm ci",
                "npm run build",
                "cargo build",
                "cargo test",
                "cargo clean",
            ];
            cmds[i % cmds.len()].into()
        }
        _ => resource_command(case, i),
    }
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

#[derive(Parser)]
struct Args {
    #[arg(long, hide = true)]
    bench: bool,
    #[arg(long, default_value = "4")]
    repeat: NonZeroUsize,
    #[arg(long)]
    case: Option<String>,
    #[arg(long)]
    jobs: Option<usize>,
    #[arg(long, hide = true)]
    worker: Option<usize>,
}

fn sample(id: usize) {
    let (case, n) = CASES[id / 2];
    let commands: Vec<_> = (0..n).map(|i| command(case, i, n)).collect();
    let env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
    let planner = if id % 2 == 0 {
        build_graph_all_pairs
    } else {
        build_graph
    };
    let start = Instant::now();
    let graph = planner(&commands, Some("/tmp"), Some(&env), Actor::Human, None).unwrap();
    let elapsed = start.elapsed();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|v| v.split_whitespace().next())
        .unwrap_or("");
    println!("{},{},{}", graph.edges.len(), elapsed.as_nanos(), peak);
    std::io::Write::write_all(&mut std::io::stdout(), &snapshot(&graph)).unwrap();
}

fn main() {
    let args = Args::parse();
    if let Some(id) = args.worker {
        return sample(id);
    }
    let exe = std::env::current_exe().unwrap();
    let mut matched = false;
    println!("case,jobs,trial,method,edges,total_ns,peak_kib");
    for (id, &(case, n)) in CASES.iter().enumerate() {
        if args.case.as_deref().is_some_and(|name| name != case)
            || args.jobs.is_some_and(|jobs| jobs != n)
        {
            continue;
        }
        matched = true;
        let mut expected = None;
        for trial in 1..=args.repeat.get() {
            // The first worker is the exhaustive baseline. Alternate thereafter.
            for index in [0, 1] {
                let method = (trial - 1 + index) % 2;
                let name = ["original", "production"][method];
                let out = Command::new(&exe)
                    .arg("--worker")
                    .arg((2 * id + method).to_string())
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{case} {name}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let mut parts = out.stdout.splitn(2, |&b| b == b'\n');
                let timing = std::str::from_utf8(parts.next().unwrap()).unwrap();
                let graph = parts.next().unwrap();
                let reference = expected.get_or_insert_with(|| graph.to_vec());
                assert!(
                    graph == reference.as_slice(),
                    "{case} {n} {name} graph mismatch"
                );
                println!("{case},{n},{trial},{name},{timing}");
            }
        }
    }
    assert!(matched, "no matching workload");
}
