//! Resource modeling and command classification for Arbiter.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::parser::ParsedCommand;

pub const DEFAULT_CRITICAL_RESOURCES: &[&str] = &["dpkg", "apt-lists"];
pub const PARALLEL_RESOURCE_NAMES: &[&str] = &["cpu", "gpu", "net"];

const READ_ONLY_BINS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "wc",
    "grep",
    "rg",
    "awk",
    "stat",
    "file",
    "ls",
    "find",
    "md5sum",
    "sha256sum",
    "diff",
    "cmp",
    "readlink",
    "realpath",
];

const WRITE_ALL_BINS: &[&str] = &[
    "rm", "rmdir", "mkdir", "touch", "truncate", "chmod", "chown", "tee",
];

const PATH_EXT_HINTS: &[&str] = &[
    ".txt", ".log", ".json", ".csv", ".tsv", ".db", ".sqlite", ".sqlite3", ".toml", ".yaml",
    ".yml", ".xml", ".md", ".conf", ".ini", ".out", ".dat",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceMode {
    Serial,
    Parallel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceSpec {
    pub name: String,
    pub mode: ResourceMode,
    #[serde(default)]
    pub critical: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Classification {
    pub profile: String,
    pub reads: BTreeSet<String>,
    pub writes: BTreeSet<String>,
    pub serializes_on: BTreeSet<String>,
    pub parallel_resources: BTreeSet<String>,
    pub display_resources: Vec<String>,
}

/// Lexical path normalization matching Python's `os.path.normpath`.
pub fn norm_path_str(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let is_abs = path.is_absolute();
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                    } else if !is_abs {
                        parts.push("..".to_string());
                    }
                } else if !is_abs {
                    parts.push("..".to_string());
                }
            }
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

pub fn normalize_resource_name(res: &str, cwd: &str) -> String {
    if let Some(raw_path) = res.strip_prefix("fs:") {
        let p_str = if raw_path.is_empty() { "." } else { raw_path };
        let p = Path::new(p_str);
        let joined = if p.is_absolute() {
            PathBuf::from(p)
        } else {
            Path::new(cwd).join(p)
        };
        format!("fs:{}", norm_path_str(&joined))
    } else {
        res.to_string()
    }
}

pub fn is_parallel_resource(
    name: &str,
    resource_overrides: Option<&HashMap<String, ResourceSpec>>,
) -> bool {
    if let Some(overrides) = resource_overrides {
        if let Some(spec) = overrides.get(name) {
            return spec.mode == ResourceMode::Parallel;
        }
    }
    PARALLEL_RESOURCE_NAMES.contains(&name)
}

pub fn is_critical_resource(
    name: &str,
    resource_overrides: Option<&HashMap<String, ResourceSpec>>,
) -> bool {
    if let Some(overrides) = resource_overrides {
        if let Some(spec) = overrides.get(name) {
            return spec.critical;
        }
    }
    DEFAULT_CRITICAL_RESOURCES.contains(&name)
}

fn subcmd(args: &[String]) -> &str {
    args.iter()
        .find(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
        .unwrap_or("")
}

fn non_flag_args(args: &[String]) -> Vec<&str> {
    args.iter()
        .filter(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
        .collect()
}

pub fn classify_command(parsed: &ParsedCommand, cwd: &str) -> Classification {
    let cwd_norm = norm_path_str(Path::new(cwd));

    // 1. Explicit annotation takes precedence over heuristics
    if let Some(explicit) = &parsed.explicit_resources {
        let mut reads = BTreeSet::new();
        let mut writes = BTreeSet::new();
        let mut serializes_on = BTreeSet::new();
        let mut parallel_res = BTreeSet::new();
        let mut display = Vec::new();

        for raw_res in explicit {
            display.push(raw_res.clone());
            if let Some(rest) = raw_res.strip_prefix("r:") {
                reads.insert(normalize_resource_name(rest, &cwd_norm));
            } else if let Some(rest) = raw_res.strip_prefix("w:") {
                let norm = normalize_resource_name(rest, &cwd_norm);
                writes.insert(norm.clone());
                serializes_on.insert(norm);
            } else {
                let norm = normalize_resource_name(raw_res, &cwd_norm);
                if is_parallel_resource(&norm, None) {
                    parallel_res.insert(norm);
                } else {
                    writes.insert(norm.clone());
                    serializes_on.insert(norm);
                }
            }
        }
        return Classification {
            profile: if parsed.primary_bin.is_empty() {
                "explicit".to_string()
            } else {
                parsed.primary_bin.clone()
            },
            reads,
            writes,
            serializes_on,
            parallel_resources: parallel_res,
            display_resources: display,
        };
    }

    let bin_name = parsed.primary_bin.as_str();
    let args = &parsed.args;
    let sub = subcmd(args);

    // 2. apt / apt-get
    if matches!(bin_name, "apt" | "apt-get") {
        if sub == "update" {
            return Classification {
                profile: "apt".to_string(),
                writes: ["apt-lists".to_string()].into_iter().collect(),
                serializes_on: ["apt-lists".to_string()].into_iter().collect(),
                parallel_resources: ["net".to_string()].into_iter().collect(),
                display_resources: vec!["apt-lists".to_string()],
                ..Default::default()
            };
        }
        if matches!(
            sub,
            "upgrade"
                | "dist-upgrade"
                | "full-upgrade"
                | "install"
                | "remove"
                | "purge"
                | "autoremove"
        ) {
            return Classification {
                profile: "apt".to_string(),
                reads: ["apt-lists".to_string()].into_iter().collect(),
                writes: ["dpkg".to_string()].into_iter().collect(),
                serializes_on: ["dpkg".to_string(), "apt-lists".to_string()]
                    .into_iter()
                    .collect(),
                parallel_resources: ["net".to_string()].into_iter().collect(),
                display_resources: vec!["dpkg".to_string(), "apt-lists".to_string()],
            };
        }
        return Classification {
            profile: "apt".to_string(),
            reads: ["apt-lists".to_string()].into_iter().collect(),
            display_resources: vec!["apt-lists".to_string()],
            ..Default::default()
        };
    }

    // 3. cargo
    if bin_name == "cargo" {
        let target_res = format!("fs:{}", norm_path_str(&Path::new(&cwd_norm).join("target")));
        if matches!(sub, "build" | "test" | "check" | "clippy" | "run" | "bench") {
            let src_res = format!("fs:{}", norm_path_str(&Path::new(&cwd_norm).join("src")));
            return Classification {
                profile: "cargo".to_string(),
                reads: [src_res].into_iter().collect(),
                writes: [target_res.clone()].into_iter().collect(),
                serializes_on: [target_res].into_iter().collect(),
                parallel_resources: ["cpu".to_string()].into_iter().collect(),
                display_resources: vec!["fs:./target".to_string(), "cpu".to_string()],
            };
        }
        return Classification {
            profile: "cargo".to_string(),
            serializes_on: [target_res].into_iter().collect(),
            parallel_resources: ["cpu".to_string()].into_iter().collect(),
            display_resources: vec!["fs:./target".to_string(), "cpu".to_string()],
            ..Default::default()
        };
    }

    // 4. npm / pnpm / yarn
    if matches!(bin_name, "npm" | "pnpm" | "yarn") {
        let node_modules = format!(
            "fs:{}",
            norm_path_str(&Path::new(&cwd_norm).join("node_modules"))
        );
        if matches!(sub, "install" | "ci" | "add" | "remove" | "update") {
            return Classification {
                profile: "npm".to_string(),
                writes: [node_modules.clone()].into_iter().collect(),
                serializes_on: [node_modules].into_iter().collect(),
                parallel_resources: ["net".to_string()].into_iter().collect(),
                display_resources: vec!["fs:./node_modules".to_string(), "net".to_string()],
                ..Default::default()
            };
        }
        if sub == "run" {
            let non_flags = non_flag_args(args);
            let script_name = non_flags.get(1).copied().unwrap_or("");
            if matches!(script_name, "lint" | "typecheck" | "format:check" | "check") {
                let src_res = format!("fs:{}", norm_path_str(&Path::new(&cwd_norm).join("src")));
                return Classification {
                    profile: "npm".to_string(),
                    reads: [src_res].into_iter().collect(),
                    parallel_resources: ["cpu".to_string()].into_iter().collect(),
                    display_resources: vec!["fs:./src".to_string()],
                    ..Default::default()
                };
            }
            if matches!(script_name, "build" | "dist") {
                let src_res = format!("fs:{}", norm_path_str(&Path::new(&cwd_norm).join("src")));
                let dist_res = format!("fs:{}", norm_path_str(&Path::new(&cwd_norm).join("dist")));
                return Classification {
                    profile: "npm".to_string(),
                    reads: [src_res].into_iter().collect(),
                    writes: [dist_res.clone()].into_iter().collect(),
                    serializes_on: [dist_res].into_iter().collect(),
                    parallel_resources: ["cpu".to_string()].into_iter().collect(),
                    display_resources: vec!["fs:./dist".to_string(), "cpu".to_string()],
                };
            }
        }
        if sub == "test" {
            let src_res = format!("fs:{}", norm_path_str(&Path::new(&cwd_norm).join("src")));
            return Classification {
                profile: "npm".to_string(),
                reads: [src_res].into_iter().collect(),
                parallel_resources: ["cpu".to_string()].into_iter().collect(),
                display_resources: vec!["fs:./src".to_string(), "cpu".to_string()],
                ..Default::default()
            };
        }
        let cwd_res = format!("fs:{cwd_norm}");
        return Classification {
            profile: "npm".to_string(),
            reads: [node_modules].into_iter().collect(),
            writes: [cwd_res.clone()].into_iter().collect(),
            serializes_on: [cwd_res.clone()].into_iter().collect(),
            display_resources: vec![cwd_res],
            ..Default::default()
        };
    }

    // 5. git
    if bin_name == "git" {
        let git_repo = format!("git:{cwd_norm}");
        if matches!(sub, "status" | "diff" | "log" | "show" | "branch") {
            return Classification {
                profile: "git".to_string(),
                reads: [git_repo.clone()].into_iter().collect(),
                display_resources: vec![git_repo],
                ..Default::default()
            };
        }
        if sub == "fetch" {
            return Classification {
                profile: "git".to_string(),
                writes: [git_repo.clone()].into_iter().collect(),
                serializes_on: [git_repo.clone()].into_iter().collect(),
                parallel_resources: ["net".to_string()].into_iter().collect(),
                display_resources: vec![git_repo, "net".to_string()],
                ..Default::default()
            };
        }
        return Classification {
            profile: "git".to_string(),
            writes: [git_repo.clone(), format!("fs:{cwd_norm}")]
                .into_iter()
                .collect(),
            serializes_on: [git_repo.clone()].into_iter().collect(),
            display_resources: vec![git_repo],
            ..Default::default()
        };
    }

    // 6. docker
    if bin_name == "docker" {
        let non_flags = non_flag_args(args);
        if sub == "build" {
            let mut img = "default";
            for i in 0..args.len() {
                if matches!(args[i].as_str(), "-t" | "--tag") && i + 1 < args.len() {
                    img = args[i + 1].as_str();
                    break;
                }
            }
            let res = format!("docker:image:{img}");
            return Classification {
                profile: "docker".to_string(),
                writes: [res.clone()].into_iter().collect(),
                serializes_on: [res.clone()].into_iter().collect(),
                parallel_resources: ["cpu".to_string(), "net".to_string()].into_iter().collect(),
                display_resources: vec![res, "cpu".to_string()],
                ..Default::default()
            };
        }
        if sub == "run" {
            let img = non_flags.get(1).copied().unwrap_or("default");
            let res = format!("docker:image:{img}");
            let mut serials = BTreeSet::new();
            let mut display = vec![res.clone()];
            for i in 0..args.len() {
                if matches!(args[i].as_str(), "-p" | "--publish") && i + 1 < args.len() {
                    let host_port = args[i + 1].split(':').next().unwrap_or("");
                    let port_res = format!("port:{host_port}");
                    serials.insert(port_res.clone());
                    display.push(port_res);
                }
            }
            return Classification {
                profile: "docker".to_string(),
                reads: [res].into_iter().collect(),
                serializes_on: serials,
                display_resources: display,
                ..Default::default()
            };
        }
        let d_res = format!("docker:{}", if sub.is_empty() { "cli" } else { sub });
        return Classification {
            profile: "docker".to_string(),
            serializes_on: [d_res.clone()].into_iter().collect(),
            display_resources: vec![d_res],
            ..Default::default()
        };
    }

    // 7. terraform
    if bin_name == "terraform" {
        let tf_dir = format!(
            "fs:{}",
            norm_path_str(&Path::new(&cwd_norm).join(".terraform"))
        );
        let tf_state = format!(
            "fs:{}",
            norm_path_str(&Path::new(&cwd_norm).join("terraform.tfstate"))
        );
        if sub == "init" {
            return Classification {
                profile: "terraform".to_string(),
                writes: [tf_dir.clone()].into_iter().collect(),
                serializes_on: [tf_dir].into_iter().collect(),
                parallel_resources: ["net".to_string()].into_iter().collect(),
                display_resources: vec!["fs:./.terraform".to_string(), "net".to_string()],
                ..Default::default()
            };
        }
        if sub == "plan" {
            let tfplan = format!("fs:{}", norm_path_str(&Path::new(&cwd_norm).join("tfplan")));
            return Classification {
                profile: "terraform".to_string(),
                reads: [tf_dir].into_iter().collect(),
                writes: [tfplan].into_iter().collect(),
                serializes_on: [tf_state].into_iter().collect(),
                display_resources: vec!["fs:./terraform.tfstate".to_string()],
                ..Default::default()
            };
        }
        if sub == "apply" {
            return Classification {
                profile: "terraform".to_string(),
                reads: [tf_dir].into_iter().collect(),
                writes: [tf_state.clone()].into_iter().collect(),
                serializes_on: [tf_state].into_iter().collect(),
                display_resources: vec!["fs:./terraform.tfstate".to_string()],
                ..Default::default()
            };
        }
        return Classification {
            profile: "terraform".to_string(),
            serializes_on: [tf_state].into_iter().collect(),
            display_resources: vec!["fs:./terraform.tfstate".to_string()],
            ..Default::default()
        };
    }

    // 8. Generic
    classify_generic(parsed, &cwd_norm)
}

fn looks_like_path(tok: &str, cwd_norm: &str) -> bool {
    if tok.is_empty() || tok.starts_with('-') {
        return false;
    }
    if matches!(
        tok,
        "|" | "||" | "&&" | ";" | ">" | ">>" | "<" | "2>" | "2>>" | "&>"
    ) {
        return false;
    }
    if tok.contains('/') || tok.starts_with('.') {
        return true;
    }
    let lower = tok.to_ascii_lowercase();
    if PATH_EXT_HINTS.iter().any(|ext| lower.ends_with(ext)) {
        return true;
    }
    Path::new(cwd_norm).join(tok).exists()
}

fn strip_shell_tail(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip_next = false;
    for tok in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            tok.as_str(),
            ">" | ">>" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>" | "<" | "0<"
        ) {
            skip_next = true;
            continue;
        }
        if matches!(tok.as_str(), "|" | "||" | "&&" | ";") {
            break;
        }
        out.push(tok.clone());
    }
    out
}

fn add_read(
    raw_path: &str,
    cwd_norm: &str,
    reads: &mut BTreeSet<String>,
    display: &mut Vec<String>,
) {
    let res = normalize_resource_name(&format!("fs:{raw_path}"), cwd_norm);
    if reads.insert(res) {
        display.push(format!("r:{raw_path}"));
    }
}

fn add_write(
    raw_path: &str,
    cwd_norm: &str,
    writes: &mut BTreeSet<String>,
    serializes_on: &mut BTreeSet<String>,
    display: &mut Vec<String>,
) {
    let res = normalize_resource_name(&format!("fs:{raw_path}"), cwd_norm);
    if writes.insert(res.clone()) {
        serializes_on.insert(res);
        display.push(format!("w:{raw_path}"));
    }
}

fn classify_generic(parsed: &ParsedCommand, cwd_norm: &str) -> Classification {
    let mut reads = BTreeSet::new();
    let mut writes = BTreeSet::new();
    let mut serializes_on = BTreeSet::new();
    let mut display = Vec::new();

    for r in &parsed.redirect_reads {
        add_read(r, cwd_norm, &mut reads, &mut display);
    }
    for w in &parsed.redirect_writes {
        add_write(w, cwd_norm, &mut writes, &mut serializes_on, &mut display);
    }

    let bin_name = parsed.primary_bin.as_str();
    let clean_args = strip_shell_tail(&parsed.args);
    let non_flags = non_flag_args(&clean_args);

    if READ_ONLY_BINS.contains(&bin_name) {
        let candidates = if matches!(bin_name, "grep" | "rg" | "awk") && non_flags.len() > 1 {
            &non_flags[1..]
        } else {
            &non_flags[..]
        };
        for tok in candidates {
            if looks_like_path(tok, cwd_norm)
                || matches!(
                    bin_name,
                    "cat" | "head" | "tail" | "wc" | "stat" | "md5sum" | "sha256sum"
                )
            {
                add_read(tok, cwd_norm, &mut reads, &mut display);
            }
        }
    } else if bin_name == "cp" && non_flags.len() >= 2 {
        for src in &non_flags[..non_flags.len() - 1] {
            add_read(src, cwd_norm, &mut reads, &mut display);
        }
        add_write(
            non_flags[non_flags.len() - 1],
            cwd_norm,
            &mut writes,
            &mut serializes_on,
            &mut display,
        );
    } else if (bin_name == "mv" && non_flags.len() >= 2) || WRITE_ALL_BINS.contains(&bin_name) {
        for tok in &non_flags {
            add_write(tok, cwd_norm, &mut writes, &mut serializes_on, &mut display);
        }
    } else if bin_name == "sed" {
        let in_place = clean_args
            .iter()
            .any(|a| a == "-i" || a.starts_with("-i") || a == "--in-place");
        let candidates = if non_flags.len() > 1 {
            &non_flags[1..]
        } else {
            &[][..]
        };
        for tok in candidates {
            if in_place {
                add_write(tok, cwd_norm, &mut writes, &mut serializes_on, &mut display);
            } else {
                add_read(tok, cwd_norm, &mut reads, &mut display);
            }
        }
    } else {
        let mut i = 0;
        let mut consumed_indices = HashSet::new();
        while i < clean_args.len() {
            let tok = clean_args[i].as_str();
            if matches!(tok, "-o" | "--output" | "--out") && i + 1 < clean_args.len() {
                add_write(
                    &clean_args[i + 1],
                    cwd_norm,
                    &mut writes,
                    &mut serializes_on,
                    &mut display,
                );
                consumed_indices.insert(i);
                consumed_indices.insert(i + 1);
                i += 2;
                continue;
            }
            if let Some(val) = tok
                .strip_prefix("--output=")
                .or_else(|| tok.strip_prefix("--out="))
            {
                add_write(val, cwd_norm, &mut writes, &mut serializes_on, &mut display);
                consumed_indices.insert(i);
                i += 1;
                continue;
            }
            if matches!(tok, "--input" | "--in") && i + 1 < clean_args.len() {
                add_read(&clean_args[i + 1], cwd_norm, &mut reads, &mut display);
                consumed_indices.insert(i);
                consumed_indices.insert(i + 1);
                i += 2;
                continue;
            }
            if let Some(val) = tok
                .strip_prefix("--input=")
                .or_else(|| tok.strip_prefix("--in="))
            {
                add_read(val, cwd_norm, &mut reads, &mut display);
                consumed_indices.insert(i);
                i += 1;
                continue;
            }
            i += 1;
        }

        if reads.is_empty() && writes.is_empty() {
            for (idx, tok) in clean_args.iter().enumerate() {
                if consumed_indices.contains(&idx) {
                    continue;
                }
                if looks_like_path(tok, cwd_norm) {
                    add_write(tok, cwd_norm, &mut writes, &mut serializes_on, &mut display);
                }
            }
        }
    }

    if reads.is_empty() && writes.is_empty() {
        let cwd_res = format!("fs:{cwd_norm}");
        writes.insert(cwd_res.clone());
        serializes_on.insert(cwd_res.clone());
        display.push(cwd_res);
    }

    Classification {
        profile: "generic".to_string(),
        reads,
        writes,
        serializes_on,
        parallel_resources: BTreeSet::new(),
        display_resources: display,
    }
}
