//! [`CancellationToken`] — per-request cancellation, always present.
//!
//! Every in-flight request carries a fresh token. The dispatcher
//! triggers it when a matching `notifications/cancelled` arrives; the graceful
//! shutdown path cancels a parent that cascades to all children.
//!
//! On `std` this is a thin newtype over `tokio_util::sync::CancellationToken`
//! (hierarchical, awaitable via [`CancellationToken::cancelled`]). On
//! `no_std`/`wasm32` it uses a lightweight hierarchical atomic chain — pollable
//! (not awaitable), with the same unidirectional parent-to-child propagation
//! and [`DropGuard`] support.

#[cfg(feature = "std")]
pub use std_impl::{CancellationToken, DropGuard};

#[cfg(not(feature = "std"))]
pub use no_std_impl::{CancellationToken, DropGuard};

#[cfg(feature = "std")]
mod std_impl {
    /// Hierarchical, awaitable cancellation backed by `tokio-util`.
    #[derive(Clone, Debug, Default)]
    pub struct CancellationToken(tokio_util::sync::CancellationToken);

    impl CancellationToken {
        /// Create a new root token.
        #[must_use]
        pub fn new() -> Self {
            Self(tokio_util::sync::CancellationToken::new())
        }

        /// Create a child token that is cancelled when this token (or the
        /// child itself) is cancelled, but not vice versa.
        #[must_use]
        pub fn child_token(&self) -> Self {
            Self(self.0.child_token())
        }

        /// Cancel this token (and, transitively, its children).
        pub fn cancel(&self) {
            self.0.cancel();
        }

        /// Whether cancellation has been requested.
        #[must_use]
        pub fn is_cancelled(&self) -> bool {
            self.0.is_cancelled()
        }

        /// Resolve once the token is cancelled. Use in `tokio::select!`.
        #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
        pub async fn cancelled(&self) {
            self.0.cancelled().await;
        }

        /// Run `fut` until it finishes (`Some` of its output) or this token is
        /// cancelled (`None`, and `fut` is dropped).
        #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
        pub async fn run_until_cancelled<F: core::future::Future>(
            &self,
            fut: F,
        ) -> Option<F::Output> {
            self.0.run_until_cancelled(fut).await
        }

        /// A guard that cancels this token when it is dropped, unless it is
        /// [`disarm`](DropGuard::disarm)ed first.
        pub fn drop_guard(self) -> DropGuard {
            DropGuard(self.0.drop_guard())
        }
    }

    /// Cancels its token when dropped, unless [`disarm`](Self::disarm)ed. From
    /// [`CancellationToken::drop_guard`].
    #[derive(Debug)]
    #[must_use = "dropping the guard cancels its token at once"]
    pub struct DropGuard(tokio_util::sync::DropGuard);

    impl DropGuard {
        /// Keep the token uncancelled, and hand it back.
        pub fn disarm(self) -> CancellationToken {
            CancellationToken(self.0.disarm())
        }
    }
}

#[cfg(not(feature = "std"))]
mod no_std_impl {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug, Default)]
    struct Node {
        cancelled: AtomicBool,
        parent: Option<Arc<Node>>,
    }

    impl Drop for Node {
        fn drop(&mut self) {
            // Iteratively unlink parent pointers when this node is the last
            // owner so deep child chains cannot overflow the call stack.
            let mut next = self.parent.take();
            while let Some(arc) = next {
                next = Arc::into_inner(arc).and_then(|mut node| node.parent.take());
            }
        }
    }

    /// Hierarchical atomic-flag cancellation for `no_std`/`wasm32`. Pollable,
    /// not awaitable.
    #[derive(Clone, Debug, Default)]
    pub struct CancellationToken(Arc<Node>);

    impl CancellationToken {
        /// Create a new root token.
        #[must_use]
        pub fn new() -> Self {
            Self(Arc::new(Node::default()))
        }

        /// Create a child token that is cancelled when this token (or the
        /// child itself) is cancelled, but not vice versa.
        #[must_use]
        pub fn child_token(&self) -> Self {
            Self(Arc::new(Node {
                cancelled: AtomicBool::new(false),
                parent: Some(Arc::clone(&self.0)),
            }))
        }

        /// Cancel this token (and, transitively, its children).
        pub fn cancel(&self) {
            self.0.cancelled.store(true, Ordering::Release);
        }

        /// Whether cancellation has been requested on this token or any
        /// ancestor.
        #[must_use]
        pub fn is_cancelled(&self) -> bool {
            let mut cursor = Some(&self.0);
            while let Some(node) = cursor {
                if node.cancelled.load(Ordering::Acquire) {
                    return true;
                }
                cursor = node.parent.as_ref();
            }
            false
        }

        /// A guard that cancels this token when it is dropped, unless it is
        /// [`disarm`](DropGuard::disarm)ed first.
        pub fn drop_guard(self) -> DropGuard {
            DropGuard(Some(self))
        }
    }

    /// Cancels its token when dropped, unless [`disarm`](Self::disarm)ed. From
    /// [`CancellationToken::drop_guard`].
    #[derive(Debug)]
    #[must_use = "dropping the guard cancels its token at once"]
    pub struct DropGuard(Option<CancellationToken>);

    impl DropGuard {
        /// Keep the token uncancelled, and hand it back.
        pub fn disarm(mut self) -> CancellationToken {
            self.0.take().unwrap_or_default()
        }
    }

    impl Drop for DropGuard {
        fn drop(&mut self) {
            if let Some(token) = &self.0 {
                token.cancel();
            }
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::CancellationToken;

    #[test]
    fn child_cancels_with_parent_but_not_reverse() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        assert!(!child.is_cancelled());
        parent.cancel();
        assert!(child.is_cancelled());

        let parent2 = CancellationToken::new();
        let child2 = parent2.child_token();
        child2.cancel();
        assert!(!parent2.is_cancelled());
    }
}

// Runs under `cargo test -p turbomcp-core --no-default-features`.
#[cfg(all(test, not(feature = "std")))]
mod no_std_tests {
    use super::CancellationToken;

    #[test]
    fn no_std_token_is_hierarchical_and_supports_drop_guard() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        assert!(!parent.is_cancelled() && !child.is_cancelled());
        parent.cancel();
        assert!(child.is_cancelled());

        let parent2 = CancellationToken::new();
        let child2 = parent2.child_token();
        child2.cancel();
        assert!(!parent2.is_cancelled());

        let guarded = CancellationToken::new();
        {
            let _g = guarded.clone().drop_guard();
            assert!(!guarded.is_cancelled());
        }
        assert!(guarded.is_cancelled());

        let disarmed = CancellationToken::new();
        let guard = disarmed.clone().drop_guard();
        let _ = guard.disarm();
        assert!(!disarmed.is_cancelled());
    }
}
