//! Killing a command together with everything it started.
//!
//! What hangs is rarely the process the agent spawned. It is the pipeline, the
//! `sleep` or the job in the background that the process started, and
//! `kill_on_drop` signals only the one pid. A child spawned with
//! `process_group(0)` leads a group of its own, and killing the group reaches
//! all of them.

/// A child's process group, killed if this is dropped while the child runs.
///
/// The child must have been spawned with `process_group(0)`, so that its pid is
/// also its group's id. Once the child has been waited for, call
/// [`Group::reaped`]: the id is then no longer the child's, and could be
/// reused.
pub(crate) struct Group(Option<u32>);

impl Group {
    pub(crate) fn of(child: &tokio::process::Child) -> Self {
        Self(child.id())
    }

    /// The child has been waited for, so there is nothing left to signal.
    pub(crate) fn reaped(&mut self) {
        self.0 = None;
    }

    /// Kill everything in the group. Does nothing off unix, or a second time.
    pub(crate) fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.take() {
            // SAFETY: killpg takes two integers and touches no memory. The id
            // is the group `process_group(0)` made for a child that has not
            // been reaped, so nothing else can hold it.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Wait up to a second for `pid` to be gone, and fail naming `what` if it is
/// still running. A zombie counts as gone: it is dead, and only waiting for
/// whoever inherited it to reap it.
#[cfg(all(test, unix))]
pub(crate) async fn assert_gone(pid: &str, what: &str) {
    for _ in 0..50 {
        // Nothing once it is gone; `Z` while it waits to be reaped.
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&ps.stdout);

        if stat.trim().is_empty() || stat.trim().starts_with('Z') {
            return;
        }

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    panic!("child {pid} outlived {what}");
}

/// Drive `running` until `pidfile` holds a whole pid, and return the pid with
/// `running` still unfinished, for the caller to give up on.
///
/// Waits on the file rather than a fixed time, since a shell on a busy machine
/// can take seconds to start. Fails if `running` finishes first.
#[cfg(all(test, unix))]
pub(crate) async fn pid_while_running<F: std::future::Future>(
    mut running: std::pin::Pin<&mut F>,
    pidfile: &std::path::Path,
) -> String {
    loop {
        // `echo $! > pid` writes the pid and its newline at once, but the file
        // exists, empty, a moment before that.
        if let Ok(pid) = std::fs::read_to_string(pidfile) {
            if pid.ends_with('\n') {
                return pid.trim().to_string();
            }
        }

        tokio::select! {
            _ = running.as_mut() => panic!("finished before {} was written", pidfile.display()),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
    }
}
