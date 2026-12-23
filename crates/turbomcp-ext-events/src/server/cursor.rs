//! Opaque, process-local cursors and the bounded emit-only ring.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::wire::EventOccurrence;

const CURSOR_PREFIX: &str = "e1.";
const CURSOR_BYTES: usize = 1 + 8 + 8 + 4;

/// Why a cursor could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorError {
    /// Not a cursor this extension issued for this event type.
    Malformed,
    /// Issued by an earlier process (or before a buffer reset).
    Stale,
}

/// The position encoded in a cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cursor {
    epoch: u64,
    seq: u64,
    name: [u8; 4],
}

impl Cursor {
    /// Encode a cursor for `name` at `seq`.
    pub(crate) fn encode(epoch: u64, name: &str, seq: u64) -> String {
        let mut bytes = [0u8; CURSOR_BYTES];
        bytes[0] = 1;
        bytes[1..9].copy_from_slice(&epoch.to_be_bytes());
        bytes[9..17].copy_from_slice(&seq.to_be_bytes());
        bytes[17..].copy_from_slice(&name_fingerprint(name));
        format!("{CURSOR_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes))
    }

    /// Decode and validate a cursor for `name`.
    pub(crate) fn decode(raw: &str, epoch: u64, name: &str) -> Result<u64, CursorError> {
        let payload = raw
            .strip_prefix(CURSOR_PREFIX)
            .ok_or(CursorError::Malformed)?;
        let bytes = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| CursorError::Malformed)?;
        if bytes.len() != CURSOR_BYTES || bytes[0] != 1 {
            return Err(CursorError::Malformed);
        }
        if bytes[17..] != name_fingerprint(name) {
            return Err(CursorError::Malformed);
        }
        let found_epoch = u64::from_be_bytes(bytes[1..9].try_into().expect("8 bytes"));
        if found_epoch != epoch {
            return Err(CursorError::Stale);
        }
        Ok(u64::from_be_bytes(
            bytes[9..17].try_into().expect("8 bytes"),
        ))
    }
}

fn name_fingerprint(name: &str) -> [u8; 4] {
    let digest = Sha256::digest(name.as_bytes());
    [digest[0], digest[1], digest[2], digest[3]]
}

/// One retained emit-only occurrence.
#[derive(Clone)]
struct Entry {
    seq: u64,
    at: Instant,
    event: Arc<EventOccurrence>,
}

/// What a ring read produced.
#[derive(Clone, Debug, Default)]
pub(crate) struct RingRead {
    pub(crate) events: Vec<(u64, EventOccurrence)>,
    pub(crate) cursor: Option<String>,
    pub(crate) truncated: bool,
    pub(crate) has_more: bool,
}

/// A bounded, process-local window of emitted events for one event type.
#[derive(Clone)]
pub(crate) struct Ring {
    epoch: u64,
    name: String,
    next_seq: u64,
    entries: VecDeque<Entry>,
    max_events: usize,
    max_age: Option<Duration>,
}

impl Ring {
    pub(crate) fn new(
        epoch: u64,
        name: impl Into<String>,
        max_events: usize,
        max_age: Option<Duration>,
    ) -> Self {
        Self {
            epoch,
            name: name.into(),
            next_seq: 0,
            entries: VecDeque::new(),
            max_events: max_events.max(1),
            max_age,
        }
    }

    pub(crate) fn current_cursor(&self) -> String {
        Cursor::encode(self.epoch, &self.name, self.next_seq)
    }

    /// Append an occurrence and return its sequence.
    pub(crate) fn append(&mut self, event: EventOccurrence) -> u64 {
        self.purge();
        self.next_seq = self.next_seq.saturating_add(1);
        let seq = self.next_seq;
        self.entries.push_back(Entry {
            seq,
            at: Instant::now(),
            event: Arc::new(event),
        });
        while self.entries.len() > self.max_events {
            self.entries.pop_front();
        }
        seq
    }

    // A push replay pins two sequence numbers, never the entire retained
    // window. New emits after end are already in the live delivery queue.
    pub(super) fn push_window(
        &mut self,
        cursor: Option<&str>,
        max_age_ms: Option<u64>,
    ) -> Result<PushWindow, CursorError> {
        let (after, mut truncated) = self.start_after(cursor)?;
        let floor = age_floor(max_age_ms);
        if floor.is_some()
            && self
                .entries
                .iter()
                .any(|e| e.seq > after && e.before(floor))
        {
            truncated = true;
        }
        Ok(PushWindow {
            after,
            end: self.next_seq,
            floor,
            cursor: Cursor::encode(self.epoch, &self.name, after),
            truncated,
        })
    }

    fn start_after(&mut self, cursor: Option<&str>) -> Result<(u64, bool), CursorError> {
        self.purge();
        let Some(raw) = cursor else {
            return Ok((self.next_seq, false));
        };
        let seq = match Cursor::decode(raw, self.epoch, &self.name) {
            Ok(seq) if seq <= self.next_seq => seq,
            Ok(_) | Err(CursorError::Stale) => return Ok((self.next_seq, true)),
            Err(CursorError::Malformed) => return Err(CursorError::Malformed),
        };
        let floor = self
            .entries
            .front()
            .map_or(self.next_seq, |e| e.seq.saturating_sub(1));
        Ok((seq.max(floor), seq < floor))
    }

    /// Read after `cursor`. `None` bootstraps at "now" with no events.
    pub(crate) fn read(
        &mut self,
        cursor: Option<&str>,
        max_age_ms: Option<u64>,
        max_events: Option<std::num::NonZeroUsize>,
    ) -> Result<RingRead, CursorError> {
        let (seq, mut truncated) = self.start_after(cursor)?;
        let floor = age_floor(max_age_ms);

        let cap = max_events.map_or(usize::MAX, std::num::NonZeroUsize::get);
        let mut has_more = false;
        let mut selected = Vec::new();
        // Sequence numbers are contiguous and start_after clamps to retention.
        let remaining = (self.next_seq - seq) as usize;
        for entry in self.entries.range(self.entries.len() - remaining..) {
            if entry.before(floor) {
                truncated = true;
                continue;
            }
            if selected.len() == cap {
                has_more = true;
                break;
            }
            selected.push((entry.seq, (*entry.event).clone()));
        }

        let cursor = if has_more {
            // A positive page limit guarantees a last delivered entry.
            let seq = selected.last().expect("a full page").0;
            Cursor::encode(self.epoch, &self.name, seq)
        } else {
            self.current_cursor()
        };
        Ok(RingRead {
            events: selected,
            cursor: Some(cursor),
            truncated,
            has_more,
        })
    }

    fn purge(&mut self) {
        let Some(max_age) = self.max_age else {
            return;
        };
        let now = Instant::now();
        while self
            .entries
            .front()
            .is_some_and(|entry| now.duration_since(entry.at) > max_age)
        {
            self.entries.pop_front();
        }
    }
}

fn age_floor(max_age_ms: Option<u64>) -> Option<OffsetDateTime> {
    max_age_ms.and_then(|ms| {
        let ms = i64::try_from(ms).unwrap_or(i64::MAX);
        OffsetDateTime::now_utc().checked_sub(time::Duration::milliseconds(ms))
    })
}

impl Entry {
    fn before(&self, floor: Option<OffsetDateTime>) -> bool {
        floor.is_some_and(|floor| {
            OffsetDateTime::parse(&self.event.timestamp, &Rfc3339).is_ok_and(|at| at < floor)
        })
    }
}

pub(super) struct PushWindow {
    after: u64,
    end: u64,
    floor: Option<OffsetDateTime>,
    pub cursor: String,
    pub truncated: bool,
}

impl PushWindow {
    // Failure means retention overtook an in-progress replay. The stream
    // must stop before advancing to any newer live cursor.
    pub fn next(
        &mut self,
        ring: &Ring,
    ) -> Result<Option<(u64, Arc<EventOccurrence>)>, CursorError> {
        while self.after < self.end {
            self.after += 1;
            let first = ring.entries.front().ok_or(CursorError::Stale)?.seq;
            let offset = self.after.checked_sub(first).ok_or(CursorError::Stale)?;
            let entry = ring
                .entries
                .get(offset as usize)
                .ok_or(CursorError::Stale)?;
            if !entry.before(self.floor) {
                return Ok(Some((entry.seq, Arc::clone(&entry.event))));
            }
        }
        Ok(None)
    }
}

/// RFC 3339 now.
pub(crate) fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

/// Canonical JSON for subscription identity.
pub(crate) fn canonical(value: &Value) -> Vec<u8> {
    serde_json_canonicalizer::to_vec(value).unwrap_or_else(|_| value.to_string().into_bytes())
}

/// Convert a canonical-JSON argument object to a `Value`.
pub(crate) fn arguments_value(arguments: &serde_json::Map<String, Value>) -> Value {
    Value::Object(arguments.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(id: &str) -> EventOccurrence {
        EventOccurrence {
            event_id: id.into(),
            name: "x".into(),
            timestamp: now_rfc3339(),
            data: json!({}),
            cursor: None,
            meta: None,
        }
    }

    #[test]
    fn bootstrap_returns_no_events_and_a_fresh_cursor() {
        let mut ring = Ring::new(7, "x", 10, None);
        let first = ring.read(None, None, None).unwrap();
        assert!(first.events.is_empty());
        assert!(first.cursor.is_some());
        ring.append(event("a"));
        let next = ring.read(first.cursor.as_deref(), None, None).unwrap();
        assert_eq!(next.events.len(), 1);
        assert!(!next.truncated);
    }

    #[test]
    fn a_cursor_from_another_epoch_is_a_gap_not_an_error() {
        let mut ring = Ring::new(7, "x", 10, None);
        let stale = Cursor::encode(6, "x", 0);
        let read = ring.read(Some(&stale), None, None).unwrap();
        assert!(read.truncated);
        assert!(read.events.is_empty());
        assert!(read.cursor.is_some());
    }

    #[test]
    fn max_events_returns_an_intermediate_cursor() {
        let mut ring = Ring::new(7, "x", 10, None);
        for id in ["a", "b", "c"] {
            ring.append(event(id));
        }
        let start = Cursor::encode(7, "x", 0);
        let page = ring
            .read(Some(&start), None, std::num::NonZeroUsize::new(2))
            .unwrap();
        assert_eq!(page.events.len(), 2);
        assert!(page.has_more);
        let rest = ring
            .read(page.cursor.as_deref(), None, std::num::NonZeroUsize::new(2))
            .unwrap();
        assert_eq!(rest.events.len(), 1);
        assert!(!rest.has_more);
    }

    #[test]
    fn push_replay_never_advances_past_evicted_or_unread_items() {
        let mut ring = Ring::new(7, "x", 2, None);
        let start = ring.current_cursor();
        for id in ["a", "b", "c"] {
            ring.append(event(id));
        }
        let mut replay = ring.push_window(Some(&start), None).unwrap();
        assert!(replay.truncated);
        // The initial cursor precedes b, not the end of the batch.
        assert_eq!(replay.cursor, Cursor::encode(7, "x", 1));
        assert_eq!(replay.next(&ring).unwrap().unwrap().1.event_id, "b");
        ring.append(event("d"));
        ring.append(event("e"));
        assert!(matches!(replay.next(&ring), Err(CursorError::Stale)));
    }

    #[test]
    fn retention_loss_is_truncated() {
        let mut ring = Ring::new(7, "x", 2, None);
        for id in ["a", "b", "c"] {
            ring.append(event(id));
        }
        let start = Cursor::encode(7, "x", 0);
        let read = ring.read(Some(&start), None, None).unwrap();
        assert!(read.truncated);
        assert_eq!(read.events.len(), 2);
    }
}
