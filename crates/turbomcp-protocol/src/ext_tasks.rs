//! Tasks extension wire types (SEP-2663, `io.modelcontextprotocol/tasks`).
//!
//! Shared between the server extension (`turbomcp-ext-tasks`) and the client
//! (`turbomcp-client`) so both sides speak the exact same typed structs.
//! Field renames follow the spec's `camelCase`; status strings are the spec's
//! lowercase/`snake_case` set.

use alloc::borrow::ToOwned;
use alloc::string::String;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The Tasks extension's identifier (SEP-2663).
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/tasks";
/// `resultType: "task"` — marks a [`CreateTaskResult`] (SEP-2663 §Polymorphic
/// Results).
pub const RESULT_TYPE_TASK: &str = "task";
/// `resultType: "complete"` — the standard result shape for `tasks/get`,
/// `tasks/update`, and `tasks/cancel`.
pub const RESULT_TYPE_COMPLETE: &str = "complete";

pub use crate::neutral::TaskStatus;

/// Operational metadata about ongoing work (SEP-2663 §Tasks). The base shape
/// shared by [`CreateTaskResult`] and [`DetailedTask`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Task {
    /// Stable identifier for this task.
    #[serde(rename = "taskId")]
    pub task_id: String,
    /// Current status.
    pub status: TaskStatus,
    /// Optional human-facing message describing the current state.
    #[serde(
        rename = "statusMessage",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub status_message: Option<String>,
    /// ISO 8601 creation timestamp.
    #[serde(rename = "createdAt")]
    pub created_at: String,
    /// ISO 8601 last-update timestamp.
    #[serde(rename = "lastUpdatedAt")]
    pub last_updated_at: String,
    /// Time-to-live from creation in integer milliseconds; `null` for
    /// unlimited. Always present (possibly null), per spec.
    #[serde(
        rename = "ttlMs",
        deserialize_with = "crate::lenient::option_integer",
        default
    )]
    pub ttl_ms: Option<i64>,
    /// Suggested polling interval in integer milliseconds.
    #[serde(
        rename = "pollIntervalMs",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::lenient::option_integer",
        default
    )]
    pub poll_interval_ms: Option<i64>,
}

impl Task {
    /// A fresh `working` task with the given id and timestamps.
    #[must_use]
    pub fn working(task_id: impl Into<String>, created_at: impl Into<String>) -> Self {
        let created_at = created_at.into();
        Self {
            task_id: task_id.into(),
            status: TaskStatus::Working,
            status_message: None,
            last_updated_at: created_at.clone(),
            created_at,
            ttl_ms: None,
            poll_interval_ms: None,
        }
    }
}

/// `CreateTaskResult` (`resultType: "task"`): returned in lieu of the standard
/// result to indicate the request will be processed asynchronously (SEP-2663
/// §Task Creation).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CreateTaskResult {
    /// Always [`RESULT_TYPE_TASK`].
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// The seed task state (typically `working`).
    #[serde(flatten)]
    pub task: Task,
}

impl CreateTaskResult {
    /// Wrap `task` as a `resultType: "task"` create result.
    #[must_use]
    pub fn new(task: Task) -> Self {
        Self {
            result_type: RESULT_TYPE_TASK.to_owned(),
            task,
        }
    }
}

/// `GetTaskResult` / `notifications/tasks` payload (`DetailedTask`): the full
/// task state, with status-specific fields inlined (SEP-2663 §Task Polling).
/// The `resultType` is `"complete"` (the standard `tasks/get` result shape).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DetailedTask {
    /// Always [`RESULT_TYPE_COMPLETE`].
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// The base task metadata.
    #[serde(flatten)]
    pub task: Task,
    /// Outstanding server→client requests (present iff `input_required`).
    #[serde(
        rename = "inputRequests",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub input_requests: Option<Map<String, Value>>,
    /// The final result (present iff `completed`); shape matches the original
    /// request's result type (e.g. `CallToolResult`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub result: Option<Value>,
    /// The JSON-RPC error that caused failure (present iff `failed`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<Value>,
}

impl DetailedTask {
    /// Build a detailed view of `task` with no status-specific extras.
    #[must_use]
    pub fn new(task: Task) -> Self {
        Self {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
            task,
            input_requests: None,
            result: None,
            error: None,
        }
    }

    /// Attach a completed task's `result`.
    #[must_use]
    pub fn with_result(mut self, result: Value) -> Self {
        self.result = Some(result);
        self
    }

    /// Attach a failed task's `error`.
    #[must_use]
    pub fn with_error(mut self, error: Value) -> Self {
        self.error = Some(error);
        self
    }

    /// Attach an `input_required` task's outstanding `inputRequests`.
    #[must_use]
    pub fn with_input_requests(mut self, requests: Map<String, Value>) -> Self {
        self.input_requests = Some(requests);
        self
    }
}

/// `tasks/update` params: `inputResponses` for an `input_required` task
/// (SEP-2663 §Task Update Requests).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UpdateTaskParams {
    /// The task to update.
    #[serde(rename = "taskId")]
    pub task_id: String,
    /// Responses keyed by their outstanding `inputRequests` key. Required by
    /// SEP-2663: an update without it is malformed, not empty.
    #[serde(rename = "inputResponses")]
    pub input_responses: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// JSON Schema counts `60000.0` as the integer `60000`, and the task
    /// fields are read through `flatten`, which buffers each number first.
    #[test]
    fn task_durations_spelled_as_whole_floats_decode() {
        let fields = r#""taskId":"t","status":"working","createdAt":"c","lastUpdatedAt":"c","ttlMs":60000.0,"pollIntervalMs":500.0"#;
        let created: CreateTaskResult =
            serde_json::from_str(&alloc::format!(r#"{{"resultType":"task",{fields}}}"#)).unwrap();
        assert_eq!(created.task.ttl_ms, Some(60_000));
        assert_eq!(created.task.poll_interval_ms, Some(500));
        let detailed: DetailedTask =
            serde_json::from_str(&alloc::format!(r#"{{"resultType":"complete",{fields}}}"#))
                .unwrap();
        assert_eq!(detailed.task.ttl_ms, Some(60_000));
        assert_eq!(detailed.task.poll_interval_ms, Some(500));
    }

    #[test]
    fn a_null_ttl_is_unlimited_and_a_fraction_is_refused() {
        let task: Task = serde_json::from_str(
            r#"{"taskId":"t","status":"working","createdAt":"c","lastUpdatedAt":"c","ttlMs":null}"#,
        )
        .unwrap();
        assert_eq!(task.ttl_ms, None);
        assert_eq!(task.poll_interval_ms, None);
        assert!(
            serde_json::from_str::<Task>(
                r#"{"taskId":"t","status":"working","createdAt":"c","lastUpdatedAt":"c","ttlMs":1.5}"#,
            )
            .is_err()
        );
    }
}
