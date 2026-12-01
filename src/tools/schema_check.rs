//! Validation for model-authored JSON Schemas used as tool parameters.
//!
//! JSON Schema is an open-world format, so this module validates the
//! structures most commonly rejected by OpenAI-compatible tool endpoints
//! without trying to implement the full specification.

use fancy_regex::Regex;
use serde_json::Value;

const MAX_DEPTH: usize = 12;
const VALID_TYPES: &[&str] = &[
    "array", "boolean", "integer", "null", "number", "object", "string",
];

/// Validate a JSON Schema intended for a tool's `parameters` field.
/// The root must be an object schema (or omit `type`, which is legal and is
/// defaulted to `object` by the loader).
pub fn validate(schema: &Value) -> Result<(), String> {
    let root = schema
        .as_object()
        .ok_or_else(|| "tool schema must be a JSON object".to_string())?;
    if let Some(kind) = root.get("type")
        && !is_type_value(kind)
    {
        return Err(format!(
            "type: expected a valid JSON Schema type, got {kind}"
        ));
    }
    if let Some(kind) = root.get("type")
        && kind.as_str().is_some_and(|s| s != "object")
    {
        return Err(format!(
            "type: tool parameters must have root type 'object', got {kind}"
        ));
    }
    validate_node(schema, "$", 0)
}

fn is_type_value(value: &Value) -> bool {
    match value {
        Value::String(s) => VALID_TYPES.contains(&s.as_str()),
        Value::Array(types) => {
            !types.is_empty()
                && types
                    .iter()
                    .all(|t| t.as_str().is_some_and(|s| VALID_TYPES.contains(&s)))
        }
        _ => false,
    }
}

fn validate_node(schema: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!(
            "{path}: schema nesting exceeds maximum depth {MAX_DEPTH}"
        ));
    }
    let obj = schema
        .as_object()
        .ok_or_else(|| format!("{path}: schema node must be an object"))?;

    if let Some(kind) = obj.get("type")
        && !is_type_value(kind)
    {
        return Err(format!("{path}.type: invalid JSON Schema type {kind}"));
    }

    if let Some(properties) = obj.get("properties") {
        let properties = properties
            .as_object()
            .ok_or_else(|| format!("{path}.properties: must be an object"))?;
        for (name, child) in properties {
            let child_path = format!("{path}.properties.{name}");
            if !child.is_object() {
                return Err(format!("{child_path}: property schema must be an object"));
            }
            validate_node(child, &child_path, depth + 1)?;
        }
    }

    if let Some(required) = obj.get("required") {
        let required = required
            .as_array()
            .ok_or_else(|| format!("{path}.required: must be an array of strings"))?;
        let properties = obj.get("properties").and_then(Value::as_object);
        for item in required {
            let name = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                format!("{path}.required: every entry must be a non-empty string")
            })?;
            if !properties.is_some_and(|p| p.contains_key(name)) {
                return Err(format!(
                    "{path}.required: '{name}' is not declared in properties"
                ));
            }
        }
    }

    if let Some(values) = obj.get("enum") {
        let values = values
            .as_array()
            .ok_or_else(|| format!("{path}.enum: must be a non-empty array"))?;
        if values.is_empty() {
            return Err(format!("{path}.enum: must not be empty"));
        }
    }

    if let Some(pattern) = obj.get("pattern") {
        let pattern = pattern
            .as_str()
            .ok_or_else(|| format!("{path}.pattern: must be a string"))?;
        // Two rules, both learned from the Round-3 poison-tool incident
        // (a model filled `pattern` with prose and every request that
        // advertised the tool 400'd at the endpoint):
        //  1. it must compile — catches genuinely broken regexes;
        //  2. it must not contain literal whitespace — a real constraint
        //     never needs a literal space (use `\s`), while prose always
        //     has one. Compilation alone cannot catch prose: "the name
        //     of the tool" is a perfectly valid regex that simply never
        //     matches.
        if pattern.chars().any(char::is_whitespace) {
            return Err(format!(
                "{path}.pattern: contains whitespace — a pattern is a regular expression, not prose (use \\s for whitespace)"
            ));
        }
        Regex::new(pattern)
            .map_err(|e| format!("{path}.pattern: invalid regular expression: {e}"))?;
    }

    if let Some(items) = obj.get("items") {
        if !items.is_object() {
            return Err(format!("{path}.items: must be a schema object"));
        }
        validate_node(items, &format!("{path}.items"), depth + 1)?;
    }

    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = obj.get(key) {
            let branches = branches
                .as_array()
                .ok_or_else(|| format!("{path}.{key}: must be an array of schemas"))?;
            if branches.is_empty() {
                return Err(format!("{path}.{key}: must not be empty"));
            }
            for (index, branch) in branches.iter().enumerate() {
                validate_node(branch, &format!("{path}.{key}[{index}]"), depth + 1)?;
            }
        }
    }

    Ok(())
}

/// Extract the optional `-- schema:` header from the leading comment block of
/// a Lua source file (at most the first eight lines). The block ends at the
/// first line that is neither blank nor a `--` comment, so a `-- schema:`
/// line inside the function body is not mistaken for a header. Malformed
/// JSON is an error rather than silently becoming the default schema, so a
/// model gets a chance to correct its own output.
pub fn extract_schema_from_code(code: &str) -> Result<Option<Value>, String> {
    for line in code.lines().take(8) {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with("--") {
            break; // end of the leading comment block
        }
        if let Some(rest) = trimmed.strip_prefix("-- schema:") {
            return serde_json::from_str(rest.trim())
                .map(Some)
                .map_err(|e| format!("-- schema: header is not valid JSON: {e}"));
        }
    }
    Ok(None)
}
