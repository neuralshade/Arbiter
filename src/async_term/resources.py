"""Resource modeling and command classification for async-term."""

from __future__ import annotations

from dataclasses import dataclass, field
import os
from pathlib import Path
from typing import Literal

from .parser import ParsedCommand

ResourceMode = Literal["serial", "parallel"]

DEFAULT_CRITICAL_RESOURCES: frozenset[str] = frozenset({"dpkg", "apt-lists"})
PARALLEL_RESOURCE_NAMES: frozenset[str] = frozenset({"cpu", "gpu", "net"})


@dataclass(frozen=True, slots=True)
class ResourceSpec:
    name: str
    mode: ResourceMode
    critical: bool = False


@dataclass(slots=True)
class Classification:
    profile: str
    reads: set[str] = field(default_factory=set)
    writes: set[str] = field(default_factory=set)
    serializes_on: set[str] = field(default_factory=set)
    parallel_resources: set[str] = field(default_factory=set)
    display_resources: list[str] = field(default_factory=list)


def normalize_resource_name(res: str, cwd: str) -> str:
    """Normalize resource identifiers, resolving relative fs: paths against cwd."""
    if res.startswith("fs:"):
        raw_path = res[3:]
        if not raw_path:
            raw_path = "."
        p = Path(raw_path)
        if not p.is_absolute():
            p = Path(cwd) / p
        return f"fs:{os.path.normpath(str(p))}"
    return res


def is_parallel_resource(name: str, resource_overrides: dict[str, ResourceSpec] | None = None) -> bool:
    if resource_overrides and name in resource_overrides:
        return resource_overrides[name].mode == "parallel"
    if name in PARALLEL_RESOURCE_NAMES:
        return True
    return False


def is_critical_resource(name: str, resource_overrides: dict[str, ResourceSpec] | None = None) -> bool:
    if resource_overrides and name in resource_overrides:
        return resource_overrides[name].critical
    return name in DEFAULT_CRITICAL_RESOURCES


def _subcmd(args: list[str]) -> str:
    for a in args:
        if not a.startswith("-"):
            return a
    return ""


def _non_flag_args(args: list[str]) -> list[str]:
    return [a for a in args if not a.startswith("-")]


def classify_command(parsed: ParsedCommand, cwd: str) -> Classification:
    """Classify a parsed command into profile + read/write/serial/parallel resources."""
    cwd_norm = os.path.normpath(cwd)

    # 1. Explicit annotation takes precedence over heuristics
    if parsed.explicit_resources:
        reads: set[str] = set()
        writes: set[str] = set()
        serializes_on: set[str] = set()
        parallel_res: set[str] = set()
        display: list[str] = []
        for raw_res in parsed.explicit_resources:
            norm = normalize_resource_name(raw_res, cwd_norm)
            display.append(raw_res)
            if is_parallel_resource(norm):
                parallel_res.add(norm)
            else:
                writes.add(norm)
                serializes_on.add(norm)
        return Classification(
            profile=parsed.primary_bin or "explicit",
            reads=reads,
            writes=writes,
            serializes_on=serializes_on,
            parallel_resources=parallel_res,
            display_resources=display,
        )

    bin_name = parsed.primary_bin
    args = parsed.args
    sub = _subcmd(args)

    # 2. apt / apt-get
    if bin_name in ("apt", "apt-get"):
        if sub == "update":
            return Classification(
                profile="apt",
                writes={"apt-lists"},
                serializes_on={"apt-lists"},
                parallel_resources={"net"},
                display_resources=["apt-lists"],
            )
        if sub in ("upgrade", "dist-upgrade", "full-upgrade", "install", "remove", "purge", "autoremove"):
            return Classification(
                profile="apt",
                reads={"apt-lists"},
                writes={"dpkg"},
                serializes_on={"dpkg", "apt-lists"},
                parallel_resources={"net"},
                display_resources=["dpkg", "apt-lists"],
            )
        return Classification(
            profile="apt",
            reads={"apt-lists"},
            serializes_on=set(),
            display_resources=["apt-lists"],
        )

    # 3. cargo
    if bin_name == "cargo":
        target_res = f"fs:{os.path.join(cwd_norm, 'target')}"
        if sub in ("build", "test", "check", "clippy", "run", "bench"):
            return Classification(
                profile="cargo",
                reads={f"fs:{os.path.join(cwd_norm, 'src')}"},
                writes={target_res},
                serializes_on={target_res},
                parallel_resources={"cpu"},
                display_resources=["fs:./target", "cpu"],
            )
        return Classification(
            profile="cargo",
            serializes_on={target_res},
            parallel_resources={"cpu"},
            display_resources=["fs:./target", "cpu"],
        )

    # 4. npm / pnpm / yarn
    if bin_name in ("npm", "pnpm", "yarn"):
        node_modules = f"fs:{os.path.join(cwd_norm, 'node_modules')}"
        if sub in ("install", "ci", "add", "remove", "update"):
            return Classification(
                profile="npm",
                writes={node_modules},
                serializes_on={node_modules},
                parallel_resources={"net"},
                display_resources=["fs:./node_modules", "net"],
            )
        if sub == "run":
            non_flags = _non_flag_args(args)
            script_name = non_flags[1] if len(non_flags) > 1 else ""
            if script_name in ("lint", "typecheck", "format:check", "check"):
                src_res = f"fs:{os.path.join(cwd_norm, 'src')}"
                return Classification(
                    profile="npm",
                    reads={src_res},
                    writes=set(),
                    serializes_on=set(),
                    parallel_resources={"cpu"},
                    display_resources=["fs:./src"],
                )
            if script_name in ("build", "dist"):
                dist_res = f"fs:{os.path.join(cwd_norm, 'dist')}"
                return Classification(
                    profile="npm",
                    reads={f"fs:{os.path.join(cwd_norm, 'src')}"},
                    writes={dist_res},
                    serializes_on={dist_res},
                    parallel_resources={"cpu"},
                    display_resources=["fs:./dist", "cpu"],
                )
        if sub == "test":
            return Classification(
                profile="npm",
                reads={f"fs:{os.path.join(cwd_norm, 'src')}"},
                writes=set(),
                serializes_on=set(),
                parallel_resources={"cpu"},
                display_resources=["fs:./src", "cpu"],
            )
        return Classification(
            profile="npm",
            reads={node_modules},
            writes={f"fs:{cwd_norm}"},
            serializes_on={f"fs:{cwd_norm}"},
            display_resources=[f"fs:{cwd_norm}"],
        )

    # 5. git
    if bin_name == "git":
        git_repo = f"git:{cwd_norm}"
        if sub in ("status", "diff", "log", "show", "branch"):
            return Classification(
                profile="git",
                reads={git_repo},
                serializes_on=set(),
                display_resources=[f"git:{cwd_norm}"],
            )
        if sub == "fetch":
            return Classification(
                profile="git",
                writes={git_repo},
                serializes_on={git_repo},
                parallel_resources={"net"},
                display_resources=[f"git:{cwd_norm}", "net"],
            )
        return Classification(
            profile="git",
            writes={git_repo, f"fs:{cwd_norm}"},
            serializes_on={git_repo},
            display_resources=[f"git:{cwd_norm}"],
        )

    # 6. docker
    if bin_name == "docker":
        non_flags = _non_flag_args(args)
        if sub == "build":
            img = "default"
            for i, tok in enumerate(args):
                if tok in ("-t", "--tag") and i + 1 < len(args):
                    img = args[i + 1]
                    break
            res = f"docker:image:{img}"
            return Classification(
                profile="docker",
                writes={res},
                serializes_on={res},
                parallel_resources={"cpu", "net"},
                display_resources=[res, "cpu"],
            )
        if sub == "run":
            img = non_flags[1] if len(non_flags) > 1 else "default"
            res = f"docker:image:{img}"
            serials = set()
            display = [res]
            for i, tok in enumerate(args):
                if tok in ("-p", "--publish") and i + 1 < len(args):
                    host_port = args[i + 1].split(":")[0]
                    port_res = f"port:{host_port}"
                    serials.add(port_res)
                    display.append(port_res)
            return Classification(
                profile="docker",
                reads={res},
                serializes_on=serials,
                display_resources=display,
            )
        return Classification(
            profile="docker",
            serializes_on={f"docker:{sub or 'cli'}"},
            display_resources=[f"docker:{sub or 'cli'}"],
        )

    # 7. terraform
    if bin_name == "terraform":
        tf_dir = f"fs:{os.path.join(cwd_norm, '.terraform')}"
        tf_state = f"fs:{os.path.join(cwd_norm, 'terraform.tfstate')}"
        if sub == "init":
            return Classification(
                profile="terraform",
                writes={tf_dir},
                serializes_on={tf_dir},
                parallel_resources={"net"},
                display_resources=["fs:./.terraform", "net"],
            )
        if sub == "plan":
            return Classification(
                profile="terraform",
                reads={tf_dir},
                writes={f"fs:{os.path.join(cwd_norm, 'tfplan')}"},
                serializes_on={tf_state},
                display_resources=["fs:./terraform.tfstate"],
            )
        if sub == "apply":
            return Classification(
                profile="terraform",
                reads={tf_dir},
                writes={tf_state},
                serializes_on={tf_state},
                display_resources=["fs:./terraform.tfstate"],
            )
        return Classification(
            profile="terraform",
            serializes_on={tf_state},
            display_resources=["fs:./terraform.tfstate"],
        )

    # 8. Generic conservative fallback: serialize on fs:<cwd>
    cwd_res = f"fs:{cwd_norm}"
    return Classification(
        profile="generic",
        writes={cwd_res},
        serializes_on={cwd_res},
        display_resources=[f"fs:{cwd_norm}"],
    )
