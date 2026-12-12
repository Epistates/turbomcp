# turbomcp-ext-events

The `io.modelcontextprotocol/events` extension for TurboMCP: event discovery,
poll delivery, push delivery, and signed webhook delivery.

The extension is defined for protocol revision `2026-07-28` and later. It is
outside the `4.0` GA promise while its conformance and interoperability gates
are completed.

## Resuming a push stream

The client buffers up to 128 items per subscription. If the reader falls
behind, it receives the buffered items followed by `EventStreamItem::Failed`
and the request is cancelled. Persist `stream.cursor()` after processing each
item successfully. Use that position when opening the next stream. An absent
cursor clears an earlier position. Check the next active notification for
replay truncation.

## Polling and validation

Omit `PollParams::max_events` for the default page size. Set it to
`Some(NonZeroUsize::MIN)` for one event. Zero is invalid on the wire.
The `schema-validation` feature also works without a server. Compile an
event descriptor once with `EventType::compile_schemas`, then reuse
`accepts_arguments` and `accepts_payload` on its compiled schemas.
