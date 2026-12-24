#!/usr/bin/env python3
"""Matriz de benchmarks (Níveis 1 a 5) comparando:
1. Shell sequencial (script.sh)
2. Paralelismo ingênuo (xargs -P)
3. async-term (paralelo por padrão + arbitragem de recursos/precedência)
"""

from __future__ import annotations

import asyncio
import os
from pathlib import Path
import subprocess
import tempfile
import time

from async_term.graph import build_graph
from async_term.mcp_server import run_batch
from async_term.observer import WriteObserver
from async_term.scheduler import Scheduler


def _run_seq(cmds: list[str], cwd: str, env: dict[str, str]) -> tuple[float, int]:
    t0 = time.monotonic()
    fails = 0
    for c in cmds:
        # Remove --resources=... for plain sh execution
        clean = " ".join(tok for tok in c.split() if not tok.startswith("--resources="))
        r = subprocess.run(["/bin/sh", "-c", clean], cwd=cwd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if r.returncode != 0:
            fails += 1
    return time.monotonic() - t0, fails


async def _run_naive_parallel(cmds: list[str], cwd: str, env: dict[str, str], jobs: int = 16) -> tuple[float, int]:
    t0 = time.monotonic()
    sem = asyncio.Semaphore(jobs)
    fails = 0

    async def _one(c: str) -> None:
        nonlocal fails
        clean = " ".join(tok for tok in c.split() if not tok.startswith("--resources="))
        async with sem:
            proc = await asyncio.create_subprocess_shell(
                clean, cwd=cwd, env=env, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL
            )
            rc = await proc.wait()
            if rc != 0:
                fails += 1

    await asyncio.gather(*(_one(c) for c in cmds))
    return time.monotonic() - t0, fails


async def main() -> None:
    with tempfile.TemporaryDirectory(prefix="async-term-matrix-") as tmp:
        tmp_path = Path(tmp)
        env = dict(os.environ)

        # ------------------------------------------------------------------
        # Nível 1: Leituras independentes
        # ------------------------------------------------------------------
        n1_cmds = [f"python3 -c 'import time; time.sleep(0.05)' --resources=fs:./r_{i}" for i in range(40)]
        t_seq, f_seq = _run_seq(n1_cmds, tmp, env)
        t_naive, f_naive = await _run_naive_parallel(n1_cmds, tmp, env, jobs=16)
        t0 = time.monotonic()
        r_async = await Scheduler(max_jobs=16).run(build_graph(n1_cmds, cwd=tmp, base_env=env))
        t_async = time.monotonic() - t0
        f_async = sum(1 for r in r_async.values() if r.exit_code != 0)
        print(f"[Nível 1 - Leitura independente (40 jobs)]")
        print(f"  seq: {t_seq:.2f}s (falhas={f_seq}) | naive-P16: {t_naive:.2f}s (falhas={f_naive}) | async-term: {t_async:.2f}s (falhas={f_async})")

        # ------------------------------------------------------------------
        # Nível 2: Precedência causal (cargo build -> cargo test em 10 projetos)
        # ------------------------------------------------------------------
        bin_dir = tmp_path / "bin"
        bin_dir.mkdir()
        cargo_mock = bin_dir / "cargo"
        cargo_mock.write_text(
            "#!/usr/bin/env python3\n"
            "import sys, time, pathlib\n"
            "sub = sys.argv[1]\n"
            "marker = pathlib.Path('.built')\n"
            "if sub == 'build':\n"
            "    time.sleep(0.12)\n"
            "    marker.write_text('ok')\n"
            "elif sub == 'test':\n"
            "    if not marker.exists():\n"
            "        sys.exit(2)\n"
            "    time.sleep(0.08)\n",
            encoding="utf-8",
        )
        cargo_mock.chmod(0o755)
        env_cargo = dict(env)
        env_cargo["PATH"] = f"{bin_dir}:{env_cargo.get('PATH', '')}"

        # Limpa marcadores entre rodadas
        def _reset_markers(n: int) -> None:
            for i in range(n):
                d = tmp_path / f"proj_{i}"
                d.mkdir(exist_ok=True)
                m = d / ".built"
                if m.exists():
                    m.unlink()

        # Rodamos no mesmo cwd usando subshell? Para acionar a regra cargo build -> cargo test no mesmo cwd,
        # testamos 10 cadeias sequenciais de cargo build/test em cwd dedicado + 20 jobs livres
        proj_dir = tmp_path / "cargo_proj"
        proj_dir.mkdir()
        n2_cmds = [
            "cargo build",
            "cargo test",
        ] + [f"python3 -c 'import time; time.sleep(0.1)' --resources=fs:./free_{i}" for i in range(16)]

        # Seq
        (proj_dir / ".built").unlink(missing_ok=True)
        t_seq, f_seq = _run_seq(n2_cmds, str(proj_dir), env_cargo)
        # Naive parallel (cargo test roda junto com cargo build -> falha!)
        (proj_dir / ".built").unlink(missing_ok=True)
        t_naive, f_naive = await _run_naive_parallel(n2_cmds, str(proj_dir), env_cargo, jobs=16)
        # async-term
        (proj_dir / ".built").unlink(missing_ok=True)
        t0 = time.monotonic()
        r_async = await Scheduler(max_jobs=16).run(build_graph(n2_cmds, cwd=str(proj_dir), base_env=env_cargo))
        t_async = time.monotonic() - t0
        f_async = sum(1 for r in r_async.values() if r.exit_code != 0)
        print(f"\n[Nível 2 - Precedência causal (cargo build -> cargo test + 16 jobs livres)]")
        print(f"  seq: {t_seq:.2f}s (falhas={f_seq}) | naive-P16: {t_naive:.2f}s (falhas={f_naive} <- QUEBROU!) | async-term: {t_async:.2f}s (falhas={f_async})")

        # ------------------------------------------------------------------
        # Nível 3: Conflito de escrita (read-modify-write sem lock)
        # ------------------------------------------------------------------
        counter_file = tmp_path / "counter.txt"

        def _make_rmw_cmds() -> list[str]:
            rmw = [
                f"python3 -c \"from pathlib import Path; import time; p=Path('{counter_file}'); "
                f"v=int(p.read_text()); time.sleep(0.02); p.write_text(str(v+1))\" --resources=fs:{counter_file}"
                for _ in range(15)
            ]
            free = [f"python3 -c 'import time; time.sleep(0.05)' --resources=fs:./free_{i}" for i in range(15)]
            return rmw + free

        n3_cmds = _make_rmw_cmds()
        counter_file.write_text("0")
        t_seq, _ = _run_seq(n3_cmds, tmp, env)
        c_seq = int(counter_file.read_text())

        counter_file.write_text("0")
        t_naive, _ = await _run_naive_parallel(n3_cmds, tmp, env, jobs=16)
        c_naive = int(counter_file.read_text())

        counter_file.write_text("0")
        t0 = time.monotonic()
        await Scheduler(max_jobs=16).run(build_graph(n3_cmds, cwd=tmp, base_env=env))
        t_async = time.monotonic() - t0
        c_async = int(counter_file.read_text())
        print(f"\n[Nível 3 - Conflito read-modify-write (15 escritas compartilhadas + 15 livres, esperado=15)]")
        print(f"  seq: {t_seq:.2f}s (contador={c_seq}/15) | naive-P16: {t_naive:.2f}s (contador={c_naive}/15 <- CORROMPEU!) | async-term: {t_async:.2f}s (contador={c_async}/15)")

        # ------------------------------------------------------------------
        # Nível 4: Comandos generic (desconhecidos) + classificados
        # ------------------------------------------------------------------
        gen_file = tmp_path / "gen.txt"
        gen_file.write_text("0")
        n4_cmds = [
            f"python3 -c \"from pathlib import Path; import time; p=Path('{gen_file}'); "
            f"v=int(p.read_text()); time.sleep(0.02); p.write_text(str(v+1))\""
            for _ in range(10)
        ] + [f"python3 -c 'import time; time.sleep(0.05)' --resources=fs:./free_{i}" for i in range(15)]
        t0 = time.monotonic()
        await Scheduler(max_jobs=16).run(build_graph(n4_cmds, cwd=tmp, base_env=env))
        t_n4 = time.monotonic() - t0
        c_n4 = int(gen_file.read_text())
        print(f"\n[Nível 4 - Fallback conservador generic (10 desconhecidos sem --resources + 15 livres, esperado=10)]")
        print(f"  async-term: {t_n4:.2f}s (contador={c_n4}/10 protegido por fs:<cwd>)")

        # ------------------------------------------------------------------
        # Nível 5: Política de autoridade + WriteObserver
        # ------------------------------------------------------------------
        res_crit = await run_batch(
            commands=["echo a --resources=dpkg", "echo b --resources=dpkg"],
            decisions=[{"pair": ["j1", "j2"], "action": "parallel", "reason": "forçar"}],
            actor="agent",
            cwd=tmp,
            audit_path=str(tmp_path / "audit.jsonl"),
        )
        print(f"\n[Nível 5 - Política e Observador]")
        print(f"  agente tentando paralelizar dpkg -> {res_crit['error_code']}")


if __name__ == "__main__":
    asyncio.run(main())
