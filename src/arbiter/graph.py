"""Dependency and conflict graph for async-term."""

from __future__ import annotations

from dataclasses import dataclass, field
import os
from typing import Callable, Literal

from .parser import ParsedCommand, parse_command
from .resources import Classification, ResourceSpec, classify_command, is_parallel_resource

Actor = Literal["human", "agent", "system"]
EdgeKind = Literal["precedence", "exclusion"]
EdgeAction = Literal["serial", "parallel"]


@dataclass(slots=True)
class JobNode:
    id: str
    index: int
    raw: str
    parsed: ParsedCommand
    cwd: str
    env: dict[str, str]
    actor: Actor
    profile: str
    reads: set[str] = field(default_factory=set)
    writes: set[str] = field(default_factory=set)
    serializes_on: set[str] = field(default_factory=set)
    parallel_resources: set[str] = field(default_factory=set)
    display_resources: list[str] = field(default_factory=list)


@dataclass(slots=True)
class Edge:
    src: str
    dst: str
    kind: EdgeKind
    reason: str
    shared_resources: list[str] = field(default_factory=list)
    overridable: bool = True
    resolved_action: EdgeAction | None = None
    decided_by: str | None = None
    decision_reason: str | None = None

    @property
    def is_ambiguous(self) -> bool:
        return self.kind == "exclusion" and self.resolved_action is None


@dataclass(frozen=True, slots=True)
class PrecedenceRule:
    name: str
    same_cwd: bool
    match_src: Callable[[ParsedCommand], bool]
    match_dst: Callable[[ParsedCommand], bool]


def _sub(p: ParsedCommand) -> str:
    for a in p.args:
        if not a.startswith("-"):
            return a
    return ""


def _npm_script(p: ParsedCommand) -> str:
    non_flags = [a for a in p.args if not a.startswith("-")]
    return non_flags[1] if len(non_flags) > 1 else ""


PRECEDENCE_RULES: list[PrecedenceRule] = [
    PrecedenceRule(
        name="apt update → apt upgrade/install",
        same_cwd=False,
        match_src=lambda p: p.primary_bin in ("apt", "apt-get") and _sub(p) == "update",
        match_dst=lambda p: p.primary_bin in ("apt", "apt-get")
        and _sub(p) in ("upgrade", "install", "dist-upgrade", "full-upgrade"),
    ),
    PrecedenceRule(
        name="terraform init → terraform plan",
        same_cwd=True,
        match_src=lambda p: p.primary_bin == "terraform" and _sub(p) == "init",
        match_dst=lambda p: p.primary_bin == "terraform" and _sub(p) == "plan",
    ),
    PrecedenceRule(
        name="terraform plan → terraform apply",
        same_cwd=True,
        match_src=lambda p: p.primary_bin == "terraform" and _sub(p) == "plan",
        match_dst=lambda p: p.primary_bin == "terraform" and _sub(p) == "apply",
    ),
    PrecedenceRule(
        name="terraform init → terraform apply",
        same_cwd=True,
        match_src=lambda p: p.primary_bin == "terraform" and _sub(p) == "init",
        match_dst=lambda p: p.primary_bin == "terraform" and _sub(p) == "apply",
    ),
    PrecedenceRule(
        name="git fetch → git merge/pull",
        same_cwd=True,
        match_src=lambda p: p.primary_bin == "git" and _sub(p) == "fetch",
        match_dst=lambda p: p.primary_bin == "git" and _sub(p) in ("merge", "pull"),
    ),
    PrecedenceRule(
        name="npm install/ci → npm test/build",
        same_cwd=True,
        match_src=lambda p: p.primary_bin in ("npm", "pnpm", "yarn") and _sub(p) in ("ci", "install"),
        match_dst=lambda p: p.primary_bin in ("npm", "pnpm", "yarn")
        and (_sub(p) == "test" or (_sub(p) == "run" and _npm_script(p) in ("build", "dist"))),
    ),
    PrecedenceRule(
        name="cargo build → cargo test",
        same_cwd=True,
        match_src=lambda p: p.primary_bin == "cargo" and _sub(p) == "build",
        match_dst=lambda p: p.primary_bin == "cargo" and _sub(p) == "test",
    ),
]


@dataclass(slots=True)
class ExecutionGraph:
    nodes: list[JobNode]
    edges: list[Edge]
    node_map: dict[str, JobNode] = field(init=False)

    def __post_init__(self) -> None:
        self.node_map = {n.id: n for n in self.nodes}

    def topo_sort(self) -> list[JobNode]:
        """Topological sort respecting precedence edges, preserving submission order for ties."""
        in_degree: dict[str, int] = {n.id: 0 for n in self.nodes}
        adj: dict[str, list[str]] = {n.id: [] for n in self.nodes}

        for edge in self.edges:
            if edge.kind == "precedence":
                adj[edge.src].append(edge.dst)
                in_degree[edge.dst] += 1

        ready = [n for n in self.nodes if in_degree[n.id] == 0]
        ready.sort(key=lambda n: n.index)
        ordered: list[JobNode] = []

        while ready:
            curr = ready.pop(0)
            ordered.append(curr)
            for nxt_id in adj[curr.id]:
                in_degree[nxt_id] -= 1
                if in_degree[nxt_id] == 0:
                    ready.append(self.node_map[nxt_id])
            ready.sort(key=lambda n: n.index)

        if len(ordered) != len(self.nodes):
            raise ValueError("Cycle detected in precedence graph")
        return ordered

    def precedence_preds(self, job_id: str) -> list[Edge]:
        return [e for e in self.edges if e.dst == job_id and e.kind == "precedence"]

    def blocking_exclusion_preds(self, job_id: str) -> list[Edge]:
        """Exclusion edges where job_id must wait for src (serial or unresolved)."""
        return [
            e
            for e in self.edges
            if e.dst == job_id
            and e.kind == "exclusion"
            and e.resolved_action != "parallel"
        ]

    def ambiguous_edges(self) -> list[Edge]:
        return [e for e in self.edges if e.is_ambiguous]


def build_graph(
    commands: list[str],
    cwd: str | None = None,
    base_env: dict[str, str] | None = None,
    actor: Actor = "human",
    resource_overrides: dict[str, ResourceSpec] | None = None,
) -> ExecutionGraph:
    """Parse, classify, and build the ExecutionGraph for a batch of commands."""
    effective_cwd = os.path.normpath(cwd or os.getcwd())
    env_snapshot = dict(base_env if base_env is not None else os.environ)

    nodes: list[JobNode] = []
    for idx, raw in enumerate(commands):
        parsed = parse_command(raw)
        cls: Classification = classify_command(parsed, effective_cwd)
        job_env = dict(env_snapshot)
        job_env.update(parsed.env_overrides)
        nodes.append(
            JobNode(
                id=f"j{idx + 1}",
                index=idx,
                raw=raw,
                parsed=parsed,
                cwd=effective_cwd,
                env=job_env,
                actor=actor,
                profile=cls.profile,
                reads=cls.reads,
                writes=cls.writes,
                serializes_on=cls.serializes_on,
                parallel_resources=cls.parallel_resources,
                display_resources=cls.display_resources,
            )
        )

    edges: list[Edge] = []
    for i in range(len(nodes)):
        for j in range(i + 1, len(nodes)):
            a = nodes[i]
            b = nodes[j]

            # 1. Check precedence rules (A -> B)
            prec_reason: str | None = None
            for rule in PRECEDENCE_RULES:
                if rule.same_cwd and a.cwd != b.cwd:
                    continue
                if rule.match_src(a.parsed) and rule.match_dst(b.parsed):
                    prec_reason = rule.name
                    break

            if prec_reason is not None:
                edges.append(
                    Edge(
                        src=a.id,
                        dst=b.id,
                        kind="precedence",
                        reason=prec_reason,
                        overridable=False,
                        resolved_action="serial",
                    )
                )
                continue

            # 2. Check exclusion (shared serialized resources or read/write conflicts)
            shared_serial = a.serializes_on & b.serializes_on
            rw_conflicts = (
                (a.writes & b.writes)
                | (a.writes & b.reads)
                | (a.reads & b.writes)
            )
            conflict_res = sorted(
                r
                for r in (shared_serial | rw_conflicts)
                if not is_parallel_resource(r, resource_overrides)
            )
            if conflict_res:
                edges.append(
                    Edge(
                        src=a.id,
                        dst=b.id,
                        kind="exclusion",
                        reason=f"shared resource: {', '.join(conflict_res)}",
                        shared_resources=conflict_res,
                        overridable=True,
                        resolved_action=None,
                    )
                )

    return ExecutionGraph(nodes=nodes, edges=edges)


def format_plan(graph: ExecutionGraph) -> str:
    """Render a human-readable Gantt-style execution plan."""
    ordered = graph.topo_sort()
    waiting_reasons: dict[str, list[str]] = {n.id: [] for n in ordered}

    for edge in graph.edges:
        src_node = graph.node_map[edge.src]
        if edge.kind == "precedence":
            waiting_reasons[edge.dst].append(
                f"⚠ precedência: {src_node.raw} → {graph.node_map[edge.dst].raw}"
            )
        elif edge.kind == "exclusion" and edge.resolved_action != "parallel":
            res_label = ", ".join(edge.shared_resources)
            status_note = "exclusão" if edge.resolved_action is None else f"exclusão ({edge.resolved_action})"
            waiting_reasons[edge.dst].append(
                f"⚠ {status_note}: {src_node.raw} ({res_label})"
            )

    immediate_count = sum(1 for n in ordered if not waiting_reasons[n.id])
    waiting_count = len(ordered) - immediate_count

    lines = [
        f"PLANO · {len(ordered)} comandos · {immediate_count} simultâneos, {waiting_count} aguardando"
    ]

    max_cmd_len = max((len(n.raw) for n in ordered), default=10)
    max_cmd_len = min(max(max_cmd_len, 16), 36)

    for n in ordered:
        res_str = ", ".join(n.display_resources) if n.display_resources else "-"
        cmd_col = n.raw.ljust(max_cmd_len)
        if not waiting_reasons[n.id]:
            lines.append(f"[00:00 ────────]  [{n.id}] {cmd_col} · {res_str}")
        else:
            reason_str = " ; ".join(waiting_reasons[n.id])
            lines.append(f"[   ⏳ aguardando] [{n.id}] {cmd_col} {reason_str}")

    ambig = graph.ambiguous_edges()
    if ambig:
        lines.append("")
        lines.append(f"⚠ {len(ambig)} aresta(s) de exclusão não classificada(s) (serial por padrão):")
        for idx, edge in enumerate(ambig, start=1):
            a = graph.node_map[edge.src]
            b = graph.node_map[edge.dst]
            lines.append(
                f"  ({idx}) [{a.id}] {a.raw}  ⟷  [{b.id}] {b.raw}  ({', '.join(edge.shared_resources)})"
            )

    return "\n".join(lines)
