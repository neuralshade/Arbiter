use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arbiter::graph::{build_graph, Actor, EdgeAction};
use arbiter::observer::WriteObserver;
use arbiter::scheduler::{PostJobHook, PreJobHook, Scheduler};
use tempfile::TempDir;

#[tokio::test]
async fn test_parallel_vs_serial_timing_with_sleep() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();

    let cmds = vec![
        "sh -c 'sleep 0.3' --resources=fs:./a".to_string(),
        "sh -c 'sleep 0.3' --resources=fs:./b".to_string(),
        "sh -c 'sleep 0.15' --resources=fs:./a".to_string(),
    ];
    let g = build_graph(&cmds, Some(&cwd), None, Actor::Human, None).unwrap();
    let sched = Scheduler::new(Some(4), 2.0);
    let results = sched.run(&g, None, None, None, None).await.unwrap();

    assert!(results.values().all(|r| r.exit_code == 0));
    let r1 = &results["j1"];
    let r2 = &results["j2"];
    let r3 = &results["j3"];

    // j1 and j2 must overlap in time (parallel)
    assert!(r1.started_at < r2.finished_at && r2.started_at < r1.finished_at);
    // j3 must start after j1 finishes (serial exclusion on fs:./a)
    assert!(r3.started_at + Duration::from_millis(20) >= r1.finished_at);
}

#[tokio::test]
async fn test_process_group_cancellation_kills_children() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let pid_file = tmp.path().join("child.pid");

    let cmd = format!(
        "sh -c 'sleep 30 & echo $! > {}; wait' --resources=cpu",
        pid_file.display()
    );
    let g = build_graph(&[cmd], Some(&cwd), None, Actor::Human, None).unwrap();
    let sched = Arc::new(Scheduler::new(Some(2), 0.3));

    let sched_clone = sched.clone();
    let handle = tokio::spawn(async move { sched_clone.run(&g, None, None, None, None).await });

    for _ in 0..40 {
        if pid_file.exists() {
            if let Ok(content) = fs::read_to_string(&pid_file) {
                if !content.trim().is_empty() {
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(pid_file.exists(), "Child process did not start in time");
    let child_pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    sched.cancel_all();
    let results = handle.await.unwrap().unwrap();
    assert!(results["j1"].cancelled);

    tokio::time::sleep(Duration::from_millis(100)).await;
    let rc = unsafe { libc::kill(child_pid, 0) };
    assert_eq!(rc, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[tokio::test]
async fn test_observer_detects_parallel_write_collision() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().to_string_lossy().into_owned();
    let dist_dir = tmp.path().join("dist");
    fs::create_dir_all(&dist_dir).unwrap();
    let shared_file = dist_dir.join("out.txt");
    fs::write(&shared_file, "init\n").unwrap();

    let cmds = vec![
        format!(
            "sh -c 'echo A >> {}; sleep 0.1' --resources=fs:./dist/out.txt",
            shared_file.display()
        ),
        format!(
            "sh -c 'echo B >> {}; sleep 0.1' --resources=fs:./dist/out.txt",
            shared_file.display()
        ),
    ];
    let mut g = build_graph(&cmds, Some(&cwd), None, Actor::Human, None).unwrap();
    g.edges[0].resolved_action = Some(EdgeAction::Parallel);
    g.edges[0].decided_by = Some("human".to_string());

    let observer = Arc::new(Mutex::new(WriteObserver::new()));
    let obs_pre = observer.clone();
    let pre_hook: PreJobHook = Arc::new(move |node| {
        obs_pre.lock().unwrap().before_job(node);
    });
    let obs_post = observer.clone();
    let post_hook: PostJobHook = Arc::new(move |node, _res| {
        obs_post.lock().unwrap().after_job(node);
    });

    let sched = Scheduler::new(Some(2), 2.0);
    sched
        .run(&g, None, None, Some(pre_hook), Some(post_hook))
        .await
        .unwrap();

    let warnings = observer.lock().unwrap().detect_collisions(&g);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("paralelo autorizado por human colidiu em"));
}
