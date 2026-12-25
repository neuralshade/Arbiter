//! Async PTY scheduler with process-group isolation and resource arbitration.

use std::collections::{BTreeSet, HashMap};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::unix::AsyncFd;
use tokio::process::Command;
use tokio::sync::{Notify, Semaphore};

use crate::graph::{EdgeAction, EdgeKind, ExecutionGraph, JobNode};

#[derive(Debug, Clone)]
pub struct JobResult {
    pub job_id: String,
    pub command: String,
    pub exit_code: i32,
    pub started_at: Instant,
    pub finished_at: Instant,
    pub output: Vec<String>,
    pub cancelled: bool,
    pub error: Option<String>,
}

impl JobResult {
    pub fn duration_s(&self) -> f64 {
        self.finished_at
            .saturating_duration_since(self.started_at)
            .as_secs_f64()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    pub job_id: String,
    pub command: String,
    pub state: String,
    pub pid: Option<u32>,
    pub pgid: Option<i32>,
    pub exit_code: Option<i32>,
}

pub type OutputCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub type StatusCallback = Arc<dyn Fn(&JobStatus) + Send + Sync>;
pub type PreJobHook = Arc<dyn Fn(&JobNode) + Send + Sync>;
pub type PostJobHook = Arc<dyn Fn(&JobNode, &JobResult) + Send + Sync>;

async fn terminate_pgid(pgid: i32, timeout_secs: f64) {
    unsafe {
        if libc::killpg(pgid, libc::SIGTERM) != 0 {
            return;
        }
    }

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);
    while Instant::now() < deadline {
        let rc = unsafe { libc::killpg(pgid, 0) };
        if rc != 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

fn open_pty() -> Result<(OwnedFd, OwnedFd), String> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(format!(
            "openpty failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    unsafe {
        let flags = libc::fcntl(master, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        Ok((OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)))
    }
}

fn drain_lines(
    buf: &mut Vec<u8>,
    output_lines: &mut Vec<String>,
    job_id: &str,
    on_output: Option<&OutputCallback>,
) {
    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
        let mut raw_line = buf[..nl].to_vec();
        buf.drain(..=nl);
        while raw_line.last() == Some(&b'\r') {
            raw_line.pop();
        }
        let text = String::from_utf8_lossy(&raw_line).into_owned();
        output_lines.push(text.clone());
        if let Some(cb) = on_output {
            cb(job_id, &text);
        }
    }
}

pub async fn run_pty_command(
    node: &JobNode,
    on_output: Option<OutputCallback>,
    on_pid: Option<Box<dyn FnOnce(u32, i32) + Send>>,
    kill_timeout: f64,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
) -> JobResult {
    let started_at = Instant::now();
    let mut output_lines = Vec::new();

    if node.parsed.exec_argv.is_empty() {
        return JobResult {
            job_id: node.id.clone(),
            command: node.raw.clone(),
            exit_code: 127,
            started_at,
            finished_at: Instant::now(),
            output: output_lines,
            cancelled: false,
            error: Some("Empty executable".to_string()),
        };
    }

    let (master_fd, slave_fd) = match open_pty() {
        Ok(fds) => fds,
        Err(e) => {
            return JobResult {
                job_id: node.id.clone(),
                command: node.raw.clone(),
                exit_code: 1,
                started_at,
                finished_at: Instant::now(),
                output: output_lines,
                cancelled: false,
                error: Some(e),
            };
        }
    };

    let master_raw = master_fd.as_raw_fd();
    let slave_raw = slave_fd.as_raw_fd();

    let mut cmd = Command::new(&node.parsed.exec_argv[0]);
    if node.parsed.exec_argv.len() > 1 {
        cmd.args(&node.parsed.exec_argv[1..]);
    }
    cmd.current_dir(&node.cwd);
    cmd.env_clear();
    cmd.envs(&node.env);

    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
            if libc::dup2(slave_raw, 0) == -1
                || libc::dup2(slave_raw, 1) == -1
                || libc::dup2(slave_raw, 2) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            if slave_raw > 2 {
                libc::close(slave_raw);
            }
            if master_raw > 2 {
                libc::close(master_raw);
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            drop(slave_fd);
            drop(master_fd);
            return JobResult {
                job_id: node.id.clone(),
                command: node.raw.clone(),
                exit_code: 127,
                started_at,
                finished_at: Instant::now(),
                output: output_lines,
                cancelled: false,
                error: Some(e.to_string()),
            };
        }
    };

    // Close slave side in parent so master receives EOF/EIO when child exits.
    drop(slave_fd);

    let pid = child.id().unwrap_or(0);
    let pgid = pid as i32;
    if let Some(cb) = on_pid {
        cb(pid, pgid);
    }

    let async_master = match unsafe { AsyncFd::register(master_fd) } {
        Ok(af) => af,
        Err(e) => {
            return JobResult {
                job_id: node.id.clone(),
                command: node.raw.clone(),
                exit_code: 1,
                started_at,
                finished_at: Instant::now(),
                output: output_lines,
                cancelled: false,
                error: Some(e.to_string()),
            };
        }
    };

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut reader_eof = false;
    let mut child_exit: Option<i32> = None;
    let mut cancelled = false;

    loop {
        if cancel_flag.load(Ordering::SeqCst) && !cancelled {
            cancelled = true;
            terminate_pgid(pgid, kill_timeout).await;
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            child_exit = Some(-libc::SIGTERM);
            break;
        }

        if child_exit.is_some() && reader_eof {
            break;
        }

        tokio::select! {
            _ = cancel_notify.notified(), if !cancelled => {
                cancelled = true;
                terminate_pgid(pgid, kill_timeout).await;
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                child_exit = Some(-libc::SIGTERM);
                break;
            }
            status = child.wait(), if child_exit.is_none() => {
                let code = match status {
                    Ok(st) => st.code().unwrap_or(1),
                    Err(_) => 1,
                };
                child_exit = Some(code);
                if reader_eof {
                    break;
                }
                // Drain remaining bytes briefly
                let drain_deadline = tokio::time::sleep(Duration::from_millis(200));
                tokio::pin!(drain_deadline);
                while !reader_eof {
                    tokio::select! {
                        _ = &mut drain_deadline => {
                            break;
                        }
                        guard = async_master.readable() => {
                            match guard {
                                Ok(mut g) => {
                                    loop {
                                        let n = unsafe {
                                            libc::read(
                                                g.get_inner().as_raw_fd(),
                                                tmp.as_mut_ptr() as *mut libc::c_void,
                                                tmp.len(),
                                            )
                                        };
                                        if n > 0 {
                                            buf.extend_from_slice(&tmp[..n as usize]);
                                            drain_lines(&mut buf, &mut output_lines, &node.id, on_output.as_ref());
                                        } else if n == 0 {
                                            reader_eof = true;
                                            break;
                                        } else {
                                            let err = std::io::Error::last_os_error();
                                            if err.kind() == std::io::ErrorKind::WouldBlock {
                                                g.clear_ready();
                                                break;
                                            }
                                            reader_eof = true;
                                            break;
                                        }
                                    }
                                }
                                Err(_) => {
                                    break;
                                }
                            }
                        }
                    }
                }
                break;
            }
            guard = async_master.readable(), if !reader_eof => {
                match guard {
                    Ok(mut g) => {
                        loop {
                            let n = unsafe {
                                libc::read(
                                    g.get_inner().as_raw_fd(),
                                    tmp.as_mut_ptr() as *mut libc::c_void,
                                    tmp.len(),
                                )
                            };
                            if n > 0 {
                                buf.extend_from_slice(&tmp[..n as usize]);
                                drain_lines(&mut buf, &mut output_lines, &node.id, on_output.as_ref());
                            } else if n == 0 {
                                reader_eof = true;
                                break;
                            } else {
                                let err = std::io::Error::last_os_error();
                                if err.kind() == std::io::ErrorKind::WouldBlock {
                                    g.clear_ready();
                                    break;
                                }
                                reader_eof = true;
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        reader_eof = true;
                    }
                }
            }
        }
    }

    if !buf.is_empty() {
        while buf.last() == Some(&b'\r') {
            buf.pop();
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        if !text.is_empty() {
            output_lines.push(text.clone());
            if let Some(cb) = &on_output {
                cb(&node.id, &text);
            }
        }
    }

    JobResult {
        job_id: node.id.clone(),
        command: node.raw.clone(),
        exit_code: child_exit.unwrap_or(1),
        started_at,
        finished_at: Instant::now(),
        output: output_lines,
        cancelled,
        error: None,
    }
}

pub struct Scheduler {
    pub max_jobs: usize,
    pub kill_timeout: f64,
    pub statuses: Arc<Mutex<HashMap<String, JobStatus>>>,
    pub logs: Arc<Mutex<HashMap<String, Vec<String>>>>,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
}

impl Scheduler {
    pub fn new(max_jobs: Option<usize>, kill_timeout: f64) -> Self {
        let default_jobs = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Self {
            max_jobs: max_jobs.unwrap_or(default_jobs).max(1),
            kill_timeout,
            statuses: Arc::new(Mutex::new(HashMap::new())),
            logs: Arc::new(Mutex::new(HashMap::new())),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            cancel_notify: Arc::new(Notify::new()),
        }
    }

    pub fn cancel_all(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    pub async fn run(
        &self,
        graph: &ExecutionGraph,
        on_output: Option<OutputCallback>,
        on_status: Option<StatusCallback>,
        pre_job_hook: Option<PreJobHook>,
        post_job_hook: Option<PostJobHook>,
    ) -> Result<HashMap<String, JobResult>, String> {
        let ordered = graph.topo_sort()?;
        let done_flags: HashMap<String, Arc<(AtomicBool, Notify)>> = ordered
            .iter()
            .map(|n| {
                (
                    n.id.clone(),
                    Arc::new((AtomicBool::new(false), Notify::new())),
                )
            })
            .collect();

        let global_sem = Arc::new(Semaphore::new(self.max_jobs));

        let mut overridden_resources = BTreeSet::new();
        for e in &graph.edges {
            if e.kind == EdgeKind::Exclusion && e.resolved_action == Some(EdgeAction::Parallel) {
                for r in &e.shared_resources {
                    overridden_resources.insert(r.clone());
                }
            }
        }

        let mut resource_sems: HashMap<String, Arc<Semaphore>> = HashMap::new();
        for n in &ordered {
            for r in &n.serializes_on {
                if !overridden_resources.contains(r) && !resource_sems.contains_key(r) {
                    resource_sems.insert(r.clone(), Arc::new(Semaphore::new(1)));
                }
            }
        }

        {
            let mut st_map = self.statuses.lock().unwrap();
            let mut lg_map = self.logs.lock().unwrap();
            for n in &ordered {
                st_map.insert(
                    n.id.clone(),
                    JobStatus {
                        job_id: n.id.clone(),
                        command: n.raw.clone(),
                        state: "pending".to_string(),
                        pid: None,
                        pgid: None,
                        exit_code: None,
                    },
                );
                lg_map.insert(n.id.clone(), Vec::new());
            }
        }

        let mut handles = Vec::with_capacity(ordered.len());

        for node in ordered {
            let preds: Vec<String> = graph
                .precedence_preds(&node.id)
                .into_iter()
                .chain(graph.blocking_exclusion_preds(&node.id))
                .map(|e| e.src.clone())
                .collect();

            let pred_notifies: Vec<Arc<(AtomicBool, Notify)>> =
                preds.iter().map(|id| done_flags[id].clone()).collect();
            let self_done = done_flags[&node.id].clone();

            let needed_sems: Vec<Arc<Semaphore>> = node
                .serializes_on
                .iter()
                .filter_map(|r| resource_sems.get(r).cloned())
                .collect();

            let global_sem = global_sem.clone();
            let statuses = self.statuses.clone();
            let logs = self.logs.clone();
            let on_output = on_output.clone();
            let on_status = on_status.clone();
            let pre_job_hook = pre_job_hook.clone();
            let post_job_hook = post_job_hook.clone();
            let cancel_flag = self.cancel_flag.clone();
            let cancel_notify = self.cancel_notify.clone();
            let kill_timeout = self.kill_timeout;

            let handle = tokio::spawn(async move {
                let update_status = |state: Option<&str>,
                                     pid: Option<u32>,
                                     pgid: Option<i32>,
                                     exit_code: Option<i32>| {
                    let mut st_map = statuses.lock().unwrap();
                    if let Some(st) = st_map.get_mut(&node.id) {
                        if let Some(s) = state {
                            st.state = s.to_string();
                        }
                        if pid.is_some() {
                            st.pid = pid;
                        }
                        if pgid.is_some() {
                            st.pgid = pgid;
                        }
                        if exit_code.is_some() {
                            st.exit_code = exit_code;
                        }
                        if let Some(cb) = &on_status {
                            cb(st);
                        }
                    }
                };

                if !pred_notifies.is_empty() {
                    update_status(Some("waiting"), None, None, None);
                    for p in &pred_notifies {
                        while !p.0.load(Ordering::SeqCst) {
                            if cancel_flag.load(Ordering::SeqCst) {
                                break;
                            }
                            tokio::select! {
                                _ = p.1.notified() => {}
                                _ = cancel_notify.notified() => {
                                    break;
                                }
                            }
                        }
                    }
                }

                if cancel_flag.load(Ordering::SeqCst) {
                    update_status(Some("cancelled"), None, None, Some(-libc::SIGTERM));
                    let res = JobResult {
                        job_id: node.id.clone(),
                        command: node.raw.clone(),
                        exit_code: -libc::SIGTERM,
                        started_at: Instant::now(),
                        finished_at: Instant::now(),
                        output: Vec::new(),
                        cancelled: true,
                        error: None,
                    };
                    self_done.0.store(true, Ordering::SeqCst);
                    self_done.1.notify_waiters();
                    return res;
                }

                let mut _permits = Vec::with_capacity(needed_sems.len());
                for sem in &needed_sems {
                    if let Ok(p) = sem.acquire().await {
                        _permits.push(p);
                    }
                }

                let _global_permit = global_sem.acquire().await.ok();

                update_status(Some("running"), None, None, None);
                if let Some(hook) = &pre_job_hook {
                    hook(&node);
                }

                let logs_cb = logs.clone();
                let on_out_cb = on_output.clone();
                let out_wrapper: OutputCallback = Arc::new(move |jid: &str, line: &str| {
                    {
                        let mut lg = logs_cb.lock().unwrap();
                        if let Some(v) = lg.get_mut(jid) {
                            v.push(line.to_string());
                        }
                    }
                    if let Some(cb) = &on_out_cb {
                        cb(jid, line);
                    }
                });

                let statuses_pid = statuses.clone();
                let on_status_pid = on_status.clone();
                let jid_pid = node.id.clone();
                let on_pid = Box::new(move |pid: u32, pgid: i32| {
                    let mut st_map = statuses_pid.lock().unwrap();
                    if let Some(st) = st_map.get_mut(&jid_pid) {
                        st.pid = Some(pid);
                        st.pgid = Some(pgid);
                        if let Some(cb) = &on_status_pid {
                            cb(st);
                        }
                    }
                });

                let res = run_pty_command(
                    &node,
                    Some(out_wrapper),
                    Some(on_pid),
                    kill_timeout,
                    cancel_flag,
                    cancel_notify,
                )
                .await;

                let final_state = if res.cancelled {
                    "cancelled"
                } else if res.exit_code == 0 {
                    "done"
                } else {
                    "failed"
                };
                update_status(Some(final_state), None, None, Some(res.exit_code));
                if let Some(hook) = &post_job_hook {
                    hook(&node, &res);
                }

                self_done.0.store(true, Ordering::SeqCst);
                self_done.1.notify_waiters();

                res
            });

            handles.push(handle);
        }

        let mut results = HashMap::new();
        for h in handles {
            if let Ok(res) = h.await {
                results.insert(res.job_id.clone(), res);
            }
        }
        Ok(results)
    }
}
