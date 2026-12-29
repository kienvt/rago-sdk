use std::collections::HashSet;

use serde_json::{Map, Value, json};

/// Normalizes a `schemars`-generated JSON Schema so it strictly satisfies
/// OpenAI Responses API strict structured output & function-calling rules:
/// - Strips top-level `$schema` metadata keyword.
/// - Forces `additionalProperties: false` on every object schema.
/// - Lists every property in `required`.
/// - Converts originally optional properties into nullable schemas.
pub fn normalize_strict_json_schema(schema: &mut Value) {
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
    }
    normalize_node(schema);
}

fn normalize_node(node: &mut Value) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };

    // Normalize nested definitions first.
    for defs_key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = obj.get_mut(defs_key) {
            for def in defs.values_mut() {
                normalize_node(def);
            }
        }
    }

    // Normalize array item schemas.
    if let Some(items) = obj.get_mut("items") {
        normalize_node(items);
    }

    // Normalize combinators.
    for comb_key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(arr)) = obj.get_mut(comb_key) {
            for sub in arr.iter_mut() {
                normalize_node(sub);
            }
        }
    }

    let is_object = obj.contains_key("properties")
        || matches!(obj.get("type"), Some(Value::String(t)) if t == "object")
        || matches!(
            obj.get("type"),
            Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some("object"))
        );

    if !is_object {
        return;
    }

    obj.insert("additionalProperties".to_string(), Value::Bool(false));

    let original_required: HashSet<String> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let mut all_keys: Vec<String> = Vec::new();
    if let Some(Value::Object(props)) = obj.get_mut("properties") {
        for (prop_name, prop_schema) in props.iter_mut() {
            normalize_node(prop_schema);
            if !original_required.contains(prop_name) {
                make_nullable(prop_schema);
            }
            all_keys.push(prop_name.clone());
        }
    } else {
        obj.insert("properties".to_string(), Value::Object(Map::new()));
    }

    all_keys.sort();
    obj.insert(
        "required".to_string(),
        Value::Array(all_keys.into_iter().map(Value::String).collect()),
    );
}

fn make_nullable(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };

    // If it already allows null via `type`, do nothing.
    if let Some(ty) = obj.get_mut("type") {
        match ty {
            Value::String(single) => {
                if single != "null" {
                    let prev = single.clone();
                    *ty = json!([prev, "null"]);
                }
                return;
            }
            Value::Array(arr) => {
                if !arr.iter().any(|v| v.as_str() == Some("null")) {
                    arr.push(Value::String("null".to_string()));
                }
                return;
            }
            _ => {}
        }
    }

    // If it uses anyOf / oneOf, add `{"type": "null"}` if missing.
    for comb in ["anyOf", "oneOf"] {
        if let Some(Value::Array(arr)) = obj.get_mut(comb) {
            let has_null = arr.iter().any(|v| {
                v.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("null")
            });
            if !has_null {
                arr.push(json!({ "type": "null" }));
            }
            return;
        }
    }

    // If it is a `$ref`, wrap in `anyOf` with null so no sibling keywords break strict mode.
    if obj.contains_key("$ref") {
        let original = Value::Object(obj.clone());
        obj.clear();
        obj.insert("anyOf".to_string(), json!([original, { "type": "null" }]));
    }
}

/// Recursively strips `null` values for fields that are NOT marked `required` in `schema`.
/// Useful when strict tool schemas convert optional fields into nullable required fields and
/// downstream tools/APIs expect omitted optional keys rather than explicit `null`s.
pub fn strip_null_optional_fields(args: &mut Value, schema: &Value) {
    let Some(args_obj) = args.as_object_mut() else {
        return;
    };
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let props = schema.get("properties").and_then(Value::as_object);

    let keys_to_remove: Vec<String> = args_obj
        .iter()
        .filter(|(k, v)| v.is_null() && !required.contains(k.as_str()))
        .map(|(k, _)| k.clone())
        .collect();
    for k in keys_to_remove {
        args_obj.remove(&k);
    }

    if let Some(props_map) = props {
        for (k, v) in args_obj.iter_mut() {
            if let Some(prop_schema) = props_map.get(k) {
                if v.is_object() {
                    strip_null_optional_fields(v, prop_schema);
                } else if let Some(arr) = v.as_array_mut()
                    && let Some(item_schema) = prop_schema.get("items")
                {
                    for item in arr.iter_mut() {
                        strip_null_optional_fields(item, item_schema);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use schemars::JsonSchema;
    use serde::Deserialize;

    use super::*;

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct SamplePayload {
        required_name: String,
        optional_count: Option<u32>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct NestedItem {
        code: String,
        note: Option<String>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct ComplexPayload {
        items: Vec<NestedItem>,
        metadata: Option<NestedItem>,
    }

    #[test]
    fn normalizes_schemars_output_for_strict_mode() {
        let schema = schemars::schema_for!(SamplePayload);
        let mut value = serde_json::to_value(schema).unwrap();
        normalize_strict_json_schema(&mut value);

        assert!(value.get("$schema").is_none());
        assert_eq!(value.get("additionalProperties"), Some(&Value::Bool(false)));

        let req = value.get("required").unwrap().as_array().unwrap();
        assert!(req.contains(&json!("required_name")));
        assert!(req.contains(&json!("optional_count")));
    }

    #[test]
    fn normalizes_nested_defs_arrays_and_optional_refs() {
        let schema = schemars::schema_for!(ComplexPayload);
        let mut value = serde_json::to_value(schema).unwrap();
        normalize_strict_json_schema(&mut value);

        assert_eq!(value.get("additionalProperties"), Some(&Value::Bool(false)));
        let req = value.get("required").unwrap().as_array().unwrap();
        assert!(req.contains(&json!("items")));
        assert!(req.contains(&json!("metadata")));

        if let Some(defs) = value.get("$defs").and_then(Value::as_object) {
            for def in defs.values() {
                assert_eq!(def.get("additionalProperties"), Some(&Value::Bool(false)));
            }
        }
    }

    #[test]
    fn converts_standalone_optional_ref_to_nullable_any_of() {
        let mut raw = json!({
            "type": "object",
            "properties": {
                "child": { "$ref": "#/$defs/Child" }
            },
            "$defs": {
                "Child": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } }
                }
            }
        });
        normalize_strict_json_schema(&mut raw);
        assert!(raw["properties"]["child"]["anyOf"].is_array());
        assert_eq!(raw["$defs"]["Child"]["additionalProperties"], json!(false));
    }
}
