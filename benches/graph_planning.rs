//! Benchmark interno de planejamento sem executar comandos. Cada amostra roda em
//! um processo separado para isolar o pico de memória (VmHWM no Linux).
//!
//! cargo bench --bench graph_planning
//! cargo bench --bench graph_planning -- --repeat 3 > graph.csv
//!
//! Cada comando declara um recurso. Em "pairs" cada dupla compartilha um
//! recurso; em "hot" os primeiros 100 comandos compartilham o mesmo recurso.
//! cli_us inclui a ordenação interna. audit_scan_us mede só a busca das arestas.
//! all_pairs é o número de pares possíveis, não um contador de visitas.

use arbiter::graph::{build_graph, format_plan, Actor};
use clap::Parser;
use std::{collections::BTreeMap, num::NonZeroUsize, process::Command, time::Instant};

const CASES: &[(&str, usize)] = &[
    ("independent", 1000),
    ("pairs", 1000),
    ("hot", 1000),
    ("dense", 250),
    ("pairs", 5000),
    ("independent", 10000),
    ("pairs", 10000),
];

#[derive(Parser)]
struct Args {
    // Cargo acrescenta --bench ao executar o alvo sem o harness padrão.
    #[arg(long, hide = true)]
    bench: bool,
    #[arg(long, default_value = "1")]
    repeat: NonZeroUsize,
    #[arg(long, hide = true)]
    sample: Option<usize>,
}

fn main() {
    let args = Args::parse();
    if let Some(index) = args.sample {
        let (mode, n) = CASES[index];
        measure(mode, n);
        return;
    }
    let exe = std::env::current_exe().unwrap();
    println!("case,jobs,edges,all_pairs,build_us,sort_us,pred_us,audit_scan_us,cli_us,json_us,json_bytes,peak_kib");
    for _ in 0..args.repeat.get() {
        for (i, case) in CASES.iter().enumerate() {
            let status = Command::new(&exe)
                .arg("--sample")
                .arg(i.to_string())
                .status()
                .unwrap();
            assert!(status.success(), "amostra {case:?}: {status}");
        }
    }
}

fn measure(mode: &str, n: usize) {
    let (group, expected) = match mode {
        "independent" => (1, 0),
        "pairs" => (2, n / 2),
        "hot" => (100, 100 * 99 / 2),
        "dense" => (n, n * (n - 1) / 2),
        _ => panic!(),
    };
    let cmds: Vec<_> = (0..n)
        .map(|i| {
            format!(
                "true --resources=res{}",
                if mode == "hot" && i >= group {
                    i
                } else {
                    i / group
                }
            )
        })
        .collect();
    let env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
    let start = Instant::now();
    let g = build_graph(&cmds, Some("/tmp"), Some(&env), Actor::Human, None).unwrap();
    let build = start.elapsed();
    assert_eq!(g.edges.len(), expected);
    assert_eq!(
        g.nodes.iter().map(|v| v.serializes_on.len()).sum::<usize>(),
        n
    );
    let t = Instant::now();
    let ordered = g.topo_sort().unwrap();
    let sort = t.elapsed();
    assert!(ordered.iter().enumerate().all(|(i, j)| i == j.index));
    let t = Instant::now();
    let count: usize = ordered
        .iter()
        .map(|j| g.precedence_preds(&j.id).len() + g.blocking_exclusion_preds(&j.id).len())
        .sum();
    let pred = t.elapsed();
    assert_eq!(count, expected);
    let t = Instant::now();
    let count: usize = ordered
        .iter()
        .map(|j| {
            g.edges
                .iter()
                .filter(|e| e.src == j.id || e.dst == j.id)
                .count()
        })
        .sum();
    let audit = t.elapsed();
    assert_eq!(count, expected * 2);
    let t = Instant::now();
    let plan = format_plan(&g).unwrap();
    let cli = t.elapsed();
    assert!(!plan.is_empty());
    let t = Instant::now();
    let out = serde_json::to_string(&arbiter::mcp_server::serialize_graph(&g)).unwrap();
    let json = t.elapsed();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.split_whitespace().next())
        .unwrap_or("");
    println!(
        "{mode},{n},{expected},{},{},{},{},{},{},{},{},{peak}",
        n * (n - 1) / 2,
        build.as_micros(),
        sort.as_micros(),
        pred.as_micros(),
        audit.as_micros(),
        cli.as_micros(),
        json.as_micros(),
        out.len()
    );
}
