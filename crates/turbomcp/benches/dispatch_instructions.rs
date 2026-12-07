//! Instruction counts for the dispatch hot path, under Valgrind's Callgrind
//! (through `gungraun`): the regression gate behind the wall-clock `dispatch`
//! bench.
//!
//! Wall-clock numbers move with the machine and its load, so CI can't hold a
//! change to them. Instruction counts don't: the same binary on the same
//! input executes nearly the same instructions. Each benchmark runs once,
//! measuring only the dispatch of a run of identical requests through a built,
//! warmed server (the server, runtime and first-call caches are set up outside
//! the measurement), plus the codec on the same frame.
//!
//! The budget: a change that raises a benchmark's instruction count by more
//! than 5% over the baseline it is compared with fails the run (exit code 3).
//! CI measures the base revision first and compares the change with it:
//!
//! ```text
//! just bench-instructions          # Linux with valgrind and gungraun-runner
//! ```
//!
//! Linux only, since Valgrind is; elsewhere the bench builds and says so.

#[cfg(target_os = "linux")]
mod linux {
    use std::hint::black_box;

    use bytes::Bytes;
    use gungraun::{
        Callgrind, EventKind, LibraryBenchmarkConfig, library_benchmark, library_benchmark_group,
    };
    use tokio::runtime::Runtime;
    use tower::{Service, ServiceExt};
    use turbomcp::{Codec, JsonRpcMessage, McpRequest, SerdeJsonCodec, VersionDispatcher};

    use crate::support::{BenchServer, bearer_identity, tools_call, wide_call};

    /// The most a benchmark's instruction count may rise over its baseline,
    /// in percent.
    pub const BUDGET_PERCENT: f64 = 5.0;

    pub fn config() -> LibraryBenchmarkConfig {
        let mut config = LibraryBenchmarkConfig::default();
        config.tool(Callgrind::default().soft_limits([(EventKind::Ir, BUDGET_PERCENT)]));
        config
    }

    /// How many identical requests one benchmark dispatches. The hash maps a
    /// dispatch builds are seeded at random, which moves a single call's count
    /// by up to about 3% between runs; over this many calls that averages out
    /// well inside the budget.
    const CALLS: usize = 16;

    /// A built server, its runtime, and the requests to dispatch, with one
    /// identical request dispatched already so lazily built state (schema
    /// validators, caches) is not charged to the measured calls.
    pub struct Dispatch {
        runtime: Runtime,
        server: VersionDispatcher<BenchServer>,
        requests: Vec<McpRequest>,
    }

    fn dispatch_of(request: impl Fn() -> McpRequest) -> Dispatch {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let server = BenchServer.into_server().build();
        let warm = runtime.block_on(server.clone().oneshot(request()));
        assert!(
            matches!(warm, Ok(Some(JsonRpcMessage::Response(ref r))) if r.error.is_none()),
            "the warm-up call failed: {warm:?}"
        );
        Dispatch {
            runtime,
            server,
            requests: (0..CALLS).map(|_| request()).collect(),
        }
    }

    fn plain() -> Dispatch {
        dispatch_of(|| tools_call().into())
    }

    fn authenticated() -> Dispatch {
        let identity = bearer_identity();
        dispatch_of(move || {
            let mut request = McpRequest::from(tools_call());
            request.extensions.insert(identity.clone());
            request
        })
    }

    fn wide_schema() -> Dispatch {
        dispatch_of(|| wide_call().into())
    }

    /// What [`dispatch`] hands back, so that dropping it happens outside the
    /// measurement.
    type Dispatched = (
        Runtime,
        VersionDispatcher<BenchServer>,
        Vec<Option<JsonRpcMessage>>,
    );

    /// Dispatch the requests one after another.
    ///
    /// Outside the benchmark function on purpose: Callgrind collects inside
    /// the functions under gungraun's wrapper module, and entering another
    /// one (such as an `async` block's poll function written in the benchmark
    /// itself) switches collection off again.
    #[inline(never)]
    fn dispatch_all(input: Dispatch) -> Dispatched {
        let Dispatch {
            runtime,
            mut server,
            requests,
        } = input;
        let mut responses = Vec::with_capacity(requests.len());
        runtime.block_on(async {
            for request in requests {
                let response = server
                    .ready()
                    .await
                    .expect("ready")
                    .call(black_box(request))
                    .await
                    .expect("dispatch");
                responses.push(black_box(response));
            }
        });
        (runtime, server, responses)
    }

    // `CALLS` `tools/call`s through the server, one after another.
    #[library_benchmark]
    #[bench::tools_call(setup = plain)]
    #[bench::tools_call_authenticated(setup = authenticated)]
    #[bench::tools_call_wide_schema(setup = wide_schema)]
    fn dispatch(input: Dispatch) -> Dispatched {
        dispatch_all(black_box(input))
    }

    fn frame() -> JsonRpcMessage {
        tools_call().into()
    }

    fn bytes() -> Bytes {
        SerdeJsonCodec.encode(&frame()).expect("encode")
    }

    #[library_benchmark]
    #[bench::tools_call(setup = frame)]
    fn encode(frame: JsonRpcMessage) -> (JsonRpcMessage, Bytes) {
        let bytes = SerdeJsonCodec.encode(black_box(&frame)).expect("encode");
        (frame, black_box(bytes))
    }

    #[library_benchmark]
    #[bench::tools_call(setup = bytes)]
    fn decode(bytes: Bytes) -> (Bytes, JsonRpcMessage) {
        let message: JsonRpcMessage = SerdeJsonCodec.decode(black_box(&bytes)).expect("decode");
        (bytes, black_box(message))
    }

    library_benchmark_group!(name = server, benchmarks = [dispatch]);
    library_benchmark_group!(name = codec, benchmarks = [encode, decode]);
}

#[cfg(target_os = "linux")]
#[allow(
    dead_code,
    reason = "shared with the wall-clock `dispatch` bench, which measures more of it"
)]
mod support;

#[cfg(target_os = "linux")]
use gungraun::main;
#[cfg(target_os = "linux")]
use linux::{codec, server};

#[cfg(target_os = "linux")]
main!(
    config = linux::config(),
    library_benchmark_groups = [server, codec]
);

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("dispatch_instructions counts instructions under Valgrind, which needs Linux");
}
