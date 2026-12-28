use std::time::Duration;

use tokio::process::{Child, Command};
use tracing::{debug, warn};

/// How long the helper processes of a browser that was killed are given to be gone.
#[cfg(unix)]
const GROUP_EXIT_GRACE: Duration = Duration::from_secs(2);

/// Configures OS-level parent-death and process-group isolation on `cmd`
/// so Chromium helper processes (renderer/GPU/network) never leak as orphans, and keeps
/// the browser from inheriting what this process has open.
pub fn configure_child_isolation(cmd: &mut Command) {
    #[cfg(unix)]
    {
        // SAFETY: `pre_exec` only makes system calls (`setpgid`, `prctl`, `fcntl`,
        // `getrlimit`, `proc_info`) and touches memory on its own stack.
        unsafe {
            cmd.pre_exec(|| {
                // Place the browser in its own process group so we can kill the entire tree.
                let _ = libc::setpgid(0, 0);

                #[cfg(target_os = "macos")]
                close_inherited_descriptors_on_exec();

                // On Linux, automatically SIGKILL Chromium if the Rust parent crashes or is OOM-killed.
                #[cfg(target_os = "linux")]
                {
                    let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                }

                Ok(())
            });
        }
    }

    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Marks every descriptor this process has open, beyond the three standard ones, to be
/// closed when the browser's program is loaded. Called in the child, before that.
///
/// macOS has no way to open a pipe or accept a connection with the mark already on it:
/// it is set a moment later. A browser that is started in that moment, from another
/// thread, inherits the descriptor without the mark and keeps it open for as long as it
/// runs. With the pipe over which the starting of another browser reports back, that
/// start does not return until the first browser exits (measured: a session that took
/// two minutes to be created, until the sessions beside it were closed). With a
/// connection, its other end is not told that this process closed it.
///
/// Linux sets the mark when it makes the descriptor, and needs none of this.
#[cfg(target_os = "macos")]
unsafe fn close_inherited_descriptors_on_exec() {
    /// More descriptors than this are not listed, but looked for one number at a time.
    const LISTED: usize = 4096;
    /// The highest number that is looked at then.
    const HIGHEST: libc::rlim_t = 65_536;

    // SAFETY: system calls only, on a buffer of this function's own. Each entry of the
    // list is a descriptor and its kind, two 32-bit numbers.
    unsafe {
        let mut open = [[0i32; 2]; LISTED];
        let room = size_of_val(&open) as libc::c_int;
        let filled = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            open.as_mut_ptr().cast(),
            room,
        );
        // A list that fills the room may have been cut short.
        if filled > 0 && filled < room {
            let listed = filled as usize / size_of::<[i32; 2]>();
            for [descriptor, _kind] in &open[..listed] {
                if *descriptor > libc::STDERR_FILENO {
                    libc::fcntl(*descriptor, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            return;
        }
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let highest = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur.min(HIGHEST)
        } else {
            HIGHEST
        };
        for descriptor in (libc::STDERR_FILENO + 1)..highest as libc::c_int {
            // Fails on a number that is not open, which is most of them.
            libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

/// Waits until nothing is left of the process group of a browser that was killed, or
/// gives up after [`GROUP_EXIT_GRACE`].
///
/// The helper processes of a browser are not children of this process, and are still
/// on their way out when the browser process itself has been reaped: half a second
/// later, on a busy machine. What is done with the browser's profile directory next
/// should not meet them.
#[cfg(unix)]
async fn wait_for_group_exit(pid: u32) {
    let deadline = tokio::time::Instant::now() + GROUP_EXIT_GRACE;
    let mut pause = Duration::from_millis(1);
    loop {
        // Signal 0 is sent to nobody. The answer says whether there is anybody.
        let sent = unsafe { libc::kill(-(pid as libc::pid_t), 0) };
        let nobody =
            sent != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if nobody {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            debug!(
                pid,
                "processes of a killed browser are still there after {GROUP_EXIT_GRACE:?}"
            );
            return;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// Forcefully terminates a Chromium browser process and all of its subprocesses,
/// then reaps the child handle to avoid zombie accumulation.
pub async fn terminate_and_reap(child: &mut Child) {
    // Read before waiting: once the process is reaped `id()` returns `None`.
    let pid = child.id();
    if let Some(pid) = pid {
        debug!(pid, "terminating Chromium process tree");
        #[cfg(unix)]
        {
            // Negative PID targets the entire process group created via `setpgid(0, 0)`.
            unsafe {
                let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
    #[cfg(unix)]
    if let Some(pid) = pid {
        wait_for_group_exit(pid).await;
    }
}

/// Best-effort synchronous kill used inside `Drop` when async teardown was skipped.
pub fn terminate_sync(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
}

/// Owns a spawned browser process and kills its whole process tree when dropped.
///
/// Holding the child in this guard from the moment it is spawned means a launch that
/// fails, times out, or is cancelled mid-flight can never leave a browser running.
pub struct ChildGuard(Child);

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        Self(child)
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.0
    }

    /// Kills the process tree and waits for the browser process to be reaped.
    pub async fn shutdown(mut self) {
        terminate_and_reap(&mut self.0).await;
    }

    /// Waits up to `grace` for a browser that was asked to exit to do so on its own, then
    /// kills whatever is left of its process tree. Returns `true` if it exited by itself.
    pub async fn shutdown_after_exit(mut self, grace: Duration) -> bool {
        // Read before waiting: once the process is reaped `id()` returns `None`.
        let pid = self.0.id();
        let exited = tokio::time::timeout(grace, self.0.wait()).await.is_ok();
        if !exited {
            warn!(?pid, ?grace, "browser did not exit in time; killing it");
        }
        // Helper processes normally follow the browser process down. Sweep the process
        // group for stragglers either way.
        #[cfg(unix)]
        if let Some(pid) = pid {
            unsafe {
                let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
        terminate_and_reap(&mut self.0).await;
        // The process is reaped by now, so the line above no longer knew its group.
        #[cfg(unix)]
        if let Some(pid) = pid {
            wait_for_group_exit(pid).await;
        }
        exited
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // After `shutdown` the child is already reaped and `id()` is `None`, so this is a no-op.
        terminate_sync(&mut self.0);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Stdio;
    #[cfg(target_os = "macos")]
    use std::time::Instant;

    use super::*;

    fn group_is_empty(pid: u32) -> bool {
        let sent = unsafe { libc::kill(-(pid as libc::pid_t), 0) };
        sent != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    #[tokio::test]
    async fn nothing_is_left_of_the_group_when_shutdown_returns() {
        // A process with many more behind it, as a browser has its helpers: enough of
        // them that the last is still on its way out when the first has been reaped.
        let many = "i=0; while [ $i -lt 200 ]; do sleep 30 & i=$((i+1)); done; wait";
        let mut cmd = Command::new("sh");
        cmd.args(["-c", many])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child_isolation(&mut cmd);
        let mut child = ChildGuard::new(cmd.spawn().expect("sh"));
        let pid = child.child_mut().id().expect("a pid");
        // Until the shell has started the others.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!group_is_empty(pid));

        child.shutdown().await;
        assert!(group_is_empty(pid));
    }

    /// What this process has open is not the browser's to keep. A pipe is made the way
    /// macOS makes every one, without the mark that closes it in a new program, and
    /// must not be held open by a process that is started while it is.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_started_process_does_not_keep_what_this_one_has_open() {
        let mut ends = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
        let [reading, writing] = ends;

        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_child_isolation(&mut cmd);
        let child = ChildGuard::new(cmd.spawn().expect("sleep"));

        // With this end closed here, the pipe has ended, unless the process that was
        // started holds the end as well: then reading would wait for it to exit.
        unsafe {
            libc::close(writing);
            let flags = libc::fcntl(reading, libc::F_GETFL);
            libc::fcntl(reading, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        let started = Instant::now();
        let ended = loop {
            let mut byte = 0u8;
            let read = unsafe { libc::read(reading, (&raw mut byte).cast(), 1) };
            if read == 0 {
                break true;
            }
            if started.elapsed() > Duration::from_secs(2) {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        unsafe { libc::close(reading) };
        child.shutdown().await;
        assert!(ended, "the started process kept the pipe open");
    }
}
