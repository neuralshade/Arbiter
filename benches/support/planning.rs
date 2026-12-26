use arbiter::graph::{Edge, JobNode};
use arbiter::resources::is_parallel_resource;
use std::collections::HashMap;

#[derive(Default)]
pub struct Users {
    readers: Vec<usize>,
    writers: Vec<usize>,
    serial: Vec<usize>,
}

// Store destinations by source. Only actual exclusions may suppress a rule.
pub type Rows<T> = Vec<Vec<(usize, T)>>;

pub fn users_by_key(nodes: &[JobNode]) -> HashMap<&str, Users> {
    let mut index: HashMap<&str, Users> = HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        for key in node.reads.difference(&node.writes) {
            index.entry(key).or_default().readers.push(i);
        }
        for key in &node.writes {
            index.entry(key).or_default().writers.push(i);
        }
        // Some profiles serialize a resource without declaring a write.
        for key in &node.serializes_on {
            index.entry(key).or_default().serial.push(i);
        }
    }
    index.retain(|key, _| !is_parallel_resource(key, None));
    index
}

impl Users {
    pub fn pairs(&self, key: &str, nodes: &[JobNode], mut emit: impl FnMut(usize, &[usize])) {
        for (pos, &i) in self.writers.iter().enumerate() {
            emit(i, &self.writers[pos + 1..]);
            for &j in &self.readers {
                emit(i.min(j), &[i.max(j)]);
            }
        }
        // Writer/writer pairs are already covered above.
        for &i in &self.serial {
            if !nodes[i].writes.contains(key) {
                for &j in &self.serial {
                    if j != i && (i < j || nodes[j].writes.contains(key)) {
                        emit(i.min(j), &[i.max(j)]);
                    }
                }
            }
        }
    }
}

pub fn candidates(nodes: &[JobNode]) -> (Vec<Vec<usize>>, usize) {
    let mut candidates = vec![Vec::new(); nodes.len()];
    for (key, users) in users_by_key(nodes) {
        users.pairs(key, nodes, |i, dst| candidates[i].extend_from_slice(dst));
    }
    let mut count = 0;
    for ids in &mut candidates {
        ids.sort_unstable();
        ids.dedup();
        count += ids.len();
    }
    (candidates, count)
}

// Pass exclusions to skip pairs already covered by resource conflicts.
pub fn scan_precedence<T>(
    nodes: &[JobNode],
    skip: Option<&Rows<Edge>>,
    classify: impl Fn(&JobNode, &JobNode) -> Option<T>,
) -> (Rows<T>, usize) {
    let mut checked = 0;
    let mut rows = Vec::with_capacity(nodes.len());
    for (i, node) in nodes.iter().enumerate() {
        let mut matches = Vec::new();
        let mut start = i + 1;
        let skipped = skip.map_or(&[][..], |rows| rows[i].as_slice());
        for end in skipped.iter().map(|(j, _)| *j).chain([nodes.len()]) {
            checked += end - start;
            for (offset, b) in nodes[start..end].iter().enumerate() {
                if let Some(edge) = classify(node, b) {
                    matches.push((start + offset, edge));
                }
            }
            start = end + 1;
        }
        rows.push(matches);
    }
    (rows, checked)
}

// Merge by numeric job index, preserving the planner's pair order.
pub fn merge<C, P>(
    exclusions: Rows<C>,
    precedence: Rows<P>,
    make_exclusion: impl Fn(usize, usize, C) -> Edge,
    make_rule: impl Fn(usize, usize, P) -> Edge,
) -> (Vec<Edge>, usize) {
    merge_rows(exclusions, precedence, make_exclusion, make_rule)
}

pub fn merge_rows<C, P, R: IntoIterator<Item = (usize, C)>>(
    exclusions: impl IntoIterator<Item = R>,
    precedence: Rows<P>,
    make_exclusion: impl Fn(usize, usize, C) -> Edge,
    make_rule: impl Fn(usize, usize, P) -> Edge,
) -> (Vec<Edge>, usize) {
    let mut replaced = 0;
    let mut edges = Vec::new();
    for (i, (conflicts, rules)) in exclusions.into_iter().zip(precedence).enumerate() {
        let mut rules = rules.into_iter().peekable();
        for (dst, edge) in conflicts {
            while let Some((j, rule)) = rules.next_if(|(j, _)| *j < dst) {
                edges.push(make_rule(i, j, rule));
            }
            // Take the entire mandatory edge, including its reason and policy flags.
            if let Some((j, rule)) = rules.next_if(|(j, _)| *j == dst) {
                edges.push(make_rule(i, j, rule));
                replaced += 1;
            } else {
                edges.push(make_exclusion(i, dst, edge));
            }
        }
        edges.extend(rules.map(|(j, rule)| make_rule(i, j, rule)));
    }
    (edges, replaced)
}

pub const CASES: &[(&str, usize)] = &[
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

pub fn command(case: &str, i: usize, n: usize) -> String {
    let task = if i < n / 2 {
        "cargo build"
    } else {
        "cargo test"
    };
    match case {
        "cargo-disjoint" => format!("{task} --resources=res{i}"),
        "cargo-readers" => format!("{task} --resources=r:shared"),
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
        _ => crate::support::command(case, i),
    }
}
