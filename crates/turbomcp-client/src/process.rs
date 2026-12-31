//! A server running as this process's child: the spec's stdio shutdown
//! sequence, and its stderr into `tracing`.

use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::process::Child;

/// A server process launched for a stdio connection ([`connect_child`]).
///
/// [`shutdown`](Self::shutdown) is the stdio transport's sequence: "the
/// client SHOULD initiate shutdown by first closing the input stream to the
/// child process (the server), waiting for the server to exit, or sending
/// SIGTERM if the server does not exit within a reasonable time; and sending
/// SIGKILL if the server does not exit within a reasonable time after
/// SIGTERM". Dropping it without one kills the server at once, so a host
/// that exits or panics leaves no orphan behind.
///
/// On Unix the signals go to the server's whole process group, which
/// [`connect_child`] gives it: a wrapper (`npx`, `uv run`) starts the real
/// server as its own child, and signalling the wrapper alone leaves that one
/// running.
///
/// [`connect_child`]: crate::connect_child
#[derive(Debug)]
pub struct ServerProcess {
    child: Child,
    grace: Duration,
    /// Whether shutdown and drop also signal/kill the child's process tree
    /// (its process group on Unix; tree termination on Windows).
    process_tree_cleanup: bool,
    /// The process group the server leads, taken at launch: once the server
    /// has exited and been reaped, its id is no longer on `child`, and what
    /// it started may still be running in the group.
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
}

impl ServerProcess {
    /// How long [`shutdown`](Self::shutdown) waits at each step by default.
    pub const DEFAULT_GRACE: Duration = Duration::from_secs(5);

    /// Take over `child`. Give it its own process group when spawning
    /// (`Command::process_group(0)` on Unix) for signals to reach whatever it
    /// starts.
    #[must_use]
    pub fn new(child: Child) -> Self {
        #[cfg(unix)]
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw);
        Self {
            child,
            grace: Self::DEFAULT_GRACE,
            process_tree_cleanup: true,
            #[cfg(unix)]
            group,
        }
    }

    /// Wait `grace` for the server to exit after its input closes, and again
    /// after `SIGTERM`, before escalating.
    #[must_use]
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// Choose whether [`shutdown`](Self::shutdown) and [`Drop`] also stop
    /// descendant processes started by the child (default: `true`).
    ///
    /// Pass `false` if the child manages its own session or process group and
    /// should be signalled directly rather than by process group/tree.
    #[must_use]
    pub fn with_process_tree_cleanup(mut self, enabled: bool) -> Self {
        self.process_tree_cleanup = enabled;
        self
    }

    /// Log what the server writes to stderr (when it was piped) through
    /// `tracing`, line by line under `label`: "The server MAY write UTF-8
    /// strings to its standard error (stderr) for any logging purposes ...
    /// Clients MAY capture, forward, or ignore this logging". Lines are
    /// logged at `info` on target `turbomcp::server_stderr`, truncated to
    /// 4 KiB and with control characters escaped, since the server's output
    /// is not this process's to trust.
    #[must_use]
    pub fn with_stderr_log(mut self, label: impl Into<String>) -> Self {
        if let Some(stderr) = self.child.stderr.take() {
            let label = label.into();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                while let Ok(true) = next_capped_line(&mut reader, &mut line).await {
                    let text = String::from_utf8_lossy(&line);
                    tracing::info!(
                        target: "turbomcp::server_stderr",
                        server = %label,
                        "{}",
                        sanitize_line(text.trim_end_matches('\r'))
                    );
                }
            });
        }
        self
    }

    /// The server's process id, while it runs.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// Shut the server down: wait for it to exit (its input is closed when
    /// the [`Client`](crate::Client) closes or drops), then `SIGTERM`, then
    /// `SIGKILL`, each bounded by a single [`with_grace`](Self::with_grace)
    /// deadline shared across the child and (when
    /// [`with_process_tree_cleanup`](Self::with_process_tree_cleanup) is
    /// enabled) its process group. Close the client first; this waits for the
    /// exit either way.
    pub async fn shutdown(mut self) {
        #[cfg(unix)]
        let group = self.process_tree_cleanup.then_some(self.group).flatten();

        // Step 1: One unified stdin-EOF grace deadline shared by the child
        // and any descendant processes in its group, so a grandchild whose
        // launcher exited immediately on EOF still gets the full grace window
        // to exit cleanly without receiving SIGTERM.
        let eof_deadline = tokio::time::Instant::now() + self.grace;
        let mut child_exited = self.wait_until(eof_deadline).await;
        #[cfg(unix)]
        if child_exited && let Some(pgid) = group {
            wait_for_group_until(pgid, eof_deadline).await;
        }
        #[cfg(unix)]
        let all_exited = child_exited && group.is_none_or(|pgid| !group_exists(pgid));
        #[cfg(not(unix))]
        let all_exited = child_exited;
        if all_exited {
            #[cfg(unix)]
            {
                self.group = None;
            }
            return;
        }

        // Step 2 (Unix): Send SIGTERM once (to the process group when tree
        // cleanup is enabled, else directly to the child) and wait under one
        // shared `term_deadline` so SIGKILL is never delayed across multiple
        // grace intervals.
        #[cfg(unix)]
        {
            if let Some(pgid) = group {
                let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::TERM);
            } else if let Some(pid) = self
                .child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            }
            let term_deadline = tokio::time::Instant::now() + self.grace;
            if !child_exited {
                child_exited = self.wait_until(term_deadline).await;
            }
            let group_gone = match group {
                Some(pgid) => wait_for_group_until(pgid, term_deadline).await,
                None => true,
            };
            if child_exited && group_gone {
                self.group = None;
                return;
            }
        }

        // Step 3: Escalate to SIGKILL / forced termination.
        #[cfg(unix)]
        if let Some(pgid) = group {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
            self.group = None;
        }
        #[cfg(windows)]
        if self.process_tree_cleanup
            && !child_exited
            && let Some(pid) = self.child.id()
        {
            // Terminate the process tree without unsafe FFI; fall back to
            // `start_kill` below if `taskkill` is unavailable.
            let _ = tokio::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
        }
        if !child_exited {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
    }

    async fn wait_until(&mut self, deadline: tokio::time::Instant) -> bool {
        matches!(
            tokio::time::timeout_at(deadline, self.child.wait()).await,
            Ok(Ok(_))
        )
    }

    /// If the process has exited (or does within a moment), how, with the
    /// end of its stderr when that was piped: what a failed handshake
    /// reports instead of a bare [`Closed`](crate::ClientError::Closed).
    pub(crate) async fn exited(&mut self) -> Option<crate::ClientError> {
        const SETTLE: Duration = Duration::from_millis(500);
        const TAIL: usize = 4096;
        let status = tokio::time::timeout(SETTLE, self.child.wait())
            .await
            .ok()?
            .ok()?;
        let mut stderr = None;
        if let Some(pipe) = self.child.stderr.take() {
            use tokio::io::AsyncReadExt as _;
            let mut written = Vec::new();
            // Something the server started may still hold the pipe open.
            let _ = tokio::time::timeout(SETTLE, pipe.take(1024 * 1024).read_to_end(&mut written))
                .await;
            let text = String::from_utf8_lossy(&written);
            let text = text.trim();
            let start = text
                .char_indices()
                .map(|(i, _)| i)
                .find(|&i| text.len() - i <= TAIL)
                .unwrap_or(text.len());
            let tail = sanitize_line(&text[start..]);
            stderr = (!tail.is_empty()).then_some(tail);
        }
        Some(crate::ClientError::ServerExited { status, stderr })
    }
}

/// Whether any process remains in `group`.
#[cfg(unix)]
fn group_exists(group: rustix::process::Pid) -> bool {
    match rustix::process::test_kill_process_group(group) {
        Ok(()) => true,
        Err(err) => err == rustix::io::Errno::PERM,
    }
}

/// Poll `group` until it empties or `deadline` passes. Returns `true` if the
/// group emptied before the deadline.
#[cfg(unix)]
async fn wait_for_group_until(group: rustix::process::Pid, deadline: tokio::time::Instant) -> bool {
    const POLL: Duration = Duration::from_millis(20);
    while group_exists(group) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep(POLL.min(deadline - now)).await;
    }
    true
}

impl Drop for ServerProcess {
    /// Kill the server and (when process tree cleanup is enabled) its process
    /// group. The group is signalled before the server is reaped, while its id
    /// is still the group's.
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.process_tree_cleanup
            && let Some(group) = self.group.take()
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            #[cfg(windows)]
            if self.process_tree_cleanup
                && let Some(pid) = self.child.id()
            {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            let _ = self.child.start_kill();
        }
    }
}

/// The most of one stderr line logged.
const MAX_STDERR_LINE: usize = 4096;

/// Read the next line of `reader` into `line`, without its `\n`, keeping
/// at most one byte past [`MAX_STDERR_LINE`] (enough for [`sanitize_line`]
/// to mark the cut): the rest of the line is read and dropped, so a child
/// that never ends one can't grow it. `Ok(false)` at the end of the stream.
async fn next_capped_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<bool> {
    line.clear();
    let mut read_any = false;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        let newline = buf.iter().position(|&b| b == b'\n');
        let chunk = &buf[..newline.unwrap_or(buf.len())];
        let room = (MAX_STDERR_LINE + 1).saturating_sub(line.len());
        line.extend_from_slice(&chunk[..chunk.len().min(room)]);
        let used = newline.map_or(buf.len(), |at| at + 1);
        reader.consume(used);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

/// `line` safe to log: control characters escaped (a terminal escape in a
/// server's output must not reach the operator's terminal as one), and cut
/// at [`MAX_STDERR_LINE`] bytes.
fn sanitize_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len().min(MAX_STDERR_LINE));
    for c in line.chars() {
        if out.len() >= MAX_STDERR_LINE {
            out.push('…');
            break;
        }
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_lines_are_escaped_and_bounded() {
        assert_eq!(sanitize_line("ok \u{1b}[31mred"), "ok \\u{1b}[31mred");
        let long = "x".repeat(10_000);
        assert!(sanitize_line(&long).len() <= MAX_STDERR_LINE + '…'.len_utf8());
    }

    /// A child that writes megabytes without a newline is read past, never
    /// held: a line keeps at most one byte past the cap, and the next line
    /// still arrives whole.
    #[tokio::test]
    async fn a_line_without_an_end_is_never_held_whole() {
        let mut input = vec![b'x'; 1 << 20];
        input.extend_from_slice(b"\nnext\r\n");
        let mut reader = BufReader::with_capacity(8192, input.as_slice());
        let mut line = Vec::new();
        assert!(next_capped_line(&mut reader, &mut line).await.unwrap());
        assert_eq!(line.len(), MAX_STDERR_LINE + 1);
        assert!(line.capacity() < 2 * (MAX_STDERR_LINE + 8192));
        assert!(next_capped_line(&mut reader, &mut line).await.unwrap());
        assert_eq!(line, b"next\r");
        assert!(!next_capped_line(&mut reader, &mut line).await.unwrap());
    }

    /// A server that ignores `SIGTERM` and starts a grandchild (as `npx` does)
    /// is still gone after shutdown, grandchild included.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_escalates_and_reaches_the_whole_group() {
        use std::process::Stdio;
        let dir = std::env::temp_dir().join(format!("turbomcp-client-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!(
                "trap '' TERM; sleep 60 & echo $! > {}; while true; do sleep 1; done",
                pid_file.display()
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0);
        let child = cmd.spawn().unwrap();
        let mut grandchild = None;
        for _ in 0..200 {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
            {
                grandchild = rustix::process::Pid::from_raw(pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let grandchild = grandchild.expect("the grandchild started");
        let started = std::time::Instant::now();
        ServerProcess::new(child)
            .with_grace(Duration::from_millis(100))
            .shutdown()
            .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        let mut gone = false;
        for _ in 0..200 {
            if rustix::process::test_kill_process(grandchild).is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone, "the grandchild outlived shutdown");
    }

    /// Launch `sh -c script` in its own group with piped stdin, and wait for
    /// the grandchild it records in `$PID_FILE`.
    #[cfg(unix)]
    async fn with_grandchild(name: &str, script: &str) -> (Child, rustix::process::Pid) {
        use std::process::Stdio;
        let dir = std::env::temp_dir().join(format!("turbomcp-client-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join(format!("{name}.pid"));
        let _ = std::fs::remove_file(&pid_file);
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("PID_FILE", &pid_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        for _ in 0..500 {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = std::fs::remove_file(&pid_file);
                return (child, pid);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the grandchild never started");
    }

    #[cfg(unix)]
    async fn is_gone(pid: rustix::process::Pid) -> bool {
        for _ in 0..200 {
            if rustix::process::test_kill_process(pid).is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// A server that exits when its input closes, as most do, still has what
    /// it started shut down with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_reaches_the_group_after_the_server_exits_on_its_own() {
        let (mut child, grandchild) = with_grandchild(
            "exits",
            "sleep 60 & echo $! > \"$PID_FILE\"; read _ || exit 0",
        )
        .await;
        drop(child.stdin.take());
        let started = std::time::Instant::now();
        ServerProcess::new(child)
            .with_grace(Duration::from_millis(200))
            .shutdown()
            .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            is_gone(grandchild).await,
            "the grandchild outlived shutdown"
        );
    }

    /// Dropping the handle after the server has exited kills what it left.
    #[cfg(unix)]
    #[tokio::test]
    async fn drop_reaches_the_group_after_the_server_exits_on_its_own() {
        let (mut child, grandchild) = with_grandchild(
            "dropped",
            "sleep 60 & echo $! > \"$PID_FILE\"; read _ || exit 0",
        )
        .await;
        drop(child.stdin.take());
        let process = ServerProcess::new(child);
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(process);
        assert!(
            is_gone(grandchild).await,
            "the grandchild outlived the handle"
        );
    }

    /// When a launcher exits immediately on stdin EOF, its grandchild gets the
    /// remainder of the unified `eof_deadline` to exit cleanly without
    /// receiving `SIGTERM`.
    #[cfg(unix)]
    #[tokio::test]
    async fn grandchild_gets_eof_grace_when_launcher_exits_early() {
        let dir =
            std::env::temp_dir().join(format!("turbomcp-client-eof-grace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let term_marker = dir.join("got-term");
        let _ = std::fs::remove_file(&term_marker);
        let script = format!(
            "sh -c 'trap \"touch {}\" TERM; sleep 0.08' & echo $! > \"$PID_FILE\"; read _ || exit 0",
            term_marker.display()
        );
        let (mut child, grandchild) = with_grandchild("eof-grace", &script).await;
        drop(child.stdin.take());
        ServerProcess::new(child)
            .with_grace(Duration::from_millis(500))
            .shutdown()
            .await;
        assert!(is_gone(grandchild).await);
        assert!(
            !term_marker.exists(),
            "grandchild exited within eof_deadline and should not have received SIGTERM"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A launcher that exits on `SIGTERM` and a stubborn grandchild that
    /// ignores `SIGTERM` share one `term_deadline` (~2x grace total, never 3x).
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_shares_single_term_deadline_across_group() {
        let (child, grandchild) = with_grandchild(
            "single-term",
            "(trap '' TERM; while true; do sleep 1; done) & echo $! > \"$PID_FILE\"; trap 'exit 0' TERM; while true; do sleep 1; done",
        )
        .await;
        let grace = Duration::from_millis(150);
        let started = std::time::Instant::now();
        ServerProcess::new(child).with_grace(grace).shutdown().await;
        let elapsed = started.elapsed();
        assert!(is_gone(grandchild).await, "stubborn grandchild was killed");
        // 1x EOF grace (150ms) + 1x shared TERM grace (150ms) = ~300ms.
        // The old double-SIGTERM sequence waited up to 3x grace (450ms+).
        assert!(
            elapsed < Duration::from_millis(440),
            "shutdown took {elapsed:?}; expected ~2x grace, not 3x"
        );
    }

    /// `with_process_tree_cleanup(false)` signals only the direct child and
    /// does not signal its process group.
    #[cfg(unix)]
    #[tokio::test]
    async fn disabling_process_tree_cleanup_leaves_grandchild_alone() {
        let (mut child, grandchild) = with_grandchild(
            "no-tree",
            "sleep 60 & echo $! > \"$PID_FILE\"; read _ || exit 0",
        )
        .await;
        drop(child.stdin.take());
        ServerProcess::new(child)
            .with_grace(Duration::from_millis(100))
            .with_process_tree_cleanup(false)
            .shutdown()
            .await;
        let still_alive = rustix::process::test_kill_process(grandchild).is_ok();
        let _ = rustix::process::kill_process(grandchild, rustix::process::Signal::KILL);
        assert!(
            still_alive,
            "grandchild should not be signalled when process_tree_cleanup is false"
        );
    }
}
