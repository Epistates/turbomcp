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
    /// `SIGKILL`, each after the [`with_grace`](Self::with_grace). Close the client
    /// first; this waits for the exit either way.
    ///
    /// On Unix the sequence then runs again for anything the server left
    /// running in its process group, so a server that exits when its input
    /// closes doesn't leave what it started behind.
    pub async fn shutdown(mut self) {
        if !self.exits_within_grace().await {
            self.signal(Signal::Term);
            if !self.exits_within_grace().await {
                self.signal(Signal::Kill);
                let _ = self.child.wait().await;
            }
        }
        #[cfg(unix)]
        self.shut_down_the_rest().await;
    }

    async fn exits_within_grace(&mut self) -> bool {
        matches!(
            tokio::time::timeout(self.grace, self.child.wait()).await,
            Ok(Ok(_))
        )
    }

    /// `SIGTERM` what is left of the server's process group, then `SIGKILL`
    /// it after the grace. Runs straight after the server is reaped: the
    /// group's id can't be reused while anything is still in the group, and
    /// once nothing is, signalling it is refused.
    #[cfg(unix)]
    async fn shut_down_the_rest(&mut self) {
        const POLL: Duration = Duration::from_millis(20);
        let Some(group) = self.group.take() else {
            return;
        };
        if rustix::process::kill_process_group(group, rustix::process::Signal::TERM).is_err() {
            return;
        }
        let deadline = tokio::time::Instant::now() + self.grace;
        while tokio::time::Instant::now() < deadline {
            if rustix::process::test_kill_process_group(group).is_err() {
                return;
            }
            tokio::time::sleep(POLL).await;
        }
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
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

    /// Signal the process group on Unix (see the type docs); elsewhere there
    /// is only killing the process.
    fn signal(&mut self, signal: Signal) {
        #[cfg(unix)]
        if let Some(pid) = self.group {
            let signal = match signal {
                Signal::Term => rustix::process::Signal::TERM,
                Signal::Kill => rustix::process::Signal::KILL,
            };
            if rustix::process::kill_process_group(pid, signal).is_ok() {
                return;
            }
        }
        let _ = signal;
        let _ = self.child.start_kill();
    }
}

impl Drop for ServerProcess {
    /// Kill the server and its process group. The group is signalled before
    /// the server is reaped, while its id is still the group's.
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.start_kill();
        }
    }
}

#[derive(Clone, Copy)]
enum Signal {
    Term,
    Kill,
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
}
