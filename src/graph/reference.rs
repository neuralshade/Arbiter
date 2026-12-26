//! Original exhaustive planner, only built for tests and comparisons.
use super::planning::{build_nodes, materialize_precedence};
use super::*;

pub fn build_graph_all_pairs(
    commands: &[String],
    cwd: Option<&str>,
    base_env: Option<&BTreeMap<String, String>>,
    actor: Actor,
    resource_overrides: Option<&HashMap<String, ResourceSpec>>,
) -> Result<ExecutionGraph, String> {
    let nodes = build_nodes(commands, cwd, base_env, actor)?;
    let mut edges = Vec::new();
    for i in 0..nodes.len() {
        for j in (i + 1)..nodes.len() {
            let a = &nodes[i];
            let b = &nodes[j];

            if let Some(edge) =
                precedence_edge(a, b).or_else(|| exclusion_edge(a, b, resource_overrides))
            {
                edges.push(edge);
            }
        }
    }
    Ok(ExecutionGraph::new(nodes, edges))
}

pub fn precedence_edge(a: &JobNode, b: &JobNode) -> Option<Edge> {
    precedence_reason(a, b).map(|reason| materialize_precedence(a, b, reason))
}

pub fn precedence_reason(a: &JobNode, b: &JobNode) -> Option<&'static str> {
    for rule in PRECEDENCE_RULES {
        if rule.same_cwd && a.cwd != b.cwd {
            continue;
        }
        if (rule.match_src)(&a.parsed) && (rule.match_dst)(&b.parsed) {
            return Some(rule.name);
        }
    }

    None
}

pub fn exclusion_edge(
    a: &JobNode,
    b: &JobNode,
    resource_overrides: Option<&HashMap<String, ResourceSpec>>,
) -> Option<Edge> {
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

    let conflict_res: Vec<String> = conflict_set
        .into_iter()
        .filter(|r| !is_parallel_resource(r, resource_overrides))
        .collect();

    (!conflict_res.is_empty()).then(|| Edge {
        src: a.id.clone(),
        dst: b.id.clone(),
        kind: EdgeKind::Exclusion,
        reason: format!("shared resource: {}", conflict_res.join(", ")),
        shared_resources: conflict_res,
        overridable: true,
        resolved_action: None,
        decided_by: None,
        decision_reason: None,
    })
}
