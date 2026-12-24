"""Tests for parser, resource classification, graph construction, and plan formatting."""

from async_term.graph import build_graph, format_plan
from async_term.parser import parse_command
from async_term.resources import classify_command


def test_parse_sudo_env_and_explicit_resources() -> None:
    p = parse_command("FOO=bar sudo apt update --resources=apt-lists,net")
    assert p.env_overrides == {"FOO": "bar"}
    assert p.is_sudo is True
    assert p.primary_bin == "apt"
    assert p.args == ["update"]
    assert p.explicit_resources == ["apt-lists", "net"]
    assert "--resources=apt-lists,net" not in p.exec_argv


def test_classify_profiles_and_generic_fallback(tmp_path) -> None:
    cwd = str(tmp_path)

    apt_up = classify_command(parse_command("sudo apt update"), cwd)
    assert apt_up.profile == "apt"
    assert "apt-lists" in apt_up.serializes_on

    cargo_t = classify_command(parse_command("cargo test"), cwd)
    assert cargo_t.profile == "cargo"
    assert f"fs:{tmp_path / 'target'}" in cargo_t.serializes_on
    assert "cpu" in cargo_t.parallel_resources

    npm_lint = classify_command(parse_command("npm run lint"), cwd)
    assert npm_lint.profile == "npm"
    assert npm_lint.serializes_on == set()

    gen = classify_command(parse_command("my-custom-tool --flag"), cwd)
    assert gen.profile == "generic"
    assert f"fs:{cwd}" in gen.serializes_on


def test_precedence_vs_exclusion_and_topo_sort(tmp_path) -> None:
    cwd = str(tmp_path)
    cmds = [
        "sudo apt upgrade -y",  # submitted first? Wait: precedence only if update is before upgrade
    ]
    g0 = build_graph(cmds, cwd=cwd)
    assert len(g0.nodes) == 1

    cmds2 = [
        "sudo apt update",
        "sudo apt upgrade -y",
        "cargo test",
        "npm run lint",
    ]
    g = build_graph(cmds2, cwd=cwd)
    assert len(g.edges) == 1
    edge = g.edges[0]
    assert edge.kind == "precedence"
    assert edge.overridable is False
    assert edge.src == "j1"
    assert edge.dst == "j2"

    ordered = g.topo_sort()
    ids = [n.id for n in ordered]
    assert ids.index("j1") < ids.index("j2")

    plan_txt = format_plan(g)
    assert "PLANO · 4 comandos · 3 simultâneos, 1 aguardando" in plan_txt
    assert "⚠ precedência:" in plan_txt


def test_exclusion_edges_for_shared_explicit_resource(tmp_path) -> None:
    cwd = str(tmp_path)
    g = build_graph(
        [
            "echo one --resources=fs:./dist",
            "echo two --resources=fs:./dist",
        ],
        cwd=cwd,
    )
    assert len(g.edges) == 1
    e = g.edges[0]
    assert e.kind == "exclusion"
    assert e.overridable is True
    assert e.is_ambiguous is True
    assert f"fs:{tmp_path / 'dist'}" in e.shared_resources

    plan_txt = format_plan(g)
    assert "aresta(s) de exclusão não classificada(s)" in plan_txt


def test_automatic_path_and_rw_inference_without_annotations(tmp_path) -> None:
    cwd = str(tmp_path)

    # 1. Read-read on same file -> parallel (0 edges)
    g_rr = build_graph(["cat data.txt", "sha256sum data.txt"], cwd=cwd)
    assert g_rr.edges == []

    # 2. Read vs shell redirection write on same file -> exclusion edge
    g_rw = build_graph(["cat data.txt", "echo hi >> data.txt"], cwd=cwd)
    assert len(g_rw.edges) == 1
    assert g_rw.edges[0].kind == "exclusion"
    assert f"fs:{tmp_path / 'data.txt'}" in g_rw.edges[0].shared_resources

    # 3. Distinct redirection writes in same cwd -> parallel (0 edges)
    g_dw = build_graph(["echo a > out1.txt", "echo b > out2.txt"], cwd=cwd)
    assert g_dw.edges == []

    # 4. --input shared + --output distinct -> parallel (0 edges)
    g_flags = build_graph(
        [
            "python3 proc.py --input shared.csv --output out1.json",
            "python3 proc.py --input shared.csv --output out2.json",
        ],
        cwd=cwd,
    )
    assert g_flags.edges == []

    # 5. sed -i vs cat on same file -> exclusion edge
    g_sed = build_graph(["sed -i s/a/b/ app.conf", "cat app.conf"], cwd=cwd)
    assert len(g_sed.edges) == 1
    assert f"fs:{tmp_path / 'app.conf'}" in g_sed.edges[0].shared_resources

    # 6. Explicit r:fs: vs w:fs:
    g_exp = build_graph(
        ["cmd1 --resources=r:fs:./x.txt", "cmd2 --resources=r:fs:./x.txt"],
        cwd=cwd,
    )
    assert g_exp.edges == []

