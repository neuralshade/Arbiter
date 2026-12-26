//! Reference checks for graph planning. Keep this exhaustive scan independent
//! of the planner's candidate selection and edge construction.
use super::*;
use crate::resources::ResourceMode;

fn compare_all_pairs(commands: &[String], overrides: Option<&HashMap<String, ResourceSpec>>) {
    let graph = build_graph(
        commands,
        Some("/tmp"),
        Some(&BTreeMap::new()),
        Actor::Human,
        overrides,
    )
    .unwrap();
    let original = reference::build_graph_all_pairs(
        commands,
        Some("/tmp"),
        Some(&BTreeMap::new()),
        Actor::Human,
        overrides,
    )
    .unwrap();
    assert_eq!(graph.node_map, original.node_map);
    assert_eq!(
        serde_json::to_vec(&graph.edges).unwrap(),
        serde_json::to_vec(&original.edges).unwrap()
    );
    assert_eq!(graph.nodes.len(), commands.len());
    assert_eq!(graph.node_map.len(), commands.len());
    let mut edges = graph.edges.iter();

    for (i, a) in graph.nodes.iter().enumerate() {
        assert_eq!(a.index, i);
        assert_eq!(a.id, format!("j{}", i + 1));
        assert_eq!(a.raw, commands[i]);
        assert_eq!(graph.node_map[&a.id], i);

        for b in &graph.nodes[i + 1..] {
            let rule = PRECEDENCE_RULES.iter().find(|rule| {
                (!rule.same_cwd || a.cwd == b.cwd)
                    && (rule.match_src)(&a.parsed)
                    && (rule.match_dst)(&b.parsed)
            });
            let mut shared = Vec::new();
            if rule.is_none() {
                // Examine each resource once, even when a job both reads and writes it.
                let resources: BTreeSet<_> = a
                    .serializes_on
                    .iter()
                    .chain(&a.reads)
                    .chain(&a.writes)
                    .collect();
                for key in resources {
                    let conflict = (a.serializes_on.contains(key) && b.serializes_on.contains(key))
                        || (a.writes.contains(key)
                            && (b.reads.contains(key) || b.writes.contains(key)))
                        || (a.reads.contains(key) && b.writes.contains(key));
                    if conflict && !is_parallel_resource(key, overrides) {
                        shared.push(key.clone());
                    }
                }
                if shared.is_empty() {
                    continue;
                }
            }

            // Consume in submission order so duplicate, missing and reordered
            // edges are visible even when the total count is correct.
            let pair = (&a.id, &b.id);
            let edge = edges
                .next()
                .unwrap_or_else(|| panic!("missing {pair:?} for {commands:?}"));
            assert_eq!((&edge.src, &edge.dst), pair, "{commands:?}");
            assert_eq!(edge.shared_resources, shared, "{pair:?}");
            assert_eq!(edge.overridable, rule.is_none(), "{pair:?}");
            assert_eq!(
                edge.resolved_action,
                rule.map(|_| EdgeAction::Serial),
                "{pair:?}"
            );
            assert_eq!(edge.decided_by, None);
            assert_eq!(edge.decision_reason, None);
            if let Some(rule) = rule {
                assert_eq!(edge.kind, EdgeKind::Precedence, "{pair:?}");
                assert_eq!(edge.reason, rule.name);
            } else {
                assert_eq!(edge.kind, EdgeKind::Exclusion, "{pair:?}");
                assert_eq!(
                    edge.reason,
                    format!("shared resource: {}", shared.join(", "))
                );
            }
        }
    }
    assert!(
        edges.next().is_none(),
        "unexpected trailing edges for {commands:?}"
    );
    let order: Vec<_> = graph
        .topo_sort()
        .unwrap()
        .into_iter()
        .map(|n| n.index)
        .collect();
    assert_eq!(order, (0..commands.len()).collect::<Vec<_>>());
}

#[test]
fn empty_singleton_and_duplicate_jobs() {
    for size in [0, 1, 12] {
        compare_all_pairs(&vec!["true --resources=b,a,a".into(); size], None);
        compare_all_pairs(&vec!["true --resources=r:a".into(); size], None);
    }
}

#[test]
fn precedence_with_and_without_shared_resources() {
    let mut commands = [
        "apt update",
        "apt-get install tool",
        "terraform init",
        "terraform plan",
        "terraform apply",
        "git fetch",
        "git pull",
        "npm ci",
        "npm run build",
        "cargo build --resources=a,b",
        "cargo test --resources=b,a",
        "cargo test --resources=c",
        "cargo build --resources=a,b",
    ]
    .map(String::from);
    compare_all_pairs(&commands, None);
    commands.reverse();
    compare_all_pairs(&commands, None);
}

fn overrides() -> HashMap<String, ResourceSpec> {
    [("a", ResourceMode::Parallel), ("cpu", ResourceMode::Serial)]
        .into_iter()
        .map(|(name, mode)| {
            (
                name.to_owned(),
                ResourceSpec {
                    name: name.to_owned(),
                    mode,
                    critical: false,
                },
            )
        })
        .collect()
}

#[test]
fn mixed_access_modes_and_overrides() {
    let overrides = overrides();
    let mut commands = [
        "true --resources=r:a,r:b",
        "true --resources=w:b,w:a",
        "true --resources=a,r:b",
        "true --resources=r:a,w:a,b",
        "true --resources=r:b,w:cpu",
        "true --resources=w:cpu",
        "true --resources=cpu",
        "true --resources=c",
        "cat file.txt",
        "touch file.txt",
        "cat ./file.txt",
        "cat other.txt",
    ]
    .map(String::from);
    // Exercise both directions of each pair and different job IDs.
    for _ in 0..commands.len() {
        compare_all_pairs(&commands, None);
        compare_all_pairs(&commands, Some(&overrides));
        commands.rotate_left(1);
    }
}

#[test]
fn seeded_batches_match_the_exhaustive_scan() {
    let pool = [
        "true --resources=r:z,r:a",
        "true --resources=w:z,r:a,w:a",
        "true --resources=w:a,w:z,w:b",
        "true --resources=w:cpu",
        "true --resources=r:cpu",
        "true --resources=r:b",
        "cargo clean",
        "cargo check",
        "cargo test",
        "cargo build",
        "cargo test --resources=b,z",
        "cargo build --resources=z,b",
        "apt update",
        "apt-get install example",
        "npm ci",
        "npm test",
        "git fetch",
        "git pull",
        "touch ./file",
        "cat file",
    ];
    let overrides = overrides();
    // Fixed seeds exercise repeated jobs and both directions of each access mode.
    for seed in 1..=64_u32 {
        let mut state = seed;
        let commands: Vec<_> = (0..24)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                pool[(state >> 16) as usize % pool.len()].to_owned()
            })
            .collect();
        compare_all_pairs(&commands, None);
        compare_all_pairs(&commands, Some(&overrides));
    }
}

#[test]
fn serial_only_profiles_conflict_with_writers_and_each_other() {
    let commands = ["cargo clean", "cargo check", "cargo clean"].map(String::from);
    compare_all_pairs(&commands, None);
    let graph = build_graph(
        &commands,
        Some("/tmp"),
        Some(&BTreeMap::new()),
        Actor::Human,
        None,
    )
    .unwrap();
    assert!(graph.nodes[0].writes.is_empty());
    assert_eq!(graph.edges.len(), 3);
}
