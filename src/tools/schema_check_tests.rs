//! Tests for the tool-schema gate (`schema_check::validate`).
//!
//! Background (Round-3 poison-tool incident): a model-authored
//! `-- schema:` header with a prose-filled `pattern` field passed every
//! load-time check and then 400'd every LLM request that advertised the
//! tool — wiping out all downstream tasks for that seed. These tests pin
//! the gate: a schema that reaches the LLM endpoint must be structurally
//! sound (types, properties, required ⊆ properties, enum, patterns).

use serde_json::{Value, json};

use crate::tools::schema_check::{extract_schema_from_code, validate};

fn err_of(v: &Value) -> String {
    validate(v).expect_err("schema should have been rejected")
}

fn ok(v: &Value) {
    validate(v).unwrap_or_else(|e| panic!("schema should be valid, got: {e}"));
}

#[test]
fn minimal_object_schema_is_valid() {
    ok(&json!({ "type": "object", "properties": {} }));
}

#[test]
fn missing_top_level_type_is_legal() {
    // Legal JSON Schema; the loader defaults it to "object".
    ok(&json!({ "properties": { "x": { "type": "string" } } }));
}

#[test]
fn rich_but_valid_schema_passes() {
    ok(&json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "pattern": "^[a-z][a-z0-9_]*$", "description": "tool name" },
            "count": { "type": "integer", "minimum": 1 },
            "mode": { "type": "string", "enum": ["fast", "slow"] },
            "tags": { "type": "array", "items": { "type": "string" } },
            "opts": {
                "type": "object",
                "properties": { "deep": { "type": "boolean" } },
                "required": ["deep"]
            }
        },
        "required": ["name"]
    }));
}

#[test]
fn ecma262_style_pattern_with_lookahead_is_valid() {
    // JSON Schema patterns are ECMA-262 regexes; lookaheads must not be
    // false-rejected (the `regex` crate would reject them).
    ok(&json!({
        "type": "object",
        "properties": { "id": { "type": "string", "pattern": "^(?!_)[A-Za-z0-9_]+$" } }
    }));
}

#[test]
fn non_object_schema_is_rejected() {
    for bad in [json!([1, 2, 3]), json!("string"), json!(42), json!(null)] {
        let e = err_of(&bad);
        assert!(e.contains("object"), "error should mention object: {e}");
    }
}

#[test]
fn unknown_top_level_type_is_rejected() {
    let e = err_of(&json!({ "type": "objekt", "properties": {} }));
    assert!(e.contains("type"), "error should mention type: {e}");
}

#[test]
fn type_array_with_bad_member_is_rejected() {
    let e = err_of(&json!({ "type": ["object", "strng"] }));
    assert!(e.contains("strng"), "error should name the bad member: {e}");
}

#[test]
fn properties_not_an_object_is_rejected() {
    let e = err_of(&json!({ "type": "object", "properties": "nope" }));
    assert!(
        e.contains("properties"),
        "error should mention properties: {e}"
    );
}

#[test]
fn property_value_not_an_object_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "x": "string" }
    }));
    assert!(e.contains("x"), "error should name the property: {e}");
}

#[test]
fn nested_bad_type_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "x": { "type": "sting" } }
    }));
    assert!(e.contains("sting"), "error should name the bad type: {e}");
}

#[test]
fn required_not_an_array_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "x": { "type": "string" } },
        "required": "x"
    }));
    assert!(e.contains("required"), "error should mention required: {e}");
}

#[test]
fn required_entry_missing_from_properties_is_rejected() {
    // The classic silent killer: `required` naming a property that does
    // not exist (or after sanitize dropped it) — strict grammar
    // compilers reject the whole schema.
    let e = err_of(&json!({
        "type": "object",
        "properties": { "x": { "type": "string" } },
        "required": ["x", "y"]
    }));
    assert!(e.contains("y"), "error should name the missing key: {e}");
}

#[test]
fn required_non_string_element_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "x": { "type": "string" } },
        "required": [1]
    }));
    assert!(e.contains("required"), "error should mention required: {e}");
}

#[test]
fn empty_enum_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "m": { "type": "string", "enum": [] } }
    }));
    assert!(e.contains("enum"), "error should mention enum: {e}");
}

#[test]
fn enum_not_an_array_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "m": { "type": "string", "enum": "fast" } }
    }));
    assert!(e.contains("enum"), "error should mention enum: {e}");
}

#[test]
fn prose_pattern_is_rejected() {
    // The Round-3 poison: descriptive text in `pattern`.
    let e = err_of(&json!({
        "type": "object",
        "properties": { "name": { "type": "string", "pattern": "the name of the tool to call" } }
    }));
    assert!(
        e.to_lowercase().contains("pattern"),
        "error should mention pattern: {e}"
    );
}

#[test]
fn invalid_regex_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "name": { "type": "string", "pattern": "([" } }
    }));
    assert!(e.to_lowercase().contains("pattern"), "error: {e}");
}

#[test]
fn non_string_pattern_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "name": { "type": "string", "pattern": 5 } }
    }));
    assert!(e.to_lowercase().contains("pattern"), "error: {e}");
}

#[test]
fn items_not_an_object_is_rejected() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "xs": { "type": "array", "items": "string" } }
    }));
    assert!(e.contains("items"), "error should mention items: {e}");
}

#[test]
fn anyof_branches_are_validated() {
    let e = err_of(&json!({
        "type": "object",
        "properties": { "v": { "anyOf": [ { "type": "string" }, { "type": "objekt" } ] } }
    }));
    assert!(
        e.contains("objekt"),
        "error should reach the anyOf branch: {e}"
    );
}

#[test]
fn pathologically_deep_schema_is_rejected() {
    // Build 20 nested object levels — past the depth cap.
    let mut node = json!({ "type": "object", "properties": {} });
    for _ in 0..20 {
        node = json!({ "type": "object", "properties": { "n": node } });
    }
    let e = err_of(&node);
    assert!(
        e.to_lowercase().contains("depth"),
        "error should mention depth: {e}"
    );
}

#[test]
fn moderately_nested_schema_within_depth_is_valid() {
    let mut node = json!({ "type": "boolean" });
    for _ in 0..5 {
        node = json!({ "type": "object", "properties": { "n": node } });
    }
    ok(&node);
}

// ---------------------------------------------------------------------------
// extract_schema_from_code — shared by create_lua_tool and scripted loading.
// ---------------------------------------------------------------------------

#[test]
fn extract_returns_none_without_schema_header() {
    let code = "-- desc: does a thing\nreturn function(args) return 1 end\n";
    assert!(extract_schema_from_code(code).unwrap().is_none());
}

#[test]
fn extract_parses_valid_header() {
    let code = concat!(
        "-- desc: does a thing\n",
        "-- schema: {\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"string\"}}}\n",
        "return function(args) return 1 end\n",
    );
    let v = extract_schema_from_code(code).unwrap().expect("schema");
    assert_eq!(v.get("type").and_then(Value::as_str), Some("object"));
}

#[test]
fn extract_rejects_unparseable_header_json() {
    // A `-- schema:` line whose payload is not JSON must be reported,
    // not silently ignored (silence is what let the poison tool through).
    let code = "-- schema: this is not json at all\nreturn function(args) return 1 end\n";
    let e = extract_schema_from_code(code).expect_err("must report bad JSON");
    assert!(e.to_lowercase().contains("json"), "error: {e}");
}

#[test]
fn extract_only_looks_at_leading_comment_lines() {
    // A `-- schema:` line after the exported function is not a header.
    let code = "return function(args) return 1 end\n-- schema: {\"type\":\"object\"}\n";
    assert!(extract_schema_from_code(code).unwrap().is_none());
}
