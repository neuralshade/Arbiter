"""Command parsing for async-term.

Uses shlex.split for clean tokenization, extracts VAR=val prefixes,
--resources=... annotations, and detects shell operators (|, >, &&, etc.)
that require /bin/sh -c execution while still extracting primary binary/args
for resource classification.
"""

from __future__ import annotations

from dataclasses import dataclass, field
import re
import shlex

_ENV_ASSIGN_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$")
_SHELL_TOKENS = {"|", "||", "&&", ";", ">", ">>", "<", "<<", "2>", "2>>", "&"}


@dataclass(slots=True)
class ParsedCommand:
    raw: str
    argv: list[str]
    exec_argv: list[str]
    env_overrides: dict[str, str] = field(default_factory=dict)
    primary_bin: str = ""
    args: list[str] = field(default_factory=list)
    explicit_resources: list[str] | None = None
    redirect_reads: list[str] = field(default_factory=list)
    redirect_writes: list[str] = field(default_factory=list)
    uses_shell: bool = False
    is_sudo: bool = False


def _extract_redirections(raw: str) -> tuple[list[str], list[str]]:
    """Extract shell redirection targets (> / >> / <) without executing the shell."""
    reads: list[str] = []
    writes: list[str] = []
    try:
        lex = shlex.shlex(raw, posix=True, punctuation_chars=True)
        lex.whitespace_split = True
        tokens = list(lex)
    except ValueError:
        return reads, writes

    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in (">", ">>", "1>", "1>>", "2>", "2>>", "&>", "&>>"):
            if i + 1 < len(tokens):
                target = tokens[i + 1]
                if target != "/dev/null":
                    writes.append(target)
                i += 2
                continue
        elif tok in ("<", "0<"):
            if i + 1 < len(tokens):
                src = tokens[i + 1]
                if src != "/dev/null":
                    reads.append(src)
                i += 2
                continue
        i += 1
    return reads, writes


def _has_shell_syntax(raw: str, tokens: list[str]) -> bool:
    for tok in tokens:
        if tok in _SHELL_TOKENS:
            return True
    # Also check unquoted shell operators attached to tokens like `echo a|cat` or `cmd>out`
    # shlex with punctuation_chars=False keeps `a|cat` as one token, so check raw conservatively
    # only if outside quotes; simplest reliable check is shlex with punctuation_chars=True
    try:
        lex = shlex.shlex(raw, posix=True, punctuation_chars=True)
        lex.whitespace_split = True
        for tok in lex:
            if tok in _SHELL_TOKENS or any(op in tok for op in ("|", ">", "<", ";", "&&")):
                if tok in _SHELL_TOKENS:
                    return True
    except ValueError:
        return True
    return False


def parse_command(raw: str) -> ParsedCommand:
    """Parse a raw command string into a ParsedCommand."""
    stripped = raw.strip()
    if not stripped:
        raise ValueError("Empty command")

    try:
        tokens = shlex.split(stripped)
    except ValueError as exc:
        raise ValueError(f"Invalid shell syntax in command {raw!r}: {exc}") from exc

    if not tokens:
        raise ValueError("Empty command")

    # Extract --resources=... or --resources <val>
    explicit_resources: list[str] | None = None
    cleaned_tokens: list[str] = []
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok.startswith("--resources="):
            val = tok.split("=", 1)[1]
            items = [r.strip() for r in val.split(",") if r.strip()]
            explicit_resources = (explicit_resources or []) + items
        elif tok == "--resources" and i + 1 < len(tokens):
            val = tokens[i + 1]
            items = [r.strip() for r in val.split(",") if r.strip()]
            explicit_resources = (explicit_resources or []) + items
            i += 1
        else:
            cleaned_tokens.append(tok)
        i += 1

    if not cleaned_tokens:
        raise ValueError(f"Command {raw!r} has no executable after --resources")

    # Extract leading VAR=value assignments
    env_overrides: dict[str, str] = {}
    idx = 0
    while idx < len(cleaned_tokens):
        m = _ENV_ASSIGN_RE.match(cleaned_tokens[idx])
        if m and idx < len(cleaned_tokens) - 1:
            env_overrides[m.group(1)] = m.group(2)
            idx += 1
        else:
            break

    cmd_tokens = cleaned_tokens[idx:]
    uses_shell = _has_shell_syntax(stripped, cmd_tokens)
    redirect_reads, redirect_writes = _extract_redirections(stripped) if uses_shell else ([], [])

    # Determine primary binary & args for classification (unwrap sudo if present)
    classify_tokens = list(cmd_tokens)
    is_sudo = False
    if classify_tokens and classify_tokens[0] == "sudo":
        is_sudo = True
        classify_tokens = classify_tokens[1:]
        # Skip common sudo flags like -u user, -E, -n
        while classify_tokens and classify_tokens[0].startswith("-"):
            flag = classify_tokens.pop(0)
            if flag in ("-u", "-g", "-C", "-p", "-r", "-t") and classify_tokens:
                classify_tokens.pop(0)

    primary_bin = classify_tokens[0].rsplit("/", 1)[-1] if classify_tokens else ""
    args = classify_tokens[1:] if len(classify_tokens) > 1 else []

    if uses_shell:
        # Rebuild shell string without --resources=...
        shell_cmd = " ".join(shlex.quote(t) for t in cmd_tokens) if explicit_resources is not None else stripped
        # If env_overrides were extracted, pass them via env in Popen/fork rather than duplicating,
        # or if uses_shell on raw without --resources, stripped works directly.
        if explicit_resources is not None:
            exec_argv = ["/bin/sh", "-c", shell_cmd]
        else:
            exec_argv = ["/bin/sh", "-c", stripped]
            env_overrides = {}  # /bin/sh -c handles VAR=val natively
    else:
        exec_argv = list(cmd_tokens)

    return ParsedCommand(
        raw=raw,
        argv=cmd_tokens,
        exec_argv=exec_argv,
        env_overrides=env_overrides,
        primary_bin=primary_bin,
        args=args,
        explicit_resources=explicit_resources,
        redirect_reads=redirect_reads,
        redirect_writes=redirect_writes,
        uses_shell=uses_shell,
        is_sudo=is_sudo,
    )
