#!/usr/bin/env python3
"""Benchmark de ganho de tempo e overhead de escalonamento do async-term.

Compara execução sequencial vs. async-term (paralelo por padrão + precedência)
e imprime a linha do tempo real em milissegundos para inspecionar eventuais gaps.
"""

from __future__ import annotations

import asyncio
import os
from pathlib import Path
import tempfile
import time

from async_term.graph import build_graph, format_plan
from async_term.scheduler import Scheduler


def _make_mock_bin(bin_dir: Path) -> dict[str, str]:
    bin_dir.mkdir(parents=True, exist_ok=True)
    # Cada comando dorme um tempo realista simulado para medir o paralelismo e o gap
    scripts = {
        "sudo": (
            "#!/bin/sh\n"
            "if [ \"$2\" = \"update\" ]; then sleep 1.0; else sleep 1.0; fi\n"
        ),
        "cargo": "#!/bin/sh\nsleep 1.2\n",
        "npm": "#!/bin/sh\nsleep 0.8\n",
    }
    for name, content in scripts.items():
        p = bin_dir / name
        p.write_text(content, encoding="utf-8")
        p.chmod(0o755)

    env = dict(os.environ)
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    return env


def _render_timeline(t0: float, results: dict) -> None:
    total = max(r.finished_at - t0 for r in results.values())
    width = 40
    print("\nLinha do tempo real (ms):")
    for jid in sorted(results.keys()):
        r = results[jid]
        s_ms = (r.started_at - t0) * 1000
        e_ms = (r.finished_at - t0) * 1000
        start_col = int(((r.started_at - t0) / total) * width) if total > 0 else 0
        end_col = max(start_col + 1, int(((r.finished_at - t0) / total) * width)) if total > 0 else width
        bar = " " * start_col + "█" * (end_col - start_col) + " " * max(0, width - end_col)
        print(f"  [{jid}] |{bar}| {s_ms:6.1f}ms -> {e_ms:6.1f}ms ({r.duration_s:.3f}s) · {r.command}")


async def main() -> None:
    commands = [
        "sudo apt update",
        "sudo apt upgrade -y",
        "cargo test",
        "npm run lint",
    ]

    with tempfile.TemporaryDirectory(prefix="async-term-bench-") as tmp:
        env = _make_mock_bin(Path(tmp) / "bin")

        print("=== 1. Plano gerado pelo async-term ===")
        graph = build_graph(commands, cwd=tmp, base_env=env)
        print(format_plan(graph))

        print("\n=== 2. Execução com async-term (paralelo + precedência) ===")
        t0_async = time.monotonic()
        sched = Scheduler(max_jobs=4)
        async_results = await sched.run(graph)
        total_async = time.monotonic() - t0_async
        _render_timeline(t0_async, async_results)

        gap_ms = (async_results["j2"].started_at - async_results["j1"].finished_at) * 1000
        print(f"\n  Gap de transição j1 (apt update) -> j2 (apt upgrade): {gap_ms:.2f} ms")

        print("\n=== 3. Baseline sequencial (1 por vez, estilo shell tradicional) ===")
        t0_seq = time.monotonic()
        seq_sched = Scheduler(max_jobs=1)
        seq_graph = build_graph(commands, cwd=tmp, base_env=env)
        seq_results = await seq_sched.run(seq_graph)
        total_seq = time.monotonic() - t0_seq
        _render_timeline(t0_seq, seq_results)

        saved = total_seq - total_async
        speedup = total_seq / total_async if total_async > 0 else 0.0
        print("\n=== Resumo comparativo ===")
        print(f"  Sequencial : {total_seq:.3f}s")
        print(f"  async-term : {total_async:.3f}s")
        print(f"  Ganho      : {saved:.3f}s ({speedup:.2f}x mais rápido)")


if __name__ == "__main__":
    asyncio.run(main())
