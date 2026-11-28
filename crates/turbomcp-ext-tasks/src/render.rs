//! A [`TaskSnapshot`] from the task backend, in the extension's wire shapes.
//! Kept out of [`wire`](crate::wire) so the wire types stay free of server
//! types for a client to use.

use turbomcp_server::{TaskSnapshot, TaskStatus};

use crate::wire::{DetailedTask, Task};

pub(crate) fn task(snapshot: &TaskSnapshot) -> Task {
    Task {
        task_id: snapshot.task_id.clone(),
        status: snapshot.status,
        status_message: snapshot.status_message.clone(),
        created_at: snapshot.created_at.clone(),
        last_updated_at: snapshot.last_updated_at.clone(),
        ttl_ms: snapshot.ttl_ms,
        poll_interval_ms: snapshot.poll_interval_ms,
    }
}

/// The `tasks/get` result: the task, with what its status calls for inlined
/// (every outstanding input request while `input_required`, the result once
/// `completed`, the error once `failed`).
pub(crate) fn detailed(snapshot: TaskSnapshot) -> DetailedTask {
    let mut detailed = DetailedTask::new(task(&snapshot));
    match (snapshot.status, snapshot.outcome) {
        (TaskStatus::InputRequired, _) => {
            detailed.input_requests = Some(snapshot.input_requests);
        }
        (TaskStatus::Completed, Some(Ok(result))) => {
            detailed.result = Some(result);
        }
        (TaskStatus::Failed, Some(Err(error))) => {
            detailed.error = serde_json::to_value(error).ok();
        }
        // A shared `TaskBackend` serving `2025-11-25` too can store a
        // `FailedResult` (`status == Failed`, `outcome == Ok(result)`).
        // SEP-2663 reserves `result` for `completed` and `error` for `failed`,
        // so project it to a valid JSON-RPC error object here.
        (TaskStatus::Failed, Some(Ok(_))) => {
            let err = turbomcp_core::JsonRpcError {
                code: turbomcp_core::codes::INTERNAL_ERROR,
                message: snapshot
                    .status_message
                    .unwrap_or_else(|| "the task failed".to_owned()),
                data: None,
            };
            detailed.error = serde_json::to_value(err).ok();
        }
        _ => {}
    }
    detailed
}
