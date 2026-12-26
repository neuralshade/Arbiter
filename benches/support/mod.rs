pub fn command(case: &str, i: usize) -> String {
    let key = i / 2;
    let resources = match case {
        "independent" => format!("res{i}"),
        "pairs" => format!("res{key}"),
        "hot" if i < 100 => "hot".into(),
        "hot" => format!("res{i}"),
        "readers" => "r:shared".into(),
        "mixed" if i % 100 == 0 => "w:shared".into(),
        "mixed" => "r:shared".into(),
        "overlap" => format!("w:a{key},r:b{},w:b{},w:c{}", i / 4, i / 4, i / 8),
        "dense" => "shared".into(),
        "dense4" => "a,b,c,d".into(),
        _ => unreachable!(),
    };
    format!("true --resources={resources}")
}
