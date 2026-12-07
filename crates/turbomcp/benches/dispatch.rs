//! Self-baseline microbenchmarks for the v4 hot path — a regression harness and
//! the evidence behind "performance as a feature".
//!
//! - `dispatch/tools_call`: one `tools/call` driven through the built
//!   `VersionDispatcher` (the modern draft path): argument deserialization +
//!   schema-validated invocation + neutral→wire conversion + response assembly.
//!   This is the per-request server cost, minus transport framing.
//! - `codec/encode` + `codec/decode`: `SerdeJsonCodec` throughput on a
//!   representative `tools/call` frame — the framing cost the dispatch bench
//!   excludes.
//!
//! Run with `cargo bench -p turbomcp --bench dispatch`.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use tower::{Service, ServiceExt};
use turbomcp::{
    Codec, Composite, Implementation, JsonRpcMessage, LegacySessionAdapter, ObservedHeaders,
    SerdeJsonCodec,
};

mod support;
use support::{
    BenchServer, GenericBench, bearer_identity, legacy_initialize, legacy_tools_call, tools_call,
    wide_call, wide_call_named,
};

fn bench_dispatch(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let svc = BenchServer.into_server().build();

    let fixture = rt.block_on(async {
        svc.clone()
            .oneshot(tools_call().into())
            .await
            .expect("fixture dispatch")
    });
    assert!(matches!(fixture, Some(JsonRpcMessage::Response(ref r))
        if r.error.is_none() && r.result.as_ref().is_some_and(|v| v["content"][0]["text"] == "42")));

    c.bench_function("dispatch/tools_call", |b| {
        b.to_async(&rt).iter(|| {
            let mut svc = svc.clone();
            async move {
                let resp = svc
                    .ready()
                    .await
                    .expect("ready")
                    .call(black_box(tools_call()).into())
                    .await
                    .expect("dispatch");
                black_box(resp);
            }
        });
    });
}

/// The same call from an authenticated caller: a bearer identity with a
/// realistic claim set (a few KB of JWT body), which every per-request
/// context clone used to copy.
fn bench_dispatch_authenticated(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let svc = BenchServer.into_server().build();
    let identity = bearer_identity();
    c.bench_function("dispatch/tools_call_authenticated", |b| {
        b.to_async(&rt).iter(|| {
            let mut svc = svc.clone();
            let identity = identity.clone();
            async move {
                let mut request = turbomcp::McpRequest::from(black_box(tools_call()));
                request.extensions.insert(identity);
                let resp = svc
                    .ready()
                    .await
                    .expect("ready")
                    .call(request)
                    .await
                    .expect("dispatch");
                black_box(resp);
            }
        });
    });
}

/// A call to a tool with a large input schema: what the per-call lookup,
/// clone and validation cost grows with.
fn bench_dispatch_wide(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let svc = BenchServer.into_server().build();
    c.bench_function("dispatch/tools_call_wide_schema", |b| {
        b.to_async(&rt).iter(|| {
            let mut svc = svc.clone();
            async move {
                let resp = svc
                    .ready()
                    .await
                    .expect("ready")
                    .call(black_box(wide_call()).into())
                    .await
                    .expect("dispatch");
                black_box(resp);
            }
        });
    });
}

/// The wide call as Streamable HTTP delivers it: with the `Mcp-Param-*`
/// headers it saw (none, as for most tools), which turns on the check that
/// they mirror the arguments.
fn bench_dispatch_wide_http(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let svc = BenchServer.into_server().build();
    c.bench_function("dispatch/tools_call_wide_http", |b| {
        b.to_async(&rt).iter(|| {
            let mut svc = svc.clone();
            async move {
                let mut request = turbomcp::McpRequest::from(black_box(wide_call()));
                request
                    .extensions
                    .insert(ObservedHeaders(Default::default()));
                let resp = svc
                    .ready()
                    .await
                    .expect("ready")
                    .call(request)
                    .await
                    .expect("dispatch");
                black_box(resp);
            }
        });
    });
}

/// A call on a `2025-11-25` session, whose client said what it is and what
/// it can do once, at `initialize`, and each request reads back.
fn bench_dispatch_legacy(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let svc = LegacySessionAdapter::new(BenchServer.into_server().build());
    rt.block_on(async {
        let mut svc = svc.clone();
        let init = svc
            .ready()
            .await
            .expect("ready")
            .call(legacy_initialize().into())
            .await
            .expect("initialize");
        assert!(matches!(init, Some(JsonRpcMessage::Response(ref r)) if r.error.is_none()));
        let initialized = turbomcp::JsonRpcNotification::new("notifications/initialized", None);
        svc.ready()
            .await
            .expect("ready")
            .call(JsonRpcMessage::from(initialized).into())
            .await
            .expect("initialized");
        let call = svc
            .ready()
            .await
            .expect("ready")
            .call(legacy_tools_call().into())
            .await
            .expect("call");
        assert!(
            matches!(call, Some(JsonRpcMessage::Response(ref r)) if r.error.is_none()),
            "{call:?}"
        );
    });
    c.bench_function("dispatch/tools_call_legacy", |b| {
        b.to_async(&rt).iter(|| {
            let mut svc = svc.clone();
            async move {
                let resp = svc
                    .ready()
                    .await
                    .expect("ready")
                    .call(black_box(legacy_tools_call()).into())
                    .await
                    .expect("dispatch");
                black_box(resp);
            }
        });
    });
}

/// The wide call through a prefixed `Composite` mount, which renames the
/// tool it looks up, and into a server generic over a type, whose macro
/// can't keep its tools in a `static`: each call's tool should still be
/// the one whose compiled schema the validator cache holds.
fn bench_dispatch_wide_composed(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let mounted = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount("b", BenchServer.into_server())
        .expect("mount")
        .into_server()
        .build();
    let generic = GenericBench::<u8>::new().into_server().build();
    macro_rules! wide_through {
        ($label:literal, $svc:expr, $name:literal) => {{
            let svc = $svc;
            let fixture = rt.block_on(svc.clone().oneshot(wide_call_named($name).into()));
            assert!(
                matches!(fixture, Ok(Some(JsonRpcMessage::Response(ref r))) if r.error.is_none()),
                "{}: {fixture:?}",
                $label
            );
            c.bench_function($label, |b| {
                b.to_async(&rt).iter(|| {
                    let mut svc = svc.clone();
                    async move {
                        let resp = svc
                            .ready()
                            .await
                            .expect("ready")
                            .call(black_box(wide_call_named($name)).into())
                            .await
                            .expect("dispatch");
                        black_box(resp);
                    }
                });
            });
        }};
    }
    wide_through!("dispatch/tools_call_wide_mounted", mounted, "b__wide");
    wide_through!("dispatch/tools_call_wide_generic", generic, "wide");
}

fn bench_codec(c: &mut Criterion) {
    let codec = SerdeJsonCodec;
    let frame: JsonRpcMessage = tools_call().into();
    let bytes = codec.encode(&frame).expect("encode");

    c.bench_function("codec/encode", |b| {
        b.iter(|| black_box(codec.encode(black_box(&frame)).expect("encode")));
    });
    c.bench_function("codec/decode", |b| {
        b.iter(|| {
            let msg: JsonRpcMessage = codec.decode(black_box(&bytes)).expect("decode");
            black_box(msg);
        });
    });
}

criterion_group!(
    benches,
    bench_dispatch,
    bench_dispatch_authenticated,
    bench_dispatch_wide,
    bench_dispatch_wide_composed,
    bench_dispatch_wide_http,
    bench_dispatch_legacy,
    bench_codec
);
criterion_main!(benches);
