"""Async PTY scheduler with process-group isolation and resource arbitration."""

from __future__ import annotations

import asyncio
from dataclasses import dataclass, field
import os
import pty
import signal
import time
from typing import Callable

from .graph import ExecutionGraph, JobNode


@dataclass(slots=True)
class JobResult:
    job_id: str
    command: str
    exit_code: int
    started_at: float
    finished_at: float
    output: list[str] = field(default_factory=list)
    cancelled: bool = False
    error: str | None = None

    @property
    def duration_s(self) -> float:
        return max(0.0, self.finished_at - self.started_at)


@dataclass(slots=True)
class JobStatus:
    job_id: str
    command: str
    state: str  # pending | waiting | running | done | failed | cancelled
    pid: int | None = None
    pgid: int | None = None
    exit_code: int | None = None


OutputCallback = Callable[[str, str], None]
StatusCallback = Callable[[JobStatus], None]


async def _terminate_pgid(pgid: int, timeout: float = 2.0) -> None:
    """Send SIGTERM to the entire process group, escalating to SIGKILL after timeout."""
    try:
        os.killpg(pgid, signal.SIGTERM)
    except ProcessLookupError:
        return

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            os.killpg(pgid, 0)
        except ProcessLookupError:
            return
        await asyncio.sleep(0.05)

    try:
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        return


async def run_pty_command(
    node: JobNode,
    on_output: OutputCallback | None = None,
    on_pid: Callable[[int, int], None] | None = None,
    kill_timeout: float = 2.0,
) -> JobResult:
    """Execute a single JobNode inside its own PTY and process group."""
    started_at = time.monotonic()
    output_lines: list[str] = []
    master_fd, slave_fd = pty.openpty()
    os.set_blocking(master_fd, False)

    loop = asyncio.get_running_loop()
    read_done = loop.create_future()
    buf = bytearray()

    def _drain_chunk(data: bytes) -> None:
        buf.extend(data)
        while True:
            nl = buf.find(b"\n")
            if nl == -1:
                break
            raw_line = bytes(buf[:nl]).rstrip(b"\r")
            del buf[: nl + 1]
            text = raw_line.decode("utf-8", errors="replace")
            output_lines.append(text)
            if on_output is not None:
                on_output(node.id, text)

    def _on_master_readable() -> None:
        try:
            while True:
                chunk = os.read(master_fd, 4096)
                if not chunk:
                    _finish_reader()
                    return
                _drain_chunk(chunk)
        except BlockingIOError:
            return
        except OSError:
            _finish_reader()

    def _finish_reader() -> None:
        loop.remove_reader(master_fd)
        if not read_done.done():
            read_done.set_result(None)

    proc: asyncio.subprocess.Process | None = None
    pgid: int | None = None
    cancelled = False

    try:
        loop.add_reader(master_fd, _on_master_readable)
        proc = await asyncio.create_subprocess_exec(
            *node.parsed.exec_argv,
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=slave_fd,
            cwd=node.cwd,
            env=node.env,
            start_new_session=True,
        )
        os.close(slave_fd)
        slave_fd = -1
        pgid = proc.pid
        if on_pid is not None:
            on_pid(proc.pid, pgid)

        exit_code = await proc.wait()
        # Give reader a brief moment to flush remaining PTY bytes
        try:
            await asyncio.wait_for(read_done, timeout=0.2)
        except asyncio.TimeoutError:
            pass
    except asyncio.CancelledError:
        cancelled = True
        if pgid is not None:
            await _terminate_pgid(pgid, timeout=kill_timeout)
        if proc is not None and proc.returncode is None:
            try:
                await asyncio.wait_for(proc.wait(), timeout=1.0)
            except asyncio.TimeoutError:
                pass
        exit_code = -signal.SIGTERM
        raise
    finally:
        if slave_fd != -1:
            try:
                os.close(slave_fd)
            except OSError:
                pass
        try:
            loop.remove_reader(master_fd)
        except Exception:
            pass
        try:
            os.close(master_fd)
        except OSError:
            pass
        if buf:
            text = bytes(buf).rstrip(b"\r").decode("utf-8", errors="replace")
            if text:
                output_lines.append(text)
                if on_output is not None:
                    on_output(node.id, text)

    finished_at = time.monotonic()
    return JobResult(
        job_id=node.id,
        command=node.raw,
        exit_code=exit_code,
        started_at=started_at,
        finished_at=finished_at,
        output=output_lines,
        cancelled=cancelled,
    )


class Scheduler:
    """Executes an ExecutionGraph with concurrency limits and edge arbitration."""

    def __init__(
        self,
        max_jobs: int | None = None,
        kill_timeout: float = 2.0,
    ) -> None:
        self.max_jobs = max_jobs or (os.cpu_count() or 4)
        self.kill_timeout = kill_timeout
        self.statuses: dict[str, JobStatus] = {}
        self.logs: dict[str, list[str]] = {}
        self._tasks: dict[str, asyncio.Task[JobResult]] = {}

    def cancel_all(self) -> None:
        for task in self._tasks.values():
            if not task.done():
                task.cancel()

    async def run(
        self,
        graph: ExecutionGraph,
        on_output: OutputCallback | None = None,
        on_status: StatusCallback | None = None,
        pre_job_hook: Callable[[JobNode], None] | None = None,
        post_job_hook: Callable[[JobNode, JobResult], None] | None = None,
    ) -> dict[str, JobResult]:
        ordered = graph.topo_sort()
        done_events: dict[str, asyncio.Event] = {n.id: asyncio.Event() for n in ordered}
        global_sem = asyncio.Semaphore(self.max_jobs)

        # Build per-resource semaphores only for resources without parallel overrides
        overridden_resources: set[str] = set()
        for e in graph.edges:
            if e.kind == "exclusion" and e.resolved_action == "parallel":
                overridden_resources.update(e.shared_resources)

        resource_sems: dict[str, asyncio.Semaphore] = {}
        for n in ordered:
            for r in n.serializes_on:
                if r not in overridden_resources and r not in resource_sems:
                    resource_sems[r] = asyncio.Semaphore(1)

        for n in ordered:
            self.statuses[n.id] = JobStatus(job_id=n.id, command=n.raw, state="pending")
            self.logs[n.id] = []

        def _update_status(job_id: str, **kwargs: object) -> None:
            st = self.statuses[job_id]
            for k, v in kwargs.items():
                setattr(st, k, v)
            if on_status is not None:
                on_status(st)

        def _handle_output(job_id: str, line: str) -> None:
            self.logs[job_id].append(line)
            if on_output is not None:
                on_output(job_id, line)

        async def _run_node(node: JobNode) -> JobResult:
            preds = graph.precedence_preds(node.id) + graph.blocking_exclusion_preds(node.id)
            if preds:
                _update_status(node.id, state="waiting")
                await asyncio.gather(*(done_events[e.src].wait() for e in preds))

            # Acquire non-overridden resource semaphores in sorted order (deadlock-free)
            needed_sems = sorted(r for r in node.serializes_on if r in resource_sems)
            acquired: list[asyncio.Semaphore] = []
            try:
                for r in needed_sems:
                    sem = resource_sems[r]
                    await sem.acquire()
                    acquired.append(sem)

                async with global_sem:
                    _update_status(node.id, state="running")
                    if pre_job_hook is not None:
                        pre_job_hook(node)
                    try:
                        res = await run_pty_command(
                            node,
                            on_output=_handle_output,
                            on_pid=lambda pid, pgid: _update_status(node.id, pid=pid, pgid=pgid),
                            kill_timeout=self.kill_timeout,
                        )
                    except asyncio.CancelledError:
                        _update_status(node.id, state="cancelled", exit_code=-signal.SIGTERM)
                        res = JobResult(
                            job_id=node.id,
                            command=node.raw,
                            exit_code=-signal.SIGTERM,
                            started_at=time.monotonic(),
                            finished_at=time.monotonic(),
                            output=list(self.logs[node.id]),
                            cancelled=True,
                        )
                        if post_job_hook is not None:
                            post_job_hook(node, res)
                        return res

                    final_state = "done" if res.exit_code == 0 else "failed"
                    _update_status(node.id, state=final_state, exit_code=res.exit_code)
                    if post_job_hook is not None:
                        post_job_hook(node, res)
                    return res
            finally:
                for sem in reversed(acquired):
                    sem.release()
                done_events[node.id].set()

        self._tasks = {n.id: asyncio.create_task(_run_node(n)) for n in ordered}
        results_list = await asyncio.gather(*self._tasks.values(), return_exceptions=False)
        return {res.job_id: res for res in results_list}
