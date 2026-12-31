#![no_main]
//! SEP-2127 MCP Server Card untrusted document parser & validator: arbitrary
//! JSON payloads deserialized into `ServerCard` and checked by
//! `ServerCard::validate`, plus `default_url` URL resolution.
//! None may panic on arbitrary peer input.

use libfuzzer_sys::fuzz_target;
use turbomcp_protocol::server_card::{ServerCard, default_url};

fuzz_target!(|input: (String, String, String, Vec<u8>)| {
    let (name, description, endpoint_or_version, json_bytes) = input;

    let _ = default_url(&endpoint_or_version);

    let constructed = ServerCard::new(name, description)
        .with_version(endpoint_or_version.clone())
        .with_website_url(endpoint_or_version);
    let _ = constructed.validate();

    if let Ok(card) = serde_json::from_slice::<ServerCard>(&json_bytes) {
        let _ = card.validate();
    }
});
