use tokio::process::{Child, Command};
use tracing::debug;

/// Configures OS-level parent-death and process-group isolation on `cmd`
/// so Chromium helper processes (renderer/GPU/network) never leak as orphans.
pub fn configure_child_isolation(cmd: &mut Command) {
    #[cfg(unix)]
    {
        // SAFETY: `pre_exec` only invokes async-signal-safe syscalls (`setpgid`, `prctl`).
        unsafe {
            cmd.pre_exec(|| {
                // Place the browser in its own process group so we can kill the entire tree.
                let _ = libc::setpgid(0, 0);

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

/// Forcefully terminates a Chromium browser process and all of its subprocesses,
/// then reaps the child handle to avoid zombie accumulation.
pub async fn terminate_and_reap(child: &mut Child) {
    if let Some(pid) = child.id() {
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
}

/// Best-effort synchronous kill used inside `Drop` when async teardown was skipped.
pub fn terminate_sync(child: &mut Child) {
    if let Some(pid) = child.id() {
        #[cfg(unix)]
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
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // After `shutdown` the child is already reaped and `id()` is `None`, so this is a no-op.
        terminate_sync(&mut self.0);
    }
}
