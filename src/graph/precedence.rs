//! Match forward precedence pairs in declaration order.
#[cfg(test)]
use super::JobNode;
use super::ParsedCommand;

#[derive(Clone, Copy)]
pub struct PrecedenceRule {
    pub name: &'static str,
    pub same_cwd: bool,
    pub match_src: fn(&ParsedCommand) -> bool,
    pub match_dst: fn(&ParsedCommand) -> bool,
}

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

pub(super) const PRECEDENCE_RULES: &[PrecedenceRule] = &[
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

#[cfg(test)]
pub(super) type Matches = Vec<Vec<(usize, &'static str)>>;

#[cfg(test)]
pub(super) fn discover(nodes: &[JobNode], rules: &[PrecedenceRule]) -> Matches {
    let mut rows = vec![Vec::new(); nodes.len()];
    for rule in rules {
        let sources: Vec<_> = nodes
            .iter()
            .enumerate()
            .filter_map(|(i, node)| (rule.match_src)(&node.parsed).then_some(i))
            .collect();
        let Some(&first) = sources.first() else {
            continue;
        };
        // Earlier destinations cannot follow any matching source.
        let destinations: Vec<_> = nodes
            .iter()
            .enumerate()
            .skip(first + 1)
            .filter_map(|(i, node)| (rule.match_dst)(&node.parsed).then_some(i))
            .collect();
        for i in sources {
            let start = destinations.partition_point(|&j| j <= i);
            for &j in &destinations[start..] {
                if !rule.same_cwd || nodes[i].cwd == nodes[j].cwd {
                    rows[i].push((j, rule.name));
                }
            }
        }
    }
    for row in &mut rows {
        // Stable sort keeps the first applicable rule for each destination.
        row.sort_by_key(|&(j, _)| j);
        row.dedup_by_key(|entry| entry.0);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{build_nodes, Actor};
    use std::collections::BTreeMap;

    #[test]
    fn first_matching_rule_wins_only_when_cwd_matches() {
        let mut nodes = build_nodes(
            &vec!["true".to_owned(); 3],
            Some("/tmp"),
            Some(&BTreeMap::new()),
            Actor::Human,
        )
        .unwrap();
        nodes[2].cwd = "/other".into();
        let first = PrecedenceRule {
            name: "first",
            same_cwd: true,
            match_src: |_| true,
            match_dst: |_| true,
        };
        let fallback = PrecedenceRule {
            name: "fallback",
            same_cwd: false,
            ..first
        };
        assert_eq!(
            discover(&nodes, &[first, fallback]),
            vec![
                vec![(1, "first"), (2, "fallback")],
                vec![(2, "fallback")],
                vec![]
            ]
        );
    }

    #[test]
    fn skips_unreachable_destinations() {
        let commands = ["echo", "true", "false"].map(String::from);
        let nodes = build_nodes(
            &commands,
            Some("/tmp"),
            Some(&BTreeMap::new()),
            Actor::Human,
        )
        .unwrap();
        let absent = PrecedenceRule {
            name: "absent",
            same_cwd: false,
            match_src: |_| false,
            match_dst: |_| panic!("no source"),
        };
        let late = PrecedenceRule {
            name: "late",
            match_src: |p| p.primary_bin == "true",
            match_dst: |p| {
                assert_eq!(p.primary_bin, "false");
                true
            },
            ..absent
        };
        assert_eq!(
            discover(&nodes, &[absent, late]),
            vec![vec![], vec![(2, "late")], vec![]]
        );
    }
}
