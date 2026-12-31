use super::*;
use serde_json::json;
use turbomcp_core::McpErrorKind;

/// One declaration, three wires. A revision that cannot express a
/// sub-capability must not be told about it: `2025-06-18` has bare
/// `elicitation`/`sampling` objects, and `2026-07-28` dropped
/// `roots.listChanged`.
#[test]
fn capabilities_render_per_revision() {
    let caps = ClientCapabilities {
        elicitation: Some(ElicitationCapability {
            form: true,
            url: true,
        }),
        sampling: Some(SamplingCapability {
            context: true,
            tools: true,
        }),
        roots: Some(RootsCapability { list_changed: true }),
        experimental: None,
        extensions: None,
    };
    assert_eq!(
        caps.to_wire(&ProtocolVersion::V2025_11_25),
        json!({
            "elicitation": { "form": {}, "url": {} },
            "sampling": { "context": {}, "tools": {} },
            "roots": { "listChanged": true },
        })
    );
    assert_eq!(
        caps.to_wire(&ProtocolVersion::V2025_06_18),
        json!({
            "elicitation": {},
            "sampling": {},
            "roots": { "listChanged": true },
        })
    );
    assert_eq!(
        caps.to_wire(&ProtocolVersion::V2026_07_28),
        json!({
            "elicitation": { "form": {}, "url": {} },
            "sampling": { "context": {}, "tools": {} },
            "roots": {},
        })
    );
}

/// Declaring nothing is `{}`, and a capability with no sub-capability is
/// still the capability. Both are statements a server acts on, so neither
/// may collapse to an absent key.
#[test]
fn an_empty_declaration_is_still_an_object() {
    assert_eq!(
        ClientCapabilities::new().to_wire(&ProtocolVersion::V2025_11_25),
        json!({})
    );
    let form_only = ClientCapabilities {
        elicitation: Some(ElicitationCapability {
            form: true,
            url: false,
        }),
        ..ClientCapabilities::new()
    };
    assert_eq!(
        form_only.to_wire(&ProtocolVersion::V2025_11_25),
        json!({ "elicitation": { "form": {} } }),
        "a form-only client must not read as url-capable"
    );
}

/// A non-object `outputSchema` is legal on `2026-07-28` and forbidden on
/// the legacy wires, so it must not survive the step-down.
///
/// `-> Json<Vec<T>>` produces `{"type":"array", …}`. The legacy
/// `ToolOutputSchema.type` is an unchecked `String`, so it used to
/// round-trip onto a wire whose schema requires the literal `"object"` —
/// and the paired `structuredContent` was dropped on the same call, leaving
/// the tool advertising a schema it could never satisfy.
#[test]
fn a_non_object_output_schema_does_not_reach_the_legacy_wires() {
    let array = Tool::new("rows", json!({"type": "object", "properties": {}}))
        .with_output_schema(json!({ "type": "array", "items": { "type": "string" } }));

    let draft: v0728::Tool = array.clone().into();
    assert!(
        draft.output_schema.is_some(),
        "2026-07-28 allows any JSON Schema, so it keeps it"
    );

    let legacy: legacy::Tool = array.into();
    assert!(
        legacy.output_schema.is_none(),
        "a wire that requires type=object must not be handed type=array"
    );

    // An object schema still crosses, so this drops nothing it shouldn't.
    let object = Tool::new("stats", json!({"type": "object", "properties": {}}))
        .with_output_schema(
            json!({ "type": "object", "properties": { "n": { "type": "integer" } } }),
        );
    let legacy: legacy::Tool = object.into();
    assert_eq!(
        legacy.output_schema.expect("object schemas survive").type_,
        "object"
    );
}

/// A hand-written schema that leaves `type` out, or lists several, used to
/// fail the wire wrapper's deserialization and be advertised as an empty
/// object: the model saw no parameters while calls were still validated
/// against the real ones. The wire now gets `type: "object"` and keeps
/// everything else.
#[test]
fn an_untyped_input_schema_root_keeps_its_properties() {
    for schema in [
        json!({ "properties": { "q": { "type": "string" } }, "required": ["q"] }),
        json!({ "type": ["object", "null"], "properties": { "q": { "type": "string" } }, "required": ["q"] }),
    ] {
        assert!(is_object_root(&schema), "{schema}");
        let tool = Tool::new("search", schema);

        let v = serde_json::to_value(v0728::Tool::from(tool.clone())).unwrap();
        assert_eq!(v["inputSchema"]["type"], "object", "{v}");
        assert_eq!(v["inputSchema"]["required"], json!(["q"]), "{v}");

        let v = serde_json::to_value(legacy::Tool::from(tool)).unwrap();
        assert_eq!(v["inputSchema"]["type"], "object", "{v}");
        assert_eq!(v["inputSchema"]["properties"]["q"]["type"], "string", "{v}");
    }

    for schema in [json!({ "type": "string" }), json!(null), json!(false)] {
        assert!(!is_object_root(&schema), "{schema}");
        let v = serde_json::to_value(v0728::Tool::from(Tool::new("bad", schema))).unwrap();
        assert_eq!(v["inputSchema"], json!({ "type": "object" }));
    }
}

#[test]
fn an_embedded_resource_always_names_its_mime_type() {
    let text = Content::resource(ResourceContents::text("mem://a", "hi"));
    let blob = Content::resource(ResourceContents::blob("mem://b", "AA=="));
    let typed = Content::resource(
        ResourceContents::text("mem://c", "{}").with_mime_type("application/json"),
    );
    for (content, mime) in [
        (text, "text/plain"),
        (blob, "application/octet-stream"),
        (typed, "application/json"),
    ] {
        let v = serde_json::to_value(v0728::ContentBlock::from(content.clone())).unwrap();
        assert_eq!(v["resource"]["mimeType"], mime, "{v}");
        let v = serde_json::to_value(legacy::ContentBlock::from(content)).unwrap();
        assert_eq!(v["resource"]["mimeType"], mime, "{v}");
    }
}

#[test]
fn tool_widens_to_draft_wire() {
    let neutral = Tool::new("echo", json!({"type": "object", "properties": {}}))
        .with_description("Echoes input");
    let wire: v0728::Tool = neutral.into();
    assert_eq!(wire.name, "echo");
    assert_eq!(wire.input_schema.type_, "object");
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["name"], "echo");
    assert_eq!(v["inputSchema"]["type"], "object");
}

#[test]
fn call_result_carries_result_type_and_is_error() {
    let wire: v0728::CallToolResult = CallToolResult::error("boom").into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["resultType"], "complete");
    assert_eq!(v["isError"], true);
    assert_eq!(v["content"][0]["type"], "text");
    assert_eq!(v["content"][0]["text"], "boom");
}

#[test]
fn list_result_fills_draft_required_fields() {
    let wire: v0728::ListToolsResult =
        ListToolsResult::new(alloc::vec![Tool::new("a", json!({"type": "object"}))]).into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["resultType"], "complete");
    assert_eq!(v["cacheScope"], "private");
    assert_eq!(v["ttlMs"], 0);
    assert_eq!(v["tools"][0]["name"], "a");
}

#[test]
fn read_resource_text_widens_to_wire_union() {
    let wire: v0728::ReadResourceResult = ReadResourceResult::text("file://a", "hi").into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["resultType"], "complete");
    assert_eq!(v["cacheScope"], "private");
    assert_eq!(v["contents"][0]["uri"], "file://a");
    assert_eq!(v["contents"][0]["text"], "hi");
}

#[test]
fn list_resources_and_templates_fill_required_fields() {
    let res: v0728::ListResourcesResult = ListResourcesResult::new(alloc::vec![
        Resource::new("file://a", "a").with_mime_type("text/plain"),
    ])
    .into();
    let v = serde_json::to_value(&res).unwrap();
    assert_eq!(v["resultType"], "complete");
    assert_eq!(v["resources"][0]["mimeType"], "text/plain");

    let templates: v0728::ListResourceTemplatesResult = ListResourceTemplatesResult::new(
        alloc::vec![ResourceTemplate::new("file://{path}", "files",)],
    )
    .into();
    let v = serde_json::to_value(&templates).unwrap();
    assert_eq!(v["resourceTemplates"][0]["uriTemplate"], "file://{path}");
    assert_eq!(v["cacheScope"], "private");
}

#[test]
fn prompt_get_widens_with_roles() {
    let wire: v0728::GetPromptResult = GetPromptResult::new(alloc::vec![
        PromptMessage::user_text("hello"),
        PromptMessage::assistant_text("hi there"),
    ])
    .with_description("greeting")
    .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["resultType"], "complete");
    assert_eq!(v["description"], "greeting");
    assert_eq!(v["messages"][0]["role"], "user");
    assert_eq!(v["messages"][0]["content"]["text"], "hello");
    assert_eq!(v["messages"][1]["role"], "assistant");
}

#[test]
fn list_prompts_carries_arguments() {
    let wire: v0728::ListPromptsResult = ListPromptsResult::new(alloc::vec![
        Prompt::new("summarize")
            .with_description("Summarize text")
            .with_argument(PromptArgument::new("text").with_required(true)),
    ])
    .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["prompts"][0]["name"], "summarize");
    assert_eq!(v["prompts"][0]["arguments"][0]["name"], "text");
    assert_eq!(v["prompts"][0]["arguments"][0]["required"], true);
}

#[test]
fn complete_result_nests_completion() {
    let wire: v0728::CompleteResult = CompleteResult::new(alloc::vec!["foo".to_string()])
        .with_total(1)
        .with_has_more(false)
        .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["resultType"], "complete");
    assert_eq!(v["completion"]["values"][0], "foo");
    assert_eq!(v["completion"]["total"], 1);
    assert_eq!(v["completion"]["hasMore"], false);
}

// ---- legacy (2025-11-25) conversions ----------------------------------

#[test]
fn legacy_tool_widens_without_draft_envelope() {
    let wire: legacy::ListToolsResult = ListToolsResult::new(alloc::vec![
        Tool::new(
            "echo",
            json!({"type": "object", "properties": {"msg": {"type": "string"}}, "required": ["msg"]}),
        )
        .with_description("Echoes input"),
    ])
    .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["tools"][0]["name"], "echo");
    assert_eq!(v["tools"][0]["inputSchema"]["type"], "object");
    assert_eq!(
        v["tools"][0]["inputSchema"]["properties"]["msg"]["type"],
        "string"
    );
    assert_eq!(v["tools"][0]["inputSchema"]["required"][0], "msg");
    // The draft caching envelope must not leak onto the legacy wire.
    let obj = v.as_object().unwrap();
    assert!(!obj.contains_key("resultType"));
    assert!(!obj.contains_key("cacheScope"));
    assert!(!obj.contains_key("ttlMs"));
}

#[test]
fn legacy_call_result_keeps_object_structured_content_drops_non_object() {
    let mut ok = CallToolResult::text("done");
    ok.structured_content = Some(json!({"answer": 42}));
    let wire: legacy::CallToolResult = ok.into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["isError"], false);
    assert_eq!(v["content"][0]["text"], "done");
    assert_eq!(v["structuredContent"]["answer"], 42);

    let mut bad = CallToolResult::text("done");
    bad.structured_content = Some(json!(7)); // not an object: unrepresentable
    let wire: legacy::CallToolResult = bad.into();
    let v = serde_json::to_value(&wire).unwrap();
    assert!(v.as_object().unwrap().get("structuredContent").is_none());
}

#[test]
fn legacy_resources_round_trip() {
    let wire: legacy::ListResourcesResult = ListResourcesResult::new(alloc::vec![
        Resource::new("file://a", "a").with_mime_type("text/plain"),
    ])
    .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["resources"][0]["uri"], "file://a");
    assert_eq!(v["resources"][0]["mimeType"], "text/plain");

    let wire: legacy::ReadResourceResult = ReadResourceResult::text("file://a", "hi").into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["contents"][0]["text"], "hi");

    let wire: legacy::ListResourceTemplatesResult =
        ListResourceTemplatesResult::new(alloc::vec![ResourceTemplate::new(
            "file://{path}",
            "files"
        )])
        .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["resourceTemplates"][0]["uriTemplate"], "file://{path}");
}

#[test]
fn legacy_prompts_and_completion_round_trip() {
    let wire: legacy::ListPromptsResult = ListPromptsResult::new(alloc::vec![
        Prompt::new("summarize").with_argument(PromptArgument::new("text").with_required(true)),
    ])
    .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["prompts"][0]["arguments"][0]["required"], true);

    let wire: legacy::GetPromptResult =
        GetPromptResult::new(alloc::vec![PromptMessage::user_text("hello")]).into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["messages"][0]["role"], "user");
    assert_eq!(v["messages"][0]["content"]["type"], "text");

    let wire: legacy::CompleteResult = CompleteResult::new(alloc::vec!["x".to_string()])
        .with_total(5)
        .into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["completion"]["total"], 5);
    assert_eq!(v["completion"]["values"][0], "x");
}

// ---- wire → neutral (the client's inbound path) -----------------------
//
// Round-trip the common subset: neutral → version wire → neutral must
// preserve every field neutral models. The version envelope (resultType,
// cacheScope, …) is dropped on the way back, which is the point.

#[test]
fn draft_tools_round_trip_through_neutral() {
    let original = ListToolsResult::new(alloc::vec![
        Tool::new("echo", json!({"type": "object"}))
            .with_title("Echo")
            .with_description("Echoes input"),
    ]);
    let wire: v0728::ListToolsResult = original.into();
    let back: ListToolsResult = wire.into();
    assert_eq!(back.tools.len(), 1);
    assert_eq!(back.tools[0].name, "echo");
    assert_eq!(back.tools[0].title.as_deref(), Some("Echo"));
    assert_eq!(back.tools[0].description.as_deref(), Some("Echoes input"));
    assert_eq!(back.tools[0].input_schema["type"], "object");
}

#[test]
fn legacy_tools_round_trip_through_neutral() {
    let original = ListToolsResult::new(alloc::vec![Tool::new("add", json!({"type": "object"}))]);
    let wire: legacy::ListToolsResult = original.into();
    let back: ListToolsResult = wire.into();
    assert_eq!(back.tools[0].name, "add");
}

/// A tool carrying every metadata surface — annotations (all five hints),
/// icons (with theme), and namespaced `_meta`.
fn metadata_tool() -> Tool {
    Tool::new("audit", json!({"type": "object"}))
        .with_title("Audit")
        .with_annotations(
            ToolAnnotations::new()
                .with_read_only(true)
                .with_destructive(false)
                .with_idempotent(true)
                .with_open_world(false),
        )
        .with_icon(
            Icon::new("https://example.com/audit.png")
                .with_mime_type("image/png")
                .with_sizes(alloc::vec!["48x48"])
                .with_theme(IconTheme::Dark),
        )
        .with_meta_entry("com.example/tags", json!(["read", "safety"]))
}

fn assert_metadata_preserved(back: &Tool) {
    let a = back.annotations.as_ref().expect("annotations survive");
    assert_eq!(a.read_only_hint, Some(true));
    assert_eq!(a.destructive_hint, Some(false));
    assert_eq!(a.idempotent_hint, Some(true));
    assert_eq!(a.open_world_hint, Some(false));
    assert_eq!(back.icons.len(), 1);
    assert_eq!(back.icons[0].src, "https://example.com/audit.png");
    assert_eq!(back.icons[0].mime_type.as_deref(), Some("image/png"));
    assert_eq!(back.icons[0].sizes, alloc::vec!["48x48".to_string()]);
    assert_eq!(back.icons[0].theme, Some(IconTheme::Dark));
    assert_eq!(back.meta["com.example/tags"], json!(["read", "safety"]));
}

#[test]
fn tool_annotations_icons_and_meta_round_trip_the_draft_wire() {
    let wire: v0728::Tool = metadata_tool().into();
    let v = serde_json::to_value(&wire).unwrap();
    // Exact spec wire names.
    assert_eq!(v["annotations"]["readOnlyHint"], json!(true));
    assert_eq!(v["annotations"]["destructiveHint"], json!(false));
    assert_eq!(v["annotations"]["idempotentHint"], json!(true));
    assert_eq!(v["annotations"]["openWorldHint"], json!(false));
    assert_eq!(v["icons"][0]["src"], "https://example.com/audit.png");
    assert_eq!(v["icons"][0]["theme"], "dark");
    assert_eq!(v["_meta"]["com.example/tags"], json!(["read", "safety"]));
    let back: Tool = wire.into();
    assert_metadata_preserved(&back);
}

#[test]
fn tool_annotations_icons_and_meta_round_trip_the_legacy_wire() {
    let wire: legacy::Tool = metadata_tool().into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["annotations"]["readOnlyHint"], json!(true));
    assert_eq!(v["icons"][0]["theme"], "dark");
    assert_eq!(v["_meta"]["com.example/tags"], json!(["read", "safety"]));
    let back: Tool = wire.into();
    assert_metadata_preserved(&back);
}

#[test]
fn absent_tool_metadata_stays_absent_on_the_wire() {
    let wire: v0728::Tool = Tool::new("plain", json!({"type": "object"})).into();
    let v = serde_json::to_value(&wire).unwrap();
    assert!(v.get("annotations").is_none(), "no annotations key: {v}");
    assert!(v.get("icons").is_none(), "no icons key: {v}");
    assert!(v.get("_meta").is_none(), "no _meta key: {v}");
}

/// A resource carrying every metadata surface: spec `Annotations`
/// (audience/priority/lastModified), an icon, and namespaced `_meta`.
fn metadata_resource() -> Resource {
    Resource::new("mem://doc", "doc")
        .with_annotations(
            Annotations::new()
                .with_audience(Role::User)
                .with_priority(0.75)
                .with_last_modified("2026-07-20T00:00:00Z"),
        )
        .with_icon(Icon::new("https://example.com/doc.png"))
        .with_meta_entry("com.example/tags", json!(["docs"]))
}

fn assert_resource_metadata(back: &Resource) {
    let a = back.annotations.as_ref().expect("annotations survive");
    assert_eq!(a.audience, alloc::vec![Role::User]);
    assert_eq!(a.priority, Some(0.75));
    assert_eq!(a.last_modified.as_deref(), Some("2026-07-20T00:00:00Z"));
    assert_eq!(back.icons[0].src, "https://example.com/doc.png");
    assert_eq!(back.meta["com.example/tags"], json!(["docs"]));
}

#[test]
fn resource_metadata_round_trips_both_wires() {
    let draft_wire: v0728::Resource = metadata_resource().into();
    let v = serde_json::to_value(&draft_wire).unwrap();
    assert_eq!(v["annotations"]["audience"], json!(["user"]));
    assert_eq!(v["annotations"]["priority"], json!(0.75));
    assert_eq!(v["annotations"]["lastModified"], "2026-07-20T00:00:00Z");
    assert_eq!(v["_meta"]["com.example/tags"], json!(["docs"]));
    let back: Resource = draft_wire.into();
    assert_resource_metadata(&back);

    let legacy_wire: legacy::Resource = metadata_resource().into();
    let back: Resource = legacy_wire.into();
    assert_resource_metadata(&back);
}

#[test]
fn resource_template_and_prompt_metadata_round_trip_both_wires() {
    let template = ResourceTemplate::new("file://{path}", "files")
        .with_annotations(Annotations::new().with_audience(Role::Assistant))
        .with_meta_entry("com.example/kind", json!("fs"));
    let draft_wire: v0728::ResourceTemplate = template.clone().into();
    let back: ResourceTemplate = draft_wire.into();
    assert_eq!(
        back.annotations.as_ref().unwrap().audience,
        alloc::vec![Role::Assistant]
    );
    assert_eq!(back.meta["com.example/kind"], json!("fs"));
    let legacy_wire: legacy::ResourceTemplate = template.into();
    let back: ResourceTemplate = legacy_wire.into();
    assert_eq!(back.meta["com.example/kind"], json!("fs"));

    let prompt = Prompt::new("summarize")
        .with_icon(Icon::new("https://example.com/p.png"))
        .with_meta_entry("com.example/category", json!("text"));
    let draft_wire: v0728::Prompt = prompt.clone().into();
    let back: Prompt = draft_wire.into();
    assert_eq!(back.icons[0].src, "https://example.com/p.png");
    assert_eq!(back.meta["com.example/category"], json!("text"));
    let legacy_wire: legacy::Prompt = prompt.into();
    let back: Prompt = legacy_wire.into();
    assert_eq!(back.icons[0].src, "https://example.com/p.png");
}

#[test]
fn resource_link_content_carries_metadata_both_wires() {
    let content = Content::ResourceLink(Box::new(metadata_resource()));
    let wire: v0728::ContentBlock = content.clone().into();
    let back: Content = wire.into();
    let Content::ResourceLink(r) = back else {
        panic!("resource link survives");
    };
    assert_resource_metadata(&r);

    let wire: legacy::ContentBlock = content.into();
    let back: Content = wire.into();
    let Content::ResourceLink(r) = back else {
        panic!("resource link survives");
    };
    assert_resource_metadata(&r);
}

#[test]
fn content_block_annotations_and_meta_round_trip_both_wires() {
    let annotations = Annotations::new()
        .with_audience(Role::User)
        .with_priority(0.5)
        .with_last_modified("2026-07-21T00:00:00Z");
    for content in [
        Content::text("hi"),
        Content::image("aGk=", "image/png"),
        Content::audio("aGk=", "audio/wav"),
    ] {
        let content = content
            .with_annotations(annotations.clone())
            .with_meta_entry("com.example/source", json!("cache"));

        let wire: v0728::ContentBlock = content.clone().into();
        let v = serde_json::to_value(&wire).unwrap();
        // Exact spec wire names on the block itself.
        assert_eq!(v["annotations"]["audience"], json!(["user"]), "{v}");
        assert_eq!(v["annotations"]["priority"], json!(0.5));
        assert_eq!(v["annotations"]["lastModified"], "2026-07-21T00:00:00Z");
        assert_eq!(v["_meta"]["com.example/source"], json!("cache"));
        let back: Content = wire.into();
        assert_eq!(back, content);

        let wire: legacy::ContentBlock = content.clone().into();
        let v = serde_json::to_value(&wire).unwrap();
        assert_eq!(v["annotations"]["priority"], json!(0.5));
        assert_eq!(v["_meta"]["com.example/source"], json!("cache"));
        let back: Content = wire.into();
        assert_eq!(back, content);
    }
}

#[test]
fn embedded_resource_block_and_contents_meta_round_trip_both_wires() {
    // Block-level annotations/_meta and the inner contents' _meta are
    // distinct spec surfaces; both must survive.
    let contents = ResourceContents::text("ui://app", "<html></html>")
        .with_mime_type("text/html;profile=mcp-app")
        .with_meta_entry("io.modelcontextprotocol/ui", json!({"prefersBorder": true}));
    let content = Content::resource(contents)
        .with_annotations(Annotations::new().with_audience(Role::User))
        .with_meta_entry("com.example/origin", json!("embedded"));

    let wire: v0728::ContentBlock = content.clone().into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["_meta"]["com.example/origin"], json!("embedded"));
    assert_eq!(
        v["resource"]["_meta"]["io.modelcontextprotocol/ui"]["prefersBorder"],
        json!(true)
    );
    let back: Content = wire.into();
    assert_eq!(back, content);

    let wire: legacy::ContentBlock = content.clone().into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["_meta"]["com.example/origin"], json!("embedded"));
    assert_eq!(
        v["resource"]["_meta"]["io.modelcontextprotocol/ui"]["prefersBorder"],
        json!(true)
    );
    let back: Content = wire.into();
    assert_eq!(back, content);
}

#[test]
fn read_resource_contents_meta_round_trips_both_wires() {
    let make = || {
        ReadResourceResult::new(alloc::vec![
            ResourceContents::text("file://a", "hi")
                .with_meta_entry("com.example/etag", json!("abc")),
            ResourceContents::blob("file://b", "Zm9v")
                .with_meta_entry("com.example/etag", json!("def")),
        ])
    };
    let assert_meta = |back: &ReadResourceResult| {
        let (ResourceContents::Text { meta, .. }, ResourceContents::Blob { meta: bmeta, .. }) =
            (&back.contents[0], &back.contents[1])
        else {
            panic!("variants survive");
        };
        assert_eq!(meta["com.example/etag"], json!("abc"));
        assert_eq!(bmeta["com.example/etag"], json!("def"));
    };

    let wire: v0728::ReadResourceResult = make().into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["contents"][0]["_meta"]["com.example/etag"], json!("abc"));
    let back: ReadResourceResult = wire.into();
    assert_meta(&back);

    let wire: legacy::ReadResourceResult = make().into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["contents"][1]["_meta"]["com.example/etag"], json!("def"));
    let back: ReadResourceResult = wire.into();
    assert_meta(&back);
}

#[test]
fn absent_content_metadata_stays_absent_on_the_wire() {
    let wire: v0728::ContentBlock = Content::text("plain").into();
    let v = serde_json::to_value(&wire).unwrap();
    assert!(v.get("annotations").is_none(), "no annotations key: {v}");
    assert!(v.get("_meta").is_none(), "no _meta key: {v}");

    let wire: legacy::ContentBlock = Content::text("plain").into();
    let v = serde_json::to_value(&wire).unwrap();
    assert!(v.get("annotations").is_none(), "no annotations key: {v}");
    assert!(v.get("_meta").is_none(), "no _meta key: {v}");

    let wire: v0728::ReadResourceResult = ReadResourceResult::text("file://a", "hi").into();
    let v = serde_json::to_value(&wire).unwrap();
    assert!(v["contents"][0].get("_meta").is_none(), "no _meta key: {v}");
}

#[test]
fn draft_call_result_round_trips_content_and_is_error() {
    let original = CallToolResult::error("boom");
    let wire: v0728::CallToolResult = original.into();
    let back: CallToolResult = wire.into();
    assert!(back.is_error);
    assert_eq!(back.content.len(), 1);
    assert!(matches!(&back.content[0], Content::Text { text, .. } if text == "boom"));
}

#[test]
fn legacy_call_result_object_structured_content_round_trips() {
    let mut original = CallToolResult::text("ok");
    original.structured_content = Some(json!({"answer": 42}));
    let wire: legacy::CallToolResult = original.into();
    let back: CallToolResult = wire.into();
    assert!(!back.is_error);
    assert_eq!(back.structured_content, Some(json!({"answer": 42})));
}

#[test]
fn read_resource_round_trips_text_and_blob() {
    let original = ReadResourceResult::new(alloc::vec![
        ResourceContents::text("file://a", "hi").with_mime_type("text/plain"),
        ResourceContents::blob("file://b", "Zm9v"),
    ]);
    let wire: v0728::ReadResourceResult = original.into();
    let back: ReadResourceResult = wire.into();
    assert_eq!(back.contents.len(), 2);
    assert!(
        matches!(&back.contents[0], ResourceContents::Text { uri, text, mime_type, .. }
            if uri == "file://a" && text == "hi" && mime_type.as_deref() == Some("text/plain"))
    );
    assert!(
        matches!(&back.contents[1], ResourceContents::Blob { uri, blob, .. }
            if uri == "file://b" && blob == "Zm9v")
    );
}

#[test]
fn prompts_and_completion_round_trip() {
    let prompts = ListPromptsResult::new(alloc::vec![
        Prompt::new("summarize")
            .with_description("Summarize text")
            .with_argument(PromptArgument::new("text").with_required(true)),
    ]);
    let wire: v0728::ListPromptsResult = prompts.into();
    let back: ListPromptsResult = wire.into();
    assert_eq!(back.prompts[0].name, "summarize");
    assert!(back.prompts[0].arguments[0].required);

    let get = GetPromptResult::new(alloc::vec![PromptMessage::user_text("hello")])
        .with_description("greeting");
    let wire: legacy::GetPromptResult = get.into();
    let back: GetPromptResult = wire.into();
    assert_eq!(back.description.as_deref(), Some("greeting"));
    assert!(matches!(&back.messages[0].content, Content::Text { text, .. } if text == "hello"));
    assert!(matches!(back.messages[0].role, Role::User));

    let complete = CompleteResult::new(alloc::vec!["foo".to_string()])
        .with_total(1)
        .with_has_more(false);
    let wire: v0728::CompleteResult = complete.into();
    let back: CompleteResult = wire.into();
    assert_eq!(back.values, alloc::vec!["foo".to_string()]);
    assert_eq!(back.total, Some(1));
    assert_eq!(back.has_more, Some(false));
}

#[test]
fn image_and_audio_content_round_trip() {
    for content in [
        Content::image("Zm9v", "image/png"),
        Content::audio("YmFy", "audio/wav"),
    ] {
        // draft
        let draft_block: v0728::ContentBlock = content.clone().into();
        assert_eq!(Content::from(draft_block), content);
        // legacy
        let legacy_block: legacy::ContentBlock = content.clone().into();
        assert_eq!(Content::from(legacy_block), content);
    }
}

#[test]
fn resource_and_resource_link_content_round_trip() {
    for content in [
        Content::resource(ResourceContents::text("file://x", "hi").with_mime_type("text/plain")),
        Content::resource(ResourceContents::blob("file://y", "Zm9v").with_mime_type("image/png")),
        Content::resource_link(
            Resource::new("file://x", "x")
                .with_title("X")
                .with_mime_type("text/plain"),
        ),
    ] {
        // draft
        let draft_block: v0728::ContentBlock = content.clone().into();
        assert_eq!(Content::from(draft_block), content);
        // legacy
        let legacy_block: legacy::ContentBlock = content.clone().into();
        assert_eq!(Content::from(legacy_block), content);
    }
}

#[test]
fn task_support_round_trips_the_legacy_wire_and_drops_on_draft() {
    for (ts, wire_str) in [
        (TaskSupport::Forbidden, "forbidden"),
        (TaskSupport::Optional, "optional"),
        (TaskSupport::Required, "required"),
    ] {
        let make = || Tool::new("t", json!({"type": "object"})).with_task_support(ts);
        let wire: legacy::Tool = make().into();
        let v = serde_json::to_value(&wire).unwrap();
        assert_eq!(v["execution"]["taskSupport"], wire_str);
        let back: Tool = wire.into();
        assert_eq!(back.task_support, Some(ts));

        // The draft models Tasks as an extension, not a per-tool wire field.
        let wire: v0728::Tool = make().into();
        let v = serde_json::to_value(&wire).unwrap();
        assert!(v.get("execution").is_none(), "no draft execution key: {v}");
        let back: Tool = wire.into();
        assert_eq!(back.task_support, None);
    }
    // A legacy tool without `execution` reads back as None.
    let wire: legacy::Tool = Tool::new("t", json!({"type": "object"})).into();
    let back: Tool = wire.into();
    assert_eq!(back.task_support, None);
}

#[test]
fn a_key_no_revision_defines_crosses_every_wire() {
    use crate::v2025_06_18::types as v0618;
    let vendor = json!({ "trace": [1, "two"] });
    let wire: v0728::CallToolResult = serde_json::from_value(json!({
        "content": [], "resultType": "complete", "x-vendor": vendor
    }))
    .unwrap();
    let result: CallToolResult = wire.into();
    assert_eq!(result.extra.get("x-vendor"), Some(&vendor));

    let legacy_wire = legacy::CallToolResult::from(result.clone());
    assert_eq!(
        serde_json::to_value(&legacy_wire).unwrap()["x-vendor"],
        vendor
    );
    let oldest = serde_json::to_value(v0618::CallToolResult::from(legacy_wire)).unwrap();
    assert_eq!(oldest["x-vendor"], vendor);
    let draft = serde_json::to_value(v0728::CallToolResult::from(result)).unwrap();
    assert_eq!(draft["x-vendor"], vendor);
}

/// `icons` is unknown on `2025-06-18`, so a peer that sends it there has it
/// kept as an extra; on `2025-11-25` it is a field, and the extra must not
/// write it a second time.
#[test]
fn an_extra_never_shadows_a_field_the_target_declares() {
    use crate::v2025_06_18::types as v0618;
    let oldest: v0618::Tool = serde_json::from_value(json!({
        "name": "t", "inputSchema": { "type": "object" },
        "icons": [{ "src": "https://example.com/i.png" }], "x-vendor": 1
    }))
    .unwrap();
    assert!(oldest.extra.contains_key("icons"));
    let legacy_wire = legacy::Tool::from(oldest);
    let text = serde_json::to_string(&legacy_wire).unwrap();
    assert!(text.matches("\"icons\"").count() <= 1, "{text}");
    let tool: Tool = legacy_wire.into();
    assert!(tool.extra.contains_key("x-vendor") && !tool.extra.contains_key("icons"));

    // And from the neutral side, an extra named like a field is dropped.
    let mut tool = Tool::new("t", json!({ "type": "object" }));
    tool.extra.insert("name".into(), json!("shadow"));
    let text = serde_json::to_string(&v0728::Tool::from(tool)).unwrap();
    assert_eq!(text.matches("\"name\"").count(), 1, "{text}");
}

#[test]
fn draft_structured_content_null_decodes_as_present() {
    let decode = |v: Value| -> CallToolResult {
        serde_json::from_value::<v0728::CallToolResult>(v)
            .unwrap()
            .into()
    };
    let null = decode(json!({ "content": [], "structuredContent": null }));
    assert_eq!(null.structured_content, Some(Value::Null));
    let wire = serde_json::to_value(v0728::CallToolResult::from(null)).unwrap();
    assert!(wire.get("structuredContent").is_some_and(Value::is_null));
    let absent = decode(json!({ "content": [] }));
    assert_eq!(absent.structured_content, None);
}

#[test]
fn draft_structured_content_keeps_non_object_values() {
    // The draft (unlike legacy) allows any JSON value here — a future
    // narrowing to objects must fail this, mirroring the legacy-drop test.
    for sc in [json!(7), json!([1, 2, 3]), json!("str"), json!(true)] {
        let mut r = CallToolResult::text("ok");
        r.structured_content = Some(sc.clone());
        let wire: v0728::CallToolResult = r.into();
        let v = serde_json::to_value(&wire).unwrap();
        assert_eq!(v["structuredContent"], sc);
        let back: CallToolResult = wire.into();
        assert_eq!(back.structured_content, Some(sc));
    }
}

#[test]
fn cache_policy_round_trips_the_draft_wire_and_drops_on_legacy() {
    // Outbound + inbound Public arm.
    let result = ListToolsResult::new(alloc::vec![])
        .with_cache(CachePolicy::public(core::time::Duration::from_secs(60)));
    let wire: v0728::ListToolsResult = result.into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["ttlMs"], 60_000);
    assert_eq!(v["cacheScope"], "public");
    let back: ListToolsResult = wire.into();
    assert_eq!(
        back.cache,
        Some(CachePolicy::from_wire(60_000, CacheScope::Public))
    );

    // resources/read carries the same envelope (Private arm).
    let rr = ReadResourceResult::text("file://a", "hi")
        .with_cache(CachePolicy::private(core::time::Duration::from_millis(500)));
    let wire: v0728::ReadResourceResult = rr.into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["ttlMs"], 500);
    assert_eq!(v["cacheScope"], "private");
    let back: ReadResourceResult = wire.into();
    assert_eq!(
        back.cache,
        Some(CachePolicy::from_wire(500, CacheScope::Private))
    );

    // The legacy wire has no cache fields: dropped outbound, None inbound.
    let result = ListToolsResult::new(alloc::vec![])
        .with_cache(CachePolicy::public(core::time::Duration::from_secs(60)));
    let wire: legacy::ListToolsResult = result.into();
    let back: ListToolsResult = wire.into();
    assert_eq!(back.cache, None);

    // Pinned asymmetry: neutral `cache: None` re-enters from the draft
    // wire as the explicit conservative default (the wire always carries
    // the fields), never as None.
    let wire: v0728::ListToolsResult = ListToolsResult::new(alloc::vec![]).into();
    let back: ListToolsResult = wire.into();
    assert_eq!(back.cache, Some(CachePolicy::NO_CACHE));
}

#[test]
fn legacy_annotations_wire_names_are_exact() {
    // The draft names are asserted elsewhere; pin the legacy JSON too so a
    // codegen rename regression (e.g. lastModified -> last_modified) fails.
    let wire: legacy::Resource = metadata_resource().into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["annotations"]["audience"], json!(["user"]));
    assert_eq!(v["annotations"]["priority"], json!(0.75));
    assert_eq!(v["annotations"]["lastModified"], "2026-07-20T00:00:00Z");

    let content = Content::text("hi").with_annotations(
        Annotations::new()
            .with_audience(Role::User)
            .with_last_modified("2026-07-21T00:00:00Z"),
    );
    let wire: legacy::ContentBlock = content.into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["annotations"]["audience"], json!(["user"]));
    assert_eq!(v["annotations"]["lastModified"], "2026-07-21T00:00:00Z");
}

#[test]
fn absent_tool_metadata_stays_absent_on_the_legacy_wire() {
    let wire: legacy::Tool = Tool::new("plain", json!({"type": "object"})).into();
    let v = serde_json::to_value(&wire).unwrap();
    assert!(v.get("annotations").is_none(), "no annotations key: {v}");
    assert!(v.get("icons").is_none(), "no icons key: {v}");
    assert!(v.get("_meta").is_none(), "no _meta key: {v}");
    assert!(v.get("execution").is_none(), "no execution key: {v}");
}

#[test]
fn resource_size_round_trips_and_clamps() {
    let mut resource = Resource::new("file://big", "big");
    resource.size = Some(4096);
    for wire_v in [
        serde_json::to_value(v0728::Resource::from(resource.clone())).unwrap(),
        serde_json::to_value(legacy::Resource::from(resource.clone())).unwrap(),
    ] {
        assert_eq!(wire_v["size"], 4096);
    }
    let back: Resource = v0728::Resource::from(resource.clone()).into();
    assert_eq!(back.size, Some(4096));
    let back: Resource = legacy::Resource::from(resource.clone()).into();
    assert_eq!(back.size, Some(4096));

    // Documented clamp: the wire types `size` as i64, so a u64 beyond
    // i64::MAX saturates — identically on Resource…
    resource.size = Some(u64::MAX);
    let back: Resource = v0728::Resource::from(resource.clone()).into();
    assert_eq!(back.size, Some(u64::try_from(i64::MAX).unwrap()));
    // …and on ResourceLink (the invariant is "never panic, never go
    // negative, never silently drop").
    let wire: v0728::ContentBlock = Content::resource_link(resource).into();
    let Content::ResourceLink(r) = Content::from(wire) else {
        panic!("resource link survives");
    };
    assert_eq!(r.size, Some(u64::try_from(i64::MAX).unwrap()));
}

#[test]
fn icon_theme_light_round_trips_both_wires() {
    let tool = Tool::new("t", json!({"type": "object"}))
        .with_icon(Icon::new("https://example.com/i.png").with_theme(IconTheme::Light));
    let wire: v0728::Tool = tool.clone().into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["icons"][0]["theme"], "light");
    let back: Tool = wire.into();
    assert_eq!(back.icons[0].theme, Some(IconTheme::Light));

    let wire: legacy::Tool = tool.into();
    let v = serde_json::to_value(&wire).unwrap();
    assert_eq!(v["icons"][0]["theme"], "light");
    let back: Tool = wire.into();
    assert_eq!(back.icons[0].theme, Some(IconTheme::Light));
}

#[test]
fn empty_annotations_serialize_as_empty_object_not_empty_arrays() {
    let content = Content::text("hi").with_annotations(Annotations::new());
    for v in [
        serde_json::to_value(v0728::ContentBlock::from(content.clone())).unwrap(),
        serde_json::to_value(legacy::ContentBlock::from(content.clone())).unwrap(),
    ] {
        // Present (the caller set it) but empty — never `"audience": []`.
        assert_eq!(v["annotations"], json!({}), "{v}");
    }
    let wire: v0728::ContentBlock = content.clone().into();
    let back: Content = wire.into();
    assert_eq!(back, content);
}

// ---- sampling ------------------------------------------------------------

/// One conversation, three wires, and the shape each one accepts.
///
/// A lone block renders bare rather than as a one-element array: that is
/// the only form `2025-06-18` defines, and every later client reads it too,
/// so there is nothing to gain from the array.
#[test]
fn a_single_block_message_renders_bare_on_every_wire() {
    let params = CreateMessageParams::new(alloc::vec![SamplingMessage::text(Role::User, "hi")], 64);
    for version in ProtocolVersion::SUPPORTED {
        let wire = params.to_wire(version).expect("plain text is universal");
        assert_eq!(
            wire["messages"][0]["content"],
            json!({ "type": "text", "text": "hi" }),
            "{version}"
        );
        assert_eq!(wire["maxTokens"], 64, "{version}");
    }
}

/// `2025-06-18` predates multi-block content, agentic sampling and message
/// `_meta`; each is refused rather than dropped, because a conversation
/// with a hole in it is answered wrongly instead of failing.
#[test]
fn the_2025_06_18_step_down_refuses_rather_than_truncates() {
    let two_blocks = CreateMessageParams::new(
        alloc::vec![SamplingMessage::new(
            Role::User,
            alloc::vec![
                SamplingContent::text("see this"),
                SamplingContent::image("aGk=", "image/png"),
            ],
        )],
        64,
    );
    let agentic = CreateMessageParams::new(Vec::new(), 64)
        .with_tools(alloc::vec![Tool::new("echo", json!({ "type": "object" }))]);

    for params in [&two_blocks, &agentic] {
        assert!(matches!(
            params.to_wire(&ProtocolVersion::V2025_06_18),
            Err(SamplingError::Unsupported { .. })
        ));
        assert!(params.to_wire(&ProtocolVersion::V2025_11_25).is_ok());
        assert!(params.to_wire(&ProtocolVersion::V2026_07_28).is_ok());
    }

    // Message `_meta` is dropped rather than refused: it is advisory
    // metadata, so losing it costs a cache hint, not the conversation.
    let with_meta = CreateMessageParams::new(
        alloc::vec![SamplingMessage::text(Role::User, "hi").with_meta_entry("x/cache", json!("k")),],
        64,
    );
    let older = with_meta.to_wire(&ProtocolVersion::V2025_06_18).unwrap();
    assert!(older["messages"][0].get("_meta").is_none());
    let newer = with_meta.to_wire(&ProtocolVersion::V2025_11_25).unwrap();
    assert_eq!(newer["messages"][0]["_meta"]["x/cache"], "k");
}

/// An embedded resource is in no revision's `SamplingMessageContentBlock`,
/// so it is refused everywhere rather than emitted as a block the client
/// cannot parse.
#[test]
fn a_resource_block_is_not_sampling_content_on_any_wire() {
    let params = CreateMessageParams::new(
        alloc::vec![SamplingMessage::new(
            Role::User,
            alloc::vec![SamplingContent::Media(Content::resource(
                ResourceContents::text("file:///a", "x"),
            ))],
        )],
        8,
    );
    for version in ProtocolVersion::SUPPORTED {
        assert!(
            matches!(
                params.to_wire(version),
                Err(SamplingError::Unsupported { .. })
            ),
            "{version}"
        );
    }

    // And the same block arriving from a peer is refused, not accepted.
    let inbound = json!({
        "maxTokens": 8,
        "messages": [{
            "role": "user",
            "content": { "type": "resource", "resource": { "uri": "file:///a", "text": "x" } }
        }]
    });
    assert!(matches!(
        CreateMessageParams::from_wire(&inbound),
        Err(SamplingError::Invalid(_))
    ));
}

/// What a client sends a `2025-03-26` or `2024-11-05` server is stepped down
/// to that revision's schema: every block keeps its annotations' audience and
/// priority, and loses the `lastModified` and `_meta` neither revision has.
/// `2024-11-05` predates audio, so an audio block is refused there, not dropped.
#[test]
fn sampling_blocks_step_down_to_the_two_older_revisions() {
    let annotated = |audience: &[Role]| {
        let mut a = Annotations::new()
            .with_priority(0.5)
            .with_last_modified("2026-07-21T00:00:00Z");
        for role in audience {
            a = a.with_audience(*role);
        }
        a
    };
    let block = |content: Content, audience: &[Role]| {
        SamplingContent::Media(
            content
                .with_annotations(annotated(audience))
                .with_meta_entry("com.example/k", json!(1)),
        )
    };
    let text = SamplingMessage::new(
        Role::User,
        alloc::vec![block(Content::text("see"), &[Role::User, Role::Assistant])],
    );
    let image = SamplingMessage::new(
        Role::Assistant,
        alloc::vec![block(
            Content::image("aGk=", "image/png"),
            &[Role::Assistant]
        )],
    );
    let audio = SamplingMessage::new(
        Role::User,
        alloc::vec![block(Content::audio("aGk=", "audio/wav"), &[Role::User])],
    );
    let text_wire = json!({
        "type": "text", "text": "see",
        "annotations": { "audience": ["user", "assistant"], "priority": 0.5 }
    });
    let image_wire = json!({
        "type": "image", "data": "aGk=", "mimeType": "image/png",
        "annotations": { "audience": ["assistant"], "priority": 0.5 }
    });
    let audio_wire = json!({
        "type": "audio", "data": "aGk=", "mimeType": "audio/wav",
        "annotations": { "audience": ["user"], "priority": 0.5 }
    });

    let all = CreateMessageParams::new(alloc::vec![text.clone(), image.clone(), audio], 32);
    let wire = all.to_wire(&ProtocolVersion::V2025_03_26).unwrap();
    assert_eq!(wire["messages"][0]["content"], text_wire);
    assert_eq!(wire["messages"][1]["role"], "assistant");
    assert_eq!(wire["messages"][1]["content"], image_wire);
    assert_eq!(wire["messages"][2]["content"], audio_wire);

    assert!(matches!(
        all.to_wire(&ProtocolVersion::V2024_11_05),
        Err(SamplingError::Unsupported { .. })
    ));
    let no_audio = CreateMessageParams::new(alloc::vec![text, image], 32);
    let wire = no_audio.to_wire(&ProtocolVersion::V2024_11_05).unwrap();
    assert_eq!(wire["messages"][0]["content"], text_wire);
    assert_eq!(wire["messages"][1]["content"], image_wire);
}

/// The two tool-use MUSTs, and the round trip of a balanced conversation.
#[test]
fn tool_conversations_are_checked_and_round_trip() {
    let call = SamplingMessage::new(
        Role::Assistant,
        alloc::vec![
            SamplingContent::tool_use(ToolUse::new("c1", "echo")),
            SamplingContent::tool_use(ToolUse::new("c2", "echo")),
        ],
    );
    let one_answer = SamplingMessage::new(
        Role::User,
        alloc::vec![SamplingContent::tool_result(ToolResult::new(
            "c1",
            alloc::vec![Content::text("42")],
        ))],
    );
    let both = SamplingMessage::new(
        Role::User,
        alloc::vec![
            SamplingContent::tool_result(ToolResult::new("c1", alloc::vec![Content::text("42")])),
            SamplingContent::tool_result(ToolResult::error("c2", "boom")),
        ],
    );

    // A call left unanswered, and a call only half answered.
    for messages in [
        alloc::vec![call.clone()],
        alloc::vec![call.clone(), one_answer],
    ] {
        assert!(matches!(
            CreateMessageParams::new(messages, 64).validate(),
            Err(SamplingError::Invalid(_))
        ));
    }

    let balanced = CreateMessageParams::new(alloc::vec![call, both], 64);
    balanced.validate().expect("every call is answered");
    let wire = balanced.to_wire(&ProtocolVersion::V2025_11_25).unwrap();
    assert_eq!(wire["messages"][0]["content"][0]["type"], "tool_use");
    assert_eq!(wire["messages"][1]["content"][1]["isError"], true);

    let back = CreateMessageParams::from_wire(&wire).expect("round trip");
    assert_eq!(back.messages, balanced.messages);
}

/// Tool calls come from the model and tool results from the user side;
/// balance alone let `[assistant: call, assistant: result]` through.
#[test]
fn tool_calls_and_results_must_sit_on_the_right_role() {
    let call = |role| {
        SamplingMessage::new(
            role,
            alloc::vec![SamplingContent::tool_use(ToolUse::new("c1", "echo"))],
        )
    };
    let answer = |role| {
        SamplingMessage::new(
            role,
            alloc::vec![SamplingContent::tool_result(ToolResult::new(
                "c1",
                Vec::new()
            ))],
        )
    };
    for messages in [
        alloc::vec![call(Role::Assistant), answer(Role::Assistant)],
        alloc::vec![call(Role::User), answer(Role::User)],
    ] {
        assert!(matches!(
            CreateMessageParams::new(messages, 8).validate(),
            Err(SamplingError::Invalid(_))
        ));
    }
    CreateMessageParams::new(alloc::vec![call(Role::Assistant), answer(Role::User)], 8)
        .validate()
        .expect("the model calls, the user answers");
}

/// `2026-07-28` lets a tool result's `structuredContent` be any JSON value;
/// `2025-11-25` only an object, so anything else is dropped there rather
/// than parsed into an empty map.
#[test]
fn a_tool_results_structured_content_follows_each_wire() {
    let messages = |structured| {
        alloc::vec![
            SamplingMessage::new(
                Role::Assistant,
                alloc::vec![SamplingContent::tool_use(ToolUse::new("c1", "echo"))],
            ),
            SamplingMessage::new(
                Role::User,
                alloc::vec![SamplingContent::tool_result(
                    ToolResult::new("c1", Vec::new()).with_structured_content(structured),
                )],
            ),
        ]
    };
    let array = CreateMessageParams::new(messages(json!([1, 2])), 8);
    let modern = array.to_wire(&ProtocolVersion::V2026_07_28).unwrap();
    assert_eq!(
        modern["messages"][1]["content"]["structuredContent"],
        json!([1, 2])
    );
    assert_eq!(CreateMessageParams::from_wire(&modern).unwrap(), array);
    let legacy = array.to_wire(&ProtocolVersion::V2025_11_25).unwrap();
    assert!(
        legacy["messages"][1]["content"]
            .get("structuredContent")
            .is_none()
    );

    let object = CreateMessageParams::new(messages(json!({ "n": 1 })), 8);
    let legacy = object.to_wire(&ProtocolVersion::V2025_11_25).unwrap();
    assert_eq!(
        legacy["messages"][1]["content"]["structuredContent"],
        json!({ "n": 1 })
    );
}

/// Every revision's `CreateMessageResult` has `_meta`; only the message
/// `_meta` is `2025-11-25`-and-later.
#[test]
fn a_sampling_results_meta_reaches_every_wire() {
    let result = CreateMessageResult::new("m", alloc::vec![SamplingContent::text("hi")])
        .with_meta_entry("x/trace", json!("t"));
    for version in ProtocolVersion::SUPPORTED {
        let wire = result.to_wire(version).unwrap();
        assert_eq!(wire["_meta"]["x/trace"], "t", "{version}");
    }
}

/// Params and results survive the wire in both directions, including the
/// fields the older revisions share.
#[test]
fn sampling_params_and_results_round_trip() {
    let params = CreateMessageParams::new(alloc::vec![SamplingMessage::text(Role::User, "hi")], 32)
        .with_system_prompt("be brief")
        .with_temperature(0.25)
        .with_stop_sequences(alloc::vec!["STOP".into()])
        .with_include_context(IncludeContext::ThisServer)
        .with_model_preferences(ModelPreferences::hinting(["sonnet"]))
        .with_tool_choice(ToolChoice::Required);

    let wire = params.to_wire(&ProtocolVersion::V2026_07_28).unwrap();
    assert_eq!(wire["includeContext"], "thisServer");
    assert_eq!(wire["toolChoice"], json!({ "mode": "required" }));
    assert_eq!(wire["modelPreferences"]["hints"][0]["name"], "sonnet");
    assert_eq!(CreateMessageParams::from_wire(&wire).unwrap(), params);

    let result = CreateMessageResult::new(
        "m",
        alloc::vec![SamplingContent::tool_use(ToolUse::new("c1", "echo"))],
    )
    .with_stop_reason("toolUse");
    let wire = result.to_wire(&ProtocolVersion::V2025_11_25).unwrap();
    assert_eq!(wire["stopReason"], "toolUse");
    assert_eq!(CreateMessageResult::from_wire(&wire).unwrap(), result);
    assert_eq!(result.tool_uses().count(), 1);

    // A result is the assistant's turn, so it cannot carry tool results.
    assert!(
        CreateMessageResult::from_wire(&json!({
            "model": "m",
            "role": "assistant",
            "content": [{ "type": "tool_result", "toolUseId": "c1", "content": [] }],
        }))
        .is_err()
    );
}

/// Which sub-capability a request needs is a property of the request.
#[test]
fn a_requests_declared_needs_come_from_what_it_carries() {
    let plain = CreateMessageParams::new(Vec::new(), 8);
    assert!(!plain.uses_tools() && !plain.uses_context());
    assert!(
        !plain
            .clone()
            .with_include_context(IncludeContext::None)
            .uses_context(),
        "`none` is the undeclared-safe value"
    );
    assert!(
        plain
            .clone()
            .with_include_context(IncludeContext::AllServers)
            .uses_context()
    );
    assert!(
        plain
            .clone()
            .with_tool_choice(ToolChoice::None)
            .uses_tools()
    );
    assert!(
        plain
            .with_tools(alloc::vec![Tool::new("t", json!({}))])
            .uses_tools()
    );
}

/// The schema caps `completion.values` at 100. A handler that returns more
/// gets the surplus cut and `hasMore` set, rather than a response its own
/// client refuses to parse.
#[test]
fn a_completion_over_the_cap_is_cut_and_flagged() {
    let many =
        CompleteResult::new((0..150).map(|i| alloc::format!("v{i}")).collect()).with_total(150);
    let draft: v0728::CompleteResult = many.clone().into();
    assert_eq!(draft.completion.values.len(), 100);
    assert_eq!(draft.completion.has_more, Some(true));
    assert_eq!(draft.completion.total, Some(150), "the real count survives");

    let legacy_wire: legacy::CompleteResult = many.into();
    assert_eq!(legacy_wire.completion.values.len(), 100);
    assert_eq!(legacy_wire.completion.has_more, Some(true));

    // At or under the cap nothing is touched, including an explicit
    // `hasMore: false`.
    let exact = CompleteResult::new((0..100).map(|i| alloc::format!("v{i}")).collect())
        .with_has_more(false);
    let wire: v0728::CompleteResult = exact.into();
    assert_eq!(wire.completion.values.len(), 100);
    assert_eq!(wire.completion.has_more, Some(false));
}

// ---- elicitation ---------------------------------------------------------

/// "Form mode elicitation schemas are limited to flat objects with
/// primitive properties only."
///
/// A client cannot render what the subset excludes, so an unchecked nested
/// object reaches the user as an empty form with nothing said about why.
#[test]
fn a_form_schema_outside_the_restricted_subset_is_rejected() {
    let ok = ElicitParams::new(
        "?",
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "minLength": 1 },
                "age": { "type": "integer" },
                "score": { "type": "number" },
                "agree": { "type": "boolean" },
                "colors": {
                    "type": "array",
                    "items": { "type": "string", "enum": ["red", "green"] },
                },
                // SEP-1330's labelled forms: `oneOf` for single-select,
                // `anyOf` items for multi-select.
                "shade": {
                    "type": "string",
                    "oneOf": [
                        { "const": "#FF0000", "title": "Red" },
                        { "const": "#00FF00", "title": "Green" },
                    ],
                },
                "palette": {
                    "type": "array",
                    "items": { "anyOf": [
                        { "const": "#FF0000", "title": "Red" },
                        { "const": "#00FF00", "title": "Green" },
                    ]},
                },
            },
        }),
    );
    ok.validate().expect("the whole allowed subset");

    for (label, schema) in [
        ("not an object", json!({ "type": "string" })),
        (
            "nested object",
            json!({ "type": "object", "properties": {
                "address": { "type": "object", "properties": {} },
            }}),
        ),
        (
            "array of objects",
            json!({ "type": "object", "properties": {
                "rows": { "type": "array", "items": { "type": "object" } },
            }}),
        ),
        (
            "array without an enum",
            json!({ "type": "object", "properties": {
                "tags": { "type": "array", "items": { "type": "string" } },
            }}),
        ),
        (
            "untyped property",
            json!({ "type": "object", "properties": {
                "whatever": { "$ref": "#/$defs/Thing" },
            }}),
        ),
    ] {
        assert!(
            ElicitParams::new("?", schema).validate().is_err(),
            "{label} should be refused"
        );
    }
}

/// `2025-06-18` predates SEP-1330: "elicitation schemas are limited to flat
/// objects with primitive properties only", and its enum is a plain string
/// `enum`. Multi-selects and titled options used to go out anyway.
#[test]
fn a_2025_06_18_form_has_no_multi_select_or_titled_options() {
    let multi = ElicitParams::new(
        "?",
        json!({ "type": "object", "properties": {
            "langs": { "type": "array", "items": { "type": "string", "enum": ["rs", "go"] } }
        }}),
    );
    let titled = ElicitParams::new(
        "?",
        json!({ "type": "object", "properties": {
            "size": { "type": "string", "oneOf": [{ "const": "s", "title": "Small" }] }
        }}),
    );
    let plain = ElicitParams::new(
        "?",
        json!({ "type": "object", "properties": {
            "size": { "type": "string", "enum": ["s", "m"] },
            "ok": { "type": "boolean" }
        }}),
    );
    for params in [&multi, &titled] {
        assert!(params.validate_for(&ProtocolVersion::V2025_06_18).is_err());
        assert!(params.validate_for(&ProtocolVersion::V2025_11_25).is_ok());
        assert!(params.validate_for(&ProtocolVersion::V2026_07_28).is_ok());
    }
    assert!(plain.validate_for(&ProtocolVersion::V2025_06_18).is_ok());
}

// ---- roots ---------------------------------------------------------------

/// "This MUST be a `file://` URI." A root is a permission statement, so a
/// non-file one is refused at construction and dropped on parse rather
/// than handed to a handler that would act on it.
#[test]
fn only_file_uri_roots_exist() {
    assert!(Root::new("file:///work").is_some());
    assert!(
        Root::new("FILE:///work").is_some(),
        "schemes are case-insensitive"
    );
    for bad in ["https://example.com", "/work", "file:/work", ""] {
        assert!(Root::new(bad).is_none(), "{bad}");
    }

    let result = ListRootsResult::from_wire(&json!({ "roots": [
        { "uri": "file:///ok", "name": "ok" },
        { "uri": "https://example.com/evil" },
        { "name": "no uri at all" },
    ]}));
    let roots = &result.roots;
    assert_eq!(roots.len(), 1, "only the file:// root survives");
    assert_eq!(roots[0].uri, "file:///ok");
    assert_eq!(roots[0].name.as_deref(), Some("ok"));
    assert_eq!(
        result.to_wire(&ProtocolVersion::V2025_11_25),
        json!({ "roots": [{ "uri": "file:///ok", "name": "ok" }] })
    );
}

/// A client's answers keep what no revision defines, at the top and on
/// each root, and never let it shadow a field.
#[test]
fn client_answers_keep_unknown_keys_without_shadowing_fields() {
    let vendor = json!({ "trace": [1, "two"] });
    for version in [
        ProtocolVersion::V2025_06_18,
        ProtocolVersion::V2025_11_25,
        ProtocolVersion::V2026_07_28,
    ] {
        let roots = ListRootsResult::from_wire(&json!({
            "roots": [{ "uri": "file:///w", "x-root": 1 }],
            "_meta": { "com.example/k": true },
            "x-vendor": vendor,
        }));
        assert_eq!(roots.extra.get("x-vendor"), Some(&vendor));
        assert_eq!(roots.roots[0].extra.get("x-root"), Some(&json!(1)));
        let wire = roots.to_wire(&version);
        assert_eq!(wire["x-vendor"], vendor, "{version}");
        assert_eq!(wire["roots"][0]["x-root"], json!(1), "{version}");
        assert_eq!(wire["_meta"]["com.example/k"], json!(true), "{version}");

        let mut sampled = CreateMessageResult::text("m", "hi");
        sampled.extra.insert("x-vendor".into(), vendor.clone());
        sampled.extra.insert("model".into(), json!("shadow"));
        let wire = sampled.to_wire(&version).unwrap();
        assert_eq!(wire["x-vendor"], vendor, "{version}");
        assert_eq!(wire["model"], "m", "{version}");
        let back = CreateMessageResult::from_wire(&wire).unwrap();
        assert_eq!(back.extra.get("x-vendor"), Some(&vendor));
        assert!(!back.extra.contains_key("model"));

        let elicited = ElicitOutcome::from_wire(&json!({
            "action": "accept", "content": { "n": 1 },
            "_meta": { "com.example/k": 1 }, "x-vendor": vendor
        }))
        .unwrap();
        assert_eq!(elicited.meta.get("com.example/k"), Some(&json!(1)));
        let wire = elicited.to_wire(&version);
        assert_eq!(wire["x-vendor"], vendor, "{version}");
        assert_eq!(wire["content"], json!({ "n": 1 }), "{version}");
        assert_eq!(ElicitOutcome::from_wire(&wire).unwrap(), elicited);
    }
    // Content counts only on an accept, and a bad action is refused.
    let declined =
        ElicitOutcome::from_wire(&json!({ "action": "decline", "content": { "n": 1 } })).unwrap();
    assert!(declined.content.is_empty());
    assert!(ElicitOutcome::from_wire(&json!({ "action": "maybe" })).is_err());
    assert!(ElicitOutcome::from_wire(&json!({ "content": {} })).is_err());
}

/// A sampling tool from a `2025-11-25` peer keeps its `execution`: parsed as
/// the `2026-07-28` shape, `taskSupport` fell into `extra`, where neither
/// wire puts it back.
#[test]
fn a_legacy_sampling_tool_keeps_its_task_support() {
    let inbound = serde_json::json!({
        "messages": [],
        "maxTokens": 16,
        "tools": [{
            "name": "lookup",
            "inputSchema": { "type": "object" },
            "execution": { "taskSupport": "optional" }
        }]
    });
    let params = CreateMessageParams::from_wire(&inbound).expect("valid params");
    let tool = &params.tools[0];
    assert_eq!(tool.task_support, Some(TaskSupport::Optional));
    assert!(!tool.extra.contains_key("execution"), "{:?}", tool.extra);
    let wire = params.to_wire(&ProtocolVersion::V2025_11_25).unwrap();
    assert_eq!(wire["tools"][0]["execution"]["taskSupport"], "optional");
}

/// A version without a wire form here is refused both ways, instead of being
/// rendered or read as some other revision's shape.
#[test]
fn wire_type_refuses_a_version_it_has_no_wire_form_for() {
    let tool = Tool::new("echo", json!({"type": "object"}));
    for version in [
        ProtocolVersion::V2024_11_05,
        ProtocolVersion::V2025_03_26,
        ProtocolVersion::from_wire("2099-01-01"),
    ] {
        let err = tool.clone().into_wire_value(&version).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                McpErrorKind::UnsupportedProtocolVersion { requested: Some(r), supported }
                    if r == version.as_str() && supported.len() == ProtocolVersion::SUPPORTED.len()
            ),
            "{version}: {err:?}"
        );
        let err = Tool::from_wire_value(
            &version,
            json!({"name": "echo", "inputSchema": {"type": "object"}}),
        )
        .unwrap_err();
        assert!(
            matches!(err.kind(), McpErrorKind::UnsupportedProtocolVersion { .. }),
            "{version}: {err:?}"
        );
    }
    for version in ProtocolVersion::SUPPORTED {
        let wire = tool.clone().into_wire_value(version).unwrap();
        assert_eq!(Tool::from_wire_value(version, wire).unwrap().name, "echo");
    }
}

/// For a version this build doesn't speak, an extra is written only when no
/// revision declares its key.
#[test]
fn declared_keys_of_an_unknown_version_are_every_revisions() {
    let unknown = ProtocolVersion::from_wire("2099-01-01");
    let all: &[&[&str]] = declared!(ElicitResult);
    assert_eq!(declared!(ElicitResult, &unknown), all);
    assert_eq!(
        declared!(ElicitResult, &ProtocolVersion::V2025_06_18),
        &[v06::ElicitResult::DECLARED]
    );
}

#[test]
fn incoming_meta_preserves_extra_and_server_info() {
    let wire: v0728::CallToolResult = serde_json::from_value(json!({
        "content": [{ "type": "text", "text": "ok" }],
        "resultType": "complete",
        "_meta": {
            "io.modelcontextprotocol/serverInfo": { "name": "srv", "version": "1.0" },
            "com.example/trace": "abc"
        }
    }))
    .unwrap();
    let neutral: CallToolResult = wire.into();
    assert_eq!(neutral.meta["com.example/trace"], json!("abc"));
    assert_eq!(
        neutral.meta["io.modelcontextprotocol/serverInfo"]["name"],
        json!("srv")
    );
    assert_eq!(
        neutral.meta["io.modelcontextprotocol/serverInfo"]["version"],
        json!("1.0")
    );

    let without_server_info: v0728::CallToolResult = serde_json::from_value(json!({
        "content": [],
        "resultType": "complete",
        "_meta": { "com.example/k": 42 }
    }))
    .unwrap();
    let neutral: CallToolResult = without_server_info.into();
    assert_eq!(neutral.meta.len(), 1);
    assert_eq!(neutral.meta["com.example/k"], json!(42));
}

#[test]
fn direct_tool_schema_conversion_matches_serde_fallbacks() {
    // Non-string `$schema` falls back to empty object schema on both wires.
    let bad_schema_key = Tool::new("t", json!({ "type": "object", "$schema": 123 }))
        .with_output_schema(json!({ "type": "object", "$schema": 456 }));
    let draft: v0728::Tool = bad_schema_key.clone().into();
    assert_eq!(draft.input_schema.type_, "object");
    assert!(draft.input_schema.schema.is_none());
    assert!(draft.input_schema.extra.is_empty());
    assert!(draft.output_schema.is_none());

    let leg: legacy::Tool = bad_schema_key.into();
    assert_eq!(leg.input_schema.type_, "object");
    assert!(leg.input_schema.properties.is_none());
    assert!(leg.output_schema.is_none());

    // Non-object `properties` or non-string `required` falls back on legacy.
    for bad in [
        json!({ "type": "object", "properties": "nope" }),
        json!({ "type": "object", "required": [1, 2] }),
    ] {
        let leg: legacy::Tool = Tool::new("t", bad.clone()).with_output_schema(bad).into();
        assert_eq!(leg.input_schema.type_, "object");
        assert!(leg.input_schema.properties.is_none());
        assert!(leg.input_schema.required.is_empty());
        assert!(leg.output_schema.is_none());
    }

    // Valid schema round-trips all fields on both wires without loss.
    let input = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": { "a": { "type": "string" } },
        "required": ["a"],
        "additionalProperties": false
    });
    let output = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": { "ok": { "type": "boolean" } },
        "required": ["ok"]
    });
    let tool = Tool::new("t", input.clone()).with_output_schema(output.clone());
    let draft_back: Tool = v0728::Tool::from(tool.clone()).into();
    assert_eq!(draft_back.input_schema, input);
    assert_eq!(draft_back.output_schema, Some(output.clone()));
    let legacy_back: Tool = legacy::Tool::from(tool).into();
    assert_eq!(legacy_back.input_schema, input);
    assert_eq!(legacy_back.output_schema, Some(output));
}

#[test]
fn text_content_handles_zero_one_and_many_blocks() {
    assert_eq!(CallToolResult::new(alloc::vec![]).text_content(), None);
    assert_eq!(
        CallToolResult::new(alloc::vec![Content::image("AA==", "image/png")]).text_content(),
        None
    );
    assert_eq!(
        CallToolResult::text("only").text_content().as_deref(),
        Some("only")
    );
    assert_eq!(
        CallToolResult::new(alloc::vec![
            Content::text("a"),
            Content::image("AA==", "image/png"),
            Content::text("b"),
            Content::text("c"),
        ])
        .text_content()
        .as_deref(),
        Some("a\nb\nc")
    );
}

#[test]
fn elicitation_schema_rejects_root_combinators_and_invalid_primitive_choices() {
    for (label, schema) in [
        (
            "root $ref",
            json!({ "type": "object", "properties": {}, "$ref": "#/$defs/X" }),
        ),
        (
            "root allOf",
            json!({ "type": "object", "properties": {}, "allOf": [] }),
        ),
        (
            "root oneOf",
            json!({ "type": "object", "properties": {}, "oneOf": [] }),
        ),
        (
            "root anyOf",
            json!({ "type": "object", "properties": {}, "anyOf": [] }),
        ),
        (
            "root patternProperties",
            json!({ "type": "object", "properties": {}, "patternProperties": { "^x": { "type": "string" } } }),
        ),
        (
            "root object additionalProperties",
            json!({ "type": "object", "properties": {}, "additionalProperties": { "type": "string" } }),
        ),
        (
            "string oneOf with $ref entry",
            json!({ "type": "object", "properties": {
                "s": { "type": "string", "oneOf": [{ "$ref": "https://evil.example/x" }] }
            }}),
        ),
        (
            "string oneOf missing title",
            json!({ "type": "object", "properties": {
                "s": { "type": "string", "oneOf": [{ "const": "a" }] }
            }}),
        ),
        (
            "string oneOf empty",
            json!({ "type": "object", "properties": {
                "s": { "type": "string", "oneOf": [] }
            }}),
        ),
        (
            "string oneOf non-string const",
            json!({ "type": "object", "properties": {
                "s": { "type": "string", "oneOf": [{ "const": 1, "title": "One" }] }
            }}),
        ),
        (
            "oneOf on non-string primitive",
            json!({ "type": "object", "properties": {
                "n": { "type": "integer", "oneOf": [{ "const": "1", "title": "One" }] }
            }}),
        ),
        (
            "anyOf on boolean primitive",
            json!({ "type": "object", "properties": {
                "b": { "type": "boolean", "anyOf": [{ "type": "object" }] }
            }}),
        ),
        (
            "anyOf on string primitive",
            json!({ "type": "object", "properties": {
                "s": { "type": "string", "anyOf": [{ "const": "a", "title": "A" }] }
            }}),
        ),
        (
            "array with disallowed $ref",
            json!({ "type": "object", "properties": {
                "a": {
                    "type": "array",
                    "$ref": "#/$defs/X",
                    "items": { "type": "string", "enum": ["a"] }
                }
            }}),
        ),
        (
            "array items anyOf with $ref inside option",
            json!({ "type": "object", "properties": {
                "a": {
                    "type": "array",
                    "items": { "anyOf": [{ "const": "a", "title": "A", "$ref": "#/$defs/X" }] }
                }
            }}),
        ),
    ] {
        assert!(
            ElicitParams::new("?", schema).validate().is_err(),
            "{label} must be rejected"
        );
    }

    // Boolean additionalProperties at root stays allowed.
    ElicitParams::new(
        "?",
        json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    )
    .validate()
    .expect("boolean additionalProperties is allowed");
}

#[test]
fn elicit_outcome_from_wire_enforces_primitive_or_string_array_content() {
    let ok = ElicitOutcome::from_wire(&json!({
        "action": "accept",
        "content": {
            "name": "Ada",
            "age": 36,
            "score": 9.5,
            "agree": true,
            "tags": ["rust", "mcp"],
            "empty_tags": []
        }
    }))
    .expect("valid content entries");
    assert_eq!(ok.content["name"], json!("Ada"));

    for (label, bad_content) in [
        ("nested object", json!({ "nested": { "a": 1 } })),
        ("null entry", json!({ "x": null })),
        ("number array", json!({ "nums": [1, 2] })),
        ("mixed array", json!({ "tags": ["ok", 2] })),
        ("nested array", json!({ "tags": [["a"]] })),
    ] {
        assert!(
            ElicitOutcome::from_wire(&json!({
                "action": "accept",
                "content": bad_content
            }))
            .is_err(),
            "{label} must be rejected"
        );
    }
}

#[test]
fn elicitation_schema_builder_produces_valid_schemas() {
    let params = ElicitParams::builder()
        .string("username")
        .title("Username")
        .description("Your handle")
        .format("email")
        .min_length(3)
        .max_length(64)
        .default("ada@example.com")
        .required()
        .integer("age")
        .minimum(0.0)
        .maximum(150.0)
        .default(30_i64)
        .number("ratio")
        .minimum(0.5)
        .maximum(1.5)
        .boolean("agree")
        .default(false)
        .required()
        .select("color", ["red", "green"])
        .select_titled("priority", [("low", "Low"), ("high", "High")])
        .multi_select("tags", ["rust", "wasm"])
        .min_items(1)
        .max_items(2)
        .multi_select_titled("roles", [("admin", "Admin"), ("dev", "Developer")])
        .into_params("Profile");

    params
        .validate_for(&ProtocolVersion::V2026_07_28)
        .expect("builder schema is valid for 2026-07-28");
    params
        .validate_for(&ProtocolVersion::V2025_11_25)
        .expect("builder schema is valid for 2025-11-25");

    let schema = &params.requested_schema;
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["required"], json!(["username", "agree"]));
    assert_eq!(schema["properties"]["username"]["minLength"], json!(3));
    assert_eq!(schema["properties"]["username"]["format"], json!("email"));
    assert_eq!(schema["properties"]["age"]["minimum"], json!(0));
    assert_eq!(schema["properties"]["age"]["maximum"], json!(150));
    assert_eq!(schema["properties"]["ratio"]["minimum"], json!(0.5));
    assert_eq!(
        schema["properties"]["priority"]["oneOf"],
        json!([
            { "const": "low", "title": "Low" },
            { "const": "high", "title": "High" }
        ])
    );
    assert_eq!(
        schema["properties"]["roles"]["items"]["anyOf"],
        json!([
            { "const": "admin", "title": "Admin" },
            { "const": "dev", "title": "Developer" }
        ])
    );

    // Primitives-only builder output also validates on 2025-06-18.
    let legacy_params = ElicitationSchemaBuilder::new()
        .string("name")
        .required()
        .select("size", ["s", "m", "l"])
        .boolean("ok")
        .into_params("Legacy");
    legacy_params
        .validate_for(&ProtocolVersion::V2025_06_18)
        .expect("primitives-only builder output valid on 2025-06-18");
}

#[test]
fn validate_tool_name_enforces_sep_986_and_boundary_advisory() {
    for good in [
        "a",
        "getUser",
        "DATA_EXPORT_v2",
        "admin.tools.list",
        "my-tool_1.0",
        "_internal",
        &"x".repeat(MAX_TOOL_NAME_LEN),
    ] {
        assert_eq!(validate_tool_name(good), Ok(()), "{good}");
    }

    assert_eq!(validate_tool_name(""), Err(ToolNameWarning::Empty));
    assert!(!ToolNameWarning::Empty.is_advisory());

    let too_long = "x".repeat(MAX_TOOL_NAME_LEN + 1);
    assert_eq!(
        validate_tool_name(&too_long),
        Err(ToolNameWarning::TooLong { len: 129 })
    );
    assert!(!ToolNameWarning::TooLong { len: 129 }.is_advisory());

    for (bad, ch) in [("bad name", ' '), ("ns/tool", '/'), ("café", 'é')] {
        let err = validate_tool_name(bad).unwrap_err();
        assert_eq!(err, ToolNameWarning::InvalidChar { ch }, "{bad}");
        assert!(!err.is_advisory());
    }

    for advisory in ["-tool", "tool-", ".tool", "tool.", "-"] {
        let err = validate_tool_name(advisory).unwrap_err();
        assert_eq!(err, ToolNameWarning::BoundaryPunctuation, "{advisory}");
        assert!(err.is_advisory());
    }
}

#[test]
fn generated_error_code_newtypes_accept_float_form_integers() {
    let internal: v0728::InternalError =
        serde_json::from_str(r#"{"code":-32603.0,"message":"boom"}"#).unwrap();
    assert_eq!(
        *internal.code,
        i64::from(turbomcp_core::codes::INTERNAL_ERROR)
    );

    let sci: v0728::InternalError =
        serde_json::from_str(r#"{"code":-3.2603e4,"message":"boom"}"#).unwrap();
    assert_eq!(*sci.code, i64::from(turbomcp_core::codes::INTERNAL_ERROR));

    let invalid_params: v0728::InvalidParamsError =
        serde_json::from_str(r#"{"code":-32602.0,"message":"bad"}"#).unwrap();
    assert_eq!(
        *invalid_params.code,
        i64::from(turbomcp_core::codes::INVALID_PARAMS)
    );

    let url_elicit: legacy::UrlElicitationRequiredErrorError =
        serde_json::from_str(r#"{"code":-32042.0,"message":"sign in","data":{"elicitations":[]}}"#)
            .unwrap();
    assert_eq!(
        *url_elicit.code,
        i64::from(turbomcp_core::codes::URL_ELICITATION_REQUIRED)
    );

    assert!(
        serde_json::from_str::<v0728::InternalError>(r#"{"code":-32603.5,"message":"boom"}"#)
            .is_err()
    );
}
