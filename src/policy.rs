//! Authority policy and TOML profile persistence for Arbiter.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::graph::{Actor, Edge, EdgeAction, EdgeKind, ExecutionGraph};
use crate::resources::{
    is_critical_resource, ResourceMode, ResourceSpec, DEFAULT_CRITICAL_RESOURCES,
};

pub fn default_global_profile_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("arbiter").join("profiles.toml");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("arbiter")
        .join("profiles.toml")
}

pub fn default_local_profile_path(cwd: Option<&str>) -> PathBuf {
    match cwd {
        Some(c) => PathBuf::from(c).join("async.toml"),
        None => std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("async.toml"),
    }
}

#[derive(Debug, Clone)]
pub struct PolicyError {
    pub code: String,
    pub message: String,
}

impl PolicyError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for PolicyError {}

#[derive(Debug, Clone)]
pub struct ProfileRule {
    pub pair: (String, String),
    pub decided_by: String,
    pub reason: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default)]
pub struct PolicyConfig {
    pub resources: HashMap<String, ResourceSpec>,
    pub allow: Vec<ProfileRule>,
    pub deny: Vec<ProfileRule>,
}

fn load_toml_table(path: &Path) -> toml::map::Map<String, toml::Value> {
    if !path.is_file() {
        return toml::map::Map::new();
    }
    let Ok(content) = fs::read_to_string(path) else {
        return toml::map::Map::new();
    };
    match content.parse::<toml::Table>() {
        Ok(tbl) => tbl,
        Err(_) => toml::map::Map::new(),
    }
}

pub fn load_policy(
    cwd: Option<&str>,
    global_path: Option<&Path>,
    local_path: Option<&Path>,
) -> PolicyConfig {
    let g_path = global_path
        .map(PathBuf::from)
        .unwrap_or_else(default_global_profile_path);
    let l_path = local_path
        .map(PathBuf::from)
        .unwrap_or_else(|| default_local_profile_path(cwd));

    let mut config = PolicyConfig::default();
    for &name in DEFAULT_CRITICAL_RESOURCES {
        config.resources.insert(
            name.to_string(),
            ResourceSpec {
                name: name.to_string(),
                mode: ResourceMode::Serial,
                critical: true,
            },
        );
    }

    for path in [&g_path, &l_path] {
        let data = load_toml_table(path);
        if let Some(toml::Value::Table(res_tbl)) = data.get("resources") {
            for (res_name, res_val) in res_tbl {
                if let toml::Value::Table(cfg) = res_val {
                    let mode_str = cfg
                        .get("mode")
                        .and_then(|v| v.as_str())
                        .unwrap_or("serial");
                    let mode = if mode_str == "parallel" {
                        ResourceMode::Parallel
                    } else {
                        ResourceMode::Serial
                    };
                    let critical = cfg
                        .get("critical")
                        .and_then(|v| v.as_bool())
                        .unwrap_or_else(|| DEFAULT_CRITICAL_RESOURCES.contains(&res_name.as_str()));
                    config.resources.insert(
                        res_name.clone(),
                        ResourceSpec {
                            name: res_name.clone(),
                            mode,
                            critical,
                        },
                    );
                }
            }
        }

        if let Some(toml::Value::Array(allow_arr)) = data.get("allow") {
            for entry_val in allow_arr {
                if let toml::Value::Table(entry) = entry_val {
                    if let Some(toml::Value::Array(pair)) = entry.get("pair") {
                        if pair.len() == 2 {
                            let p0 = pair[0]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| pair[0].to_string());
                            let p1 = pair[1]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| pair[1].to_string());
                            config.allow.push(ProfileRule {
                                pair: (p0, p1),
                                decided_by: entry
                                    .get("decided_by")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("human")
                                    .to_string(),
                                reason: entry
                                    .get("reason")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                kind: "exclusion".to_string(),
                            });
                        }
                    }
                }
            }
        }

        if let Some(toml::Value::Array(deny_arr)) = data.get("deny") {
            for entry_val in deny_arr {
                if let toml::Value::Table(entry) = entry_val {
                    if let Some(toml::Value::Array(pair)) = entry.get("pair") {
                        if pair.len() == 2 {
                            let p0 = pair[0]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| pair[0].to_string());
                            let p1 = pair[1]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| pair[1].to_string());
                            config.deny.push(ProfileRule {
                                pair: (p0, p1),
                                decided_by: entry
                                    .get("decided_by")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("human")
                                    .to_string(),
                                reason: entry
                                    .get("reason")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                kind: entry
                                    .get("kind")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("exclusion")
                                    .to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    config
}

fn pair_matches(pair: &(String, String), cmd_a: &str, cmd_b: &str) -> bool {
    (pair.0 == cmd_a && pair.1 == cmd_b) || (pair.0 == cmd_b && pair.1 == cmd_a)
}

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    pub global_path: PathBuf,
    pub local_path: PathBuf,
    pub config: PolicyConfig,
}

impl PolicyEngine {
    pub fn new(
        cwd: Option<&str>,
        global_path: Option<&Path>,
        local_path: Option<&Path>,
    ) -> Self {
        let g_path = global_path
            .map(PathBuf::from)
            .unwrap_or_else(default_global_profile_path);
        let l_path = local_path
            .map(PathBuf::from)
            .unwrap_or_else(|| default_local_profile_path(cwd));
        let config = load_policy(cwd, Some(&g_path), Some(&l_path));
        Self {
            global_path: g_path,
            local_path: l_path,
            config,
        }
    }

    pub fn apply_saved_rules(&self, graph: &mut ExecutionGraph) {
        for edge in &mut graph.edges {
            let a_raw = graph.nodes[graph.node_map[&edge.src]].raw.clone();
            let b_raw = graph.nodes[graph.node_map[&edge.dst]].raw.clone();

            for rule in &self.config.deny {
                if pair_matches(&rule.pair, &a_raw, &b_raw) {
                    if rule.kind == "precedence" {
                        edge.kind = EdgeKind::Precedence;
                        edge.overridable = false;
                    }
                    edge.resolved_action = Some(EdgeAction::Serial);
                    edge.decided_by = Some(rule.decided_by.clone());
                    edge.decision_reason = Some(if rule.reason.is_empty() {
                        "profile [[deny]]".to_string()
                    } else {
                        rule.reason.clone()
                    });
                }
            }

            if edge.kind == EdgeKind::Exclusion && edge.resolved_action.is_none() {
                for rule in &self.config.allow {
                    if pair_matches(&rule.pair, &a_raw, &b_raw) {
                        edge.resolved_action = Some(EdgeAction::Parallel);
                        edge.decided_by = Some(rule.decided_by.clone());
                        edge.decision_reason = Some(if rule.reason.is_empty() {
                            "profile [[allow]]".to_string()
                        } else {
                            rule.reason.clone()
                        });
                    }
                }
            }
        }
    }

    fn find_edge_indices(&self, graph: &ExecutionGraph, pair: (&str, &str)) -> Vec<usize> {
        let (p0, p1) = pair;
        let mut matched = Vec::new();
        for (idx, edge) in graph.edges.iter().enumerate() {
            let a = graph.node(&edge.src);
            let b = graph.node(&edge.dst);
            let a_match0 = p0 == a.id || p0 == a.raw;
            let b_match1 = p1 == b.id || p1 == b.raw;
            let a_match1 = p1 == a.id || p1 == a.raw;
            let b_match0 = p0 == b.id || p0 == b.raw;
            if (a_match0 && b_match1) || (a_match1 && b_match0) {
                matched.push(idx);
            }
        }
        matched
    }

    pub fn apply_decision(
        &self,
        graph: &mut ExecutionGraph,
        pair: (&str, &str),
        action: EdgeAction,
        actor: Actor,
        reason: &str,
        permanent: bool,
        target_path: Option<&Path>,
    ) -> Result<Vec<Edge>, PolicyError> {
        if permanent && actor != Actor::Human {
            return Err(PolicyError::new(
                "POLICY_DENIED",
                "POLICY_DENIED: permanent profile writes require actor=human",
            ));
        }

        if actor == Actor::Agent && reason.trim().is_empty() {
            return Err(PolicyError::new(
                "REASON_REQUIRED",
                "REASON_REQUIRED: actor=agent must provide a non-empty reason",
            ));
        }

        let indices = self.find_edge_indices(graph, pair);
        if indices.is_empty() {
            return Ok(Vec::new());
        }

        for &idx in &indices {
            let edge = &graph.edges[idx];
            if (edge.kind == EdgeKind::Precedence || !edge.overridable)
                && action == EdgeAction::Parallel
            {
                return Err(PolicyError::new(
                    "PRECEDENCE_LOCKED",
                    format!(
                        "PRECEDENCE_LOCKED: cannot override precedence edge ({})",
                        edge.reason
                    ),
                ));
            }
            if action == EdgeAction::Parallel && actor == Actor::Agent {
                let critical_hits: Vec<&str> = edge
                    .shared_resources
                    .iter()
                    .filter(|r| is_critical_resource(r, Some(&self.config.resources)))
                    .map(|s| s.as_str())
                    .collect();
                if !critical_hits.is_empty() {
                    return Err(PolicyError::new(
                        "CRITICAL_RESOURCE_LOCKED",
                        format!(
                            "CRITICAL_RESOURCE_LOCKED: actor=agent cannot parallelize critical resource(s): {}",
                            critical_hits.join(", ")
                        ),
                    ));
                }
            }
        }

        let mut applied = Vec::with_capacity(indices.len());
        for &idx in &indices {
            let edge = &mut graph.edges[idx];
            if edge.kind == EdgeKind::Exclusion {
                edge.resolved_action = Some(action);
                edge.decided_by = Some(actor.as_str().to_string());
                edge.decision_reason = Some(reason.to_string());
            }
            applied.push(edge.clone());
        }

        if permanent {
            let a_raw = graph.node(&applied[0].src).raw.clone();
            let b_raw = graph.node(&applied[0].dst).raw.clone();
            self.persist_pair_rule(
                (&a_raw, &b_raw),
                action,
                actor.as_str(),
                reason,
                target_path.unwrap_or(&self.global_path),
            )?;
        }

        Ok(applied)
    }

    pub fn persist_resource_mode(
        &self,
        resource_name: &str,
        mode: &str,
        actor: Actor,
        critical: bool,
        target_path: Option<&Path>,
    ) -> Result<(), PolicyError> {
        if actor != Actor::Human {
            return Err(PolicyError::new(
                "POLICY_DENIED",
                "POLICY_DENIED: permanent profile writes require actor=human",
            ));
        }
        let path = target_path.unwrap_or(&self.global_path);
        let mut data = load_toml_table(path);
        let res_entry = data
            .entry("resources".to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if let toml::Value::Table(tbl) = res_entry {
            let mut spec_tbl = toml::map::Map::new();
            spec_tbl.insert("mode".to_string(), toml::Value::String(mode.to_string()));
            spec_tbl.insert("critical".to_string(), toml::Value::Boolean(critical));
            tbl.insert(resource_name.to_string(), toml::Value::Table(spec_tbl));
        }
        write_toml_table(path, &data)
    }

    fn persist_pair_rule(
        &self,
        pair: (&str, &str),
        action: EdgeAction,
        actor: &str,
        reason: &str,
        target_path: &Path,
    ) -> Result<(), PolicyError> {
        let mut data = load_toml_table(target_path);
        let section = if action == EdgeAction::Parallel {
            "allow"
        } else {
            "deny"
        };
        let entries_val = data
            .entry(section.to_string())
            .or_insert_with(|| toml::Value::Array(Vec::new()));
        if let toml::Value::Array(entries) = entries_val {
            let mut entry = toml::map::Map::new();
            entry.insert(
                "pair".to_string(),
                toml::Value::Array(vec![
                    toml::Value::String(pair.0.to_string()),
                    toml::Value::String(pair.1.to_string()),
                ]),
            );
            entry.insert(
                "decided_by".to_string(),
                toml::Value::String(actor.to_string()),
            );
            let final_reason = if reason.is_empty() {
                if action == EdgeAction::Parallel {
                    "human decision"
                } else {
                    "human serial"
                }
            } else {
                reason
            };
            entry.insert(
                "reason".to_string(),
                toml::Value::String(final_reason.to_string()),
            );
            if section == "deny" {
                entry.insert(
                    "kind".to_string(),
                    toml::Value::String("exclusion".to_string()),
                );
            }
            entries.push(toml::Value::Table(entry));
        }
        write_toml_table(target_path, &data)
    }
}

fn write_toml_table(
    path: &Path,
    data: &toml::map::Map<String, toml::Value>,
) -> Result<(), PolicyError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PolicyError::new("IO_ERROR", format!("Failed to create dir: {e}")))?;
    }
    let serialized = toml::to_string_pretty(data)
        .map_err(|e| PolicyError::new("TOML_ERROR", format!("Failed to serialize TOML: {e}")))?;
    fs::write(path, serialized)
        .map_err(|e| PolicyError::new("IO_ERROR", format!("Failed to write TOML: {e}")))?;
    Ok(())
}
