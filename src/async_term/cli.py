"""CLI and optional Textual TUI front-end for async-term."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
from pathlib import Path
import signal
import sys
from typing import Any

from .audit import AuditLogger
from .graph import Actor, ExecutionGraph, build_graph, format_plan
from .observer import WriteObserver
from .policy import PolicyEngine, PolicyError
from .scheduler import JobResult, JobStatus, Scheduler


def _state_dir() -> Path:
    xdg_state = os.environ.get("XDG_STATE_HOME")
    base = Path(xdg_state) if xdg_state else Path.home() / ".local" / "state"
    return base / "async-term"


def save_last_run(
    statuses: dict[str, JobStatus],
    logs: dict[str, list[str]],
    state_path: Path | None = None,
) -> None:
    target = state_path or (_state_dir() / "last_run.json")
    target.parent.mkdir(parents=True, exist_ok=True)
    payload = {
        "statuses": {
            jid: {
                "job_id": st.job_id,
                "command": st.command,
                "state": st.state,
                "pid": st.pid,
                "pgid": st.pgid,
                "exit_code": st.exit_code,
            }
            for jid, st in statuses.items()
        },
        "logs": logs,
    }
    target.write_text(json.dumps(payload, indent=2, ensure_ascii=False), encoding="utf-8")


def load_last_run(state_path: Path | None = None) -> dict[str, Any]:
    target = state_path or (_state_dir() / "last_run.json")
    if not target.is_file():
        return {"statuses": {}, "logs": {}}
    return json.loads(target.read_text(encoding="utf-8"))


def _collect_commands(args: argparse.Namespace) -> list[str]:
    cmds: list[str] = []
    if getattr(args, "file", None):
        file_path = Path(args.file)
        for line in file_path.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if line and not line.startswith("#"):
                cmds.append(line)
    if getattr(args, "commands", None):
        cmds.extend(args.commands)
    if not cmds and not sys.stdin.isatty():
        for line in sys.stdin.read().splitlines():
            line = line.strip()
            if line and not line.startswith("#"):
                cmds.append(line)
    return cmds


def prompt_ambiguous_edges(
    graph: ExecutionGraph,
    policy: PolicyEngine,
    audit: AuditLogger,
    actor: Actor,
    input_fn: Any = input,
    output_fn: Any = print,
) -> None:
    """Interactively resolve ambiguous exclusion edges."""
    for edge in graph.ambiguous_edges():
        a = graph.node_map[edge.src]
        b = graph.node_map[edge.dst]
        output_fn(
            f"\n⚠ Conflito de exclusão: [{a.id}] {a.raw}  ⟷  [{b.id}] {b.raw} ({', '.join(edge.shared_resources)})"
        )
        output_fn("  [s] serial agora  [p] paralelo agora (assumo risco)")
        output_fn("  [A] sempre paralelo p/ este par  [S] sempre serial p/ este recurso")

        while True:
            choice = input_fn("Escolha [s/p/A/S] (default=s): ").strip() or "s"
            if choice not in ("s", "p", "A", "S"):
                output_fn("Opção inválida. Use s, p, A ou S.")
                continue

            try:
                if choice == "s":
                    policy.apply_decision(
                        graph,
                        pair=(a.raw, b.raw),
                        action="serial",
                        actor=actor,
                        reason="interactive serial",
                        permanent=False,
                    )
                    audit.log_decision(
                        actor=actor,
                        pair=[a.raw, b.raw],
                        action="serial",
                        reason="interactive serial",
                        permanent=False,
                    )
                elif choice == "p":
                    reason = input_fn("Motivo para paralelo: ").strip() if actor == "agent" else "interactive parallel"
                    policy.apply_decision(
                        graph,
                        pair=(a.raw, b.raw),
                        action="parallel",
                        actor=actor,
                        reason=reason or "interactive parallel",
                        permanent=False,
                    )
                    audit.log_decision(
                        actor=actor,
                        pair=[a.raw, b.raw],
                        action="parallel",
                        reason=reason or "interactive parallel",
                        permanent=False,
                    )
                elif choice == "A":
                    reason = input_fn("Motivo para permitir sempre paralelo: ").strip() or "human permanent allow"
                    policy.apply_decision(
                        graph,
                        pair=(a.raw, b.raw),
                        action="parallel",
                        actor=actor,
                        reason=reason,
                        permanent=True,
                    )
                    audit.log_decision(
                        actor=actor,
                        pair=[a.raw, b.raw],
                        action="parallel",
                        reason=reason,
                        permanent=True,
                    )
                elif choice == "S":
                    policy.apply_decision(
                        graph,
                        pair=(a.raw, b.raw),
                        action="serial",
                        actor=actor,
                        reason="human permanent serial resource",
                        permanent=False,
                    )
                    for res_name in edge.shared_resources:
                        policy.persist_resource_mode(res_name, mode="serial", actor=actor)
                    audit.log_decision(
                        actor=actor,
                        pair=[a.raw, b.raw],
                        action="serial",
                        reason="permanent serial resource",
                        permanent=True,
                    )
                break
            except PolicyError as exc:
                output_fn(f"Erro de política: {exc.message}")
                if actor == "agent":
                    # Fall back to safe serial if agent cannot persist
                    continue


async def _run_tui(
    graph: ExecutionGraph,
    scheduler: Scheduler,
    observer: WriteObserver,
) -> dict[str, JobResult]:
    from textual.app import App, ComposeResult
    from textual.widgets import DataTable, Footer, Header, RichLog

    class AsyncTermTUI(App):
        BINDINGS = [("q", "quit_cancel", "Quit/Cancel")]

        def __init__(self) -> None:
            super().__init__()
            self.results: dict[str, JobResult] = {}

        def compose(self) -> ComposeResult:
            yield Header(show_clock=True)
            yield DataTable(id="jobs")
            yield RichLog(id="log", highlight=True, markup=False)
            yield Footer()

        def on_mount(self) -> None:
            table = self.query_one("#jobs", DataTable)
            table.add_columns("ID", "Command", "State", "Resources", "Exit")
            for n in graph.nodes:
                table.add_row(
                    n.id,
                    n.raw,
                    "pending",
                    ", ".join(n.display_resources),
                    "-",
                    key=n.id,
                )
            self.run_worker(self._execute(), exclusive=True)

        async def _execute(self) -> None:
            log_widget = self.query_one("#log", RichLog)
            table = self.query_one("#jobs", DataTable)

            def on_out(jid: str, line: str) -> None:
                log_widget.write(f"[{jid}] {line}")

            def on_st(st: JobStatus) -> None:
                table.update_cell(st.job_id, "State", st.state)
                if st.exit_code is not None:
                    table.update_cell(st.job_id, "Exit", str(st.exit_code))

            self.results = await scheduler.run(
                graph,
                on_output=on_out,
                on_status=on_st,
                pre_job_hook=observer.before_job,
                post_job_hook=lambda node, _res: observer.after_job(node),
            )

        def action_quit_cancel(self) -> None:
            scheduler.cancel_all()
            self.exit()

    app = AsyncTermTUI()
    await app.run_async()
    return app.results


async def execute_batch(
    graph: ExecutionGraph,
    policy: PolicyEngine,
    audit: AuditLogger,
    jobs: int | None = None,
    use_tui: bool = False,
    actor: Actor = "human",
) -> tuple[dict[str, JobResult], list[str], list[str]]:
    scheduler = Scheduler(max_jobs=jobs)
    observer = WriteObserver()

    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        try:
            loop.add_signal_handler(sig, scheduler.cancel_all)
        except NotImplementedError:
            pass

    if use_tui:
        results = await _run_tui(graph, scheduler, observer)
    else:
        def _print_line(jid: str, line: str) -> None:
            print(f"[{jid}] {line}", flush=True)

        results = await scheduler.run(
            graph,
            on_output=_print_line,
            pre_job_hook=observer.before_job,
            post_job_hook=lambda node, _res: observer.after_job(node),
        )

    save_last_run(scheduler.statuses, scheduler.logs)

    audit_ids: list[str] = []
    for node in graph.nodes:
        res = results.get(node.id)
        if res is None:
            continue
        node_edges = [
            {
                "src": e.src,
                "dst": e.dst,
                "kind": e.kind,
                "resolved_action": e.resolved_action,
                "decided_by": e.decided_by,
                "reason": e.decision_reason or e.reason,
            }
            for e in graph.edges
            if e.src == node.id or e.dst == node.id
        ]
        outcome = "cancelled" if res.cancelled else ("success" if res.exit_code == 0 else "failed")
        aid = audit.log_job(
            actor=actor,
            command=node.raw,
            job_id=node.id,
            exit_code=res.exit_code,
            observed_writes=observer.observed_writes.get(node.id, []),
            edges=node_edges,
            outcome=outcome,
        )
        audit_ids.append(aid)

    warnings = observer.detect_collisions(graph)
    return results, warnings, audit_ids


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="async-term",
        description="Asynchronous terminal runner with concurrency arbitration",
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_plan = sub.add_parser("plan", help="Show execution plan without running")
    p_plan.add_argument("commands", nargs="*", help="Commands to plan")
    p_plan.add_argument("--file", help="File with one command per line")
    p_plan.add_argument("--cwd", help="Working directory snapshot")

    p_run = sub.add_parser("run", help="Plan, confirm ambiguities, and run commands")
    p_run.add_argument("commands", nargs="*", help="Commands to run")
    p_run.add_argument("--file", help="File with one command per line")
    p_run.add_argument("--cwd", help="Working directory snapshot")
    p_run.add_argument("--jobs", type=int, default=None, help="Max concurrent jobs")
    p_run.add_argument("--yes", "-y", action="store_true", help="Skip interactive confirmation")
    p_run.add_argument("--actor", choices=["human", "agent"], default="human", help="Actor authority")
    p_run.add_argument("--tui", action="store_true", help="Launch Textual TUI")

    p_logs = sub.add_parser("logs", help="Show logs for a job ID from the last run")
    p_logs.add_argument("job_id", help="Job ID (e.g. j1)")

    sub.add_parser("status", help="Show status of jobs from the last run")

    p_audit = sub.add_parser("audit", help="Show recent audit log entries")
    p_audit.add_argument("--limit", type=int, default=20, help="Number of entries to show")

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.subcommand == "plan":
        cmds = _collect_commands(args)
        if not cmds:
            print("No commands provided.", file=sys.stderr)
            return 2
        policy = PolicyEngine(cwd=args.cwd)
        graph = build_graph(cmds, cwd=args.cwd, resource_overrides=policy.config.resources)
        policy.apply_saved_rules(graph)
        print(format_plan(graph))
        return 0

    if args.subcommand == "run":
        cmds = _collect_commands(args)
        if not cmds:
            print("No commands provided.", file=sys.stderr)
            return 2
        actor: Actor = args.actor
        policy = PolicyEngine(cwd=args.cwd)
        audit = AuditLogger()
        graph = build_graph(cmds, cwd=args.cwd, actor=actor, resource_overrides=policy.config.resources)
        policy.apply_saved_rules(graph)

        print(format_plan(graph))
        if graph.ambiguous_edges() and not args.yes and sys.stdin.isatty():
            prompt_ambiguous_edges(graph, policy, audit, actor)

        print("\n--- Execução ---")
        results, warnings, _ = asyncio.run(
            execute_batch(graph, policy, audit, jobs=args.jobs, use_tui=args.tui, actor=actor)
        )

        print("\n--- Resumo ---")
        overall_rc = 0
        for node in graph.nodes:
            res = results[node.id]
            status_tag = "OK" if res.exit_code == 0 else f"EXIT({res.exit_code})"
            if res.exit_code != 0:
                overall_rc = 1
            print(f"[{node.id}] {status_tag} ({res.duration_s:.2f}s) · {node.raw}")

        for w in warnings:
            print(w)

        return overall_rc

    if args.subcommand == "logs":
        data = load_last_run()
        lines = data.get("logs", {}).get(args.job_id)
        if lines is None:
            print(f"No logs found for job {args.job_id}", file=sys.stderr)
            return 1
        for line in lines:
            print(line)
        return 0

    if args.subcommand == "status":
        data = load_last_run()
        statuses = data.get("statuses", {})
        if not statuses:
            print("No recorded runs yet.")
            return 0
        for jid, st in statuses.items():
            print(f"[{jid}] {st['state']:10s} exit={st['exit_code']} · {st['command']}")
        return 0

    if args.subcommand == "audit":
        audit = AuditLogger()
        records = audit.read_records(limit=args.limit)
        if not records:
            print("Audit log is empty.")
            return 0
        for rec in records:
            print(
                f"{rec['timestamp']} [{rec['id']}] {rec['kind']} actor={rec['actor']} "
                f"outcome={rec['outcome']} cmd={rec['command']}"
            )
        return 0

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
