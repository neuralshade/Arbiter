#!/usr/bin/env python3
"""Stress test CLI: gera diretórios aleatórios + 1.200 comandos em batch.txt e script.sh.

Compara a execução real via CLI (`async-term run --yes --file batch.txt`)
contra um script shell tradicional (`./script.sh`).
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile
import time


def generate_workload(
    base_dir: Path,
    num_dirs: int = 300,
    cmds_per_dir: int = 4,
    sleep_s: float = 0.1,
    seed: int = 42,
) -> tuple[Path, Path]:
    rng = random.Random(seed)
    work_dir = base_dir / "random_workspace"
    work_dir.mkdir(parents=True, exist_ok=True)

    batch_lines: list[str] = []
    sh_lines: list[str] = ["#!/usr/bin/env bash", "set -e"]

    for i in range(num_dirs):
        tag = f"dir_{i:04d}_{rng.randint(1000, 9999)}"
        d = work_dir / tag
        d.mkdir(parents=True, exist_ok=True)
        seed_file = d / "input.txt"
        seed_file.write_text(f"payload-{tag}-{rng.random()}\n", encoding="utf-8")

        for step in range(cmds_per_dir):
            out_file = d / f"out_{step}.txt"
            # Cada comando processa o arquivo no seu diretório e simula trabalho (~sleep_s)
            # Anotamos --resources=fs:./random_workspace/<tag> para o async-term saber
            # que diretórios diferentes são independentes (paralelos) e o mesmo diretório é serial.
            raw_cmd = (
                f"python3 -c \"import time, hashlib; "
                f"data=open('{seed_file}').read().encode(); "
                f"h=hashlib.sha256(data).hexdigest()[:12]; "
                f"time.sleep({sleep_s}); "
                f"open('{out_file}', 'w').write(h + '\\\\n')\""
            )
            batch_lines.append(f"{raw_cmd} --resources=fs:{d}")
            sh_lines.append(raw_cmd)

    batch_file = base_dir / "batch.txt"
    script_file = base_dir / "script.sh"
    batch_file.write_text("\n".join(batch_lines) + "\n", encoding="utf-8")
    script_file.write_text("\n".join(sh_lines) + "\n", encoding="utf-8")
    script_file.chmod(0o755)
    return batch_file, script_file


def main() -> None:
    parser = argparse.ArgumentParser(description="Stress test async-term vs ./script.sh")
    parser.add_argument("--dirs", type=int, default=300, help="Número de diretórios aleatórios")
    parser.add_argument("--per-dir", type=int, default=4, help="Comandos por diretório")
    parser.add_argument("--sleep", type=float, default=0.1, help="Duração simulada de cada comando (s)")
    parser.add_argument("--jobs", type=int, default=32, help="Paralelismo --jobs no async-term")
    parser.add_argument("--run-bash", action="store_true", help="Também executa o ./script.sh inteiro")
    parser.add_argument("--keep", action="store_true", help="Mantém o diretório temporário após rodar")
    args = parser.parse_args()

    total_cmds = args.dirs * args.per_dir
    tmp = Path(tempfile.mkdtemp(prefix="async-term-stress-"))
    print(f"Workspace de teste: {tmp}")
    print(f"Gerando {args.dirs} diretórios aleatórios e {total_cmds} comandos (~{args.sleep}s cada)...")

    batch_file, script_file = generate_workload(
        tmp,
        num_dirs=args.dirs,
        cmds_per_dir=args.per_dir,
        sleep_s=args.sleep,
    )
    print(f"Arquivos gerados:\n  - {batch_file}\n  - {script_file}")

    async_term_bin = Path(sys.executable).parent / "async-term"
    if not async_term_bin.exists():
        async_term_bin = Path("async-term")

    print(f"\n[1/2] Executando via CLI: {async_term_bin} run --yes --jobs {args.jobs} --file {batch_file}")
    t0 = time.monotonic()
    proc = subprocess.run(
        [str(async_term_bin), "run", "--yes", "--jobs", str(args.jobs), "--file", str(batch_file)],
        cwd=str(tmp),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    async_elapsed = time.monotonic() - t0
    if proc.returncode != 0:
        print(f"ERRO no async-term (exit={proc.returncode}):\n{proc.stderr}", file=sys.stderr)
        sys.exit(proc.returncode)
    print(f"  -> async-term terminou {total_cmds} comandos em {async_elapsed:.2f}s!")

    if args.run_bash:
        print(f"\n[2/2] Executando baseline: {script_file}")
        t1 = time.monotonic()
        bproc = subprocess.run([str(script_file)], cwd=str(tmp))
        bash_elapsed = time.monotonic() - t1
        if bproc.returncode != 0:
            print(f"ERRO no script.sh (exit={bproc.returncode})", file=sys.stderr)
            sys.exit(bproc.returncode)
        print(f"  -> ./script.sh terminou {total_cmds} comandos em {bash_elapsed:.2f}s!")
        print(f"\nGanho real: {bash_elapsed / async_elapsed:.2f}x mais rápido ({bash_elapsed - async_elapsed:.2f}s economizados)")
    else:
        est_seq = total_cmds * args.sleep
        print(
            f"\n[2/2] ./script.sh não executado (passe --run-bash para rodar). "
            f"Tempo sequencial mínimo estimado: ~{est_seq:.1f}s ({est_seq / 60:.1f} min) "
            f"vs {async_elapsed:.2f}s no async-term (~{est_seq / async_elapsed:.1f}x)."
        )

    if not args.keep:
        shutil.rmtree(tmp, ignore_errors=True)
    else:
        print(f"Arquivos mantidos em {tmp} para inspeção.")


if __name__ == "__main__":
    main()
