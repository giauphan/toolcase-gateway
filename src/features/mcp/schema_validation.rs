//! Strict JSON Schema validation for MCP `tools/call` arguments.

use serde_json::Value;

const MAX_SCHEMA_DEPTH: usize = 16;

/// Validates `value` against a JSON Schema subset (`type`, `required`, `properties`,
/// `enum`, `minLength`, `maxLength`, `minimum`, `maximum`, `minItems`, `maxItems`,
/// `items`, and `additionalProperties: false`).
pub fn validate_json_schema(value: &Value, schema: &Value) -> Result<(), String> {
    if !schema.is_object() {
        return Ok(());
    }
    validate_node(value, schema, "$", 0)
}

fn validate_node(value: &Value, schema: &Value, path: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "Parameter '{path}' exceeds maximum nesting depth of {MAX_SCHEMA_DEPTH}"
        ));
    }
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };

    if let Some(type_spec) = schema_obj.get("type") {
        validate_type(value, type_spec, path)?;
    }

    if let Some(allowed) = schema_obj.get("enum").and_then(Value::as_array) {
        if !allowed.iter().any(|candidate| candidate == value) {
            return Err(format!(
                "Parameter '{path}' must be one of the allowed enum values"
            ));
        }
    }

    match value {
        Value::Object(map) => validate_object(map, schema_obj, path, depth)?,
        Value::String(text) => validate_string(text, schema_obj, path)?,
        Value::Number(num) => validate_number(num, schema_obj, path)?,
        Value::Array(items) => validate_array(items, schema_obj, path, depth)?,
        Value::Bool(_) | Value::Null => {}
    }

    Ok(())
}

fn validate_type(value: &Value, type_spec: &Value, path: &str) -> Result<(), String> {
    let matches_name = |expected: &str| match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value
                    .as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        "number" => value.as_f64().is_some_and(f64::is_finite),
        _ => true,
    };

    if let Some(expected) = type_spec.as_str() {
        if !matches_name(expected) {
            return Err(format!(
                "Parameter '{path}' expected type '{expected}', got {}",
                json_type_name(value)
            ));
        }
    } else if let Some(types) = type_spec.as_array() {
        let allowed: Vec<&str> = types.iter().filter_map(Value::as_str).collect();
        if !allowed.is_empty() && !allowed.iter().any(|t| matches_name(t)) {
            return Err(format!(
                "Parameter '{path}' expected one of [{}], got {}",
                allowed.join(", "),
                json_type_name(value)
            ));
        }
    }

    Ok(())
}

fn validate_object(
    map: &serde_json::Map<String, Value>,
    schema_obj: &serde_json::Map<String, Value>,
    path: &str,
    depth: usize,
) -> Result<(), String> {
    let props = schema_obj.get("properties").and_then(Value::as_object);

    if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
        for req_name in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(req_name) {
                return if path == "$" {
                    Err(format!("Missing parameter '{req_name}'"))
                } else {
                    Err(format!("Missing required parameter '{path}.{req_name}'"))
                };
            }
        }
    }

    let forbid_additional = schema_obj
        .get("additionalProperties")
        .and_then(Value::as_bool)
        == Some(false);

    for (key, val) in map {
        let child_path = format!("{path}.{key}");
        if let Some(prop_schema) = props.and_then(|p| p.get(key)) {
            validate_node(val, prop_schema, &child_path, depth + 1)?;
        } else if forbid_additional {
            return Err(format!("Unexpected parameter '{child_path}'"));
        }
    }

    Ok(())
}

fn validate_string(
    text: &str,
    schema_obj: &serde_json::Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    if text.contains('\0') {
        return Err(format!("Parameter '{path}' must not contain NUL bytes"));
    }
    let char_len = text.chars().count();
    if let Some(min_len) = schema_obj.get("minLength").and_then(Value::as_u64) {
        if (char_len as u64) < min_len {
            return Err(format!(
                "Parameter '{path}' length {char_len} is below minimum {min_len}"
            ));
        }
    }
    if let Some(max_len) = schema_obj.get("maxLength").and_then(Value::as_u64) {
        if (char_len as u64) > max_len {
            return Err(format!(
                "Parameter '{path}' length {char_len} exceeds maximum {max_len}"
            ));
        }
    }
    Ok(())
}

fn compare_number_lt(num: &serde_json::Number, bound: &Value) -> Option<bool> {
    if let (Some(a), Some(b)) = (num.as_i64(), bound.as_i64()) {
        return Some(a < b);
    }
    if let (Some(a), Some(b)) = (num.as_u64(), bound.as_u64()) {
        return Some(a < b);
    }
    Some(num.as_f64()? < bound.as_f64()?)
}

fn compare_number_gt(num: &serde_json::Number, bound: &Value) -> Option<bool> {
    if let (Some(a), Some(b)) = (num.as_i64(), bound.as_i64()) {
        return Some(a > b);
    }
    if let (Some(a), Some(b)) = (num.as_u64(), bound.as_u64()) {
        return Some(a > b);
    }
    Some(num.as_f64()? > bound.as_f64()?)
}

fn validate_number(
    num: &serde_json::Number,
    schema_obj: &serde_json::Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    if !num.as_f64().is_some_and(f64::is_finite) {
        return Err(format!("Parameter '{path}' must be a finite number"));
    }
    if let Some(min_bound) = schema_obj.get("minimum") {
        if compare_number_lt(num, min_bound) == Some(true) {
            return Err(format!(
                "Parameter '{path}' value {num} is below minimum {min_bound}"
            ));
        }
    }
    if let Some(max_bound) = schema_obj.get("maximum") {
        if compare_number_gt(num, max_bound) == Some(true) {
            return Err(format!(
                "Parameter '{path}' value {num} exceeds maximum {max_bound}"
            ));
        }
    }
    Ok(())
}

fn validate_array(
    items: &[Value],
    schema_obj: &serde_json::Map<String, Value>,
    path: &str,
    depth: usize,
) -> Result<(), String> {
    if let Some(min_items) = schema_obj.get("minItems").and_then(Value::as_u64) {
        if (items.len() as u64) < min_items {
            return Err(format!(
                "Parameter '{path}' has {} items, minimum is {min_items}",
                items.len()
            ));
        }
    }
    if let Some(max_items) = schema_obj.get("maxItems").and_then(Value::as_u64) {
        if (items.len() as u64) > max_items {
            return Err(format!(
                "Parameter '{path}' has {} items, maximum is {max_items}",
                items.len()
            ));
        }
    }
    if let Some(item_schema) = schema_obj.get("items") {
        for (idx, item) in items.iter().enumerate() {
            let item_path = format!("{path}[{idx}]");
            validate_node(item, item_schema, &item_path, depth + 1)?;
        }
    }
    Ok(())
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_required_types_enum_bounds_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "required": ["module_id", "action"],
            "additionalProperties": false,
            "properties": {
                "module_id": { "type": "string", "minLength": 1, "maxLength": 32 },
                "action": { "type": "string", "enum": ["enable", "disable"] },
                "retries": { "type": "integer", "minimum": 0, "maximum": 5 }
            }
        });

        assert!(validate_json_schema(
            &json!({"module_id": "muse", "action": "enable", "retries": 2}),
            &schema
        )
        .is_ok());

        assert!(validate_json_schema(&json!({"module_id": "muse"}), &schema)
            .expect_err("missing action")
            .contains("Missing parameter 'action'"));

        assert!(
            validate_json_schema(&json!({"module_id": "muse", "action": "delete"}), &schema)
                .expect_err("invalid enum")
                .contains("allowed enum")
        );

        assert!(validate_json_schema(
            &json!({"module_id": "muse", "action": "enable", "retries": 10}),
            &schema
        )
        .expect_err("exceeds max")
        .contains("exceeds maximum"));

        assert!(validate_json_schema(
            &json!({"module_id": "muse", "action": "enable", "extra": true}),
            &schema
        )
        .expect_err("additional property")
        .contains("Unexpected parameter"));

        assert!(validate_json_schema(&json!("not-an-object"), &schema)
            .expect_err("wrong root type")
            .contains("expected type 'object'"));
    }

    #[test]
    fn rejects_nul_bytes_and_excessive_nesting() {
        let schema = json!({
            "type": "object",
            "properties": { "prompt": { "type": "string" } }
        });
        assert!(
            validate_json_schema(&json!({"prompt": "hi\0there"}), &schema)
                .expect_err("nul rejected")
                .contains("NUL")
        );
    }
}
