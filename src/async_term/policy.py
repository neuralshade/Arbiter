"""Authority policy and TOML profile persistence for async-term."""

from __future__ import annotations

from dataclasses import dataclass, field
import os
from pathlib import Path
import tomllib
from typing import Any

import tomli_w

from .graph import Actor, Edge, EdgeAction, ExecutionGraph
from .resources import DEFAULT_CRITICAL_RESOURCES, ResourceSpec, is_critical_resource


def default_global_profile_path() -> Path:
    xdg = os.environ.get("XDG_CONFIG_HOME")
    base = Path(xdg) if xdg else Path.home() / ".config"
    return base / "async-term" / "profiles.toml"


def default_local_profile_path(cwd: str | None = None) -> Path:
    return Path(cwd or os.getcwd()) / "async.toml"


class PolicyError(Exception):
    """Raised when a concurrency decision violates authority policy."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


@dataclass(slots=True)
class ProfileRule:
    pair: tuple[str, str]
    decided_by: str = "human"
    reason: str = ""
    kind: str = "exclusion"


@dataclass(slots=True)
class PolicyConfig:
    resources: dict[str, ResourceSpec] = field(default_factory=dict)
    allow: list[ProfileRule] = field(default_factory=list)
    deny: list[ProfileRule] = field(default_factory=list)


def _load_toml(path: Path) -> dict[str, Any]:
    if not path.is_file():
        return {}
    with path.open("rb") as f:
        return tomllib.load(f)


def load_policy(
    cwd: str | None = None,
    global_path: Path | None = None,
    local_path: Path | None = None,
) -> PolicyConfig:
    """Load global (~/.config/async-term/profiles.toml) and local (./async.toml) profiles."""
    g_path = global_path or default_global_profile_path()
    l_path = local_path or default_local_profile_path(cwd)

    config = PolicyConfig()
    # Seed default critical resources
    for name in DEFAULT_CRITICAL_RESOURCES:
        config.resources[name] = ResourceSpec(name=name, mode="serial", critical=True)

    for path in (g_path, l_path):
        data = _load_toml(path)
        for res_name, res_cfg in data.get("resources", {}).items():
            if isinstance(res_cfg, dict):
                config.resources[res_name] = ResourceSpec(
                    name=res_name,
                    mode=res_cfg.get("mode", "serial"),
                    critical=bool(res_cfg.get("critical", res_name in DEFAULT_CRITICAL_RESOURCES)),
                )
        for entry in data.get("allow", []):
            pair = entry.get("pair", [])
            if len(pair) == 2:
                config.allow.append(
                    ProfileRule(
                        pair=(str(pair[0]), str(pair[1])),
                        decided_by=str(entry.get("decided_by", "human")),
                        reason=str(entry.get("reason", "")),
                        kind="exclusion",
                    )
                )
        for entry in data.get("deny", []):
            pair = entry.get("pair", [])
            if len(pair) == 2:
                config.deny.append(
                    ProfileRule(
                        pair=(str(pair[0]), str(pair[1])),
                        decided_by=str(entry.get("decided_by", "human")),
                        reason=str(entry.get("reason", "")),
                        kind=str(entry.get("kind", "exclusion")),
                    )
                )
    return config


def _pair_matches(pair: tuple[str, str], cmd_a: str, cmd_b: str) -> bool:
    return (pair[0] == cmd_a and pair[1] == cmd_b) or (pair[0] == cmd_b and pair[1] == cmd_a)


class PolicyEngine:
    """Validates and applies concurrency decisions against authority rules."""

    def __init__(
        self,
        config: PolicyConfig | None = None,
        global_path: Path | None = None,
        local_path: Path | None = None,
        cwd: str | None = None,
    ) -> None:
        self.global_path = global_path or default_global_profile_path()
        self.local_path = local_path or default_local_profile_path(cwd)
        self.config = config or load_policy(cwd=cwd, global_path=self.global_path, local_path=self.local_path)

    def apply_saved_rules(self, graph: ExecutionGraph) -> None:
        """Apply [[allow]] and [[deny]] rules from loaded TOML profiles to the graph."""
        for edge in graph.edges:
            a_raw = graph.node_map[edge.src].raw
            b_raw = graph.node_map[edge.dst].raw

            for rule in self.config.deny:
                if _pair_matches(rule.pair, a_raw, b_raw):
                    if rule.kind == "precedence":
                        edge.kind = "precedence"
                        edge.overridable = False
                    edge.resolved_action = "serial"
                    edge.decided_by = rule.decided_by
                    edge.decision_reason = rule.reason or "profile [[deny]]"

            if edge.kind == "exclusion" and edge.resolved_action is None:
                for rule in self.config.allow:
                    if _pair_matches(rule.pair, a_raw, b_raw):
                        edge.resolved_action = "parallel"
                        edge.decided_by = rule.decided_by
                        edge.decision_reason = rule.reason or "profile [[allow]]"

    def _find_edges(self, graph: ExecutionGraph, pair: tuple[str, str]) -> list[Edge]:
        p0, p1 = pair
        matched: list[Edge] = []
        for edge in graph.edges:
            a = graph.node_map[edge.src]
            b = graph.node_map[edge.dst]
            a_keys = {a.id, a.raw}
            b_keys = {b.id, b.raw}
            if (p0 in a_keys and p1 in b_keys) or (p1 in a_keys and p0 in b_keys):
                matched.append(edge)
        return matched

    def apply_decision(
        self,
        graph: ExecutionGraph,
        pair: tuple[str, str],
        action: EdgeAction,
        actor: Actor,
        reason: str = "",
        permanent: bool = False,
        target_path: Path | None = None,
    ) -> list[Edge]:
        """Validate and apply a decision for a command pair."""
        if permanent and actor != "human":
            raise PolicyError(
                "POLICY_DENIED",
                "POLICY_DENIED: permanent profile writes require actor=human",
            )

        if actor == "agent" and not reason.strip():
            raise PolicyError(
                "REASON_REQUIRED",
                "REASON_REQUIRED: actor=agent must provide a non-empty reason",
            )

        edges = self._find_edges(graph, pair)
        if not edges:
            return []

        for edge in edges:
            if edge.kind == "precedence" or not edge.overridable:
                if action == "parallel":
                    raise PolicyError(
                        "PRECEDENCE_LOCKED",
                        f"PRECEDENCE_LOCKED: cannot override precedence edge ({edge.reason})",
                    )
            if action == "parallel" and actor == "agent":
                critical_hits = [
                    r for r in edge.shared_resources if is_critical_resource(r, self.config.resources)
                ]
                if critical_hits:
                    raise PolicyError(
                        "CRITICAL_RESOURCE_LOCKED",
                        f"CRITICAL_RESOURCE_LOCKED: actor=agent cannot parallelize critical resource(s): {', '.join(critical_hits)}",
                    )

        for edge in edges:
            if edge.kind == "exclusion":
                edge.resolved_action = action
                edge.decided_by = actor
                edge.decision_reason = reason

        if permanent:
            a_raw = graph.node_map[edges[0].src].raw
            b_raw = graph.node_map[edges[0].dst].raw
            self._persist_pair_rule(
                pair=(a_raw, b_raw),
                action=action,
                actor=actor,
                reason=reason,
                target_path=target_path or self.global_path,
            )

        return edges

    def persist_resource_mode(
        self,
        resource_name: str,
        mode: str,
        actor: Actor,
        critical: bool = False,
        target_path: Path | None = None,
    ) -> None:
        if actor != "human":
            raise PolicyError(
                "POLICY_DENIED",
                "POLICY_DENIED: permanent profile writes require actor=human",
            )
        path = target_path or self.global_path
        data = _load_toml(path)
        resources = data.setdefault("resources", {})
        resources[resource_name] = {"mode": mode, "critical": critical}
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("wb") as f:
            tomli_w.dump(data, f)

    def _persist_pair_rule(
        self,
        pair: tuple[str, str],
        action: EdgeAction,
        actor: str,
        reason: str,
        target_path: Path,
    ) -> None:
        data = _load_toml(target_path)
        section = "allow" if action == "parallel" else "deny"
        entries = data.setdefault(section, [])
        entry: dict[str, Any] = {
            "pair": [pair[0], pair[1]],
            "decided_by": actor,
            "reason": reason or ("human decision" if action == "parallel" else "human serial"),
        }
        if section == "deny":
            entry["kind"] = "exclusion"
        entries.append(entry)
        target_path.parent.mkdir(parents=True, exist_ok=True)
        with target_path.open("wb") as f:
            tomli_w.dump(data, f)
