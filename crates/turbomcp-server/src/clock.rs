//! A call's time limit, stopped while the call waits on its client.
//!
//! On the `2025-*` wires an elicitation, a sampling request or a roots
//! request inside a tool call is an inline request on the session, and the
//! person answering it is waiting time inside the call. A flat wall clock
//! cancelled the call under them: with a 30 s limit and a form that took a
//! minute to fill in, the answer arrived for a call that no longer existed.
//! [`ServerBuilder::with_call_timeout`](crate::ServerBuilder::with_call_timeout)
//! bounds the handler's own work, so the clock stops while an inline request
//! is out and starts again when its answer (or its own timeout) comes back.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

/// How much of a call's limit is left. Cloned into the request's extensions,
/// where the inline-request path finds it.
#[derive(Clone, Debug)]
pub(crate) struct CallClock(Arc<watch::Sender<Left>>);

/// The limit left when the clock last stopped, and since when it has run
/// again (`None` while any inline request is out).
#[derive(Debug)]
struct Left {
    left: Duration,
    running_since: Option<Instant>,
    waiting: usize,
}

impl CallClock {
    /// A clock with `limit` to run, running from now.
    pub(crate) fn start(limit: Duration) -> Self {
        Self(Arc::new(watch::Sender::new(Left {
            left: limit,
            running_since: Some(Instant::now()),
            waiting: 0,
        })))
    }

    /// Stop the clock until the returned guard drops: the call is waiting
    /// on its client. Nested waits stop it once.
    pub(crate) fn stop(&self) -> Stopped {
        self.0.send_modify(|state| {
            if let Some(since) = state.running_since.take() {
                state.left = state.left.saturating_sub(since.elapsed());
            }
            state.waiting += 1;
        });
        Stopped(self.clone())
    }

    /// Resolves once the call has run for its whole limit, not counting
    /// the time the clock was stopped.
    pub(crate) async fn run_out(&self) {
        let mut changes = self.0.subscribe();
        loop {
            let deadline = {
                let state = changes.borrow_and_update();
                state.running_since.map(|since| since + state.left)
            };
            match deadline {
                Some(deadline) => {
                    tokio::select! {
                        () = tokio::time::sleep_until(deadline) => return,
                        changed = changes.changed() => {
                            if changed.is_err() {
                                tokio::time::sleep_until(deadline).await;
                                return;
                            }
                        }
                    }
                }
                None => {
                    if changes.changed().await.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
        }
    }
}

/// Starts its [`CallClock`] again when dropped, once no other wait holds it.
#[must_use = "the clock starts again when this is dropped"]
pub(crate) struct Stopped(CallClock);

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.0.send_modify(|state| {
            state.waiting = state.waiting.saturating_sub(1);
            if state.waiting == 0 {
                state.running_since = Some(Instant::now());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn time_stopped_does_not_count() {
        let clock = CallClock::start(Duration::from_millis(100));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let stopped = clock.stop();
        let nested = clock.stop();
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(stopped);
        // Still stopped: the other wait holds it.
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(nested);
        let started = Instant::now();
        clock.run_out().await;
        let ran = started.elapsed();
        assert!(
            ran >= Duration::from_millis(40) && ran < Duration::from_millis(41),
            "{ran:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_while_running_out_pushes_the_deadline_back() {
        let clock = CallClock::start(Duration::from_millis(100));
        let waiter = tokio::spawn({
            let clock = clock.clone();
            async move {
                clock.run_out().await;
                Instant::now()
            }
        });
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stopped = clock.stop();
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(stopped);
        let ended = waiter.await.unwrap();
        assert_eq!(ended - started, Duration::from_millis(600));
    }
}
