use arbiter::graph::{build_graph, Actor, EdgeKind};
use arbiter::scheduler::{Scheduler, StatusCallback};
use std::sync::{Arc, Mutex};
use tokio::time::{timeout, Duration};

const LIMIT: Duration = Duration::from_secs(3);

#[tokio::test]
async fn cancel_with_capacity_and_predecessor_waiters() {
    let tmp = tempfile::tempdir().unwrap();
    let graph = build_graph(
        &[
            "sh -c 'echo ready; exec sleep 10' --resources=a".into(),
            "touch queued --resources=b".into(),
            "touch dependent --resources=a".into(),
        ],
        tmp.path().to_str(),
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    assert_eq!(graph.edges.len(), 1);
    let scheduler = Scheduler::new(Some(1), 0.1);
    let events = Arc::new(Mutex::new(Vec::new()));
    let records = events.clone();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let waiter = tx.clone();
    let status: StatusCallback = Arc::new(move |s| {
        records.lock().unwrap().push(s.clone());
        if s.state == "waiting" && s.job_id == "j3" {
            waiter.send("waiting").unwrap();
        }
    });
    let hooks = Arc::new(Mutex::new(Vec::new()));
    let starts = hooks.clone();
    let run = scheduler.run(
        &graph,
        Some(Arc::new(move |id, line| {
            if id == "j1" && line == "ready" {
                tx.send("ready").unwrap();
            }
        })),
        Some(status),
        Some(Arc::new(move |node| {
            starts.lock().unwrap().push(node.id.clone())
        })),
        None,
    );
    let cancel = async {
        let mut signals = [rx.recv().await.unwrap(), rx.recv().await.unwrap()];
        signals.sort();
        assert_eq!(signals, ["ready", "waiting"]);
        scheduler.cancel_all();
        scheduler.cancel_all();
    };
    let (results, _) = timeout(LIMIT, async { tokio::join!(run, cancel) })
        .await
        .unwrap();
    let results = results.unwrap();
    assert_eq!(results.len(), 3);
    assert!(results.values().all(|r| r.cancelled));
    let events = events.lock().unwrap();
    for id in ["j1", "j2", "j3"] {
        assert_eq!(
            events
                .iter()
                .filter(|s| s.job_id == id && s.exit_code.is_some())
                .count(),
            1
        );
        if id != "j1" {
            assert!(
                events
                    .iter()
                    .filter(|s| s.job_id == id)
                    .all(|s| s.state != "running" && s.pid.is_none()),
                "{events:?}"
            );
        }
    }
    assert_eq!(*hooks.lock().unwrap(), ["j1"]);
    assert!(!tmp.path().join("queued").exists());
    assert!(!tmp.path().join("dependent").exists());
}

#[tokio::test]
async fn status_callbacks_can_inspect_statuses() {
    let scheduler = Scheduler::new(None, 0.1);
    let statuses = scheduler.statuses.clone();
    let graph = build_graph(&["true".into()], None, None, Actor::Human, None).unwrap();
    let callback = Arc::new(move |s: &arbiter::scheduler::JobStatus| {
        let map = statuses.try_lock().expect("callback holds status lock");
        assert_eq!(map[&s.job_id].pid, s.pid);
    });
    let results = scheduler
        .run(&graph, None, Some(callback), None, None)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
}

#[tokio::test]
async fn panic_unblocks_dependents_and_cancels_siblings() {
    let scheduler = Scheduler::new(Some(3), 0.1);
    let graph = build_graph(
        &[
            "sleep 10 --resources=b".into(),
            "true --resources=a".into(),
            "true --resources=a".into(),
        ],
        None,
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let run = scheduler.run(
        &graph,
        None,
        None,
        Some(Arc::new(|n| {
            if n.id == "j2" {
                panic!("hook failed");
            }
        })),
        None,
    );
    let error = timeout(LIMIT, run).await.unwrap().unwrap_err();
    assert!(error.contains("hook failed"));
    let statuses = scheduler.statuses.lock().unwrap();
    assert_eq!(statuses["j1"].state, "cancelled");
    assert_eq!(statuses["j3"].state, "cancelled");
}

#[tokio::test]
async fn failure_orders_but_does_not_skip_successors() {
    let graph = build_graph(
        &[
            "false --resources=a",
            "true --resources=a,b",
            "true --resources=a,b,c",
            "true --resources=a",
            "true --resources=d",
        ]
        .map(String::from),
        None,
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let mut graph = graph;
    for e in &mut graph.edges {
        if e.dst == "j2" || e.dst == "j3" {
            e.kind = EdgeKind::Precedence;
        }
    }
    let results = timeout(
        LIMIT,
        Scheduler::new(Some(3), 0.1).run(&graph, None, None, None, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(results.len(), 5);
    for (id, r) in &results {
        assert_eq!(r.exit_code, i32::from(id == "j1"));
    }
    for e in &graph.edges {
        assert!(results[&e.src].finished_at <= results[&e.dst].started_at);
    }
}

#[tokio::test]
async fn conflicting_groups_serialize_while_independent_jobs_progress() {
    for seed in [1, 7, 23] {
        let mut commands = vec!["sleep 0.1 --resources=d,e".to_owned()];
        for i in 0..120 {
            let pair = [["a,b", "b,a"], ["b,c", "c,b"], ["c,a", "a,c"]][(i + seed) % 3]
                [(i * seed / 3) % 2];
            commands.push(format!("true --resources={pair}"));
        }
        let graph = build_graph(&commands, None, None, Actor::Human, None).unwrap();
        assert_eq!(graph.edges.len(), 120 * 119 / 2);
        let results = timeout(
            Duration::from_secs(15),
            Scheduler::new(Some(4), 0.1).run(&graph, None, None, None, None),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(results.len(), 121);
        assert!(results.values().all(|r| r.exit_code == 0));
        assert!(results["j2"].started_at < results["j1"].finished_at);
        for e in &graph.edges {
            assert!(results[&e.src].finished_at <= results[&e.dst].started_at);
        }
    }
}

#[tokio::test]
async fn sustained_output_can_be_cancelled_after_a_long_line() {
    let scheduler = Arc::new(Scheduler::new(Some(1), 0.05));
    let graph = build_graph(
        &["sh -c 'printf %131072s x; echo; exec yes short' --resources=cpu".into()],
        None,
        None,
        Actor::Human,
        None,
    )
    .unwrap();
    let cancel = scheduler.clone();
    let output = Arc::new(move |_: &str, line: &str| {
        if line == "short" {
            cancel.cancel_all();
        }
    });
    let results = timeout(LIMIT, scheduler.run(&graph, Some(output), None, None, None))
        .await
        .unwrap()
        .unwrap();
    let r = &results["j1"];
    assert!(r.cancelled);
    assert_eq!(r.output[0].len(), 131072);
    assert_eq!(r.output[1], "short");
}
