//! Assemble the final graph in submission order, with one edge per pair.
use super::precedence::PrecedenceRule;
use super::*;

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

pub fn build_edges(
    nodes: &[JobNode],
    overrides: Option<&HashMap<String, ResourceSpec>>,
    rules: &[PrecedenceRule],
) -> Vec<Edge> {
    let conflicts = conflicts::discover(nodes, overrides);
    let matches = precedence::discover(nodes, rules);
    let mut edges = Vec::new();
    // Consume one source row at a time so its temporary hits can be released.
    for (i, (row, mandatory)) in conflicts.rows.into_iter().zip(matches).enumerate() {
        let source = &nodes[i];
        let mut mandatory = mandatory.into_iter().peekable();
        let make_rule =
            |(j, reason): (usize, &str)| materialize_precedence(source, &nodes[j], reason);
        for group in row.chunk_by(|a, b| a.destination == b.destination) {
            let dst = group[0].destination;
            while let Some(pair) = mandatory.next_if(|(j, _)| *j < dst) {
                edges.push(make_rule(pair));
            }
            if let Some(pair) = mandatory.next_if(|(j, _)| *j == dst) {
                edges.push(make_rule(pair));
            } else {
                let shared_resources = group
                    .iter()
                    .map(|hit| conflicts.keys[hit.resource_id].to_owned())
                    .collect();
                edges.push(materialize_exclusion(source, &nodes[dst], shared_resources));
            }
        }
        edges.extend(mandatory.map(make_rule));
    }
    edges
}

fn materialize_exclusion(a: &JobNode, b: &JobNode, shared_resources: Vec<String>) -> Edge {
    Edge {
        src: a.id.clone(),
        dst: b.id.clone(),
        kind: EdgeKind::Exclusion,
        reason: format!("shared resource: {}", shared_resources.join(", ")),
        shared_resources,
        overridable: true,
        resolved_action: None,
        decided_by: None,
        decision_reason: None,
    }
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
