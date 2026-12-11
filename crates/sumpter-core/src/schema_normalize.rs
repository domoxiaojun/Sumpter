//! Local JSON Schema normalization across Anthropic, OpenAI Strict, and Gemini targets.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaTarget {
    Standard,
    OpenAIStrict,
}

const MAX_REF_DEPTH: usize = 32;
const MAX_EXPANDED_NODES: usize = 4_096;

const SUBSCHEMA_MAP_KEYS: &[&str] = &["properties", "patternProperties", "dependentSchemas"];
const SUBSCHEMA_SINGLE_KEYS: &[&str] = &[
    "additionalProperties",
    "not",
    "if",
    "then",
    "else",
    "contains",
    "propertyNames",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contentSchema",
];
const SUBSCHEMA_ARRAY_KEYS: &[&str] = &["prefixItems", "anyOf", "oneOf", "allOf"];

/// Normalize an inbound JSON Schema according to the upstream protocol target:
/// - resolves local `#/$defs/...` and `#/definitions/...` `$ref` pointers with cycle and node-budget guards;
/// - preserves `$defs`/`definitions` whenever any `$ref` remains anywhere outside definitions;
/// - ensures object nodes declaring `properties` also declare `"type": "object"` and empty `{}` becomes `{"type": "object"}`;
/// - enforces `additionalProperties: false` + full `required` (with previously optional properties made nullable) on `OpenAIStrict` object nodes.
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
    let mut budget = MAX_EXPANDED_NODES;
    let mut expanded = expand_node(
        schema,
        &defs,
        &definitions,
        &mut visited,
        0,
        &mut budget,
        &mut unresolved_ref,
    );

    if !unresolved_ref
        && !contains_ref_outside_defs(&expanded)
        && let Some(obj) = expanded.as_object_mut()
    {
        obj.remove("$defs");
        obj.remove("definitions");
    }

    if expanded.as_object().is_some_and(|obj| obj.is_empty()) {
        expanded = json!({"type": "object"});
    }

    apply_target_rules(&mut expanded, target);
    expanded
}

fn contains_ref_outside_defs(node: &Value) -> bool {
    let Some(obj) = node.as_object() else {
        return false;
    };
    for (key, value) in obj {
        if key == "$defs" || key == "definitions" {
            continue;
        }
        if contains_any_ref(key, value) {
            return true;
        }
    }
    false
}

fn contains_any_ref(key: &str, value: &Value) -> bool {
    if key == "$ref" && value.is_string() {
        return true;
    }
    match value {
        Value::Object(map) => map.iter().any(|(k, v)| contains_any_ref(k, v)),
        Value::Array(items) => items.iter().any(|item| contains_any_ref("", item)),
        _ => false,
    }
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

fn merge_ref_sibling(resolved_obj: &mut Map<String, Value>, key: String, sibling: Value) {
    match (key.as_str(), resolved_obj.get_mut(&key), sibling) {
        ("properties", Some(Value::Object(existing)), Value::Object(extra)) => {
            for (prop, prop_schema) in extra {
                existing.insert(prop, prop_schema);
            }
        }
        ("required", Some(Value::Array(existing)), Value::Array(extra)) => {
            for item in extra {
                if !existing.contains(&item) {
                    existing.push(item);
                }
            }
        }
        (_, _, val) => {
            resolved_obj.insert(key, val);
        }
    }
}

fn expand_node(
    node: &Value,
    defs: &Map<String, Value>,
    definitions: &Map<String, Value>,
    visited: &mut HashSet<String>,
    depth: usize,
    budget: &mut usize,
    unresolved_ref: &mut bool,
) -> Value {
    if *budget == 0 {
        *unresolved_ref = true;
        return node.clone();
    }
    *budget -= 1;

    let Some(obj) = node.as_object() else {
        return node.clone();
    };

    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        if depth < MAX_REF_DEPTH
            && *budget > 0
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
                budget,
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
                            budget,
                            unresolved_ref,
                        );
                        merge_ref_sibling(resolved_obj, key.clone(), expanded_sibling);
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
            expand_child_value(
                key,
                val,
                defs,
                definitions,
                visited,
                depth,
                budget,
                unresolved_ref,
            ),
        );
    }
    Value::Object(out)
}

#[allow(clippy::too_many_arguments)]
fn expand_child_value(
    key: &str,
    val: &Value,
    defs: &Map<String, Value>,
    definitions: &Map<String, Value>,
    visited: &mut HashSet<String>,
    depth: usize,
    budget: &mut usize,
    unresolved_ref: &mut bool,
) -> Value {
    if SUBSCHEMA_MAP_KEYS.contains(&key) {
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
                        budget,
                        unresolved_ref,
                    ),
                );
            }
            return Value::Object(next);
        }
        return val.clone();
    }
    if SUBSCHEMA_SINGLE_KEYS.contains(&key) {
        if val.is_object() {
            return expand_node(
                val,
                defs,
                definitions,
                visited,
                depth + 1,
                budget,
                unresolved_ref,
            );
        }
        return val.clone();
    }
    if key == "items" {
        if val.is_object() {
            return expand_node(
                val,
                defs,
                definitions,
                visited,
                depth + 1,
                budget,
                unresolved_ref,
            );
        } else if let Some(arr) = val.as_array() {
            return Value::Array(
                arr.iter()
                    .map(|item| {
                        expand_node(
                            item,
                            defs,
                            definitions,
                            visited,
                            depth + 1,
                            budget,
                            unresolved_ref,
                        )
                    })
                    .collect(),
            );
        }
        return val.clone();
    }
    if SUBSCHEMA_ARRAY_KEYS.contains(&key) {
        if let Some(arr) = val.as_array() {
            return Value::Array(
                arr.iter()
                    .map(|item| {
                        expand_node(
                            item,
                            defs,
                            definitions,
                            visited,
                            depth + 1,
                            budget,
                            unresolved_ref,
                        )
                    })
                    .collect(),
            );
        }
        return val.clone();
    }
    val.clone()
}

fn is_object_schema(obj: &Map<String, Value>) -> bool {
    if obj.get("properties").is_some_and(Value::is_object) {
        return true;
    }
    match obj.get("type") {
        Some(Value::String(s)) => s == "object",
        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some("object")),
        _ => false,
    }
}

fn make_nullable(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    if let Some(type_val) = obj.get_mut("type") {
        match type_val {
            Value::String(kind) if kind != "null" => {
                let kind = kind.clone();
                *type_val = json!([kind, "null"]);
                if let Some(Value::Array(enum_vals)) = obj.get_mut("enum")
                    && !enum_vals.iter().any(Value::is_null)
                {
                    enum_vals.push(Value::Null);
                }
                return;
            }
            Value::String(_) => return,
            Value::Array(kinds) => {
                if !kinds.iter().any(|v| v.as_str() == Some("null")) {
                    kinds.push(json!("null"));
                }
                if let Some(Value::Array(enum_vals)) = obj.get_mut("enum")
                    && !enum_vals.iter().any(Value::is_null)
                {
                    enum_vals.push(Value::Null);
                }
                return;
            }
            _ => {}
        }
    }
    if let Some(Value::Array(variants)) = obj.get_mut("anyOf") {
        if !variants
            .iter()
            .any(|v| v.get("type").and_then(Value::as_str) == Some("null"))
        {
            variants.push(json!({"type": "null"}));
        }
        return;
    }
    if let Some(Value::Array(variants)) = obj.get_mut("oneOf") {
        if !variants
            .iter()
            .any(|v| v.get("type").and_then(Value::as_str) == Some("null"))
        {
            variants.push(json!({"type": "null"}));
        }
        return;
    }
    if let Some(Value::Array(enum_vals)) = obj.get_mut("enum") {
        if !enum_vals.iter().any(Value::is_null) {
            enum_vals.push(Value::Null);
        }
        return;
    }
    let original = Value::Object(obj.clone());
    *schema = json!({"anyOf": [original, {"type": "null"}]});
}

fn apply_target_rules(node: &mut Value, target: SchemaTarget) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };

    obj.remove("$schema");

    if obj.get("properties").is_some_and(Value::is_object) && !obj.contains_key("type") {
        obj.insert("type".into(), json!("object"));
    }

    if target == SchemaTarget::OpenAIStrict && is_object_schema(obj) {
        // OpenAI strict mode rejects absent, `true`, or sub-schema `additionalProperties`.
        obj.insert("additionalProperties".into(), json!(false));
        let prop_keys: Vec<String> = match obj.get("properties").and_then(Value::as_object) {
            Some(props) => props.keys().cloned().collect(),
            None => {
                obj.insert("properties".into(), Value::Object(Map::new()));
                Vec::new()
            }
        };
        let prop_set: HashSet<&str> = prop_keys.iter().map(String::as_str).collect();
        let mut required = Vec::new();
        let mut original_required = HashSet::new();
        if let Some(existing) = obj.get("required").and_then(Value::as_array) {
            for item in existing {
                if let Some(name) = item.as_str()
                    && prop_set.contains(name)
                    && original_required.insert(name.to_string())
                {
                    required.push(Value::String(name.to_string()));
                }
            }
        }
        let mut newly_required = Vec::new();
        for key in prop_keys {
            if !original_required.contains(&key) {
                newly_required.push(key.clone());
                required.push(Value::String(key));
            }
        }
        if !newly_required.is_empty()
            && let Some(Value::Object(props)) = obj.get_mut("properties")
        {
            for key in newly_required {
                if let Some(prop_schema) = props.get_mut(&key) {
                    // Preserve optional contract by making newly-required properties nullable.
                    apply_target_rules(prop_schema, target);
                    make_nullable(prop_schema);
                }
            }
        }
        obj.insert("required".into(), Value::Array(required));
    }

    for map_key in [
        "properties",
        "patternProperties",
        "dependentSchemas",
        "$defs",
        "definitions",
    ] {
        if let Some(Value::Object(map)) = obj.get_mut(map_key) {
            for child in map.values_mut() {
                apply_target_rules(child, target);
            }
        }
    }
    for single_key in SUBSCHEMA_SINGLE_KEYS {
        if let Some(child) = obj.get_mut(*single_key)
            && child.is_object()
        {
            apply_target_rules(child, target);
        }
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
    for arr_key in SUBSCHEMA_ARRAY_KEYS {
        if let Some(Value::Array(arr)) = obj.get_mut(*arr_key) {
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
        assert!(normalized.get("$defs").is_some());
    }

    #[test]
    fn openai_strict_fills_additional_properties_and_makes_optional_nullable() {
        let schema = json!({
            "type": "object",
            "additionalProperties": true,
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
        // Optional `meta` becomes nullable object rather than mandatory non-null.
        assert_eq!(
            normalized["properties"]["meta"]["type"],
            json!(["object", "null"])
        );
        assert_eq!(
            normalized["properties"]["meta"]["additionalProperties"],
            json!(false)
        );
        assert_eq!(normalized["properties"]["meta"]["required"], json!(["tag"]));
        assert_eq!(
            normalized["properties"]["meta"]["properties"]["tag"]["type"],
            json!(["string", "null"])
        );
    }

    #[test]
    fn pattern_properties_refs_are_expanded_without_dangling_refs() {
        let schema = json!({
            "$defs": {"V": {"type": "string"}},
            "type": "object",
            "patternProperties": {"^x-": {"$ref": "#/$defs/V"}}
        });
        let normalized = normalize_schema(&schema, SchemaTarget::Standard);
        assert!(normalized.get("$defs").is_none());
        assert_eq!(
            normalized["patternProperties"]["^x-"],
            json!({"type": "string"})
        );
    }

    #[test]
    fn exponential_ref_dag_is_bounded_and_preserves_defs() {
        let mut defs = Map::new();
        for i in 0..16 {
            let mut props = Map::new();
            let next_ref = format!("#/$defs/D{}", i + 1);
            for branch in ["a", "b", "c", "d"] {
                props.insert(branch.into(), json!({"$ref": next_ref}));
            }
            defs.insert(
                format!("D{i}"),
                json!({"type": "object", "properties": props}),
            );
        }
        defs.insert("D16".into(), json!({"type": "string"}));
        let schema = json!({
            "$defs": defs,
            "$ref": "#/$defs/D0"
        });
        let normalized = normalize_schema(&schema, SchemaTarget::Standard);
        assert!(normalized.is_object());
        // Budget cap stopped blowup and kept $defs intact for any remaining $ref.
        assert!(normalized.get("$defs").is_some());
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
