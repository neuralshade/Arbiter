"""Tests for authority policy, TOML persistence, audit log, and MCP server."""

import pytest

from async_term.audit import AuditLogger
from async_term.graph import build_graph
from async_term.mcp_server import plan_commands, run_batch
from async_term.policy import PolicyEngine, PolicyError, load_policy


def test_agent_cannot_override_precedence_or_critical_or_persist(tmp_path) -> None:
    profile_path = tmp_path / "profiles.toml"
    policy = PolicyEngine(cwd=str(tmp_path), global_path=profile_path)

    # 1. Precedence locked
    g_prec = build_graph(["sudo apt update", "sudo apt upgrade -y"], cwd=str(tmp_path))
    with pytest.raises(PolicyError) as exc1:
        policy.apply_decision(
            g_prec,
            pair=("sudo apt update", "sudo apt upgrade -y"),
            action="parallel",
            actor="agent",
            reason="try parallel",
        )
    assert exc1.value.code == "PRECEDENCE_LOCKED"

    # 2. Critical resource locked for agent
    g_crit = build_graph(
        [
            "echo a --resources=dpkg",
            "echo b --resources=dpkg",
        ],
        cwd=str(tmp_path),
    )
    with pytest.raises(PolicyError) as exc2:
        policy.apply_decision(
            g_crit,
            pair=("j1", "j2"),
            action="parallel",
            actor="agent",
            reason="try critical",
        )
    assert exc2.value.code == "CRITICAL_RESOURCE_LOCKED"

    # 3. Permanent write denied for agent
    g_excl = build_graph(
        ["echo a --resources=fs:./dist", "echo b --resources=fs:./dist"],
        cwd=str(tmp_path),
    )
    with pytest.raises(PolicyError) as exc3:
        policy.apply_decision(
            g_excl,
            pair=("j1", "j2"),
            action="parallel",
            actor="agent",
            reason="persist attempt",
            permanent=True,
        )
    assert exc3.value.code == "POLICY_DENIED"


def test_human_can_persist_allow_rule_and_reload(tmp_path) -> None:
    profile_path = tmp_path / "profiles.toml"
    policy = PolicyEngine(cwd=str(tmp_path), global_path=profile_path)

    g = build_graph(
        ["echo a --resources=fs:./dist", "echo b --resources=fs:./dist"],
        cwd=str(tmp_path),
    )
    policy.apply_decision(
        g,
        pair=("echo a --resources=fs:./dist", "echo b --resources=fs:./dist"),
        action="parallel",
        actor="human",
        reason="separate outputs",
        permanent=True,
        target_path=profile_path,
    )

    assert profile_path.exists()
    reloaded = load_policy(cwd=str(tmp_path), global_path=profile_path)
    assert len(reloaded.allow) == 1
    assert reloaded.allow[0].decided_by == "human"


@pytest.mark.asyncio
async def test_mcp_plan_and_run_batch(tmp_path) -> None:
    plan = plan_commands(["echo hello --resources=cpu", "echo world --resources=cpu"], cwd=str(tmp_path))
    assert len(plan["graph"]["nodes"]) == 2
    assert plan["ambiguous_edges"] == []

    # Agent trying to override precedence via MCP returns PRECEDENCE_LOCKED
    audit_path = tmp_path / "audit.jsonl"
    denied = await run_batch(
        commands=["sudo apt update", "sudo apt upgrade -y"],
        decisions=[
            {
                "pair": ["sudo apt update", "sudo apt upgrade -y"],
                "action": "parallel",
                "reason": "speedup",
            }
        ],
        actor="agent",
        cwd=str(tmp_path),
        audit_path=str(audit_path),
    )
    assert denied["ok"] is False
    assert denied["error_code"] == "PRECEDENCE_LOCKED"

    # Valid run_batch
    res = await run_batch(
        commands=["echo mcp1 --resources=cpu", "echo mcp2 --resources=cpu"],
        actor="agent",
        cwd=str(tmp_path),
        audit_path=str(audit_path),
    )
    assert res["ok"] is True
    assert res["summary"]["succeeded"] == 2
    assert "mcp1" in res["logs"]["j1"][0]

    records = AuditLogger(path=audit_path).read_records()
    assert len(records) >= 3
