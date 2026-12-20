//! Lightweight, zero-dependency JSON Schema validator for structured outputs.

use serde_json::Value;

/// Validate `instance` against a JSON Schema subset (`type`, `required`,
/// `properties`, `additionalProperties`, `items`, `enum`, `const`, `minLength`,
/// `maxLength`, `minimum`, `maximum`, `minItems`, `maxItems`).
pub fn validate_json_schema(schema: &Value, instance: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    validate_node(schema, instance, "$", &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_node(schema: &Value, instance: &Value, path: &str, errors: &mut Vec<String>) {
    let Some(obj) = schema.as_object() else {
        if let Some(b) = schema.as_bool()
            && !b
        {
            errors.push(format!("{path}: schema is false"));
        }
        return;
    };

    if let Some(expected_const) = obj.get("const")
        && instance != expected_const
    {
        errors.push(format!("{path}: expected constant {expected_const}"));
    }

    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array)
        && !enum_vals.iter().any(|v| v == instance)
    {
        errors.push(format!(
            "{path}: value is not one of the allowed enum values"
        ));
    }

    if let Some(ty) = obj.get("type") {
        let matches = match ty {
            Value::String(s) => matches_type(s, instance),
            Value::Array(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .any(|s| matches_type(s, instance)),
            _ => true,
        };
        if !matches {
            errors.push(format!("{path}: expected type {ty}"));
            return;
        }
    }

    if let Some(s) = instance.as_str() {
        let len = s.chars().count();
        if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
            && (len as u64) < min
        {
            errors.push(format!("{path}: string length {len} < minLength {min}"));
        }
        if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
            && (len as u64) > max
        {
            errors.push(format!("{path}: string length {len} > maxLength {max}"));
        }
    }

    if let Some(n) = instance.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
            && n < min
        {
            errors.push(format!("{path}: number {n} < minimum {min}"));
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
            && n > max
        {
            errors.push(format!("{path}: number {n} > maximum {max}"));
        }
    }

    if let Some(arr) = instance.as_array() {
        if let Some(min) = obj.get("minItems").and_then(Value::as_u64)
            && (arr.len() as u64) < min
        {
            errors.push(format!(
                "{path}: array length {} < minItems {min}",
                arr.len()
            ));
        }
        if let Some(max) = obj.get("maxItems").and_then(Value::as_u64)
            && (arr.len() as u64) > max
        {
            errors.push(format!(
                "{path}: array length {} > maxItems {max}",
                arr.len()
            ));
        }
        if let Some(item_schema) = obj.get("items") {
            for (idx, item) in arr.iter().enumerate() {
                validate_node(item_schema, item, &format!("{path}[{idx}]"), errors);
            }
        }
    }

    if let Some(map) = instance.as_object() {
        if let Some(req) = obj.get("required").and_then(Value::as_array) {
            for key in req.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    errors.push(format!("{path}: missing required property `{key}`"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        if let Some(props) = props {
            for (k, prop_schema) in props {
                if let Some(val) = map.get(k) {
                    validate_node(prop_schema, val, &format!("{path}.{k}"), errors);
                }
            }
        }
        if let Some(addl) = obj.get("additionalProperties") {
            for (k, val) in map {
                if props.is_some_and(|p| p.contains_key(k)) {
                    continue;
                }
                match addl {
                    Value::Bool(false) => {
                        errors.push(format!("{path}: additional property `{k}` is not allowed"));
                    }
                    Value::Object(_) => {
                        validate_node(addl, val, &format!("{path}.{k}"), errors);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn matches_type(ty: &str, v: &Value) -> bool {
    match ty {
        "null" => v.is_null(),
        "boolean" => v.is_boolean(),
        "string" => v.is_string(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64(),
        _ => true,
    }
}

/// Extract JSON from an assistant response (accepts raw JSON or a single
/// fenced ```json ... ``` block).
pub fn parse_structured_json(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    if let Some(rest) = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
        .or_else(|| trimmed.strip_prefix("```"))
        && let Some(end) = rest.rfind("```")
    {
        let inner = rest[..end].trim();
        if let Ok(v) = serde_json::from_str::<Value>(inner) {
            return Ok(v);
        }
    }
    Err("assistant output is not valid JSON".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_objects_arrays_types_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "required": ["status", "count"],
            "additionalProperties": false,
            "properties": {
                "status": {"type": "string", "enum": ["ok", "error"]},
                "count": {"type": "integer", "minimum": 0},
                "tags": {"type": "array", "items": {"type": "string"}}
            }
        });
        assert!(validate_json_schema(&schema, &json!({"status": "ok", "count": 3})).is_ok());
        assert!(
            validate_json_schema(&schema, &json!({"status": "ok", "count": 3, "extra": 1}))
                .is_err()
        );
        assert!(validate_json_schema(&schema, &json!({"status": "bad", "count": 3})).is_err());
        assert!(validate_json_schema(&schema, &json!({"status": "ok"})).is_err());
    }

    #[test]
    fn parses_raw_and_fenced_json() {
        assert_eq!(
            parse_structured_json(r#"{"a":1}"#).unwrap(),
            json!({"a": 1})
        );
        assert_eq!(
            parse_structured_json("```json\n{\"a\": 2}\n```").unwrap(),
            json!({"a": 2})
        );
        assert!(parse_structured_json("not json").is_err());
    }
}
