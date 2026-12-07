//! `init_otlp` in an application that set up the `log` crate first.
//!
//! With `tracing-subscriber`'s `tracing-log` feature on (feature unification
//! turns it on in most applications), installing the subscriber also bridges
//! `log`, which fails when a `log` logger is already set, after the subscriber
//! itself was installed. `init_otlp` took that for "a subscriber is already
//! installed", shut its exporters down and returned an error, leaving its own
//! subscriber installed over a dead pipeline. Its own process: the install is
//! global.

#![cfg(feature = "otlp")]

use turbomcp_telemetry::{OtlpConfig, init_otlp};

struct Quiet;

impl log::Log for Quiet {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        false
    }
    fn log(&self, _: &log::Record<'_>) {}
    fn flush(&self) {}
}

static QUIET: Quiet = Quiet;

#[tokio::test]
async fn an_application_that_set_up_log_first_still_gets_its_pipeline() {
    log::set_logger(&QUIET).expect("the first logger");
    let installed = init_otlp(OtlpConfig::new("log-first").with_endpoint("http://127.0.0.1:4318"));
    assert!(installed.is_ok(), "{:?}", installed.err());
}
