//! Account-specific Codex claims. Descriptions are data, not executable tools.
use super::{intersect_strings, json_string_list};
use serde_json::Value;
use std::collections::BTreeMap;
use sumpter_core::model_name::valid_token;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ClientClaims {
    pub speeds: Option<Vec<String>>,
    pub labels: BTreeMap<String, TierLabel>,
    pub default_tier: Option<String>,
    pub parallel: Option<bool>,
    pub tools: Option<Vec<String>>,
    pub updates: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TierLabel {
    pub name: Option<String>,
    pub description: Option<String>,
}

fn canonical(id: &str) -> &str {
    if id == "fast" { "priority" } else { id }
}

pub(crate) fn speed(id: &str) -> &str {
    if id == "priority" { "fast" } else { id }
}

pub(super) fn normalize_tiers(values: &mut Vec<String>) {
    let mut seen = std::collections::BTreeSet::new();
    values.retain_mut(|id| {
        *id = canonical(id).to_owned();
        seen.insert(id.clone())
    });
}

impl ClientClaims {
    pub(super) fn parse(value: &Value, tiers: &mut Option<Vec<String>>) -> Self {
        let Some(obj) = value.as_object() else {
            return Self::default();
        };
        let mut speeds = json_string_list(obj, &["additional_speed_tiers"]);
        if let Some(list) = &mut speeds {
            normalize_tiers(list);
            if tiers.is_none() {
                *tiers = Some(list.clone());
            }
            for id in list {
                *id = speed(id).to_owned();
            }
        }
        let mut labels = BTreeMap::new();
        for tier in value["service_tiers"]
            .as_array()
            .into_iter()
            .flatten()
            .take(32)
        {
            let Some(id) = tier
                .get("id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| valid_token(s, 64))
            else {
                continue;
            };
            let text = |key: &str, limit| {
                tier[key]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= limit && !s.contains(char::is_control))
                    .map(str::to_owned)
            };
            labels
                .entry(canonical(&id).to_owned())
                .or_insert_with(|| TierLabel {
                    name: text("name", 128),
                    description: text("description", 512),
                });
        }
        let default_tier = value["default_service_tier"]
            .as_str()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| valid_token(s, 64))
            .map(|s| canonical(&s).to_owned());
        Self {
            speeds,
            labels,
            default_tier,
            parallel: value["supports_parallel_tool_calls"].as_bool(),
            tools: json_string_list(obj, &["experimental_supported_tools"]),
            updates: value["supports_reasoning_effort_updates"].as_bool(),
        }
    }

    pub(super) fn merge(&mut self, other: &Self, independent: bool) {
        for (left, right) in [
            (&mut self.parallel, other.parallel),
            (&mut self.updates, other.updates),
        ] {
            *left = match (*left, right) {
                (Some(a), Some(b)) => Some(a && b),
                _ if independent => Some(false),
                (a, b) => a.or(b),
            };
        }
        for (left, right) in [
            (&mut self.tools, &other.tools),
            (&mut self.speeds, &other.speeds),
        ] {
            *left = match (left.take(), right) {
                (Some(a), Some(b)) => Some(intersect_strings(&a, b)),
                _ if independent => Some(Vec::new()),
                (a, b) => a.or_else(|| b.clone()),
            };
        }
        for (id, label) in &other.labels {
            self.labels
                .entry(id.clone())
                .or_insert_with(|| label.clone());
        }
        if self.default_tier != other.default_tier {
            if independent || self.default_tier.is_some() && other.default_tier.is_some() {
                self.default_tier = None;
            } else if self.default_tier.is_none() {
                self.default_tier = other.default_tier.clone();
            }
        }
    }

    pub(crate) fn aliases(&self, ids: &[String]) -> Vec<String> {
        // An explicit list (including []) takes precedence. Never substitute
        // a legacy speed alias for a tier removed by the final route intersection.
        if let Some(list) = &self.speeds {
            if ids.is_empty() {
                return Vec::new();
            }
            return list
                .iter()
                .filter(|s| {
                    !matches!(s.as_str(), "fast" | "ultrafast")
                        || ids.iter().any(|id| speed(id) == *s)
                })
                .cloned()
                .collect();
        }
        ids.iter().map(|s| speed(s).to_owned()).collect()
    }
}
