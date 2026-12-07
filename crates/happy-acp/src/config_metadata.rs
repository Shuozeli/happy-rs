//! `agent/acp/sessionConfigMetadata.ts`: ACP session config options / modes / models -> Happy
//! session metadata (`models`, `operatingModes`, `thoughtLevels` + current codes).

use happy_protocol::state::{CodeOption, Metadata};
use happy_protocol::Nullable;
use serde_json::{Map, Value};

/// `AcpSessionConfigSnapshot`.
#[derive(Debug, Clone, Default)]
pub struct AcpSessionConfigSnapshot {
    pub config_options: Option<Vec<Value>>,
    pub modes: Option<Value>,
    pub models: Option<Value>,
    pub current_mode_id: Option<String>,
}

fn is_option_value(v: &Value) -> bool {
    v.get("value").is_some_and(Value::is_string) && v.get("name").is_some_and(Value::is_string)
}

/// `description !== undefined ? {description} : {}` with JSON's null/string/other values.
fn description_of(v: &Value) -> Nullable<String> {
    match v.get("description") {
        None => Nullable::Absent,
        Some(Value::Null) => Nullable::Null,
        Some(Value::String(s)) => Nullable::Value(s.clone()),
        Some(other) => Nullable::Value(other.to_string()),
    }
}

fn code_option(code: &str, value: &str, description: Nullable<String>) -> CodeOption {
    CodeOption {
        code: code.to_owned(),
        value: value.to_owned(),
        description,
        extra: Map::new(),
    }
}

/// `flattenConfigSelectOptions`.
pub fn flatten_config_select_options(options: &Value) -> Vec<CodeOption> {
    let Some(arr) = options.as_array() else {
        return vec![];
    };
    let mut out = Vec::new();
    for entry in arr {
        if is_option_value(entry) {
            out.push(code_option(
                entry["value"].as_str().unwrap(),
                entry["name"].as_str().unwrap(),
                description_of(entry),
            ));
            continue;
        }
        if let Some(group) = entry
            .get("options")
            .and_then(Value::as_array)
            .filter(|_| entry.is_object())
        {
            for g in group.iter().filter(|g| is_option_value(g)) {
                out.push(code_option(
                    g["value"].as_str().unwrap(),
                    g["name"].as_str().unwrap(),
                    description_of(g),
                ));
            }
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Mode,
    Model,
    ThoughtLevel,
}

impl Category {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mode => "mode",
            Self::Model => "model",
            Self::ThoughtLevel => "thought_level",
        }
    }
}

fn find_by_category(options: &[&Value], c: Category) -> Option<Value> {
    options
        .iter()
        .find(|o| o["type"] == "select" && o["category"] == c.as_str())
        .map(|o| (*o).clone())
}

/// JS `metadata.currentXCode = option.currentValue` (string per schema).
fn current_value(o: &Value) -> Option<String> {
    match o.get("currentValue") {
        Some(Value::String(s)) => Some(s.clone()),
        None | Some(Value::Null) => None,
        Some(other) => Some(other.to_string()),
    }
}

fn apply_category(md: &mut Metadata, option: Option<&Value>, kind: Category) {
    let (list, current) = match kind {
        Category::Model => (&mut md.models, &mut md.current_model_code),
        Category::Mode => (&mut md.operating_modes, &mut md.current_operating_mode_code),
        Category::ThoughtLevel => (&mut md.thought_levels, &mut md.current_thought_level_code),
    };
    match option {
        None => {
            *list = None;
            *current = None;
        }
        Some(o) => {
            *list = Some(flatten_config_select_options(&o["options"]));
            *current = current_value(o);
        }
    }
}

/// `extractConfigOptionsFromPayload`.
pub fn extract_config_options_from_payload(payload: &Value) -> Option<Vec<Value>> {
    match payload {
        Value::Array(a) => Some(a.clone()),
        Value::Object(o) => o.get("configOptions").and_then(Value::as_array).cloned(),
        _ => None,
    }
}

/// `extractModeStateFromPayload`.
pub fn extract_mode_state_from_payload(payload: &Value) -> Option<Value> {
    (payload.is_object()
        && payload["availableModes"].is_array()
        && payload["currentModeId"].is_string())
    .then(|| payload.clone())
}

/// `extractModelStateFromPayload`.
pub fn extract_model_state_from_payload(payload: &Value) -> Option<Value> {
    (payload.is_object()
        && payload["availableModels"].is_array()
        && payload["currentModelId"].is_string())
    .then(|| payload.clone())
}

/// `extractCurrentModeIdFromPayload`.
pub fn extract_current_mode_id_from_payload(payload: &Value) -> Option<String> {
    payload
        .get("currentModeId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|_| payload.is_object())
}

fn str_field(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(o) => o.to_string(),
    }
}

/// `mergeAcpSessionConfigIntoMetadata`.
pub fn merge_acp_session_config_into_metadata(
    metadata: &Metadata,
    snapshot: &AcpSessionConfigSnapshot,
) -> Metadata {
    let mut next = metadata.clone();
    let mut has_mode = false;
    let mut has_model = false;
    if let Some(opts) = &snapshot.config_options {
        let filtered: Vec<&Value> = opts
            .iter()
            .filter(|o| {
                o["type"] == "select"
                    && matches!(
                        o["category"].as_str(),
                        Some("mode" | "model" | "thought_level")
                    )
            })
            .collect();
        let mode = find_by_category(&filtered, Category::Mode);
        let model = find_by_category(&filtered, Category::Model);
        let thought = find_by_category(&filtered, Category::ThoughtLevel);
        has_mode = mode.is_some();
        has_model = model.is_some();
        apply_category(&mut next, mode.as_ref(), Category::Mode);
        apply_category(&mut next, model.as_ref(), Category::Model);
        apply_category(&mut next, thought.as_ref(), Category::ThoughtLevel);
    }
    if !has_model {
        if let Some(models) = &snapshot.models {
            next.models = Some(
                models["availableModels"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|m| {
                                code_option(
                                    &str_field(m, "modelId"),
                                    &str_field(m, "name"),
                                    description_of(m),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            );
            next.current_model_code = models["currentModelId"].as_str().map(str::to_owned);
        }
    }
    if !has_mode {
        if let Some(modes) = &snapshot.modes {
            next.operating_modes = Some(
                modes["availableModes"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|m| {
                                code_option(
                                    &str_field(m, "id"),
                                    &str_field(m, "name"),
                                    description_of(m),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            );
            next.current_operating_mode_code = modes["currentModeId"].as_str().map(str::to_owned);
        }
    }
    if let Some(id) = snapshot
        .current_mode_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        next.current_operating_mode_code = Some(id.to_owned());
    }
    next
}
