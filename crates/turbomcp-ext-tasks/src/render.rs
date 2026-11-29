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
        // A shared `TaskBackend` serving `2025-11-25` too stores a tool that
        // answered `isError: true` as `failed` with that result
        // (`TaskOutcome::FailedResult`), as that revision asks. SEP-2663
        // keeps `failed` for JSON-RPC errors: a result, `isError` or not, is
        // `completed` with the result.
        (TaskStatus::Failed, Some(Ok(result))) => {
            detailed.task.status = TaskStatus::Completed;
            detailed.result = Some(result);
        }
        _ => {}
    }
    detailed
}
