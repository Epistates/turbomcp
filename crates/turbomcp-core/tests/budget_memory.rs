//! The schema budget check must cost little memory whatever schema it is
//! given: it runs on schemas a peer sends, before anything compiles them.
//!
//! Its own binary, with an allocator that records the peak, so no other
//! test's allocations land in the measurement.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Map, Value, json};
use turbomcp_core::budget::schema_within_budget;

struct Peak;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to `System` unchanged; the counters only
// observe sizes.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract for `alloc` is passed on as is.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract for `dealloc` is passed on as is.
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Peak = Peak;

/// What checking `schema` allocates at its peak, above what was live before.
fn peak_while_checking(schema: &Value) -> (bool, usize) {
    let before = CURRENT.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let within = schema_within_budget(schema);
    (within, PEAK.load(Ordering::Relaxed) - before)
}

const LIMIT: usize = 64 * 1024 * 1024;

#[test]
fn checking_a_schema_never_copies_its_base_uri_per_value() {
    // A long `$id` above a wide array: each element once took its own copy
    // of the 250 KB base, about 5 GB for a 270 KB schema.
    let wide = json!({
        "$id": format!("https://example.com/{}", "a".repeat(250_000)),
        "items": vec![0; 19_990],
    });
    let (within, peak) = peak_while_checking(&wide);
    assert!(within, "a wide schema with no references is within budget");
    assert!(peak < LIMIT, "checking a wide schema took {peak} bytes");

    // Thousands of anchors under one long `$id`: each anchor's key once
    // carried its own copy of the base.
    let mut defs = Map::new();
    for i in 0..5_000 {
        defs.insert(format!("d{i}"), json!({ "$anchor": "a" }));
    }
    let anchored = json!({
        "$id": format!("https://example.com/{}", "b".repeat(150_000)),
        "$defs": defs,
    });
    let (within, peak) = peak_while_checking(&anchored);
    assert!(within, "anchors with no references are within budget");
    assert!(
        peak < LIMIT,
        "checking an anchored schema took {peak} bytes"
    );

    // Thousands of relative `$id`s under one long one: each resolves to the
    // long base plus its own few bytes, so resolving them all is refused.
    let mut defs = Map::new();
    for i in 0..5_000 {
        defs.insert(format!("d{i}"), json!({ "$id": "c" }));
    }
    let nested = json!({
        "$id": format!("https://example.com/{}/", "p".repeat(150_000)),
        "$defs": defs,
    });
    let (within, peak) = peak_while_checking(&nested);
    assert!(!within, "gigabytes of resolved ids are over budget");
    assert!(peak < LIMIT, "checking nested ids took {peak} bytes");
}
