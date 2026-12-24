"""Non-interactive JSON MCP server front-end for async-term."""

from __future__ import annotations

from pathlib import Path
from typing import Any

try:
    from mcp.server.mcpserver import MCPServer as FastMCP
except ImportError:
    from mcp.server.fastmcp import FastMCP  # type: ignore[no-redef]

from .audit import AuditLogger
from .cli import execute_batch, load_last_run
from .graph import Actor, ExecutionGraph, build_graph, format_plan
from .policy import PolicyEngine, PolicyError

mcp = FastMCP("async-term")


def _serialize_graph(graph: ExecutionGraph) -> dict[str, Any]:
    return {
        "nodes": [
            {
                "id": n.id,
                "command": n.raw,
                "cwd": n.cwd,
                "actor": n.actor,
                "profile": n.profile,
                "reads": sorted(n.reads),
                "writes": sorted(n.writes),
                "serializes_on": sorted(n.serializes_on),
                "parallel_resources": sorted(n.parallel_resources),
                "display_resources": n.display_resources,
            }
            for n in graph.nodes
        ],
        "edges": [
            {
                "src": e.src,
                "dst": e.dst,
                "kind": e.kind,
                "reason": e.reason,
                "shared_resources": e.shared_resources,
                "overridable": e.overridable,
                "resolved_action": e.resolved_action,
                "decided_by": e.decided_by,
                "decision_reason": e.decision_reason,
            }
            for e in graph.edges
        ],
    }


@mcp.tool()
def plan_commands(commands: list[str], cwd: str | None = None) -> dict[str, Any]:
    """Build the dependency/conflict graph and execution plan without running."""
    policy = PolicyEngine(cwd=cwd)
    graph = build_graph(commands, cwd=cwd, resource_overrides=policy.config.resources)
    policy.apply_saved_rules(graph)
    serialized = _serialize_graph(graph)
    return {
        "graph": serialized,
        "plan_text": format_plan(graph),
        "ambiguous_edges": [e for e in serialized["edges"] if e["kind"] == "exclusion" and e["resolved_action"] is None],
        "conflicts": [e for e in serialized["edges"] if e["kind"] == "exclusion"],
    }


@mcp.tool()
async def run_batch(
    commands: list[str],
    decisions: list[dict[str, Any]] | None = None,
    actor: Actor = "agent",
    jobs: int | None = None,
    cwd: str | None = None,
    audit_path: str | None = None,
    global_profile_path: str | None = None,
) -> dict[str, Any]:
    """Validate decisions against policy and execute commands non-interactively."""
    g_path = Path(global_profile_path) if global_profile_path else None
    policy = PolicyEngine(cwd=cwd, global_path=g_path)
    audit = AuditLogger(path=Path(audit_path) if audit_path else None)

    graph = build_graph(commands, cwd=cwd, actor=actor, resource_overrides=policy.config.resources)
    policy.apply_saved_rules(graph)

    decision_audit_ids: list[str] = []
    for dec in decisions or []:
        pair = dec.get("pair", [])
        if len(pair) != 2:
            return {
                "ok": False,
                "error_code": "INVALID_DECISION",
                "error": "Each decision must provide pair=[cmdA, cmdB]",
            }
        action = dec.get("action", "serial")
        reason = str(dec.get("reason", ""))
        permanent = bool(dec.get("permanent", False))

        try:
            applied_edges = policy.apply_decision(
                graph,
                pair=(str(pair[0]), str(pair[1])),
                action=action,
                actor=actor,
                reason=reason,
                permanent=permanent,
            )
        except PolicyError as exc:
            audit.log_decision(
                actor=actor,
                pair=[str(pair[0]), str(pair[1])],
                action=action,
                reason=reason,
                permanent=permanent,
                outcome=f"denied:{exc.code}",
            )
            return {
                "ok": False,
                "error_code": exc.code,
                "error": exc.message,
            }

        aid = audit.log_decision(
            actor=actor,
            pair=[str(pair[0]), str(pair[1])],
            action=action,
            reason=reason,
            edges=[
                {"src": e.src, "dst": e.dst, "kind": e.kind, "shared_resources": e.shared_resources}
                for e in applied_edges
            ],
            permanent=permanent,
            outcome="applied",
        )
        decision_audit_ids.append(aid)

    results, warnings, job_audit_ids = await execute_batch(
        graph, policy, audit, jobs=jobs, use_tui=False, actor=actor
    )

    return {
        "ok": True,
        "summary": {
            "total": len(graph.nodes),
            "succeeded": sum(1 for r in results.values() if r.exit_code == 0),
            "failed": sum(1 for r in results.values() if r.exit_code != 0),
        },
        "results": {
            jid: {
                "job_id": res.job_id,
                "command": res.command,
                "exit_code": res.exit_code,
                "duration_s": round(res.duration_s, 4),
                "cancelled": res.cancelled,
            }
            for jid, res in results.items()
        },
        "logs": {jid: res.output for jid, res in results.items()},
        "audit_ids": decision_audit_ids + job_audit_ids,
        "collision_warnings": warnings,
    }


@mcp.tool()
def get_status() -> dict[str, Any]:
    """Return status of jobs from the latest run."""
    data = load_last_run()
    return {"statuses": data.get("statuses", {})}


@mcp.tool()
def get_logs(job_id: str) -> dict[str, Any]:
    """Return buffered stdout/stderr lines for a given job_id."""
    data = load_last_run()
    logs = data.get("logs", {})
    if job_id not in logs:
        return {"ok": False, "error": f"Unknown job_id: {job_id}"}
    return {"ok": True, "job_id": job_id, "lines": logs[job_id]}


@mcp.tool()
def get_audit(limit: int = 50) -> dict[str, Any]:
    """Return recent audit log entries."""
    audit = AuditLogger()
    return {"records": audit.read_records(limit=limit)}


def main() -> None:
    mcp.run()


if __name__ == "__main__":
    main()
