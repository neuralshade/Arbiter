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

READ_ONLY_BINS: frozenset[str] = frozenset({
    "cat", "head", "tail", "less", "more", "wc", "grep", "rg", "awk",
    "stat", "file", "ls", "find", "md5sum", "sha256sum", "diff", "cmp",
    "readlink", "realpath",
})
WRITE_ALL_BINS: frozenset[str] = frozenset({
    "rm", "rmdir", "mkdir", "touch", "truncate", "chmod", "chown", "tee",
})
_PATH_EXT_HINTS: tuple[str, ...] = (
    ".txt", ".log", ".json", ".csv", ".tsv", ".db", ".sqlite", ".sqlite3",
    ".toml", ".yaml", ".yml", ".xml", ".md", ".conf", ".ini", ".out", ".dat",
)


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
            display.append(raw_res)
            if raw_res.startswith("r:"):
                norm = normalize_resource_name(raw_res[2:], cwd_norm)
                reads.add(norm)
            elif raw_res.startswith("w:"):
                norm = normalize_resource_name(raw_res[2:], cwd_norm)
                writes.add(norm)
                serializes_on.add(norm)
            else:
                norm = normalize_resource_name(raw_res, cwd_norm)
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

    # 8. Generic: infer file-level reads/writes from redirections, flags, and POSIX args
    return _classify_generic(parsed, cwd_norm)


def _looks_like_path(tok: str, cwd_norm: str) -> bool:
    if not tok or tok.startswith("-"):
        return False
    if tok in ("|", "||", "&&", ";", ">", ">>", "<", "2>", "2>>", "&>"):
        return False
    if "/" in tok or tok.startswith("."):
        return True
    if tok.lower().endswith(_PATH_EXT_HINTS):
        return True
    return (Path(cwd_norm) / tok).exists()


def _strip_shell_tail(args: list[str]) -> list[str]:
    """Stop before shell redirection/pipe operators so redirect targets aren't parsed twice."""
    out: list[str] = []
    skip_next = False
    for tok in args:
        if skip_next:
            skip_next = False
            continue
        if tok in (">", ">>", "1>", "1>>", "2>", "2>>", "&>", "&>>", "<", "0<"):
            skip_next = True
            continue
        if tok in ("|", "||", "&&", ";"):
            break
        out.append(tok)
    return out


def _classify_generic(parsed: ParsedCommand, cwd_norm: str) -> Classification:
    reads: set[str] = set()
    writes: set[str] = set()
    serializes_on: set[str] = set()
    display: list[str] = []

    def _add_read(raw_path: str) -> None:
        res = normalize_resource_name(f"fs:{raw_path}", cwd_norm)
        if res not in reads:
            reads.add(res)
            display.append(f"r:{raw_path}")

    def _add_write(raw_path: str) -> None:
        res = normalize_resource_name(f"fs:{raw_path}", cwd_norm)
        if res not in writes:
            writes.add(res)
            serializes_on.add(res)
            display.append(f"w:{raw_path}")

    # 1. Shell redirections
    for r in parsed.redirect_reads:
        _add_read(r)
    for w in parsed.redirect_writes:
        _add_write(w)

    bin_name = parsed.primary_bin
    clean_args = _strip_shell_tail(parsed.args)
    non_flags = _non_flag_args(clean_args)

    # 2. Known read-only POSIX commands
    if bin_name in READ_ONLY_BINS:
        # For grep/rg/awk, first non-flag arg is pattern/program unless -e/-f is used
        candidates = non_flags[1:] if bin_name in ("grep", "rg", "awk") and len(non_flags) > 1 else non_flags
        for tok in candidates:
            if _looks_like_path(tok, cwd_norm) or bin_name in ("cat", "head", "tail", "wc", "stat", "md5sum", "sha256sum"):
                _add_read(tok)
    # 3. cp / mv
    elif bin_name == "cp" and len(non_flags) >= 2:
        for src in non_flags[:-1]:
            _add_read(src)
        _add_write(non_flags[-1])
    elif bin_name == "mv" and len(non_flags) >= 2:
        for tok in non_flags:
            _add_write(tok)
    # 4. Write-all POSIX commands
    elif bin_name in WRITE_ALL_BINS:
        for tok in non_flags:
            _add_write(tok)
    # 5. sed (-i writes, otherwise reads)
    elif bin_name == "sed":
        in_place = any(a == "-i" or a.startswith("-i") or a == "--in-place" for a in clean_args)
        candidates = non_flags[1:] if len(non_flags) > 1 else []
        for tok in candidates:
            if in_place:
                _add_write(tok)
            else:
                _add_read(tok)
    # 6. General flag + path inference (-o/--output, --input, path-like args)
    else:
        i = 0
        consumed_indices: set[int] = set()
        while i < len(clean_args):
            tok = clean_args[i]
            if tok in ("-o", "--output", "--out") and i + 1 < len(clean_args):
                _add_write(clean_args[i + 1])
                consumed_indices.update({i, i + 1})
                i += 2
                continue
            if tok.startswith(("--output=", "--out=")):
                _add_write(tok.split("=", 1)[1])
                consumed_indices.add(i)
                i += 1
                continue
            if tok in ("--input", "--in") and i + 1 < len(clean_args):
                _add_read(clean_args[i + 1])
                consumed_indices.update({i, i + 1})
                i += 2
                continue
            if tok.startswith(("--input=", "--in=")):
                _add_read(tok.split("=", 1)[1])
                consumed_indices.add(i)
                i += 1
                continue
            i += 1

        # If no redirections or explicit -o/--input flags, inspect path-like args
        if not reads and not writes:
            for idx, tok in enumerate(clean_args):
                if idx in consumed_indices:
                    continue
                if _looks_like_path(tok, cwd_norm):
                    # Conservatively treat unknown script/binary file args as writes at file granularity
                    _add_write(tok)

    # 7. Conservative fallback to fs:<cwd> only when no finer-grained path was inferred
    if not reads and not writes:
        cwd_res = f"fs:{cwd_norm}"
        writes.add(cwd_res)
        serializes_on.add(cwd_res)
        display.append(cwd_res)

    return Classification(
        profile="generic",
        reads=reads,
        writes=writes,
        serializes_on=serializes_on,
        display_resources=display,
    )
