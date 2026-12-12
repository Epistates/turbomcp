//! Additional constraints on 2026 extension frames.

use super::{LazyLock, Revision, Value};

static EVENTS: LazyLock<Revision> =
    LazyLock::new(|| Revision::load(include_str!("../schema/events-schema.json")));
static TASKS: LazyLock<Revision> =
    LazyLock::new(|| Revision::load(include_str!("../schema/tasks-schema.json")));
static SKILLS: LazyLock<Revision> = LazyLock::new(|| {
    Revision::load(include_str!(
        "../../turbomcp-ext-skills/tests/fixtures/schema.json"
    ))
});
static APPS: LazyLock<Revision> =
    LazyLock::new(|| Revision::load(include_str!("../schema/apps-schema.json")));

pub(super) fn violations(frame: &Value, answering: Option<&str>) -> Vec<String> {
    let result = frame.get("result");
    let method = frame["method"].as_str().or(answering).unwrap_or_default();
    if let Some(result) = result {
        let (field, def) = match method {
            "tools/list" => ("tools", "McpUiToolMeta"),
            "resources/list" => ("resources", "McpUiResourceMeta"),
            "resources/read" => ("contents", "McpUiResourceMeta"),
            _ => return result_errors(method, result),
        };
        return result[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.pointer("/_meta/ui"))
            .flat_map(|ui| APPS.violations(def, ui))
            .collect();
    }
    if frame.get("error").is_some() {
        return Vec::new();
    }
    let Some(schema) = extension(method) else {
        return Vec::new();
    };
    schema
        .requests
        .get(method)
        .or_else(|| schema.notifications.get(method))
        .map(|def| schema.violations(def, frame))
        .unwrap_or_default()
}

fn extension(method: &str) -> Option<&'static Revision> {
    match method {
        "tasks/get" | "tasks/cancel" | "tasks/update" | "notifications/tasks" => Some(&TASKS),
        "resources/directory/read" | "skills/get" | "skills/list" => Some(&SKILLS),
        m if m.starts_with("events/") || m.starts_with("notifications/events/") => Some(&EVENTS),
        _ => None,
    }
}

pub(super) fn task_result(result: &Value) -> Vec<String> {
    TASKS.violations("CreateTaskResult", result)
}

fn result_errors(method: &str, result: &Value) -> Vec<String> {
    let Some(schema) = extension(method) else {
        return Vec::new();
    };
    schema
        .result_def(method, result)
        .map(|def| schema.violations(&def, result))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_extension_frames_are_detected() {
        for method in [
            "events/list",
            "events/poll",
            "events/subscribe",
            "events/unsubscribe",
            "events/stream",
            "notifications/events/event",
            "tasks/get",
            "tasks/update",
            "tasks/cancel",
            "notifications/tasks",
            "skills/get",
            "skills/list",
            "resources/directory/read",
        ] {
            let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":false});
            assert!(!violations(&request, None).is_empty(), "{method}");
            if !method.starts_with("notifications/") && method != "events/unsubscribe" {
                assert!(
                    !violations(&json!({"result":false}), Some(method)).is_empty(),
                    "{method}"
                );
            }
        }
        let tools = json!({"result":{"tools":[{"_meta":{"ui":{"resourceUri":false}}}]}});
        assert!(!violations(&tools, Some("tools/list")).is_empty());
    }
}
