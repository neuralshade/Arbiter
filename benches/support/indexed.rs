use crate::planning::{candidates, merge, Rows};
use arbiter::graph::bench::{exclusion_edge, materialize_precedence, PrecedenceRule};
use arbiter::graph::{Edge, JobNode};

pub type Matches = Rows<&'static str>;

pub struct Table<T> {
    pub rule: PrecedenceRule,
    pub src: Vec<T>,
    pub dst: Vec<T>,
}

// A destination can only follow an earlier source. Evaluate all source
// predicates, then skip the prefix that cannot yield a forward edge.
pub fn prepare_lazy(nodes: &[JobNode], rules: &[PrecedenceRule]) -> Vec<Table<usize>> {
    rules
        .iter()
        .map(|&rule| {
            let src: Vec<_> = nodes
                .iter()
                .enumerate()
                .filter_map(|(i, node)| (rule.match_src)(&node.parsed).then_some(i))
                .collect();
            let start = src.first().map_or(nodes.len(), |i| i + 1);
            let dst = nodes
                .iter()
                .enumerate()
                .skip(start)
                .filter_map(|(i, node)| (rule.match_dst)(&node.parsed).then_some(i))
                .collect();
            Table { rule, src, dst }
        })
        .collect()
}

pub fn indexed(nodes: &[JobNode], tables: &[Table<usize>]) -> Matches {
    let mut rows = vec![Vec::new(); nodes.len()];
    for t in tables {
        for &i in &t.src {
            let start = t.dst.partition_point(|&j| j <= i);
            for &j in &t.dst[start..] {
                if !t.rule.same_cwd || nodes[i].cwd == nodes[j].cwd {
                    rows[i].push((j, t.rule.name));
                }
            }
        }
    }
    for row in &mut rows {
        // Stable ordering retains the first matching rule for each pair.
        row.sort_by_key(|&(j, _)| j);
        row.dedup_by_key(|entry| entry.0);
    }
    rows
}

fn conflicts(nodes: &[JobNode]) -> Rows<()> {
    let (ids, _) = candidates(nodes);
    ids.into_iter()
        .map(|row| row.into_iter().map(|j| (j, ())).collect())
        .collect()
}
fn materialize(nodes: &[JobNode], conflicts: Rows<()>, rules: Matches) -> Vec<Edge> {
    let (edges, _) = merge(
        conflicts,
        rules,
        |i, j, ()| exclusion_edge(&nodes[i], &nodes[j], None).expect("invalid exclusion"),
        |i, j, reason| materialize_precedence(&nodes[i], &nodes[j], reason),
    );
    edges
}

// Both variants use the same access-mode checks and precedence merge.
pub enum Conflicts<'a> {
    Pairs(Rows<()>),
    Carried {
        keys: Vec<&'a str>,
        hits: Rows<usize>,
    },
}

impl<'a> Conflicts<'a> {
    pub fn discover(nodes: &'a [JobNode], carry: bool) -> Self {
        if !carry {
            return Self::Pairs(conflicts(nodes));
        }
        // Number keys in lexical order so tuple sorting also orders the reason.
        let mut groups: Vec<_> = crate::planning::users_by_key(nodes).into_iter().collect();
        groups.sort_unstable_by_key(|&(key, _)| key);
        let mut hits = vec![Vec::new(); nodes.len()];
        let mut keys = Vec::with_capacity(groups.len());
        for (id, (key, users)) in groups.into_iter().enumerate() {
            keys.push(key);
            users.pairs(key, nodes, |i, dsts| {
                hits[i].extend(dsts.iter().map(|&j| (j, id)))
            });
        }
        for row in &mut hits {
            row.sort_unstable();
            row.dedup();
        }
        Self::Carried { keys, hits }
    }

    pub fn finish(self, nodes: &[JobNode], rules: Matches) -> Vec<Edge> {
        match self {
            Self::Pairs(rows) => materialize(nodes, rows, rules),
            Self::Carried { keys, hits } => {
                // Borrow each group until the merge decides whether precedence wins.
                let rows = hits.iter().map(|row| {
                    row.chunk_by(|a, b| a.0 == b.0)
                        .map(|group| (group[0].0, group))
                });
                crate::planning::merge_rows(
                    rows,
                    rules,
                    |i, j, group| {
                        let shared_resources: Vec<_> =
                            group.iter().map(|&(_, id)| keys[id].to_owned()).collect();
                        Edge {
                            src: nodes[i].id.clone(),
                            dst: nodes[j].id.clone(),
                            kind: arbiter::graph::EdgeKind::Exclusion,
                            reason: format!("shared resource: {}", shared_resources.join(", ")),
                            shared_resources,
                            overridable: true,
                            resolved_action: None,
                            decided_by: None,
                            decision_reason: None,
                        }
                    },
                    |i, j, reason| materialize_precedence(&nodes[i], &nodes[j], reason),
                )
                .0
            }
        }
    }
}
