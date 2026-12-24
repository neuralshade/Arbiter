"""Lightweight filesystem write observer and collision detector."""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path

from .graph import ExecutionGraph, JobNode


@dataclass(frozen=True, slots=True)
class FileStatSnapshot:
    exists: bool
    mtime_ns: int
    size: int


def _stat_path(path_str: str) -> dict[str, FileStatSnapshot]:
    """Snapshot a declared write path (and immediate children if it's a directory)."""
    snaps: dict[str, FileStatSnapshot] = {}
    p = Path(path_str)
    if not p.exists():
        snaps[path_str] = FileStatSnapshot(exists=False, mtime_ns=0, size=0)
        return snaps

    try:
        st = p.stat()
        snaps[path_str] = FileStatSnapshot(exists=True, mtime_ns=st.st_mtime_ns, size=st.st_size)
        if p.is_dir():
            with os.scandir(p) as it:
                for entry in it:
                    try:
                        est = entry.stat(follow_symlinks=False)
                        snaps[entry.path] = FileStatSnapshot(
                            exists=True, mtime_ns=est.st_mtime_ns, size=est.st_size
                        )
                    except OSError:
                        continue
    except OSError:
        pass
    return snaps


def read_proc_locks() -> list[str]:
    """Optionally read /proc/locks on Linux for lock diagnostics."""
    proc_locks = Path("/proc/locks")
    if not proc_locks.is_file():
        return []
    try:
        return proc_locks.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return []


class WriteObserver:
    """Snapshots declared write paths before/after jobs to detect collisions."""

    def __init__(self) -> None:
        self._pre: dict[str, dict[str, FileStatSnapshot]] = {}
        self.observed_writes: dict[str, list[str]] = {}

    def _declared_fs_paths(self, node: JobNode) -> list[str]:
        paths: list[str] = []
        for res in node.writes:
            if res.startswith("fs:"):
                paths.append(res[3:])
        return paths

    def before_job(self, node: JobNode) -> None:
        combined: dict[str, FileStatSnapshot] = {}
        for p in self._declared_fs_paths(node):
            combined.update(_stat_path(p))
        self._pre[node.id] = combined

    def after_job(self, node: JobNode) -> list[str]:
        pre_snaps = self._pre.get(node.id, {})
        post_snaps: dict[str, FileStatSnapshot] = {}
        for p in self._declared_fs_paths(node):
            post_snaps.update(_stat_path(p))

        changed: list[str] = []
        for path_str, post in post_snaps.items():
            pre = pre_snaps.get(path_str)
            if pre is None:
                if post.exists:
                    changed.append(path_str)
            elif pre != post:
                changed.append(path_str)

        self.observed_writes[node.id] = sorted(changed)
        return self.observed_writes[node.id]

    def detect_collisions(self, graph: ExecutionGraph) -> list[str]:
        """Detect write collisions on exclusion edges that were overridden to parallel."""
        warnings: list[str] = []
        for edge in graph.edges:
            if edge.kind == "exclusion" and edge.resolved_action == "parallel":
                writes_a = set(self.observed_writes.get(edge.src, []))
                writes_b = set(self.observed_writes.get(edge.dst, []))
                overlap = sorted(writes_a & writes_b)
                if overlap:
                    actor = edge.decided_by or "unknown"
                    for path_str in overlap:
                        warnings.append(
                            f"⚠ paralelo autorizado por {actor} colidiu em {path_str} — sugerir [[deny]] permanente?"
                        )
        return warnings
