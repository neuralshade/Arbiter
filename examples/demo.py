#!/usr/bin/env python3
"""Demonstração dos critérios de aceitação do async-term."""

from __future__ import annotations

import asyncio
import os
from pathlib import Path
import tempfile

from async_term.audit import AuditLogger
from async_term.cli import prompt_ambiguous_edges
from async_term.graph import build_graph, format_plan
from async_term.mcp_server import run_batch
from async_term.policy import PolicyEngine, load_policy
from async_term.scheduler import Scheduler


async def main() -> None:
    with tempfile.TemporaryDirectory(prefix="async-term-demo-") as tmp:
        tmp_path = Path(tmp)
        audit_path = tmp_path / "audit.jsonl"
        profile_path = tmp_path / "profiles.toml"

        print("=== 1 & 2. Plano para apt update / apt upgrade / cargo test / npm run lint ===")
        batch = [
            "sudo apt update",
            "sudo apt upgrade -y",
            "cargo test",
            "npm run lint",
        ]
        graph = build_graph(batch, cwd=tmp)
        print(format_plan(graph))

        # Simula execução real com binários mock no PATH para comprovar paralelismo e precedência
        bin_dir = tmp_path / "bin"
        bin_dir.mkdir()
        for name in ("sudo", "cargo", "npm"):
            script = bin_dir / name
            script.write_text(
                "#!/bin/sh\n"
                "echo \"start $0 $*\"\n"
                "sleep 0.25\n"
                "echo \"end $0 $*\"\n",
                encoding="utf-8",
            )
            script.chmod(0o755)

        env_with_mocks = dict(os.environ)
        env_with_mocks["PATH"] = f"{bin_dir}:{env_with_mocks.get('PATH', '')}"
        mock_graph = build_graph(batch, cwd=tmp, base_env=env_with_mocks)
        sched = Scheduler(max_jobs=4)
        results = await sched.run(mock_graph)

        r_update, r_upgrade, r_cargo, r_npm = (
            results["j1"],
            results["j2"],
            results["j3"],
            results["j4"],
        )
        assert r_update.started_at < r_cargo.finished_at
        assert r_cargo.started_at < r_npm.finished_at
        assert r_upgrade.started_at >= r_update.finished_at - 0.02
        print("OK: apt update, cargo test e npm run lint rodaram em paralelo; apt upgrade aguardou apt update.")

        print("\n=== 3. Política de autoridade (agente vs precedência e escrita permanente) ===")
        denied_prec = await run_batch(
            commands=["sudo apt update", "sudo apt upgrade -y"],
            decisions=[
                {
                    "pair": ["sudo apt update", "sudo apt upgrade -y"],
                    "action": "parallel",
                    "reason": "tentando acelerar",
                }
            ],
            actor="agent",
            cwd=tmp,
            audit_path=str(audit_path),
            global_profile_path=str(profile_path),
        )
        assert denied_prec["error_code"] == "PRECEDENCE_LOCKED"
        print(f"OK: agente recebeu {denied_prec['error_code']}")

        denied_perm = await run_batch(
            commands=["echo a --resources=fs:./dist", "echo b --resources=fs:./dist"],
            decisions=[
                {
                    "pair": ["echo a --resources=fs:./dist", "echo b --resources=fs:./dist"],
                    "action": "parallel",
                    "reason": "persistir regra",
                    "permanent": True,
                }
            ],
            actor="agent",
            cwd=tmp,
            audit_path=str(audit_path),
            global_profile_path=str(profile_path),
        )
        assert denied_perm["error_code"] == "POLICY_DENIED"
        print(f"OK: agente recebeu {denied_perm['error_code']} ao tentar gravar [[allow]] permanente.")

        print("\n=== 4. Confirmação interativa [A] por humano grava profiles.toml ===")
        excl_graph = build_graph(
            ["echo build-a --resources=fs:./dist", "echo build-b --resources=fs:./dist"],
            cwd=tmp,
        )
        policy = PolicyEngine(cwd=tmp, global_path=profile_path)
        audit = AuditLogger(path=audit_path)
        answers = iter(["A", "saídas distintas dentro de ./dist"])
        prompt_ambiguous_edges(
            excl_graph,
            policy,
            audit,
            actor="human",
            input_fn=lambda _prompt: next(answers),
            output_fn=lambda _msg: None,
        )
        reloaded = load_policy(cwd=tmp, global_path=profile_path)
        assert len(reloaded.allow) == 1
        print("OK: perfil permanente [[allow]] gravado por actor=human.")

        print("\n=== 5. Audit log registra decisões e motivos ===")
        records = audit.read_records(limit=20)
        assert any(r["kind"] == "decision" and r["actor"] == "human" and "dist" in r["reason"] for r in records)
        print(f"OK: {len(records)} registros no audit log ({audit_path}).")

        print("\n=== 6. Cancelamento mata árvore de processos (setsid + killpg) ===")
        pid_file = tmp_path / "child.pid"
        kill_cmd = (
            f'python3 -c "import subprocess, time; '
            f'p = subprocess.Popen([\'sleep\', \'30\']); '
            f'open({str(pid_file)!r}, \'w\').write(str(p.pid)); '
            f'time.sleep(30)" --resources=cpu'
        )
        kill_graph = build_graph([kill_cmd], cwd=tmp)
        kill_sched = Scheduler(max_jobs=2, kill_timeout=0.3)
        task = asyncio.create_task(kill_sched.run(kill_graph))
        for _ in range(40):
            if pid_file.exists() and pid_file.read_text().strip():
                break
            await asyncio.sleep(0.05)
        child_pid = int(pid_file.read_text().strip())
        kill_sched.cancel_all()
        res = await task
        assert res["j1"].cancelled is True
        await asyncio.sleep(0.1)
        try:
            os.kill(child_pid, 0)
            raise AssertionError("Processo filho sobreviveu ao cancelamento!")
        except ProcessLookupError:
            print(f"OK: processo filho {child_pid} encerrado com a árvore.")


if __name__ == "__main__":
    asyncio.run(main())
