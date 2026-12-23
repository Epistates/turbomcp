# turbomcp-ext-events

The `io.modelcontextprotocol/events` extension for TurboMCP: event discovery,
poll delivery, push delivery, and signed webhook delivery.

The extension is defined for protocol revision `2026-07-28` and later. It is
outside the `4.0` GA promise while its conformance and interoperability gates
are completed.

## Push backpressure

Each server stream accepts up to 128 pending live occurrences and 4 MiB
of compact JSON by default. Set `EventsExtension::builder().with_push_buffer(count, bytes)`
to tune both limits. The count includes the occurrence being processed.
The server queues broadcasts before per-stream authorization, filtering and
transformation. A busy event type can therefore fill a selective subscriber's
queue even when few occurrences match.

Replay reads one event at a time from the shared emit ring. Live broadcasts
queue in order while replay runs. A transformed occurrence must fit the byte
limit. Poll-backed sources receive the item limit in `SourceRequest::max_events`
and must also keep each returned batch within the byte limit. The live
queue, replay work and transport buffers are separate. Source implementations
remain responsible for memory allocated inside hooks and polls.

On overflow or eviction of an unread replay event the server stops that
stream with `ResourceExhausted` (`-32025`). After activation it sends
`notifications/events/terminated`. If the peer cannot accept that notification
within one second, the original request fails with the error. Other streams
continue independently.

## Resuming a push stream

Enable the `client` feature to use `EventsClient`. On server-side overflow,
handle `EventStreamItem::Terminated` or a failed request and resume from
the last successfully processed cursor.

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
