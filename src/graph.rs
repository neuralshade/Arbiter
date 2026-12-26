//! Dependency and conflict graph for Arbiter.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use crate::parser::{parse_command, ParsedCommand};
use crate::resources::{classify_command, is_parallel_resource, norm_path_str, ResourceSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    Human,
    Agent,
    System,
}

impl Actor {
    pub fn as_str(&self) -> &'static str {
        match self {
            Actor::Human => "human",
            Actor::Agent => "agent",
            Actor::System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeKind {
    Precedence,
    Exclusion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeAction {
    Serial,
    Parallel,
}

impl EdgeAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            EdgeAction::Serial => "serial",
            EdgeAction::Parallel => "parallel",
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobNode {
    pub id: String,
    pub index: usize,
    pub raw: String,
    pub parsed: ParsedCommand,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub actor: Actor,
    pub profile: String,
    pub reads: BTreeSet<String>,
    pub writes: BTreeSet<String>,
    pub serializes_on: BTreeSet<String>,
    pub parallel_resources: BTreeSet<String>,
    pub display_resources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub src: String,
    pub dst: String,
    pub kind: EdgeKind,
    pub reason: String,
    pub shared_resources: Vec<String>,
    pub overridable: bool,
    pub resolved_action: Option<EdgeAction>,
    pub decided_by: Option<String>,
    pub decision_reason: Option<String>,
}

impl Edge {
    pub fn is_ambiguous(&self) -> bool {
        self.kind == EdgeKind::Exclusion && self.resolved_action.is_none()
    }
}

use planning::PrecedenceRule;

fn sub(p: &ParsedCommand) -> &str {
    p.args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
        .unwrap_or("")
}

fn npm_script(p: &ParsedCommand) -> &str {
    let non_flags: Vec<&str> = p
        .args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
        .collect();
    non_flags.get(1).copied().unwrap_or("")
}

const PRECEDENCE_RULES: &[PrecedenceRule] = &[
    PrecedenceRule {
        name: "apt update → apt upgrade/install",
        same_cwd: false,
        match_src: |p| matches!(p.primary_bin.as_str(), "apt" | "apt-get") && sub(p) == "update",
        match_dst: |p| {
            matches!(p.primary_bin.as_str(), "apt" | "apt-get")
                && matches!(
                    sub(p),
                    "upgrade" | "install" | "dist-upgrade" | "full-upgrade"
                )
        },
    },
    PrecedenceRule {
        name: "terraform init → terraform plan",
        same_cwd: true,
        match_src: |p| p.primary_bin == "terraform" && sub(p) == "init",
        match_dst: |p| p.primary_bin == "terraform" && sub(p) == "plan",
    },
    PrecedenceRule {
        name: "terraform plan → terraform apply",
        same_cwd: true,
        match_src: |p| p.primary_bin == "terraform" && sub(p) == "plan",
        match_dst: |p| p.primary_bin == "terraform" && sub(p) == "apply",
    },
    PrecedenceRule {
        name: "terraform init → terraform apply",
        same_cwd: true,
        match_src: |p| p.primary_bin == "terraform" && sub(p) == "init",
        match_dst: |p| p.primary_bin == "terraform" && sub(p) == "apply",
    },
    PrecedenceRule {
        name: "git fetch → git merge/pull",
        same_cwd: true,
        match_src: |p| p.primary_bin == "git" && sub(p) == "fetch",
        match_dst: |p| p.primary_bin == "git" && matches!(sub(p), "merge" | "pull"),
    },
    PrecedenceRule {
        name: "npm install/ci → npm test/build",
        same_cwd: true,
        match_src: |p| {
            matches!(p.primary_bin.as_str(), "npm" | "pnpm" | "yarn")
                && matches!(sub(p), "ci" | "install")
        },
        match_dst: |p| {
            matches!(p.primary_bin.as_str(), "npm" | "pnpm" | "yarn")
                && (sub(p) == "test"
                    || (sub(p) == "run" && matches!(npm_script(p), "build" | "dist")))
        },
    },
    PrecedenceRule {
        name: "cargo build → cargo test",
        same_cwd: true,
        match_src: |p| p.primary_bin == "cargo" && sub(p) == "build",
        match_dst: |p| p.primary_bin == "cargo" && sub(p) == "test",
    },
];

#[derive(Debug, Clone)]
pub struct ExecutionGraph {
    pub nodes: Vec<JobNode>,
    pub edges: Vec<Edge>,
    pub node_map: HashMap<String, usize>,
}

impl ExecutionGraph {
    pub fn new(nodes: Vec<JobNode>, edges: Vec<Edge>) -> Self {
        let node_map = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
        Self {
            nodes,
            edges,
            node_map,
        }
    }

    pub fn node(&self, id: &str) -> &JobNode {
        &self.nodes[self.node_map[id]]
    }

    pub fn topo_sort(&self) -> Result<Vec<JobNode>, String> {
        let mut in_degree: HashMap<&str, usize> =
            self.nodes.iter().map(|n| (n.id.as_str(), 0)).collect();
        let mut adj: HashMap<&str, Vec<&str>> = self
            .nodes
            .iter()
            .map(|n| (n.id.as_str(), Vec::new()))
            .collect();

        for edge in &self.edges {
            if edge.kind == EdgeKind::Precedence {
                adj.get_mut(edge.src.as_str())
                    .unwrap()
                    .push(edge.dst.as_str());
                *in_degree.get_mut(edge.dst.as_str()).unwrap() += 1;
            }
        }

        let mut ready: Vec<&JobNode> = self
            .nodes
            .iter()
            .filter(|n| in_degree[n.id.as_str()] == 0)
            .collect();
        ready.sort_by_key(|n| n.index);

        let mut ordered = Vec::with_capacity(self.nodes.len());
        while !ready.is_empty() {
            let curr = ready.remove(0);
            ordered.push(curr.clone());
            for &nxt_id in &adj[curr.id.as_str()] {
                let deg = in_degree.get_mut(nxt_id).unwrap();
                *deg -= 1;
                if *deg == 0 {
                    ready.push(self.node(nxt_id));
                }
            }
            ready.sort_by_key(|n| n.index);
        }

        if ordered.len() != self.nodes.len() {
            return Err("Cycle detected in precedence graph".to_string());
        }
        Ok(ordered)
    }

    pub fn precedence_preds(&self, job_id: &str) -> Vec<&Edge> {
        self.edges
            .iter()
            .filter(|e| e.dst == job_id && e.kind == EdgeKind::Precedence)
            .collect()
    }

    pub fn blocking_exclusion_preds(&self, job_id: &str) -> Vec<&Edge> {
        self.edges
            .iter()
            .filter(|e| {
                e.dst == job_id
                    && e.kind == EdgeKind::Exclusion
                    && e.resolved_action != Some(EdgeAction::Parallel)
            })
            .collect()
    }

    pub fn ambiguous_edges(&self) -> Vec<&Edge> {
        self.edges.iter().filter(|e| e.is_ambiguous()).collect()
    }
}

pub fn build_graph(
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

// Keep the production and experimental planners on the same classification
// and pair semantics without exposing planner internals in normal builds.
use planning::{build_nodes, exclusion_edge, precedence_edge};

#[cfg(feature = "bench-internals")]
#[doc(hidden)]
pub mod bench {
    pub use super::planning::PrecedenceRule;
    pub const RULES: &[PrecedenceRule] = super::PRECEDENCE_RULES;
    pub use super::planning::{
        build_nodes, exclusion_edge, materialize_precedence, precedence_edge, precedence_reason,
    };
}

mod planning {
    use super::*;

    #[derive(Clone, Copy)]
    pub struct PrecedenceRule {
        pub name: &'static str,
        pub same_cwd: bool,
        pub match_src: fn(&ParsedCommand) -> bool,
        pub match_dst: fn(&ParsedCommand) -> bool,
    }

    pub fn build_nodes(
        commands: &[String],
        cwd: Option<&str>,
        base_env: Option<&BTreeMap<String, String>>,
        actor: Actor,
    ) -> Result<Vec<JobNode>, String> {
        let raw_cwd = match cwd {
            Some(c) => c.to_string(),
            None => std::env::current_dir()
                .map_err(|e| format!("Failed to get cwd: {e}"))?
                .to_string_lossy()
                .into_owned(),
        };
        let effective_cwd = norm_path_str(Path::new(&raw_cwd));

        let env_snapshot: BTreeMap<String, String> = match base_env {
            Some(e) => e.clone(),
            None => std::env::vars().collect(),
        };

        let mut nodes = Vec::with_capacity(commands.len());
        for (idx, raw) in commands.iter().enumerate() {
            let parsed = parse_command(raw)?;
            let cls = classify_command(&parsed, &effective_cwd);
            let mut job_env = env_snapshot.clone();
            for (k, v) in &parsed.env_overrides {
                job_env.insert(k.clone(), v.clone());
            }
            nodes.push(JobNode {
                id: format!("j{}", idx + 1),
                index: idx,
                raw: raw.clone(),
                parsed,
                cwd: effective_cwd.clone(),
                env: job_env,
                actor,
                profile: cls.profile,
                reads: cls.reads,
                writes: cls.writes,
                serializes_on: cls.serializes_on,
                parallel_resources: cls.parallel_resources,
                display_resources: cls.display_resources,
            });
        }

        Ok(nodes)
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

    pub fn materialize_precedence(a: &JobNode, b: &JobNode, reason: &str) -> Edge {
        Edge {
            src: a.id.clone(),
            dst: b.id.clone(),
            kind: EdgeKind::Precedence,
            reason: reason.to_string(),
            shared_resources: Vec::new(),
            overridable: false,
            resolved_action: Some(EdgeAction::Serial),
            decided_by: None,
            decision_reason: None,
        }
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
}

pub fn format_plan(graph: &ExecutionGraph) -> Result<String, String> {
    let ordered = graph.topo_sort()?;
    let mut waiting_reasons: HashMap<&str, Vec<String>> = ordered
        .iter()
        .map(|n| (n.id.as_str(), Vec::new()))
        .collect();

    for edge in &graph.edges {
        let src_node = graph.node(&edge.src);
        let dst_node = graph.node(&edge.dst);
        if edge.kind == EdgeKind::Precedence {
            waiting_reasons
                .get_mut(edge.dst.as_str())
                .unwrap()
                .push(format!(
                    "⚠ precedência: {} → {}",
                    src_node.raw, dst_node.raw
                ));
        } else if edge.kind == EdgeKind::Exclusion
            && edge.resolved_action != Some(EdgeAction::Parallel)
        {
            let res_label = edge.shared_resources.join(", ");
            let status_note = match edge.resolved_action {
                None => "exclusão".to_string(),
                Some(a) => format!("exclusão ({})", a.as_str()),
            };
            waiting_reasons
                .get_mut(edge.dst.as_str())
                .unwrap()
                .push(format!("⚠ {status_note}: {} ({res_label})", src_node.raw));
        }
    }

    let immediate_count = ordered
        .iter()
        .filter(|n| waiting_reasons[n.id.as_str()].is_empty())
        .count();
    let waiting_count = ordered.len() - immediate_count;

    let mut lines = vec![format!(
        "PLANO · {} comandos · {} simultâneos, {} aguardando",
        ordered.len(),
        immediate_count,
        waiting_count
    )];

    let max_cmd_len = ordered
        .iter()
        .map(|n| n.raw.len())
        .max()
        .unwrap_or(10)
        .clamp(16, 36);

    for n in &ordered {
        let res_str = if n.display_resources.is_empty() {
            "-".to_string()
        } else {
            n.display_resources.join(", ")
        };
        let cmd_col = format!("{:<width$}", n.raw, width = max_cmd_len);
        let reasons = &waiting_reasons[n.id.as_str()];
        if reasons.is_empty() {
            lines.push(format!(
                "[00:00 ────────]  [{}] {} · {}",
                n.id, cmd_col, res_str
            ));
        } else {
            lines.push(format!(
                "[   ⏳ aguardando] [{}] {} {}",
                n.id,
                cmd_col,
                reasons.join(" ; ")
            ));
        }
    }

    let ambig = graph.ambiguous_edges();
    if !ambig.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "⚠ {} aresta(s) de exclusão não classificada(s) (serial por padrão):",
            ambig.len()
        ));
        for (idx, edge) in ambig.iter().enumerate() {
            let a = graph.node(&edge.src);
            let b = graph.node(&edge.dst);
            lines.push(format!(
                "  ({}) [{}] {}  ⟷  [{}] {}  ({})",
                idx + 1,
                a.id,
                a.raw,
                b.id,
                b.raw,
                edge.shared_resources.join(", ")
            ));
        }
    }

    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod conflicts;
