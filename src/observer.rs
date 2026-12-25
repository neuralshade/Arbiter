//! Lightweight filesystem write observer and collision detector.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::graph::{EdgeAction, EdgeKind, ExecutionGraph, JobNode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStatSnapshot {
    pub exists: bool,
    pub mtime_ns: i128,
    pub size: u64,
}

fn stat_path(path_str: &str) -> HashMap<String, FileStatSnapshot> {
    let mut snaps = HashMap::new();
    let p = Path::new(path_str);
    if !p.exists() {
        snaps.insert(
            path_str.to_string(),
            FileStatSnapshot {
                exists: false,
                mtime_ns: 0,
                size: 0,
            },
        );
        return snaps;
    }

    if let Ok(meta) = fs::metadata(p) {
        let mtime_ns = (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
        snaps.insert(
            path_str.to_string(),
            FileStatSnapshot {
                exists: true,
                mtime_ns,
                size: meta.size(),
            },
        );
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(p) {
                for entry in entries.flatten() {
                    if let Ok(emeta) = fs::symlink_metadata(entry.path()) {
                        let emtime_ns =
                            (emeta.mtime() as i128) * 1_000_000_000 + (emeta.mtime_nsec() as i128);
                        snaps.insert(
                            entry.path().to_string_lossy().into_owned(),
                            FileStatSnapshot {
                                exists: true,
                                mtime_ns: emtime_ns,
                                size: emeta.size(),
                            },
                        );
                    }
                }
            }
        }
    }
    snaps
}

pub fn read_proc_locks() -> Vec<String> {
    let proc_locks = Path::new("/proc/locks");
    if !proc_locks.is_file() {
        return Vec::new();
    }
    fs::read_to_string(proc_locks)
        .map(|s| s.lines().map(String::from).collect())
        .unwrap_or_default()
}

#[derive(Debug, Default)]
pub struct WriteObserver {
    pre: HashMap<String, HashMap<String, FileStatSnapshot>>,
    pub observed_writes: HashMap<String, Vec<String>>,
}

impl WriteObserver {
    pub fn new() -> Self {
        Self::default()
    }

    fn declared_fs_paths(node: &JobNode) -> Vec<&str> {
        node.writes
            .iter()
            .filter_map(|r| r.strip_prefix("fs:"))
            .collect()
    }

    pub fn before_job(&mut self, node: &JobNode) {
        let mut combined = HashMap::new();
        for p in Self::declared_fs_paths(node) {
            combined.extend(stat_path(p));
        }
        self.pre.insert(node.id.clone(), combined);
    }

    pub fn after_job(&mut self, node: &JobNode) -> Vec<String> {
        let pre_snaps = self.pre.get(&node.id);
        let mut post_snaps = HashMap::new();
        for p in Self::declared_fs_paths(node) {
            post_snaps.extend(stat_path(p));
        }

        let mut changed = Vec::new();
        for (path_str, post) in post_snaps {
            match pre_snaps.and_then(|m| m.get(&path_str)) {
                None => {
                    if post.exists {
                        changed.push(path_str);
                    }
                }
                Some(pre) => {
                    if *pre != post {
                        changed.push(path_str);
                    }
                }
            }
        }
        changed.sort();
        self.observed_writes
            .insert(node.id.clone(), changed.clone());
        changed
    }

    pub fn detect_collisions(&self, graph: &ExecutionGraph) -> Vec<String> {
        let mut warnings = Vec::new();
        for edge in &graph.edges {
            if edge.kind == EdgeKind::Exclusion
                && edge.resolved_action == Some(EdgeAction::Parallel)
            {
                let writes_a: BTreeSet<&String> = self
                    .observed_writes
                    .get(&edge.src)
                    .map(|v| v.iter().collect())
                    .unwrap_or_default();
                let writes_b: BTreeSet<&String> = self
                    .observed_writes
                    .get(&edge.dst)
                    .map(|v| v.iter().collect())
                    .unwrap_or_default();

                let mut overlap: Vec<&&String> = writes_a.intersection(&writes_b).collect();
                overlap.sort();
                if !overlap.is_empty() {
                    let actor = edge.decided_by.as_deref().unwrap_or("unknown");
                    for path_str in overlap {
                        warnings.push(format!(
                            "⚠ paralelo autorizado por {actor} colidiu em {path_str} — sugerir [[deny]] permanente?"
                        ));
                    }
                }
            }
        }
        warnings
    }
}
