//! Local JSON Schema normalization across Anthropic, OpenAI Strict, and Gemini targets.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaTarget {
    Standard,
    OpenAIStrict,
    GeminiSubset,
}

const MAX_REF_DEPTH: usize = 32;

/// Normalize an inbound JSON Schema according to the upstream protocol target:
/// - resolves local `#/$defs/...` and `#/definitions/...` `$ref` pointers with cycle guard;
/// - ensures object nodes declaring `properties` also declare `"type": "object"` and empty `{}` becomes `{"type": "object"}`;
/// - enforces `additionalProperties: false` + full `required` on `OpenAIStrict` object nodes;
/// - strips unsupported metadata keywords for `GeminiSubset`.
pub fn normalize_schema(schema: &Value, target: SchemaTarget) -> Value {
    let Some(root_obj) = schema.as_object() else {
        return schema.clone();
    };
    if root_obj.is_empty() {
        let mut fallback = json!({"type": "object"});
        apply_target_rules(&mut fallback, target);
        return fallback;
    }

    let defs = root_obj
        .get("$defs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let definitions = root_obj
        .get("definitions")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut visited = HashSet::new();
    let mut unresolved_ref = false;
    let mut expanded = expand_node(
        schema,
        &defs,
        &definitions,
        &mut visited,
        0,
        &mut unresolved_ref,
    );

    if !unresolved_ref && let Some(obj) = expanded.as_object_mut() {
        obj.remove("$defs");
        obj.remove("definitions");
    }

    if expanded.as_object().is_some_and(|obj| obj.is_empty()) {
        expanded = json!({"type": "object"});
    }

    apply_target_rules(&mut expanded, target);
    expanded
}

fn unescape_pointer_segment(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

fn resolve_local_ref<'a>(
    reference: &str,
    defs: &'a Map<String, Value>,
    definitions: &'a Map<String, Value>,
) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    let rest = pointer.strip_prefix('/')?;
    let mut parts = rest.split('/').map(unescape_pointer_segment);
    let root_key = parts.next()?;
    let mut current: &Value = match root_key.as_str() {
        "$defs" => {
            let key = parts.next()?;
            defs.get(&key)?
        }
        "definitions" => {
            let key = parts.next()?;
            definitions.get(&key)?
        }
        _ => return None,
    };
    for segment in parts {
        current = match current {
            Value::Object(map) => map.get(&segment)?,
            Value::Array(items) => {
                let index: usize = segment.parse().ok()?;
                items.get(index)?
            }
            _ => return None,
        };
    }
    Some(current)
}

fn expand_node(
    node: &Value,
    defs: &Map<String, Value>,
    definitions: &Map<String, Value>,
    visited: &mut HashSet<String>,
    depth: usize,
    unresolved_ref: &mut bool,
) -> Value {
    let Some(obj) = node.as_object() else {
        return node.clone();
    };

    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        if depth < MAX_REF_DEPTH
            && !visited.contains(reference)
            && let Some(target_schema) = resolve_local_ref(reference, defs, definitions)
        {
            visited.insert(reference.to_string());
            let mut resolved = expand_node(
                target_schema,
                defs,
                definitions,
                visited,
                depth + 1,
                unresolved_ref,
            );
            visited.remove(reference);
            if obj.len() > 1
                && let Some(resolved_obj) = resolved.as_object_mut()
            {
                for (key, val) in obj {
                    if key != "$ref" {
                        let expanded_sibling = expand_child_value(
                            key,
                            val,
                            defs,
                            definitions,
                            visited,
                            depth + 1,
                            unresolved_ref,
                        );
                        resolved_obj.insert(key.clone(), expanded_sibling);
                    }
                }
            }
            return resolved;
        }
        *unresolved_ref = true;
    }

    let mut out = Map::new();
    for (key, val) in obj {
        out.insert(
            key.clone(),
            expand_child_value(key, val, defs, definitions, visited, depth, unresolved_ref),
        );
    }
    Value::Object(out)
}

fn expand_child_value(
    key: &str,
    val: &Value,
    defs: &Map<String, Value>,
    definitions: &Map<String, Value>,
    visited: &mut HashSet<String>,
    depth: usize,
    unresolved_ref: &mut bool,
) -> Value {
    match key {
        "properties" => {
            if let Some(map) = val.as_object() {
                let mut next = Map::new();
                for (prop, prop_schema) in map {
                    next.insert(
                        prop.clone(),
                        expand_node(
                            prop_schema,
                            defs,
                            definitions,
                            visited,
                            depth + 1,
                            unresolved_ref,
                        ),
                    );
                }
                Value::Object(next)
            } else {
                val.clone()
            }
        }
        "additionalProperties" => {
            if val.is_object() {
                expand_node(val, defs, definitions, visited, depth + 1, unresolved_ref)
            } else {
                val.clone()
            }
        }
        "items" => {
            if val.is_object() {
                expand_node(val, defs, definitions, visited, depth + 1, unresolved_ref)
            } else if let Some(arr) = val.as_array() {
                Value::Array(
                    arr.iter()
                        .map(|item| {
                            expand_node(item, defs, definitions, visited, depth + 1, unresolved_ref)
                        })
                        .collect(),
                )
            } else {
                val.clone()
            }
        }
        "prefixItems" | "anyOf" | "oneOf" | "allOf" => {
            if let Some(arr) = val.as_array() {
                Value::Array(
                    arr.iter()
                        .map(|item| {
                            expand_node(item, defs, definitions, visited, depth + 1, unresolved_ref)
                        })
                        .collect(),
                )
            } else {
                val.clone()
            }
        }
        _ => val.clone(),
    }
}

fn apply_target_rules(node: &mut Value, target: SchemaTarget) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };

    obj.remove("$schema");
    if target == SchemaTarget::GeminiSubset {
        obj.remove("exclusiveMinimum");
        obj.remove("exclusiveMaximum");
        obj.remove("additionalProperties");
    }

    if obj.get("properties").is_some_and(Value::is_object) && !obj.contains_key("type") {
        obj.insert("type".into(), json!("object"));
    }

    if target == SchemaTarget::OpenAIStrict
        && (obj.get("type").and_then(Value::as_str) == Some("object")
            || obj.get("properties").is_some_and(Value::is_object))
    {
        if !obj.contains_key("additionalProperties") {
            obj.insert("additionalProperties".into(), json!(false));
        }
        let prop_keys: Vec<String> = match obj.get("properties").and_then(Value::as_object) {
            Some(props) => props.keys().cloned().collect(),
            None => {
                obj.insert("properties".into(), Value::Object(Map::new()));
                Vec::new()
            }
        };
        let prop_set: HashSet<&str> = prop_keys.iter().map(String::as_str).collect();
        let mut required = Vec::new();
        let mut seen = HashSet::new();
        if let Some(existing) = obj.get("required").and_then(Value::as_array) {
            for item in existing {
                if let Some(name) = item.as_str()
                    && prop_set.contains(name)
                    && seen.insert(name.to_string())
                {
                    required.push(Value::String(name.to_string()));
                }
            }
        }
        for key in prop_keys {
            if seen.insert(key.clone()) {
                required.push(Value::String(key));
            }
        }
        obj.insert("required".into(), Value::Array(required));
    }

    for map_key in ["properties", "$defs", "definitions"] {
        if let Some(Value::Object(map)) = obj.get_mut(map_key) {
            for child in map.values_mut() {
                apply_target_rules(child, target);
            }
        }
    }
    if let Some(additional) = obj.get_mut("additionalProperties")
        && additional.is_object()
    {
        apply_target_rules(additional, target);
    }
    if let Some(items) = obj.get_mut("items") {
        if items.is_object() {
            apply_target_rules(items, target);
        } else if let Some(arr) = items.as_array_mut() {
            for item in arr {
                apply_target_rules(item, target);
            }
        }
    }
    for arr_key in ["prefixItems", "anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(arr)) = obj.get_mut(arr_key) {
            for item in arr {
                apply_target_rules(item, target);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_local_defs_and_fills_object_type() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "Address": {
                    "properties": {
                        "city": {"type": "string"}
                    }
                }
            },
            "properties": {
                "home": {"$ref": "#/$defs/Address", "description": "primary address"}
            }
        });
        let normalized = normalize_schema(&schema, SchemaTarget::Standard);
        assert_eq!(
            normalized,
            json!({
                "type": "object",
                "properties": {
                    "home": {
                        "type": "object",
                        "properties": {
                            "city": {"type": "string"}
                        },
                        "description": "primary address"
                    }
                }
            })
        );
    }

    #[test]
    fn cyclic_ref_does_not_loop_and_keeps_definitions() {
        let schema = json!({
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {
                        "next": {"$ref": "#/$defs/Node"}
                    }
                }
            },
            "$ref": "#/$defs/Node"
        });
        let normalized = normalize_schema(&schema, SchemaTarget::Standard);
        assert_eq!(normalized["type"], "object");
        assert!(normalized.get("properties").is_some());
    }

    #[test]
    fn openai_strict_fills_additional_properties_and_required() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "meta": {
                    "properties": {
                        "tag": {"type": "string"}
                    }
                }
            },
            "required": ["name"]
        });
        let normalized = normalize_schema(&schema, SchemaTarget::OpenAIStrict);
        assert_eq!(normalized["additionalProperties"], json!(false));
        assert_eq!(normalized["required"], json!(["name", "meta"]));
        assert_eq!(normalized["properties"]["meta"]["type"], json!("object"));
        assert_eq!(
            normalized["properties"]["meta"]["additionalProperties"],
            json!(false)
        );
        assert_eq!(normalized["properties"]["meta"]["required"], json!(["tag"]));
    }

    #[test]
    fn gemini_subset_strips_unsupported_keywords() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "count": {
                    "type": "integer",
                    "exclusiveMinimum": 0,
                    "exclusiveMaximum": 10
                }
            }
        });
        let normalized = normalize_schema(&schema, SchemaTarget::GeminiSubset);
        assert!(normalized.get("$schema").is_none());
        assert!(normalized.get("additionalProperties").is_none());
        assert!(
            normalized["properties"]["count"]
                .get("exclusiveMinimum")
                .is_none()
        );
        assert!(
            normalized["properties"]["count"]
                .get("exclusiveMaximum")
                .is_none()
        );
        assert_eq!(normalized["properties"]["count"]["type"], json!("integer"));
    }

    #[test]
    fn unused_cyclic_def_does_not_prevent_pruning_defs() {
        let schema = json!({
            "$defs": {
                "Used": {
                    "type": "string"
                },
                "UnusedLoop": {
                    "$ref": "#/$defs/UnusedLoop"
                }
            },
            "type": "object",
            "properties": {
                "field": {"$ref": "#/$defs/Used"}
            }
        });
        let normalized = normalize_schema(&schema, SchemaTarget::Standard);
        assert!(normalized.get("$defs").is_none());
        assert_eq!(normalized["properties"]["field"], json!({"type": "string"}));
    }
}
