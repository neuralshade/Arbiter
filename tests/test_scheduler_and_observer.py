"""Tests for async PTY scheduler, real concurrency, process-group kill, and observer."""

import asyncio
import os
import time

import pytest

from async_term.graph import build_graph
from async_term.observer import WriteObserver
from async_term.scheduler import Scheduler


@pytest.mark.asyncio
async def test_parallel_vs_serial_timing_with_sleep(tmp_path) -> None:
    cwd = str(tmp_path)
    # j1 and j2 have distinct resources -> run in parallel (~0.3s total, not 0.6s)
    # j3 shares fs:./a with j1 -> waits for j1
    cmds = [
        "python3 -c 'import time; print(\"start1\", time.monotonic()); time.sleep(0.3); print(\"end1\", time.monotonic())' --resources=fs:./a",
        "python3 -c 'import time; print(\"start2\", time.monotonic()); time.sleep(0.3); print(\"end2\", time.monotonic())' --resources=fs:./b",
        "python3 -c 'import time; print(\"start3\", time.monotonic()); time.sleep(0.15); print(\"end3\", time.monotonic())' --resources=fs:./a",
    ]
    g = build_graph(cmds, cwd=cwd)
    sched = Scheduler(max_jobs=4)
    results = await sched.run(g)

    assert all(r.exit_code == 0 for r in results.values())
    r1, r2, r3 = results["j1"], results["j2"], results["j3"]

    # j1 and j2 must overlap in time (parallel)
    assert r1.started_at < r2.finished_at and r2.started_at < r1.finished_at
    # j3 must start after j1 finishes (serial exclusion on fs:./a)
    assert r3.started_at >= r1.finished_at - 0.02


@pytest.mark.asyncio
async def test_process_group_cancellation_kills_children(tmp_path) -> None:
    cwd = str(tmp_path)
    pid_file = tmp_path / "child.pid"
    cmd = (
        f'python3 -c "import subprocess, time; '
        f'p = subprocess.Popen([\'sleep\', \'30\']); '
        f'open({str(pid_file)!r}, \'w\').write(str(p.pid)); '
        f'time.sleep(30)" --resources=cpu'
    )
    g = build_graph([cmd], cwd=cwd)
    sched = Scheduler(max_jobs=2, kill_timeout=0.3)

    task = asyncio.create_task(sched.run(g))
    # Wait until child PID is written
    for _ in range(40):
        if pid_file.exists() and pid_file.read_text().strip():
            break
        await asyncio.sleep(0.05)

    assert pid_file.exists(), "Child process did not start in time"
    child_pid = int(pid_file.read_text().strip())

    sched.cancel_all()
    results = await task
    assert results["j1"].cancelled is True

    # Give OS a brief moment to reap
    await asyncio.sleep(0.1)
    with pytest.raises(ProcessLookupError):
        os.kill(child_pid, 0)


@pytest.mark.asyncio
async def test_observer_detects_parallel_write_collision(tmp_path) -> None:
    cwd = str(tmp_path)
    shared_file = tmp_path / "dist" / "out.txt"
    (tmp_path / "dist").mkdir()
    shared_file.write_text("init\n")

    cmds = [
        f'python3 -c "import time; open({str(shared_file)!r}, \'a\').write(\'A\\n\'); time.sleep(0.1)" --resources=fs:./dist/out.txt',
        f'python3 -c "import time; open({str(shared_file)!r}, \'a\').write(\'B\\n\'); time.sleep(0.1)" --resources=fs:./dist/out.txt',
    ]
    g = build_graph(cmds, cwd=cwd)
    # Force parallel override on the exclusion edge
    g.edges[0].resolved_action = "parallel"
    g.edges[0].decided_by = "human"

    observer = WriteObserver()
    sched = Scheduler(max_jobs=2)
    await sched.run(
        g,
        pre_job_hook=observer.before_job,
        post_job_hook=lambda node, _res: observer.after_job(node),
    )

    warnings = observer.detect_collisions(g)
    assert len(warnings) == 1
    assert "paralelo autorizado por human colidiu em" in warnings[0]
