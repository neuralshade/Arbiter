use arbiter::graph::{build_graph, format_plan, Actor, EdgeKind};
use arbiter::parser::parse_command;
use arbiter::resources::classify_command;
use tempfile::TempDir;

#[test]
fn test_parse_sudo_env_and_explicit_resources() {
    let p = parse_command("FOO=bar sudo apt update --resources=apt-lists,net").unwrap();
    assert_eq!(p.env_overrides.get("FOO").map(String::as_str), Some("bar"));
    assert!(p.is_sudo);
    assert_eq!(p.primary_bin, "apt");
    assert_eq!(p.args, vec!["update"]);
    assert_eq!(
        p.explicit_resources,
        Some(vec!["apt-lists".to_string(), "net".to_string()])
    );
    assert!(!p
        .exec_argv
        .contains(&"--resources=apt-lists,net".to_string()));
}

#[test]
fn test_classify_profiles_and_generic_fallback() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let apt_up = classify_command(&parse_command("sudo apt update").unwrap(), &cwd);
    assert_eq!(apt_up.profile, "apt");
    assert!(apt_up.serializes_on.contains("apt-lists"));

    let cargo_t = classify_command(&parse_command("cargo test").unwrap(), &cwd);
    assert_eq!(cargo_t.profile, "cargo");
    let expected_target = format!("fs:{}", tmp.path().join("target").display());
    assert!(cargo_t.serializes_on.contains(&expected_target));
    assert!(cargo_t.parallel_resources.contains("cpu"));

    let npm_lint = classify_command(&parse_command("npm run lint").unwrap(), &cwd);
    assert_eq!(npm_lint.profile, "npm");
    assert!(npm_lint.serializes_on.is_empty());

    let gen = classify_command(&parse_command("my-custom-tool --flag").unwrap(), &cwd);
    assert_eq!(gen.profile, "generic");
    let expected_cwd = format!("fs:{cwd}");
    assert!(gen.serializes_on.contains(&expected_cwd));
}

#[test]
fn test_precedence_vs_exclusion_and_topo_sort() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let g0 = build_graph(
        &["sudo apt upgrade -y".to_string()],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert_eq!(g0.nodes.len(), 1);

    let cmds2: Vec<String> = [
        "sudo apt update",
        "sudo apt upgrade -y",
        "cargo test",
        "npm run lint",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();

    let g = build_graph(&cmds2, Some(&cwd), None, Actor::Human, None).unwrap();
    assert_eq!(g.edges.len(), 1);
    let edge = &g.edges[0];
    assert_eq!(edge.kind, EdgeKind::Precedence);
    assert!(!edge.overridable);
    assert_eq!(edge.src, "j1");
    assert_eq!(edge.dst, "j2");

    let ordered = g.topo_sort().unwrap();
    let ids: Vec<&str> = ordered.iter().map(|n| n.id.as_str()).collect();
    let pos1 = ids.iter().position(|&id| id == "j1").unwrap();
    let pos2 = ids.iter().position(|&id| id == "j2").unwrap();
    assert!(pos1 < pos2);

    let plan_txt = format_plan(&g).unwrap();
    assert!(plan_txt.contains("PLANO · 4 comandos · 3 simultâneos, 1 aguardando"));
    assert!(plan_txt.contains("⚠ precedência:"));
}

#[test]
fn test_exclusion_edges_for_shared_explicit_resource() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let cmds = vec![
        "echo one --resources=fs:./dist".to_string(),
        "echo two --resources=fs:./dist".to_string(),
    ];
    let g = build_graph(&cmds, Some(&cwd), None, Actor::Human, None).unwrap();
    assert_eq!(g.edges.len(), 1);
    let e = &g.edges[0];
    assert_eq!(e.kind, EdgeKind::Exclusion);
    assert!(e.overridable);
    assert!(e.is_ambiguous());
    let expected_dist = format!("fs:{}", tmp.path().join("dist").display());
    assert!(e.shared_resources.contains(&expected_dist));

    let plan_txt = format_plan(&g).unwrap();
    assert!(plan_txt.contains("aresta(s) de exclusão não classificada(s)"));
}

#[test]
fn test_automatic_path_and_rw_inference_without_annotations() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    // 1. Read-read on same file -> parallel (0 edges)
    let g_rr = build_graph(
        &["cat data.txt".to_string(), "sha256sum data.txt".to_string()],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert!(g_rr.edges.is_empty());

    // 2. Read vs shell redirection write on same file -> exclusion edge
    let g_rw = build_graph(
        &[
            "cat data.txt".to_string(),
            "echo hi >> data.txt".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert_eq!(g_rw.edges.len(), 1);
    assert_eq!(g_rw.edges[0].kind, EdgeKind::Exclusion);
    let expected_data = format!("fs:{}", tmp.path().join("data.txt").display());
    assert!(g_rw.edges[0].shared_resources.contains(&expected_data));

    // 3. Distinct redirection writes in same cwd -> parallel (0 edges)
    let g_dw = build_graph(
        &[
            "echo a > out1.txt".to_string(),
            "echo b > out2.txt".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert!(g_dw.edges.is_empty());

    // 4. --input shared + --output distinct -> parallel (0 edges)
    let g_flags = build_graph(
        &[
            "python3 proc.py --input shared.csv --output out1.json".to_string(),
            "python3 proc.py --input shared.csv --output out2.json".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert!(g_flags.edges.is_empty());

    // 5. sed -i vs cat on same file -> exclusion edge
    let g_sed = build_graph(
        &[
            "sed -i s/a/b/ app.conf".to_string(),
            "cat app.conf".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert_eq!(g_sed.edges.len(), 1);
    let expected_conf = format!("fs:{}", tmp.path().join("app.conf").display());
    assert!(g_sed.edges[0].shared_resources.contains(&expected_conf));

    // 6. Explicit r:fs: vs r:fs: -> parallel (0 edges)
    let g_exp = build_graph(
        &[
            "cmd1 --resources=r:fs:./x.txt".to_string(),
            "cmd2 --resources=r:fs:./x.txt".to_string(),
        ],
        Some(&cwd),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert!(g_exp.edges.is_empty());
}
