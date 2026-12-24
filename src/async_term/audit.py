"""JSONL audit logging for async-term."""

from __future__ import annotations

from datetime import datetime, timezone
import json
import os
from pathlib import Path
from typing import Any
import uuid


def default_audit_path() -> Path:
    xdg_state = os.environ.get("XDG_STATE_HOME")
    base = Path(xdg_state) if xdg_state else Path.home() / ".local" / "state"
    return base / "async-term" / "audit.jsonl"


class AuditLogger:
    """Append-only JSONL audit log for decisions and job executions."""

    def __init__(self, path: Path | None = None) -> None:
        self.path = path or default_audit_path()

    def _write_record(self, record: dict[str, Any]) -> str:
        audit_id = uuid.uuid4().hex[:12]
        full = {
            "id": audit_id,
            "timestamp": datetime.now(timezone.utc).isoformat(),
            **record,
        }
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with self.path.open("a", encoding="utf-8") as f:
            f.write(json.dumps(full, ensure_ascii=False) + "\n")
        return audit_id

    def log_decision(
        self,
        actor: str,
        pair: list[str] | tuple[str, str],
        action: str,
        reason: str,
        edges: list[dict[str, Any]] | None = None,
        permanent: bool = False,
        outcome: str = "applied",
    ) -> str:
        return self._write_record(
            {
                "kind": "decision",
                "actor": actor,
                "command": " ⟷ ".join(pair),
                "pair": list(pair),
                "action": action,
                "permanent": permanent,
                "reason": reason,
                "edges": edges or [],
                "exit_code": None,
                "observed_writes": [],
                "outcome": outcome,
            }
        )

    def log_job(
        self,
        actor: str,
        command: str,
        job_id: str,
        exit_code: int,
        observed_writes: list[str],
        edges: list[dict[str, Any]],
        outcome: str,
        reason: str = "",
    ) -> str:
        return self._write_record(
            {
                "kind": "job",
                "job_id": job_id,
                "actor": actor,
                "command": command,
                "reason": reason,
                "edges": edges,
                "exit_code": exit_code,
                "observed_writes": observed_writes,
                "outcome": outcome,
            }
        )

    def read_records(self, limit: int = 50) -> list[dict[str, Any]]:
        if not self.path.is_file():
            return []
        records: list[dict[str, Any]] = []
        with self.path.open("r", encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    records.append(json.loads(line))
                except json.JSONDecodeError:
                    continue
        if limit > 0:
            return records[-limit:]
        return records
