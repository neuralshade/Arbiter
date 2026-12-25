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

// openpty cannot request CLOEXEC atomically. Serialize that window with
// scheduler spawns, but never hold the lock while awaiting a child.
static PTY_SPAWN: Mutex<()> = Mutex::new(());

fn open_pty() -> Result<(OwnedFd, OwnedFd), String> {
    let _lock = PTY_SPAWN.lock().unwrap();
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
        let pair = (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave));
        let flags = libc::fcntl(master, libc::F_GETFL);
        if flags < 0
            || libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
            || libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) < 0
            || libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC) < 0
        {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(pair)
    }
}

// Notified remembers notify_waiters calls from construction, even before
// the first poll. Construct it before reading the durable flag.
async fn wait_for_flag(flag: &AtomicBool, notify: &Notify) {
    wait_until(notify, || flag.load(Ordering::SeqCst)).await
}

async fn wait_until(notify: &Notify, mut ready: impl FnMut() -> bool) {
    loop {
        let notified = notify.notified();
        if ready() {
            return;
        }
        notified.await;
    }
}

async fn acquire_permits<'a>(
    resources: &'a [Arc<Semaphore>],
    global: &'a Semaphore,
    flag: &AtomicBool,
    notify: &Notify,
) -> Option<Vec<tokio::sync::SemaphorePermit<'a>>> {
    let mut permits = Vec::with_capacity(resources.len() + 1);
    for sem in resources.iter().map(Arc::as_ref).chain([global]) {
        tokio::select! {
            biased;
            _ = wait_for_flag(flag, notify) => return None,
            permit = sem.acquire() => permits.push(permit.ok()?),
        }
    }
    (!flag.load(Ordering::SeqCst)).then_some(permits)
}

fn cancelled_result(node: &JobNode) -> JobResult {
    let now = Instant::now();
    JobResult {
        job_id: node.id.clone(),
        command: node.raw.clone(),
        exit_code: -libc::SIGTERM,
        started_at: now,
        finished_at: now,
        output: Vec::new(),
        cancelled: true,
        error: None,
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

    let (async_master, slave_fd) = match open_pty().and_then(|(master, slave)| {
        // SAFETY: OwnedFd keeps the nonblocking master open and stable until deregistration.
        unsafe { AsyncFd::register(master) }
            .map(|fd| (fd, slave))
            .map_err(|e| e.to_string())
    }) {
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

    let master_raw = async_master.as_raw_fd();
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

    let spawn = {
        let _lock = PTY_SPAWN.lock().unwrap();
        if cancel_flag.load(Ordering::SeqCst) {
            return cancelled_result(node);
        }
        cmd.kill_on_drop(true).spawn()
    };
    let mut child = match spawn {
        Ok(c) => c,
        Err(e) => {
            drop(slave_fd);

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

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut reader_eof = false;
    let mut child_exit: Option<i32> = None;
    let mut cancelled = false;
    let mut drain_deadline = tokio::time::Instant::now();

    loop {
        if child_exit.is_some() && reader_eof {
            break;
        }
        tokio::select! {
            biased;
            _ = wait_for_flag(&cancel_flag, &cancel_notify) => {
                cancelled = true;
                terminate_pgid(pgid, kill_timeout).await;
                let _ = child.wait().await;
                child_exit = Some(-libc::SIGTERM);
                break;
            }
            status = child.wait(), if child_exit.is_none() => {
                let code = match status {
                    Ok(st) => st.code().unwrap_or(1),
                    Err(_) => 1,
                };
                child_exit = Some(code);
                drain_deadline = tokio::time::Instant::now() + Duration::from_millis(200);
            }
            // Bound draining if a descendant retains the slave.
            _ = tokio::time::sleep_until(drain_deadline), if child_exit.is_some() => break,
            guard = async_master.readable(), if !reader_eof => {
                match guard {
                    Ok(mut g) => {
                        // One chunk per select keeps cancellation observable under load.
                        let n = unsafe { libc::read(g.get_inner().as_raw_fd(), tmp.as_mut_ptr().cast(), tmp.len()) };
                        if n > 0 {
                            let chunk = &tmp[..n as usize];
                            buf.extend_from_slice(chunk);
                            if chunk.contains(&b'\n') {
                                drain_lines(&mut buf, &mut output_lines, &node.id, on_output.as_ref());
                            }
                        } else if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
                            g.clear_ready();
                        } else {
                            reader_eof = true;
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

    /// Cancel this batch and any later runs on this instance.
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

        let mut handles = tokio::task::JoinSet::new();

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

            handles.spawn(async move {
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
                            let snapshot = st.clone();
                            drop(st_map);
                            cb(&snapshot);
                        }
                    }
                };

                if !pred_notifies.is_empty() {
                    update_status(Some("waiting"), None, None, None);
                    for p in &pred_notifies {
                        tokio::select! {
                            biased;
                            _ = wait_for_flag(&cancel_flag, &cancel_notify) => break,
                            _ = wait_for_flag(&p.0, &p.1) => {}
                        }
                    }
                }

                let Some(_permits) =
                    acquire_permits(&needed_sems, &global_sem, &cancel_flag, &cancel_notify).await
                else {
                    let res = cancelled_result(&node);
                    update_status(Some("cancelled"), None, None, Some(res.exit_code));
                    self_done.0.store(true, Ordering::SeqCst);
                    self_done.1.notify_waiters();
                    return res;
                };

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
                            let snapshot = st.clone();
                            drop(st_map);
                            cb(&snapshot);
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
        }

        let mut results = HashMap::new();
        let mut failure = None;
        while let Some(joined) = handles.join_next().await {
            match joined {
                Ok(res) => {
                    results.insert(res.job_id.clone(), res);
                }
                Err(err) => {
                    self.cancel_all();
                    failure.get_or_insert_with(|| format!("scheduler task failed: {err}"));
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[tokio::test]
    async fn signal_between_check_and_first_poll_is_remembered() {
        let notify = Notify::new();
        let mut ready = false;
        let wait = wait_until(&notify, || {
            let observed = ready;
            if !observed {
                ready = true;
                notify.notify_waiters();
            }
            observed
        });
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn another_exec_does_not_inherit_open_ptys() {
        let (master, slave) = open_pty().unwrap();
        let fds = [master.as_raw_fd(), slave.as_raw_fd()];
        let output = std::process::Command::new("ls")
            .args(["-l", "/proc/self/fd"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        for fd in fds {
            let target = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
            assert!(
                !listing.contains(&format!(" {fd} -> {}", target.display())),
                "{listing}"
            );
        }
    }

    #[tokio::test]
    async fn cancellation_releases_partial_acquisitions() {
        let flag = AtomicBool::new(false);
        let notify = Notify::new();
        let global = Semaphore::new(1);
        let resources = [Arc::new(Semaphore::new(1)), Arc::new(Semaphore::new(1))];
        for blocked in [resources[1].as_ref(), &global] {
            flag.store(false, Ordering::SeqCst);
            let held = blocked.acquire().await.unwrap();
            let mut waiter = Box::pin(acquire_permits(&resources, &global, &flag, &notify));
            std::future::poll_fn(|cx| {
                assert!(waiter.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            assert_eq!(resources[0].available_permits(), 0);
            flag.store(true, Ordering::SeqCst);
            notify.notify_waiters();
            assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .unwrap()
                .is_none());
            assert!(acquire_permits(&resources, &global, &flag, &notify)
                .await
                .is_none());
            drop(held);
            assert_eq!(global.available_permits(), 1);
            assert!(resources.iter().all(|s| s.available_permits() == 1));
        }
    }
}
