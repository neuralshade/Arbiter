//! Invert the resource sets once and carry key IDs to the final merge.
use super::{is_parallel_resource, JobNode, ResourceSpec};
use std::collections::HashMap;

#[derive(Default)]
struct Users {
    readers: Vec<usize>,
    writers: Vec<usize>,
    serial: Vec<usize>,
}

// Field order gives destination order first, then lexical resource order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Conflict {
    pub destination: usize,
    pub resource_id: usize,
}

pub(super) struct Conflicts<'a> {
    pub keys: Vec<&'a str>,
    pub rows: Vec<Vec<Conflict>>,
}

pub(super) fn discover<'a>(
    nodes: &'a [JobNode],
    overrides: Option<&HashMap<String, ResourceSpec>>,
) -> Conflicts<'a> {
    let mut index: HashMap<&str, Users> = HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        for key in node.reads.difference(&node.writes) {
            index.entry(key).or_default().readers.push(i);
        }
        for key in &node.writes {
            index.entry(key).or_default().writers.push(i);
        }
        for key in &node.serializes_on {
            index.entry(key).or_default().serial.push(i);
        }
    }

    let mut groups: Vec<_> = index
        .into_iter()
        .filter(|(key, _)| !is_parallel_resource(key, overrides))
        .collect();
    groups.sort_unstable_by_key(|&(key, _)| key);
    let mut rows = vec![Vec::new(); nodes.len()];
    let mut keys = Vec::with_capacity(groups.len());
    for (resource_id, (key, users)) in groups.into_iter().enumerate() {
        keys.push(key);
        let hit = |destination| Conflict {
            destination,
            resource_id,
        };
        for (pos, &i) in users.writers.iter().enumerate() {
            rows[i].extend(users.writers[pos + 1..].iter().copied().map(hit));
            for &j in &users.readers {
                rows[i.min(j)].push(hit(i.max(j)));
            }
        }
        // Some profiles serialize without writing. Writer pairs were already
        // covered above. Visit each remaining serial pair in one direction.
        for &i in &users.serial {
            if !nodes[i].writes.contains(key) {
                for &j in &users.serial {
                    if i < j || nodes[j].writes.contains(key) {
                        rows[i.min(j)].push(hit(i.max(j)));
                    }
                }
            }
        }
    }
    for row in &mut rows {
        row.sort_unstable();
        // Serial and read/write conflicts can describe the same key.
        row.dedup();
    }
    Conflicts { keys, rows }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{planning::build_nodes, Actor};
    use std::collections::BTreeMap;

    #[test]
    fn every_combination_of_read_write_and_serial_flags() {
        let mut nodes = build_nodes(
            &vec!["true --resources=r:key".to_owned(); 16],
            Some("/tmp"),
            Some(&BTreeMap::new()),
            Actor::Human,
        )
        .unwrap();
        for (i, node) in nodes.iter_mut().enumerate() {
            if i & 1 == 0 {
                node.reads.clear();
            }
            if i & 2 != 0 {
                node.writes.insert("key".into());
            }
            if i & 4 != 0 {
                node.serializes_on.insert("key".into());
            }
        }
        let conflicts = discover(&nodes, None);
        assert_eq!(conflicts.keys, ["key"]);
        for (i, row) in conflicts.rows.iter().enumerate() {
            let expected: Vec<_> = (i + 1..nodes.len())
                .filter(|&j| {
                    (i & j & 4 != 0) || (i & 2 != 0 && j & 3 != 0) || (i & 1 != 0 && j & 2 != 0)
                })
                .collect();
            assert_eq!(
                row.iter().map(|hit| hit.destination).collect::<Vec<_>>(),
                expected
            );
        }
    }
}
