//! What a peer's message may cost: the length of the names and URIs it sends,
//! and the size of a JSON Schema before anything compiles it.
//!
//! A name or URI arrives inside a body of up to a megabyte, and the SDK keeps
//! some (a subscription's URIs), matches some against templates (a resource
//! URI), echoes some (a progress token on every notification) and records
//! some in telemetry. [`MAX_NAME_BYTES`] and [`MAX_URI_BYTES`] bound them, far
//! above any real one.
//!
//! A tool's `inputSchema` and `outputSchema` and an elicitation's
//! `requestedSchema` can come from the other side of the connection, or from
//! a gateway's upstream, and compiling one costs time and memory with its
//! size and nesting. `2026-07-28` asks for a bound (basic/index.mdx,
//! "Composition-Keyword Resource Use": implementations "SHOULD apply
//! reasonable bounds, such as a maximum schema depth, a cap on the total
//! number of subschemas"). The server, the client and the gateway check every
//! schema against this one budget before they compile it.

use alloc::{borrow::Cow, collections::BTreeMap, format, rc::Rc, vec, vec::Vec};
use serde_json::Value;

/// The longest id the SDK keeps or echoes for a peer: a URL elicitation's
/// `elicitationId`, a string `progressToken`. Telemetry cuts a tool or prompt
/// name to it.
pub const MAX_NAME_BYTES: usize = 1024;

/// The longest resource URI a peer may name, to read, subscribe to, watch or
/// complete against. Telemetry cuts a URI to it.
pub const MAX_URI_BYTES: usize = 8 * 1024;

/// `text` cut to at most `max` bytes, on a character boundary, with `…`
/// appended when anything was cut: how a peer's string is quoted in an
/// error, a log line or a span.
#[must_use]
pub fn shortened(text: &str, max: usize) -> Cow<'_, str> {
    if text.len() <= max {
        return Cow::Borrowed(text);
    }
    Cow::Owned(format!("{}…", &text[..text.floor_char_boundary(max)]))
}

/// The deepest schema compiled (nesting of objects and arrays).
pub const MAX_SCHEMA_DEPTH: usize = 64;

/// The most JSON values a compiled schema may contain.
pub const MAX_SCHEMA_NODES: usize = 20_000;

/// The most schema values one instance value may be checked against, with
/// every `$ref` expanded. A few dozen definitions, each referring twice to
/// the next, are a small document whose expansion doubles per level:
/// validating one string against thirty levels took seconds.
pub const MAX_SCHEMA_EXPANSION: u64 = 100_000;

/// The most regular expressions a compiled schema may hold (`pattern`
/// values and `patternProperties` keys). Each compiles to up to
/// [`MAX_PATTERN_BYTES`], so the node budget alone allowed thousands.
pub const MAX_SCHEMA_PATTERNS: usize = 128;

/// The most a schema's regular expression may compile to, in bytes (the
/// engine's own default is 10 MiB).
pub const MAX_PATTERN_BYTES: usize = 1024 * 1024;

/// The most a schema's regular expression may grow its lazy DFA cache to.
pub const MAX_PATTERN_DFA_BYTES: usize = 1024 * 1024;

/// The most backtracking steps a schema's regular expression may take per
/// match, for the look-around and back-references only a backtracking engine
/// runs.
pub const MAX_PATTERN_BACKTRACK: usize = 1_000_000;

/// The most total string bytes (keys + string values, including regex patterns
/// and enum strings) a compiled schema may contain.
pub const MAX_SCHEMA_STRING_BYTES: usize = 256 * 1024;

/// The most bytes of `$id` and `$ref` URIs the budget check itself may
/// resolve. A relative `$id` resolves against its parent's, so one long
/// `$id` above thousands of short ones would otherwise make thousands of
/// long copies: a few hundred kilobytes of schema costing gigabytes before
/// anything compiles it.
const MAX_RESOLVED_ID_BYTES: usize = 8 * 1024 * 1024;

/// The schema budget, as messages quote it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SchemaBudget;

impl core::fmt::Display for SchemaBudget {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "depth {MAX_SCHEMA_DEPTH}, {MAX_SCHEMA_NODES} values, {MAX_SCHEMA_PATTERNS} patterns, \
             {MAX_SCHEMA_EXPANSION} values with references expanded"
        )
    }
}

/// Whether `schema` stays within [`MAX_SCHEMA_DEPTH`], [`MAX_SCHEMA_NODES`],
/// [`MAX_SCHEMA_PATTERNS`] and [`MAX_SCHEMA_EXPANSION`]. It walks at most
/// that many values (and each `$ref` target once), so checking costs no more
/// than the budget allows.
#[must_use]
pub fn schema_within_budget(schema: &Value) -> bool {
    within_structure(schema) && expansion(schema) <= MAX_SCHEMA_EXPANSION
}

/// The depth, size, string bytes and pattern count of the document itself.
fn within_structure(schema: &Value) -> bool {
    let mut nodes = 0usize;
    let mut patterns = 0usize;
    let mut string_bytes = 0usize;
    let mut stack = vec![(schema, 1usize)];
    while let Some((value, depth)) = stack.pop() {
        nodes += 1;
        if nodes > MAX_SCHEMA_NODES || depth > MAX_SCHEMA_DEPTH {
            return false;
        }
        match value {
            Value::String(s) => {
                string_bytes = string_bytes.saturating_add(s.len());
                if string_bytes > MAX_SCHEMA_STRING_BYTES {
                    return false;
                }
            }
            Value::Array(items) => {
                if nodes
                    .saturating_add(stack.len())
                    .saturating_add(items.len())
                    > MAX_SCHEMA_NODES
                {
                    return false;
                }
                stack.extend(items.iter().map(|v| (v, depth + 1)));
            }
            Value::Object(map) => {
                if map.get("pattern").is_some_and(Value::is_string) {
                    patterns += 1;
                }
                if let Some(Value::Object(by_pattern)) = map.get("patternProperties") {
                    patterns += by_pattern.len();
                }
                if patterns > MAX_SCHEMA_PATTERNS {
                    return false;
                }
                for key in map.keys() {
                    string_bytes = string_bytes.saturating_add(key.len());
                    if string_bytes > MAX_SCHEMA_STRING_BYTES {
                        return false;
                    }
                }
                if nodes.saturating_add(stack.len()).saturating_add(map.len()) > MAX_SCHEMA_NODES {
                    return false;
                }
                stack.extend(map.values().map(|v| (v, depth + 1)));
            }
            _ => {}
        }
    }
    true
}

/// Resolve a possibly-relative `$id` against `base` (RFC 3986-lite, `no_std`).
fn resolve_id<'a>(base: &str, id: &'a str) -> Cow<'a, str> {
    let id = id.split('#').next().unwrap_or(id);
    if id.is_empty() {
        return Cow::Owned(alloc::string::String::from(base));
    }
    if id.contains("://") || base.is_empty() {
        return Cow::Borrowed(id);
    }
    if id.starts_with('/') {
        if let Some(scheme_end) = base.find("://") {
            let after_scheme = &base[scheme_end + 3..];
            let auth_end = after_scheme
                .find('/')
                .map_or(base.len(), |i| scheme_end + 3 + i);
            return Cow::Owned(format!("{}{}", &base[..auth_end], id));
        }
        return Cow::Borrowed(id);
    }
    let dir_end = base.rfind('/').map_or(0, |i| i + 1);
    Cow::Owned(format!("{}{}", &base[..dir_end], id))
}

/// How many values validating one instance value could visit, each `$ref` /
/// `$dynamicRef` / `$recursiveRef` counted as the size of what it names.
/// Fully iterative so deep reference chains never risk call-stack overflow on
/// WASM or small worker stacks.
fn expansion(schema: &Value) -> u64 {
    expansion_impl(schema)
}

/// A resolved base URI. Every value under a resource shares its resource's
/// one copy, so the traversal holds a pointer per value, not a string.
type Base = Rc<str>;

/// A value's address, the key under which its resolved `$id` and its size
/// are remembered.
fn address(value: &Value) -> usize {
    core::ptr::from_ref(value) as usize
}

fn expansion_impl(schema: &Value) -> u64 {
    let mut ids: BTreeMap<Base, &Value> = BTreeMap::new();
    // Anchors per resource, keyed by the resource's base and then the name.
    let mut anchors: BTreeMap<Base, BTreeMap<&str, &Value>> = BTreeMap::new();
    let mut any_anchors: BTreeMap<&str, Vec<(&Value, Base)>> = BTreeMap::new();
    let mut recursive_anchors: Vec<(&Value, Base)> = Vec::new();
    // Each `$id`-bearing value's resolved base, worked out once, here, from
    // its place in the document, which is where a schema's base comes from.
    let mut bases: BTreeMap<usize, Base> = BTreeMap::new();
    let mut resolved_bytes = 0usize;

    let mut stack: Vec<(&Value, Base)> = vec![(schema, Base::from(""))];
    while let Some((value, base)) = stack.pop() {
        match value {
            Value::Object(map) => {
                let current_base = if let Some(Value::String(raw_id)) = map.get("$id") {
                    let resolved = resolve_id(&base, raw_id);
                    resolved_bytes = resolved_bytes.saturating_add(resolved.len());
                    if resolved_bytes > MAX_RESOLVED_ID_BYTES {
                        return u64::MAX;
                    }
                    let resolved_base = Base::from(resolved.as_ref());
                    ids.entry(Rc::clone(&resolved_base)).or_insert(value);
                    if resolved.as_ref() != raw_id.as_str() {
                        ids.entry(Base::from(raw_id.as_str())).or_insert(value);
                    }
                    bases.insert(address(value), Rc::clone(&resolved_base));
                    resolved_base
                } else {
                    base
                };
                for key in ["$anchor", "$dynamicAnchor"] {
                    if let Some(Value::String(name)) = map.get(key) {
                        // Keep the first definition per (resource, anchor) so a
                        // later decoy cannot shadow an earlier anchor.
                        anchors
                            .entry(Rc::clone(&current_base))
                            .or_default()
                            .entry(name.as_str())
                            .or_insert(value);
                        any_anchors
                            .entry(name.as_str())
                            .or_default()
                            .push((value, Rc::clone(&current_base)));
                    }
                }
                if map.get("$recursiveAnchor").and_then(Value::as_bool) == Some(true) {
                    recursive_anchors.push((value, Rc::clone(&current_base)));
                }
                for child in map.values() {
                    stack.push((child, Rc::clone(&current_base)));
                }
            }
            Value::Array(items) => {
                for child in items {
                    stack.push((child, Rc::clone(&base)));
                }
            }
            _ => {}
        }
    }

    let mut sizer = Sizer {
        root: schema,
        ids,
        anchors,
        any_anchors,
        recursive_anchors,
        bases,
        resolved_bytes,
        sized: BTreeMap::new(),
        over: false,
    };
    sizer.size_iterative(schema)
}

/// Works out [`expansion`] iteratively, remembering each target's size by address.
struct Sizer<'a> {
    root: &'a Value,
    ids: BTreeMap<Base, &'a Value>,
    anchors: BTreeMap<Base, BTreeMap<&'a str, &'a Value>>,
    any_anchors: BTreeMap<&'a str, Vec<(&'a Value, Base)>>,
    recursive_anchors: Vec<(&'a Value, Base)>,
    bases: BTreeMap<usize, Base>,
    /// Bytes of URIs resolved so far, both passes together.
    resolved_bytes: usize,
    sized: BTreeMap<usize, u64>,
    over: bool,
}

impl<'a> Sizer<'a> {
    /// Deeper than any document the structural check passes, plus a chain of
    /// references; past it the schema is over budget.
    const MAX_NESTING: usize = 4 * MAX_SCHEMA_DEPTH;

    fn size_iterative(&mut self, root: &'a Value) -> u64 {
        struct Frame<'a> {
            address: usize,
            children: Vec<(&'a Value, Base)>,
            next_child: usize,
            total: u64,
            min_cycle: Option<usize>,
        }

        let mut frames: Vec<Frame<'a>> = Vec::new();
        let mut active: Vec<usize> = Vec::new();

        let push_node = |sizer: &mut Self,
                         frames: &mut Vec<Frame<'a>>,
                         active: &mut Vec<usize>,
                         value: &'a Value,
                         base: Base|
         -> Option<(u64, Option<usize>)> {
            if sizer.over || frames.len() > Self::MAX_NESTING {
                sizer.over = true;
                return Some((u64::MAX, None));
            }
            let address = address(value);
            if let Some(&known) = sizer.sized.get(&address) {
                return Some((known, None));
            }
            if let Some(cycle_idx) = active.iter().position(|&a| a == address) {
                return Some((1, Some(cycle_idx)));
            }
            let mut children = Vec::new();
            match value {
                Value::Object(map) => {
                    let current_base = sizer.bases.get(&address).cloned().unwrap_or(base);
                    for (key, child) in map {
                        children.push((child, Rc::clone(&current_base)));
                        if matches!(key.as_str(), "$ref" | "$dynamicRef" | "$recursiveRef")
                            && let Value::String(reference) = child
                        {
                            for (target, target_base) in
                                sizer.resolve_all(&current_base, key, reference)
                            {
                                children.push((target, target_base));
                            }
                        }
                    }
                }
                Value::Array(items) => {
                    for child in items {
                        children.push((child, Rc::clone(&base)));
                    }
                }
                _ => {}
            }
            active.push(address);
            frames.push(Frame {
                address,
                children,
                next_child: 0,
                total: 1,
                min_cycle: None,
            });
            None
        };

        if let Some((total, _)) = push_node(self, &mut frames, &mut active, root, Base::from("")) {
            return total;
        }

        let mut last_result = (0u64, None);
        while let Some(top) = frames.last_mut() {
            if self.over {
                return u64::MAX;
            }
            if top.next_child < top.children.len() {
                let (child, child_base) = top.children[top.next_child].clone();
                top.next_child += 1;
                if let Some((child_total, child_cycle)) =
                    push_node(self, &mut frames, &mut active, child, child_base)
                {
                    let top = frames.last_mut().expect("frame exists");
                    top.total = top.total.saturating_add(child_total);
                    if top.total > MAX_SCHEMA_EXPANSION {
                        self.over = true;
                        return u64::MAX;
                    }
                    if let Some(idx) = child_cycle {
                        top.min_cycle = Some(top.min_cycle.map_or(idx, |m| m.min(idx)));
                    }
                }
            } else {
                let done = frames.pop().expect("frame exists");
                let my_idx = active.len() - 1;
                active.pop();
                let depends_on_ancestor = done.min_cycle.is_some_and(|idx| idx < my_idx);
                if !depends_on_ancestor {
                    self.sized.insert(done.address, done.total);
                }
                let propagated = done.min_cycle.filter(|&idx| idx < my_idx);
                if let Some(parent) = frames.last_mut() {
                    parent.total = parent.total.saturating_add(done.total);
                    if parent.total > MAX_SCHEMA_EXPANSION {
                        self.over = true;
                        return u64::MAX;
                    }
                    if let Some(idx) = propagated {
                        parent.min_cycle = Some(parent.min_cycle.map_or(idx, |m| m.min(idx)));
                    }
                } else {
                    last_result = (done.total, propagated);
                }
            }
        }
        last_result.0
    }

    /// `resolved`, once charged against [`MAX_RESOLVED_ID_BYTES`] if
    /// resolving it built a new string; `None` (and over budget) past the
    /// cap.
    fn charged<'r>(&mut self, resolved: Cow<'r, str>) -> Option<Cow<'r, str>> {
        if let Cow::Owned(uri) = &resolved {
            self.resolved_bytes = self.resolved_bytes.saturating_add(uri.len());
            if self.resolved_bytes > MAX_RESOLVED_ID_BYTES {
                self.over = true;
                return None;
            }
        }
        Some(resolved)
    }

    /// Resolve every local target a `$ref`, `$dynamicRef`, or `$recursiveRef`
    /// could resolve to, paired with the target's enclosing resource base URI,
    /// including scoped `$anchor`s and relative `$id`s.
    fn resolve_all(
        &mut self,
        current_base: &Base,
        keyword: &str,
        reference: &str,
    ) -> Vec<(&'a Value, Base)> {
        if keyword == "$recursiveRef" && reference == "#" {
            let mut out = self.recursive_anchors.clone();
            if out.is_empty() {
                let root_base = self
                    .bases
                    .get(&address(self.root))
                    .cloned()
                    .unwrap_or_else(|| Base::from(""));
                out.push((self.root, root_base));
            }
            return out;
        }
        let (base_uri, base_node, fragment) = match reference.split_once('#') {
            Some((base, fragment)) => {
                if base.is_empty() {
                    let node = self.ids.get(current_base).copied().unwrap_or(self.root);
                    (Rc::clone(current_base), node, fragment)
                } else {
                    let Some(resolved) = self.charged(resolve_id(current_base, base)) else {
                        return Vec::new();
                    };
                    let Some(&node) = self
                        .ids
                        .get(resolved.as_ref())
                        .or_else(|| self.ids.get(base))
                    else {
                        return Vec::new();
                    };
                    let node_base = self
                        .bases
                        .get(&address(node))
                        .cloned()
                        .unwrap_or_else(|| Base::from(resolved.as_ref()));
                    (node_base, node, fragment)
                }
            }
            None => {
                let Some(resolved) = self.charged(resolve_id(current_base, reference)) else {
                    return Vec::new();
                };
                return self
                    .ids
                    .get(resolved.as_ref())
                    .or_else(|| self.ids.get(reference))
                    .copied()
                    .map(|node| {
                        let node_base = self
                            .bases
                            .get(&address(node))
                            .cloned()
                            .unwrap_or_else(|| Base::from(resolved.as_ref()));
                        (node, node_base)
                    })
                    .into_iter()
                    .collect();
            }
        };
        if !fragment.is_empty() && !fragment.starts_with('/') {
            // Dynamic refs may resolve to any matching dynamicAnchor in scope;
            // static anchors prefer the current resource's scoped definition.
            if keyword == "$dynamicRef" {
                return self.any_anchors.get(fragment).cloned().unwrap_or_default();
            }
            if let Some(&target) = self
                .anchors
                .get(&base_uri)
                .and_then(|named| named.get(fragment))
            {
                return vec![(target, base_uri)];
            }
            return self
                .any_anchors
                .get(fragment)
                .and_then(|v| v.first().cloned())
                .into_iter()
                .collect();
        }
        let mut at = base_node;
        let mut at_base = self.bases.get(&address(at)).cloned().unwrap_or(base_uri);
        for segment in fragment.split('/').skip(1) {
            let decoded = percent_decode(segment);
            let segment = decoded.replace("~1", "/").replace("~0", "~");
            at = match at {
                Value::Object(map) => match map.get(&segment) {
                    Some(next) => next,
                    None => return Vec::new(),
                },
                Value::Array(items) => {
                    match parse_rfc6901_index(&segment).and_then(|i| items.get(i)) {
                        Some(next) => next,
                        None => return Vec::new(),
                    }
                }
                _ => return Vec::new(),
            };
            if let Some(next_base) = self.bases.get(&address(at)) {
                at_base = Rc::clone(next_base);
            }
        }
        vec![(at, at_base)]
    }
}

/// RFC 6901 §4 array index: `"0"` or `[1-9][0-9]*` (rejects `"01"`, `"+1"`).
fn parse_rfc6901_index(segment: &str) -> Option<usize> {
    let bytes = segment.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes == b"0" {
        return Some(0);
    }
    if !matches!(bytes[0], b'1'..=b'9') || !bytes[1..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    segment.parse::<usize>().ok()
}

/// Percent-decode an RFC 6901 §6 URI fragment segment (no_std).
fn percent_decode(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&b'%') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    match alloc::string::String::from_utf8(out) {
        Ok(s) => Cow::Owned(s),
        Err(e) => Cow::Owned(alloc::string::String::from_utf8_lossy(e.as_bytes()).into_owned()),
    }
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use serde_json::{Map, json};

    #[test]
    fn a_long_string_is_cut_on_a_character_boundary() {
        assert_eq!(shortened("short", 8), "short");
        assert_eq!(shortened("abcdefgh", 4), "abcd…");
        // "é" is two bytes: a cut inside it backs up to before it.
        assert_eq!(shortened("aé", 2), "a…");
    }

    /// A chain of definitions each naming the next twice is a small
    /// document with an exponential expansion; a recursive one is fine.
    #[test]
    fn a_reference_diamond_is_over_budget_and_recursion_is_not() {
        let diamond = |depth: usize| {
            let mut defs = Map::new();
            for i in 0..depth {
                let next = format!("#/$defs/d{}", i + 1);
                defs.insert(
                    format!("d{i}"),
                    json!({ "allOf": [ { "$ref": next }, { "$ref": next } ] }),
                );
            }
            defs.insert(format!("d{depth}"), json!({ "type": "string" }));
            json!({ "$defs": defs, "$ref": "#/$defs/d0" })
        };
        assert!(schema_within_budget(&diamond(8)));
        assert!(!schema_within_budget(&diamond(30)));

        // The same diamond ending in a reference back to the root: no size
        // below the root can be remembered, so without the stop at the budget
        // this is sized along each of its 2^60 paths and never returns.
        let mut looped = diamond(60);
        looped["$defs"]["d60"] = json!({ "$ref": "#" });
        assert!(!schema_within_budget(&looped));

        let tree = json!({
            "$defs": { "node": {
                "type": "object",
                "properties": { "children": { "type": "array", "items": { "$ref": "#/$defs/node" } } }
            } },
            "$ref": "#/$defs/node"
        });
        assert!(schema_within_budget(&tree));

        // An `$anchor` names a target as well as a pointer does.
        let mut anchored = Map::new();
        for i in 0..30 {
            let mut def = json!({ "allOf": [ { "$ref": format!("#a{}", i + 1) }, { "$ref": format!("#a{}", i + 1) } ] });
            def["$anchor"] = json!(format!("a{i}"));
            anchored.insert(format!("d{i}"), def);
        }
        anchored.insert("d30".into(), json!({ "$anchor": "a30", "type": "string" }));
        assert!(!schema_within_budget(
            &json!({ "$defs": anchored, "$ref": "#a0" })
        ));

        // `$dynamicAnchor` + `$dynamicRef` diamond must also be caught.
        let mut dyn_anchored = Map::new();
        for i in 0..30 {
            let mut def = json!({
                "allOf": [
                    { "$dynamicRef": format!("#da{}", i + 1) },
                    { "$dynamicRef": format!("#da{}", i + 1) }
                ]
            });
            def["$dynamicAnchor"] = json!(format!("da{i}"));
            dyn_anchored.insert(format!("d{i}"), def);
        }
        dyn_anchored.insert(
            "d30".into(),
            json!({ "$dynamicAnchor": "da30", "type": "string" }),
        );
        assert!(!schema_within_budget(
            &json!({ "$defs": dyn_anchored, "$dynamicRef": "#da0" })
        ));

        // Percent-encoded RFC 6901 fragment pointers (`%24defs` == `$defs`).
        let mut encoded = Map::new();
        for i in 0..30 {
            let next = format!("#/%24defs/d{}", i + 1);
            encoded.insert(
                format!("d{i}"),
                json!({ "allOf": [ { "$ref": next }, { "$ref": next } ] }),
            );
        }
        encoded.insert("d30".into(), json!({ "type": "string" }));
        assert!(!schema_within_budget(
            &json!({ "$defs": encoded, "$ref": "#/%24defs/d0" })
        ));
    }

    /// A diamond is caught however its references are spelled: through
    /// array indexes, through names a pointer has to escape, through `$id`s
    /// (relative, absolute-path and absolute) and through an anchor scoped
    /// to one of them. A reference the check couldn't follow would be
    /// expansion it didn't count, so each shape must be within budget when
    /// shallow and over it when deep.
    #[test]
    fn a_diamond_is_over_budget_however_its_references_are_spelled() {
        let indexed = |depth: usize| {
            let mut list = Vec::new();
            for i in 0..depth {
                let next = format!("#/$defs/list/{}", i + 1);
                list.push(json!({ "allOf": [ { "$ref": next }, { "$ref": next } ] }));
            }
            list.push(json!({ "type": "string" }));
            json!({ "$defs": { "list": list }, "$ref": "#/$defs/list/0" })
        };
        let escaped = |depth: usize| {
            let mut defs = Map::new();
            for i in 0..depth {
                let hex = if i % 2 == 0 { "%4a" } else { "%4A" };
                let next = format!("#/$defs/d{}%20{hex}~1~0", i + 1);
                defs.insert(
                    format!("d{i} J/~"),
                    json!({ "allOf": [ { "$ref": next }, { "$ref": next } ] }),
                );
            }
            defs.insert(format!("d{depth} J/~"), json!({ "type": "string" }));
            json!({ "$defs": defs, "$ref": "#/$defs/d0%20J~1~0" })
        };
        let identified = |depth: usize| {
            let mut defs = Map::new();
            for i in 0..depth {
                let next = i + 1;
                let next = match i % 4 {
                    0 => [format!("d{next}.json"), format!("d{next}.json#")],
                    1 => [
                        format!("/schemas/d{next}.json"),
                        format!("/schemas/d{next}.json"),
                    ],
                    2 => [format!("d{next}.json#start"), format!("d{next}.json#start")],
                    _ => {
                        let absolute = format!("https://example.com/schemas/d{next}.json");
                        [absolute.clone(), absolute]
                    }
                };
                defs.insert(
                    format!("d{i}"),
                    json!({
                        "$id": format!("d{i}.json"),
                        "$anchor": "start",
                        "allOf": [ { "$ref": next[0] }, { "$ref": next[1] } ]
                    }),
                );
            }
            defs.insert(
                format!("d{depth}"),
                json!({ "$id": format!("d{depth}.json"), "$anchor": "start", "type": "string" }),
            );
            json!({
                "$id": "https://example.com/schemas/root.json",
                "$defs": defs,
                "$ref": "d0.json"
            })
        };
        for (shape, build) in [
            ("indexed", &indexed as &dyn Fn(usize) -> Value),
            ("escaped", &escaped),
            ("identified", &identified),
        ] {
            assert!(schema_within_budget(&build(8)), "{shape} at depth 8");
            assert!(!schema_within_budget(&build(30)), "{shape} at depth 30");
        }

        // `$recursiveRef: "#"` goes to the nearest `$recursiveAnchor`, or
        // to the root: recursion, not expansion.
        let mut recursive = json!({
            "$recursiveAnchor": true,
            "type": "object",
            "properties": { "kids": { "type": "array", "items": { "$recursiveRef": "#" } } }
        });
        assert!(schema_within_budget(&recursive));
        recursive
            .as_object_mut()
            .unwrap()
            .remove("$recursiveAnchor");
        assert!(schema_within_budget(&recursive));
    }

    #[test]
    fn cross_resource_pointer_ref_uses_target_base_uri() {
        let build = |depth: usize| {
            let mut defs = Map::new();
            for i in 0..depth {
                defs.insert(
                    format!("d{i}"),
                    json!({
                        "$id": format!("d{i}.json"),
                        "$defs": {
                            "entry": {
                                "allOf": [
                                    { "$ref": format!("d{}.json#/$defs/entry", i + 1) },
                                    { "$ref": format!("d{}.json#/$defs/entry", i + 1) }
                                ]
                            }
                        }
                    }),
                );
            }
            defs.insert(
                format!("d{depth}"),
                json!({
                    "$id": format!("d{depth}.json"),
                    "$defs": { "entry": { "type": "string" } }
                }),
            );
            json!({
                "$id": "https://a.example/root.json",
                "$defs": {
                    "sub": {
                        "$id": "https://b.example/sub/index.json",
                        "$defs": defs
                    }
                },
                "$ref": "#/$defs/sub/$defs/d0/$defs/entry"
            })
        };
        assert!(schema_within_budget(&build(8)));
        assert!(!schema_within_budget(&build(30)));
    }

    #[test]
    fn pointer_segments_decode_as_rfc_6901_says() {
        assert_eq!(parse_rfc6901_index("0"), Some(0));
        assert_eq!(parse_rfc6901_index("12"), Some(12));
        for bad in ["", "01", "+1", "-1", "1a", "-"] {
            assert_eq!(parse_rfc6901_index(bad), None, "{bad}");
        }
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("%e2%82%AC"), "€");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        assert_eq!(percent_decode("%ff"), "\u{FFFD}");
    }

    /// Each limit on the document itself holds on its own.
    #[test]
    fn every_structural_limit_holds() {
        let long = "x".repeat(MAX_SCHEMA_STRING_BYTES + 1);
        assert!(!schema_within_budget(&json!({ "description": long })));

        let mut long_keys = Map::new();
        for i in 0..=MAX_SCHEMA_STRING_BYTES / 1000 {
            long_keys.insert(format!("{i:01000}"), json!(true));
        }
        assert!(!schema_within_budget(&json!({ "properties": long_keys })));

        assert!(!schema_within_budget(
            &json!({ "enum": vec![0; MAX_SCHEMA_NODES] })
        ));
        assert!(schema_within_budget(
            &json!({ "enum": vec![0; MAX_SCHEMA_NODES / 2] })
        ));

        let by_pattern = |n: usize| {
            let patterns: Map<String, Value> =
                (0..n).map(|i| (format!("^p{i}$"), json!({}))).collect();
            json!({ "patternProperties": patterns })
        };
        assert!(schema_within_budget(&by_pattern(MAX_SCHEMA_PATTERNS)));
        assert!(!schema_within_budget(&by_pattern(MAX_SCHEMA_PATTERNS + 1)));
    }

    #[test]
    fn the_patterns_a_schema_holds_are_bounded() {
        let many = |n: usize| {
            let properties: Map<String, Value> = (0..n)
                .map(|i| {
                    (
                        alloc::format!("p{i}"),
                        json!({ "type": "string", "pattern": "^a+$" }),
                    )
                })
                .collect();
            json!({ "type": "object", "properties": properties })
        };
        assert!(schema_within_budget(&many(MAX_SCHEMA_PATTERNS)));
        assert!(!schema_within_budget(&many(MAX_SCHEMA_PATTERNS + 1)));
        // A property that happens to be named `pattern` is not one.
        assert!(schema_within_budget(
            &json!({ "properties": { "pattern": { "type": "string" } } })
        ));
    }

    #[test]
    fn depth_and_size_are_both_bounded() {
        assert!(schema_within_budget(
            &json!({ "type": "object", "properties": { "a": { "type": "string" } } })
        ));

        let mut deep = json!({ "type": "object" });
        for _ in 0..MAX_SCHEMA_DEPTH {
            deep = json!({ "type": "object", "properties": { "x": deep } });
        }
        assert!(!schema_within_budget(&deep));

        let wide: Map<String, Value> = (0..MAX_SCHEMA_NODES)
            .map(|i| (alloc::format!("p{i}"), json!({ "type": "string" })))
            .collect();
        assert!(!schema_within_budget(
            &json!({ "type": "object", "properties": wide })
        ));
    }
}
