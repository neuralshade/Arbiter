//! Non-interactive JSON MCP server front-end for Arbiter (JSON-RPC 2.0 over stdio).

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::audit::AuditLogger;
use crate::cli::{execute_batch, load_last_run};
use crate::graph::{build_graph, format_plan, Actor, EdgeAction, EdgeKind, ExecutionGraph};
use crate::policy::PolicyEngine;

pub fn serialize_graph(graph: &ExecutionGraph) -> Value {
    let nodes: Vec<Value> = graph
        .nodes
        .iter()
        .map(|n| {
            json!({
                "id": n.id,
                "command": n.raw,
                "cwd": n.cwd,
                "actor": n.actor,
                "profile": n.profile,
                "reads": n.reads.iter().cloned().collect::<Vec<_>>(),
                "writes": n.writes.iter().cloned().collect::<Vec<_>>(),
                "serializes_on": n.serializes_on.iter().cloned().collect::<Vec<_>>(),
                "parallel_resources": n.parallel_resources.iter().cloned().collect::<Vec<_>>(),
                "display_resources": n.display_resources,
            })
        })
        .collect();

    let edges: Vec<Value> = graph
        .edges
        .iter()
        .map(|e| {
            json!({
                "src": e.src,
                "dst": e.dst,
                "kind": e.kind,
                "reason": e.reason,
                "shared_resources": e.shared_resources,
                "overridable": e.overridable,
                "resolved_action": e.resolved_action,
                "decided_by": e.decided_by,
                "decision_reason": e.decision_reason,
            })
        })
        .collect();

    json!({
        "nodes": nodes,
        "edges": edges,
    })
}

pub fn plan_commands(commands: &[String], cwd: Option<&str>) -> Result<Value, String> {
    let policy = PolicyEngine::new(cwd, None, None);
    let mut graph = build_graph(
        commands,
        cwd,
        None,
        Actor::Human,
        Some(&policy.config.resources),
    )?;
    policy.apply_saved_rules(&mut graph);
    let serialized = serialize_graph(&graph);
    let edges_arr = serialized["edges"].as_array().cloned().unwrap_or_default();
    let ambiguous_edges: Vec<Value> = edges_arr
        .iter()
        .filter(|e| e["kind"] == "exclusion" && e["resolved_action"].is_null())
        .cloned()
        .collect();
    let conflicts: Vec<Value> = edges_arr
        .iter()
        .filter(|e| e["kind"] == "exclusion")
        .cloned()
        .collect();

    Ok(json!({
        "graph": serialized,
        "plan_text": format_plan(&graph)?,
        "ambiguous_edges": ambiguous_edges,
        "conflicts": conflicts,
    }))
}

#[allow(clippy::too_many_arguments)]
pub async fn run_batch(
    commands: &[String],
    decisions: Option<&[Value]>,
    actor: Actor,
    jobs: Option<usize>,
    cwd: Option<&str>,
    audit_path: Option<&str>,
    global_profile_path: Option<&str>,
) -> Value {
    let g_path = global_profile_path.map(PathBuf::from);
    let policy = PolicyEngine::new(cwd, g_path.as_deref(), None);
    let audit = AuditLogger::new(audit_path.map(PathBuf::from));

    let mut graph = match build_graph(
        commands,
        cwd,
        None,
        actor,
        Some(&policy.config.resources),
    ) {
        Ok(g) => g,
        Err(e) => {
            return json!({
                "ok": false,
                "error_code": "BUILD_GRAPH_ERROR",
                "error": e,
            });
        }
    };
    policy.apply_saved_rules(&mut graph);

    let mut decision_audit_ids = Vec::new();
    for dec in decisions.unwrap_or(&[]) {
        let pair_arr = dec.get("pair").and_then(|v| v.as_array());
        let Some(pair) = pair_arr else {
            return json!({
                "ok": false,
                "error_code": "INVALID_DECISION",
                "error": "Each decision must provide pair=[cmdA, cmdB]",
            });
        };
        if pair.len() != 2 {
            return json!({
                "ok": false,
                "error_code": "INVALID_DECISION",
                "error": "Each decision must provide pair=[cmdA, cmdB]",
            });
        }
        let p0 = pair[0].as_str().unwrap_or("").to_string();
        let p1 = pair[1].as_str().unwrap_or("").to_string();
        let action_str = dec
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("serial");
        let action = if action_str == "parallel" {
            EdgeAction::Parallel
        } else {
            EdgeAction::Serial
        };
        let reason = dec.get("reason").and_then(|v| v.as_str()).unwrap_or("");
        let permanent = dec
            .get("permanent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let applied_edges = match policy.apply_decision(
            &mut graph,
            (&p0, &p1),
            action,
            actor,
            reason,
            permanent,
            None,
        ) {
            Ok(edges) => edges,
            Err(exc) => {
                audit.log_decision(
                    actor.as_str(),
                    &[p0, p1],
                    action_str,
                    reason,
                    Vec::new(),
                    permanent,
                    &format!("denied:{}", exc.code),
                );
                return json!({
                    "ok": false,
                    "error_code": exc.code,
                    "error": exc.message,
                });
            }
        };

        let edge_vals: Vec<Value> = applied_edges
            .iter()
            .map(|e| {
                json!({
                    "src": e.src,
                    "dst": e.dst,
                    "kind": match e.kind {
                        EdgeKind::Precedence => "precedence",
                        EdgeKind::Exclusion => "exclusion",
                    },
                    "shared_resources": e.shared_resources,
                })
            })
            .collect();

        let aid = audit.log_decision(
            actor.as_str(),
            &[p0, p1],
            action_str,
            reason,
            edge_vals,
            permanent,
            "applied",
        );
        decision_audit_ids.push(aid);
    }

    let (results, warnings, mut job_audit_ids) =
        match execute_batch(&graph, &policy, &audit, jobs, false, actor, false).await {
            Ok(r) => r,
            Err(e) => {
                return json!({
                    "ok": false,
                    "error_code": "EXECUTION_ERROR",
                    "error": e,
                });
            }
        };

    let succeeded = results.values().filter(|r| r.exit_code == 0).count();
    let failed = results.values().filter(|r| r.exit_code != 0).count();

    let mut res_map = serde_json::Map::new();
    let mut logs_map = serde_json::Map::new();
    for (jid, res) in &results {
        let rounded_dur = (res.duration_s() * 10000.0).round() / 10000.0;
        res_map.insert(
            jid.clone(),
            json!({
                "job_id": res.job_id,
                "command": res.command,
                "exit_code": res.exit_code,
                "duration_s": rounded_dur,
                "cancelled": res.cancelled,
            }),
        );
        logs_map.insert(jid.clone(), json!(res.output));
    }

    decision_audit_ids.append(&mut job_audit_ids);

    json!({
        "ok": true,
        "summary": {
            "total": graph.nodes.len(),
            "succeeded": succeeded,
            "failed": failed,
        },
        "results": res_map,
        "logs": logs_map,
        "audit_ids": decision_audit_ids,
        "collision_warnings": warnings,
    })
}

pub fn get_status() -> Value {
    let data = load_last_run(None);
    json!({ "statuses": data.get("statuses").cloned().unwrap_or_else(|| json!({})) })
}

pub fn get_logs(job_id: &str) -> Value {
    let data = load_last_run(None);
    match data.get("logs").and_then(|l| l.get(job_id)) {
        Some(lines) => json!({ "ok": true, "job_id": job_id, "lines": lines }),
        None => json!({ "ok": false, "error": format!("Unknown job_id: {job_id}") }),
    }
}

pub fn get_audit(limit: usize) -> Value {
    let audit = AuditLogger::new(None);
    json!({ "records": audit.read_records(limit) })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "plan_commands",
            "description": "Build the dependency/conflict graph and execution plan without running.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "commands": { "type": "array", "items": { "type": "string" } },
                    "cwd": { "type": "string" }
                },
                "required": ["commands"]
            }
        },
        {
            "name": "run_batch",
            "description": "Validate decisions against policy and execute commands non-interactively.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "commands": { "type": "array", "items": { "type": "string" } },
                    "decisions": { "type": "array", "items": { "type": "object" } },
                    "actor": { "type": "string", "enum": ["human", "agent", "system"], "default": "agent" },
                    "jobs": { "type": "integer" },
                    "cwd": { "type": "string" },
                    "audit_path": { "type": "string" },
                    "global_profile_path": { "type": "string" }
                },
                "required": ["commands"]
            }
        },
        {
            "name": "get_status",
            "description": "Return status of jobs from the latest run.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "get_logs",
            "description": "Return buffered stdout/stderr lines for a given job_id.",
            "inputSchema": {
                "type": "object",
                "properties": { "job_id": { "type": "string" } },
                "required": ["job_id"]
            }
        },
        {
            "name": "get_audit",
            "description": "Return recent audit log entries.",
            "inputSchema": {
                "type": "object",
                "properties": { "limit": { "type": "integer", "default": 50 } }
            }
        }
    ])
}

async fn handle_tool_call(name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "plan_commands" => {
            let cmds: Vec<String> = args
                .get("commands")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            plan_commands(&cmds, cwd)
        }
        "run_batch" => {
            let cmds: Vec<String> = args
                .get("commands")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let decisions = args.get("decisions").and_then(|v| v.as_array()).cloned();
            let actor = match args.get("actor").and_then(|v| v.as_str()) {
                Some("human") => Actor::Human,
                Some("system") => Actor::System,
                _ => Actor::Agent,
            };
            let jobs = args
                .get("jobs")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            let audit_path = args.get("audit_path").and_then(|v| v.as_str());
            let global_profile_path = args.get("global_profile_path").and_then(|v| v.as_str());
            Ok(run_batch(
                &cmds,
                decisions.as_deref(),
                actor,
                jobs,
                cwd,
                audit_path,
                global_profile_path,
            )
            .await)
        }
        "get_status" => Ok(get_status()),
        "get_logs" => {
            let jid = args.get("job_id").and_then(|v| v.as_str()).unwrap_or("");
            Ok(get_logs(jid))
        }
        "get_audit" => {
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as usize;
            Ok(get_audit(limit))
        }
        _ => Err(format!("Unknown tool: {name}")),
    }
}

pub async fn run_mcp_stdio() {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                if let Ok(out) = serde_json::to_string(&err_resp) {
                    let _ = writeln!(stdout, "{out}");
                    let _ = stdout.flush();
                }
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

        // Notifications have no id and expect no response
        let Some(req_id) = id else {
            continue;
        };

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "arbiter", "version": env!("CARGO_PKG_VERSION") }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match handle_tool_call(tool_name, &args).await {
                    Ok(val) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": serde_json::to_string(&val).unwrap_or_default()
                            }],
                            "structuredContent": val
                        }
                    }),
                    Err(err) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32601, "message": err }
                    }),
                }
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        if let Ok(out) = serde_json::to_string(&resp) {
            let _ = writeln!(stdout, "{out}");
            let _ = stdout.flush();
        }
    }
}
