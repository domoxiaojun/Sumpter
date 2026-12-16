//! 入站 OpenAI 兼容层(Codex 等 OpenAI 系客户端接入):
//! chat/completions 与 Responses 请求体 → Anthropic Messages body(请求侧),
//! Anthropic SSE → chat chunks / Responses SSE(响应侧,反向流桥)。
//!
//! 与出站桥(bridge.rs,Anthropic→OpenAI)方向相反;**必须**涵盖工具调用
//! (Codex 的 shell/apply_patch 全靠 function call),这是与出站桥「仅文本」
//! 的关键差异。转换后的 body 走既有路由/粘性/failover 管线,`stream` 恒置
//! true(客户端要非流式时由响应桥聚合出单 JSON)。

use serde_json::{Map, Value, json};

use crate::bridge::{
    BridgeTerminal, SseBlockBuffer, SseBridge, TranslationError, canonical_json, data_payload,
};
use crate::model_name::{self, ReasoningEffort};
use crate::thinking_compat::{REASONING_ENVELOPE_PREFIX, is_valid_anthropic_signature};

/// 桥内封装的推理历史解码结果（只解自己签发的 `sumpter.v1.` 信封）。
enum DecodedReasoning {
    Thinking { thinking: String, signature: String },
    Redacted { data: String },
}

/// 把一轮推理连同签名封成不透明字符串,放进 Responses 的 `encrypted_content`。
///
/// Responses 客户端会把它当作不可理解的令牌原样回传,于是下一轮能还原成 Anthropic
/// 的 thinking 块 —— 不封装的话,我们发出去的 reasoning 项会被自己的入站检查拒收。
fn encode_reasoning_envelope(thinking: &str, signature: &str) -> String {
    format!(
        "{REASONING_ENVELOPE_PREFIX}{}",
        json!({"thinking": thinking, "signature": signature})
    )
}

fn encode_redacted_thinking_envelope(data: &str) -> String {
    format!(
        "{REASONING_ENVELOPE_PREFIX}{}",
        json!({"redacted_data": data})
    )
}

/// 解开本桥自己的封装;不是我们的格式就返回 None(调用方按无法回放处理)。
fn decode_reasoning_envelope(encrypted: &str) -> Option<DecodedReasoning> {
    let payload = encrypted.strip_prefix(REASONING_ENVELOPE_PREFIX)?;
    let value: Value = serde_json::from_str(payload).ok()?;
    if let Some(data) = value.get("redacted_data").and_then(Value::as_str) {
        return Some(DecodedReasoning::Redacted {
            data: data.to_string(),
        });
    }
    let thinking = value.get("thinking").and_then(Value::as_str)?;
    let signature = value.get("signature").and_then(Value::as_str)?;
    Some(DecodedReasoning::Thinking {
        thinking: thinking.to_string(),
        signature: signature.to_string(),
    })
}

/// 入站客户端方言(由入站路径判定)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientDialect {
    /// `/v1/chat/completions`
    Chat,
    /// `/v1/responses`
    Responses,
    /// Gemini `generateContent` / `streamGenerateContent`(会话操作)。
    Gemini,
}
/// 客户端是否要求流式(`"stream": true`;缺省按非流式处理,与 OpenAI 语义一致)。
pub fn client_wants_stream(body: &Value) -> bool {
    body.get("stream").and_then(Value::as_bool).unwrap_or(false)
}

fn required_string<'a>(
    object: &'a Map<String, Value>,
    field: &str,
) -> Result<&'a str, TranslationError> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| TranslationError::InvalidInput(format!("{field} is required")))
}

fn required_value<'a>(
    object: &'a Map<String, Value>,
    field: &str,
    path: &str,
) -> Result<&'a Value, TranslationError> {
    object
        .get(field)
        .filter(|value| !value.is_null())
        .ok_or_else(|| TranslationError::InvalidInput(format!("{path}.{field} is required")))
}

fn validate_arguments(value: Option<&Value>, path: &str) -> Result<(), TranslationError> {
    let Some(value) = value else {
        return Err(TranslationError::InvalidInput(format!(
            "{path} is required"
        )));
    };
    match value {
        Value::Object(_) => Ok(()),
        Value::String(raw) => {
            let parsed = serde_json::from_str::<Value>(raw).map_err(|_| {
                TranslationError::InvalidInput(format!("{path} must be a JSON object"))
            })?;
            if parsed.is_object() {
                Ok(())
            } else {
                Err(TranslationError::InvalidInput(format!(
                    "{path} must be a JSON object"
                )))
            }
        }
        _ => Err(TranslationError::InvalidInput(format!(
            "{path} must be a JSON object"
        ))),
    }
}

fn validate_tool_definition(
    tool: &Value,
    path: &str,
    nested_function: bool,
) -> Result<(), TranslationError> {
    let object = tool
        .as_object()
        .ok_or_else(|| TranslationError::InvalidInput(format!("{path} must be an object")))?;
    let tool_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("function");
    if tool_type != "function" {
        return Err(TranslationError::UnsupportedTool(tool_type.to_string()));
    }
    let (function, function_path) = if nested_function {
        (
            object.get("function").ok_or_else(|| {
                TranslationError::InvalidInput(format!("{path}.function is required"))
            })?,
            format!("{path}.function"),
        )
    } else {
        (tool, path.to_string())
    };
    let function = function.as_object().ok_or_else(|| {
        TranslationError::InvalidInput(format!("{function_path} must be an object"))
    })?;
    required_string(function, "name")?;
    if let Some(description) = function.get("description")
        && !description.is_null()
        && !description.is_string()
    {
        return Err(TranslationError::InvalidInput(format!(
            "{function_path}.description must be a string"
        )));
    }
    if let Some(parameters) = function.get("parameters")
        && !parameters.is_null()
        && !parameters.is_object()
    {
        return Err(TranslationError::InvalidInput(format!(
            "{function_path}.parameters must be an object"
        )));
    }
    // 当前 Anthropic 自定义工具也支持 strict，保留显式布尔值和原 schema。
    if let Some(strict) = function.get("strict")
        && !strict.is_null()
        && !strict.is_boolean()
    {
        return Err(TranslationError::InvalidInput(format!(
            "{function_path}.strict must be a boolean"
        )));
    }
    Ok(())
}

fn validate_tool_choice(
    choice: Option<&Value>,
    has_tools: bool,
    nested_function: bool,
) -> Result<(), TranslationError> {
    let Some(choice) = choice.filter(|value| !value.is_null()) else {
        return Ok(());
    };
    if !has_tools {
        return match choice.as_str() {
            Some("auto" | "none") => Ok(()),
            _ => Err(TranslationError::UnsupportedField("tool_choice".into())),
        };
    }
    match choice {
        Value::String(value) if matches!(value.as_str(), "auto" | "required" | "none") => {}
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) != Some("function") {
                return Err(TranslationError::UnsupportedField("tool_choice".into()));
            }
            let function = if nested_function {
                object.get("function").and_then(Value::as_object)
            } else {
                Some(object)
            };
            if function
                .and_then(|value| value.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .is_none_or(str::is_empty)
            {
                return Err(TranslationError::InvalidInput(
                    "tool_choice function name is required".into(),
                ));
            }
        }
        _ => {
            return Err(TranslationError::InvalidInput(
                "tool_choice is not representable".into(),
            ));
        }
    }
    Ok(())
}

/// 校验一段 content 能否无损映射。与转换器共用 [`content_blocks`],所以不会出现
/// 「检查放行、转换时丢字段」。
fn check_message_content(content: Option<&Value>, path: &str) -> Result<(), TranslationError> {
    content_blocks(content, path).map(|_| ())
}

/// system 位置在 Anthropic 里只接受文本,图片没有等价位置。
fn check_system_content(content: Option<&Value>, path: &str) -> Result<(), TranslationError> {
    for block in content_blocks(content, path)? {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            return Err(TranslationError::UnsupportedContentBlock(
                "non-text block in system content".into(),
            ));
        }
    }
    Ok(())
}

/// `parallel_tool_calls` 必须是布尔值。`false` 由转换器落到
/// `tool_choice.disable_parallel_tool_use`,所以这里只校验类型。
fn validate_parallel_tool_calls(value: Option<&Value>) -> Result<(), TranslationError> {
    if let Some(value) = value.filter(|value| !value.is_null())
        && !value.is_boolean()
    {
        return Err(TranslationError::InvalidInput(
            "parallel_tool_calls must be a boolean".into(),
        ));
    }
    Ok(())
}

/// 将 OpenAI 的结构化输出映射到中间格式。保留 name/strict/description，
/// 再由目标协议检查器决定能否表达，不能在第一次归一化时丢掉这些字段。
fn openai_output_config(
    object: &Map<String, Value>,
    responses: bool,
) -> Result<Option<Value>, TranslationError> {
    let mut verbosity: Option<&str> = None;
    let (format, path) = if responses {
        let Some(text) = object.get("text").filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let text = text
            .as_object()
            .ok_or_else(|| TranslationError::InvalidInput("text must be an object".into()))?;
        for key in text.keys() {
            if !matches!(key.as_str(), "format" | "verbosity") {
                return Err(TranslationError::UnsupportedField(format!("text.{key}")));
            }
        }
        if let Some(raw_verbosity) = text.get("verbosity").filter(|value| !value.is_null()) {
            let Some(level) = raw_verbosity.as_str() else {
                return Err(TranslationError::InvalidInput(
                    "text.verbosity must be low, medium, or high".into(),
                ));
            };
            if !matches!(level, "low" | "medium" | "high") {
                return Err(TranslationError::InvalidInput(
                    "text.verbosity must be low, medium, or high".into(),
                ));
            }
            verbosity = Some(level);
        }
        (text.get("format"), "text.format")
    } else {
        (object.get("response_format"), "response_format")
    };
    let normalized_format = if let Some(format) = format.filter(|value| !value.is_null()) {
        let format = format
            .as_object()
            .ok_or_else(|| TranslationError::InvalidInput(format!("{path} must be an object")))?;
        match format.get("type").and_then(Value::as_str) {
            Some("text") if format.len() == 1 => None,
            Some("json_schema") => {
                let mut normalized = if responses {
                    Value::Object(format.clone())
                } else {
                    for key in format.keys() {
                        if !matches!(key.as_str(), "type" | "json_schema") {
                            return Err(TranslationError::UnsupportedField(format!(
                                "{path}.{key}"
                            )));
                        }
                    }
                    Value::Object(
                        format
                            .get("json_schema")
                            .and_then(Value::as_object)
                            .cloned()
                            .ok_or_else(|| {
                                TranslationError::InvalidInput(format!(
                                    "{path}.json_schema must be an object"
                                ))
                            })?,
                    )
                };
                normalized["type"] = json!("json_schema");
                crate::bridge::json_schema_format(&normalized)?;
                Some(normalized)
            }
            _ => return Err(TranslationError::UnsupportedField(format!("{path}.type"))),
        }
    } else {
        None
    };
    let mut config = Map::new();
    if let Some(format) = normalized_format {
        config.insert("format".into(), format);
    }
    if let Some(level) = verbosity {
        config.insert("verbosity".into(), json!(level));
    }
    Ok((!config.is_empty()).then_some(Value::Object(config)))
}

/// 检查 chat/completions → Anthropic 的可转换能力。
///
/// 判据是「映射会不会丢掉客户端依赖的语义」:文本、图片(data URL / http(s) URL)、
/// function 工具及其对象参数都有映射,放行;其余内容块(音频、内联文件、带引用/
/// 标注的文本)与专用工具类型没有等价位置,在进入转换器前显式拒绝。
pub fn check_chat_to_anthropic(body: &Value) -> Result<(), TranslationError> {
    let object = body
        .as_object()
        .ok_or_else(|| TranslationError::InvalidInput("body is not an object".into()))?;
    required_string(object, "model")?;
    let messages = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| TranslationError::InvalidInput("messages is required".into()))?;
    for (index, message) in messages.iter().enumerate() {
        let message = message.as_object().ok_or_else(|| {
            TranslationError::InvalidInput(format!("messages[{index}] must be an object"))
        })?;
        let role = required_string(message, "role")?;
        match role {
            "system" | "developer" => {
                let content = required_value(message, "content", &format!("messages[{index}]"))?;
                check_system_content(Some(content), &format!("messages[{index}].content"))?;
            }
            "user" => {
                let content = required_value(message, "content", &format!("messages[{index}]"))?;
                check_message_content(Some(content), &format!("messages[{index}].content"))?;
            }
            "assistant" => {
                check_message_content(
                    message.get("content"),
                    &format!("messages[{index}].content"),
                )?;
                if let Some(refusal) = message.get("refusal")
                    && !refusal.is_null()
                {
                    return Err(TranslationError::UnsupportedField(format!(
                        "messages[{index}].refusal"
                    )));
                }
                if let Some(calls) = message.get("tool_calls")
                    && !calls.is_null()
                {
                    let calls = calls.as_array().ok_or_else(|| {
                        TranslationError::InvalidInput(format!(
                            "messages[{index}].tool_calls must be an array"
                        ))
                    })?;
                    for (call_index, call) in calls.iter().enumerate() {
                        let call = call.as_object().ok_or_else(|| {
                            TranslationError::InvalidInput(format!(
                                "messages[{index}].tool_calls[{call_index}] must be an object"
                            ))
                        })?;
                        let call_type = call
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("function");
                        if call_type != "function" {
                            return Err(TranslationError::UnsupportedTool(call_type.into()));
                        }
                        required_string(call, "id")?;
                        let function = call.get("function").ok_or_else(|| {
                            TranslationError::InvalidInput(format!(
                                "messages[{index}].tool_calls[{call_index}].function is required"
                            ))
                        })?;
                        let function = function.as_object().ok_or_else(|| {
                            TranslationError::InvalidInput(format!(
                                "messages[{index}].tool_calls[{call_index}].function must be an object"
                            ))
                        })?;
                        required_string(function, "name")?;
                        validate_arguments(
                            function.get("arguments"),
                            &format!(
                                "messages[{index}].tool_calls[{call_index}].function.arguments"
                            ),
                        )?;
                    }
                }
            }
            "tool" => {
                required_string(message, "tool_call_id")?;
                let content = required_value(message, "content", &format!("messages[{index}]"))?;
                check_message_content(Some(content), &format!("messages[{index}].content"))?;
            }
            other => {
                return Err(TranslationError::UnsupportedField(format!(
                    "messages[{index}].role={other}"
                )));
            }
        }
    }

    let tools = match object.get("tools") {
        None | Some(Value::Null) => &[][..],
        Some(value) => value
            .as_array()
            .ok_or_else(|| TranslationError::InvalidInput("tools must be an array".into()))?,
    };
    for (index, tool) in tools.iter().enumerate() {
        validate_tool_definition(tool, &format!("tools[{index}]"), true)?;
    }
    validate_tool_choice(object.get("tool_choice"), !tools.is_empty(), true)?;
    validate_parallel_tool_calls(object.get("parallel_tool_calls"))?;
    openai_output_config(object, false)?;
    if let Some(effort) = object.get("reasoning_effort")
        && !effort.is_null()
        && effort
            .as_str()
            .and_then(|value| ReasoningEffort::parse(value.trim()))
            .is_none()
    {
        return Err(TranslationError::InvalidInput(
            "reasoning_effort is not supported".into(),
        ));
    }
    Ok(())
}

/// 检查 Responses → Anthropic 的可转换能力。
///
/// 与 chat checker 同一判据:文本、图片、function_call/function_call_output 与
/// `parallel_tool_calls` 放行;带正文或签名的历史 reasoning、`include`、专用工具
/// 类型等无法保真的项拒绝,不静默丢弃。
pub fn check_responses_to_anthropic(body: &Value) -> Result<(), TranslationError> {
    check_responses_native_only(body)?;
    let object = body
        .as_object()
        .ok_or_else(|| TranslationError::InvalidInput("body is not an object".into()))?;
    required_string(object, "model")?;
    if let Some(instructions) = object.get("instructions")
        && !instructions.is_null()
        && !instructions.is_string()
    {
        return Err(TranslationError::InvalidInput(
            "instructions must be a string".into(),
        ));
    }
    match object.get("input") {
        Some(Value::String(_)) => {}
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let item = item.as_object().ok_or_else(|| {
                    TranslationError::InvalidInput(format!("input[{index}] must be an object"))
                })?;
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or_else(|| {
                    if item.get("role").is_some() {
                        "message"
                    } else {
                        ""
                    }
                });
                match item_type {
                    "message" => {
                        if let Some(phase) = item.get("phase").filter(|value| !value.is_null())
                            && !phase
                                .as_str()
                                .is_some_and(|value| matches!(value, "commentary" | "final_answer"))
                        {
                            return Err(TranslationError::InvalidInput(format!(
                                "input[{index}].phase must be commentary or final_answer"
                            )));
                        }
                        let role = required_string(item, "role")?;
                        match role {
                            "system" | "developer" => {
                                let content =
                                    required_value(item, "content", &format!("input[{index}]"))?;
                                check_system_content(
                                    Some(content),
                                    &format!("input[{index}].content"),
                                )?;
                            }
                            "user" | "assistant" => {
                                let content =
                                    required_value(item, "content", &format!("input[{index}]"))?;
                                check_message_content(
                                    Some(content),
                                    &format!("input[{index}].content"),
                                )?;
                            }
                            other => {
                                return Err(TranslationError::UnsupportedField(format!(
                                    "input[{index}].role={other}"
                                )));
                            }
                        }
                    }
                    "function_call" => {
                        required_string(item, "name")?;
                        required_string(item, "call_id")
                            .or_else(|_| required_string(item, "id"))?;
                        validate_arguments(
                            item.get("arguments"),
                            &format!("input[{index}].arguments"),
                        )?;
                    }
                    "function_call_output" => {
                        required_string(item, "call_id")?;
                        let output = required_value(item, "output", &format!("input[{index}]"))?;
                        check_message_content(Some(output), &format!("input[{index}].output"))?;
                    }
                    "reasoning" => {
                        // 我们自己封装过的推理能原样还原成 Anthropic 的 thinking 块
                        // (客户端回传的正是我们上一轮发出去的项,拒收它等于自己打自己)。
                        let replayable = item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .is_some_and(|encrypted| {
                                decode_reasoning_envelope(encrypted).is_some()
                            });
                        // 其余情况:空 summary 且没有 encrypted_content 时没有可观察内容,
                        // 可以安全忽略;一旦有正文或别家的密文,中间格式无法保真表达,
                        // 必须拒绝而不是静默丢弃。
                        if !replayable {
                            let summary_empty = item.get("summary").is_none_or(|summary| {
                                summary.is_null()
                                    || summary.as_array().is_some_and(|items| items.is_empty())
                            });
                            let encrypted_empty =
                                item.get("encrypted_content").is_none_or(Value::is_null);
                            if !summary_empty || !encrypted_empty {
                                return Err(TranslationError::UnsupportedField(format!(
                                    "input[{index}].reasoning"
                                )));
                            }
                        }
                    }
                    other => {
                        return Err(TranslationError::UnsupportedContentBlock(
                            if other.is_empty() {
                                "missing input item type".into()
                            } else {
                                other.into()
                            },
                        ));
                    }
                }
            }
        }
        Some(Value::Null) | None => {
            return Err(TranslationError::InvalidInput("input is required".into()));
        }
        Some(_) => {
            return Err(TranslationError::InvalidInput(
                "input must be a string or array".into(),
            ));
        }
    }
    let tools = match object.get("tools") {
        None | Some(Value::Null) => &[][..],
        Some(value) => value
            .as_array()
            .ok_or_else(|| TranslationError::InvalidInput("tools must be an array".into()))?,
    };
    for (index, tool) in tools.iter().enumerate() {
        // Responses 内建工具的 schema 与 Anthropic 工具定义不同；其余专用
        // API 由独立 Native Adapter 处理，不能在普通消息桥中猜测转换。
        validate_tool_definition(tool, &format!("tools[{index}]"), false)?;
    }
    validate_tool_choice(object.get("tool_choice"), !tools.is_empty(), false)?;
    validate_parallel_tool_calls(object.get("parallel_tool_calls"))?;
    openai_output_config(object, true)?;
    for field in ["previous_response_id", "conversation"] {
        if object.get(field).is_some_and(|value| !value.is_null()) {
            return Err(TranslationError::UnsupportedField(field.into()));
        }
    }
    if let Some(reasoning) = object.get("reasoning")
        && !reasoning.is_null()
    {
        let reasoning = reasoning
            .as_object()
            .ok_or_else(|| TranslationError::InvalidInput("reasoning must be an object".into()))?;
        for key in reasoning.keys() {
            if !matches!(key.as_str(), "effort" | "summary") {
                return Err(TranslationError::UnsupportedField(format!(
                    "reasoning.{key}"
                )));
            }
        }
        if let Some(effort) = reasoning.get("effort")
            && !effort.is_null()
            && effort
                .as_str()
                .and_then(|value| ReasoningEffort::parse(value.trim()))
                .is_none()
        {
            return Err(TranslationError::InvalidInput(
                "reasoning.effort is not supported".into(),
            ));
        }
        if let Some(summary) = reasoning.get("summary")
            && !summary.is_null()
            && !summary
                .as_str()
                .is_some_and(|value| matches!(value, "auto" | "concise" | "detailed"))
        {
            return Err(TranslationError::InvalidInput(
                "reasoning.summary must be auto, concise, or detailed".into(),
            ));
        }
    }
    if let Some(include) = object.get("include").filter(|value| !value.is_null()) {
        let items = include
            .as_array()
            .ok_or_else(|| TranslationError::InvalidInput("include must be an array".into()))?;
        if !items.is_empty() {
            return Err(TranslationError::UnsupportedField("include".into()));
        }
    }
    Ok(())
}

/// Check only protocol control fields, never descend into user text, tool
/// arguments or schemas. Returned paths are fixed field names plus indices.
pub fn check_responses_native_only(body: &Value) -> Result<(), TranslationError> {
    for field in [
        "client_metadata",
        "compaction_trigger",
        "incremental_tools",
        "context_management",
        "generate",
        "stream_id",
        "previous_response_id",
        "conversation",
    ] {
        if body.get(field).is_some_and(|value| !value.is_null()) {
            return Err(TranslationError::UnsupportedField(field.into()));
        }
    }
    if body.get("background").and_then(Value::as_bool) == Some(true) {
        return Err(TranslationError::UnsupportedField("background".into()));
    }
    if body.get("include").is_some_and(|value| {
        !value.is_null() && value.as_array().is_none_or(|values| !values.is_empty())
    }) {
        return Err(TranslationError::UnsupportedField("include".into()));
    }
    if body
        .get("encrypted_content")
        .is_some_and(|value| !value.is_null())
    {
        return Err(TranslationError::UnsupportedField(
            "encrypted_content".into(),
        ));
    }
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            if let Some(
                kind @ ("compaction_trigger"
                | "compaction"
                | "tool_addition"
                | "tool_removal"
                | "instructions_update"),
            ) = item.get("type").and_then(Value::as_str)
            {
                return Err(TranslationError::UnsupportedField(format!(
                    "input[{index}].{kind}"
                )));
            }
            if let Some(encrypted) = item
                .get("encrypted_content")
                .filter(|value| !value.is_null())
            {
                let own_reasoning = item.get("type").and_then(Value::as_str) == Some("reasoning")
                    && encrypted
                        .as_str()
                        .and_then(decode_reasoning_envelope)
                        .is_some();
                if !own_reasoning {
                    return Err(TranslationError::UnsupportedField(format!(
                        "input[{index}].encrypted_content"
                    )));
                }
            }
            for field in ["content", "output"] {
                if let Some(parts) = item.get(field).and_then(Value::as_array) {
                    for (part, content) in parts.iter().enumerate() {
                        if content
                            .get("encrypted_content")
                            .is_some_and(|value| !value.is_null())
                        {
                            return Err(TranslationError::UnsupportedField(format!(
                                "input[{index}].{field}[{part}].encrypted_content"
                            )));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// 能力检查通过后执行 Chat → Anthropic 转换。
pub fn try_chat_to_anthropic(body: &Value) -> Result<Value, TranslationError> {
    check_chat_to_anthropic(body)?;
    chat_to_anthropic(body).map_err(TranslationError::InvalidInput)
}

/// 能力检查通过后执行 Responses → Anthropic 转换。
pub fn try_responses_to_anthropic(body: &Value) -> Result<Value, TranslationError> {
    check_responses_to_anthropic(body)?;
    responses_to_anthropic(body).map_err(TranslationError::InvalidInput)
}

// ---------------------------------------------------------------------------
// 请求侧:OpenAI → Anthropic
// ---------------------------------------------------------------------------

/// chat/completions 请求体 → Anthropic Messages body。
/// system/developer → system;assistant.tool_calls → tool_use;role:tool → tool_result;
/// 连续同 role 合并(tool 结果并进 user);`reasoning_effort` 合法档位注入模型名
/// `(effort)` 后缀交给既有管线。
///
/// 这是路由归一化所需的宽松转换，不负责能力决策。真正选择 Translated 候选前
/// 必须先调用 [`check_chat_to_anthropic`]；Native 路径只使用本结果做模型/分流，
/// Extract a lightweight routing projection directly from a native OpenAI Chat
/// request without cloning base64 images, tool payloads, or full message trees.
/// Preserves exact model(+effort), system prefix, user message prefixes (capped
/// at 2,048 chars for sticky MD5 & inspector checks), and tool `name`/`type`
/// stubs when `include_inspector_fields` is true.
pub fn extract_chat_routing_request(
    body: &Value,
    include_inspector_fields: bool,
) -> Result<crate::routing::RoutingRequest, String> {
    let object = body.as_object().ok_or("body is not an object")?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or("missing model")?;
    let inbound = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("missing messages")?;
    let has_any_message = inbound.iter().any(|message| {
        match message.get("role").and_then(Value::as_str).unwrap_or("") {
            "user" => !normalize_blocks(message.get("content"), "").is_empty(),
            "assistant" => {
                !normalize_blocks(message.get("content"), "").is_empty()
                    || message
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .is_some_and(|calls| {
                            calls.iter().any(|call| {
                                call.get("type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("function")
                                    == "function"
                                    && call
                                        .get("function")
                                        .and_then(|f| f.get("name"))
                                        .and_then(Value::as_str)
                                        .is_some_and(|n| !n.is_empty())
                            })
                        })
            }
            "tool" => true,
            _ => false,
        }
    });
    if !has_any_message {
        return Err("no convertible messages".into());
    }

    let effort = object.get("reasoning_effort").and_then(Value::as_str);
    let normalized_model = {
        let parsed = model_name::parse(&apply_effort_suffix(model, effort));
        match parsed.effort {
            Some(eff) => format!("{}({})", parsed.base_name, eff.as_str()),
            None => parsed.base_name,
        }
    };

    let mut raw = Map::new();
    raw.insert("model".into(), Value::String(normalized_model.clone()));
    raw.insert("stream".into(), json!(true));
    if let Some(bg) = object.get("background") {
        raw.insert("background".into(), bg.clone());
    }

    let mut system = None;
    let mut messages = Vec::new();
    let mut tools = Vec::new();

    if include_inspector_fields {
        let mut sys_buf = String::new();
        for message in inbound {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            match role {
                "system" | "developer" => {
                    if sys_buf.chars().count() < 4_200 {
                        let piece = text_prefix_of_content(message.get("content"), 4_200);
                        if !piece.is_empty() {
                            if !sys_buf.is_empty() {
                                sys_buf.push_str("\n\n");
                            }
                            sys_buf.push_str(&piece);
                        }
                    }
                }
                "user" | "assistant" => {
                    let piece = text_prefix_of_content(message.get("content"), 2_048);
                    messages.push(crate::routing::RoutingMessage {
                        role: role.to_string(),
                        content: Value::String(piece),
                    });
                }
                "tool" => {
                    messages.push(crate::routing::RoutingMessage {
                        role: "user".into(),
                        content: Value::String(String::new()),
                    });
                }
                _ => {}
            }
        }
        if !sys_buf.is_empty() {
            system = Some(Value::String(sys_buf));
        }
        if let Some(items) = object.get("tools").and_then(Value::as_array) {
            for t in items {
                if t.get("type").and_then(Value::as_str).unwrap_or("function") == "function"
                    && let Some(name) = t
                        .get("function")
                        .unwrap_or(t)
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                {
                    let mut stub = Map::new();
                    stub.insert("name".into(), Value::String(name.to_string()));
                    tools.push(stub);
                }
            }
        }
        if let Some(choice) =
            tool_choice_with_parallel(object.get("tool_choice"), object.get("parallel_tool_calls"))
        {
            raw.insert("tool_choice".into(), choice);
        }
    }

    Ok(crate::routing::RoutingRequest {
        model: normalized_model,
        system,
        messages,
        tools,
        raw,
    })
}

/// Extract a lightweight routing projection directly from a native OpenAI
/// Responses request without cloning multi-megabyte conversation histories or
/// base64 image payloads.
pub fn extract_responses_routing_request(
    body: &Value,
    client_stream: bool,
    include_inspector_fields: bool,
) -> Result<crate::routing::RoutingRequest, String> {
    let object = body.as_object().ok_or("body is not an object")?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or("missing model")?;

    let has_convertible_input = match object.get("input") {
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => items.iter().any(|item| {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or_else(|| {
                if item.get("role").is_some() {
                    "message"
                } else {
                    ""
                }
            });
            match item_type {
                "message" => {
                    matches!(
                        item.get("role").and_then(Value::as_str).unwrap_or(""),
                        "user" | "assistant"
                    ) && !has_empty_normalized_blocks(item.get("content"))
                }
                "function_call" => item
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| !n.is_empty()),
                "function_call_output" => true,
                "reasoning" => item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .and_then(decode_reasoning_envelope)
                    .is_some_and(|decoded| match decoded {
                        DecodedReasoning::Thinking { signature, .. } => {
                            is_valid_anthropic_signature(Some(&signature))
                        }
                        DecodedReasoning::Redacted { .. } => true,
                    }),
                _ => false,
            }
        }),
        _ => false,
    };
    if !has_convertible_input && check_responses_native_only(body).is_ok() {
        return Err("no convertible input".into());
    }

    let effort = if has_convertible_input {
        object
            .get("reasoning")
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_str)
    } else {
        None
    };
    let normalized_model = {
        let parsed = model_name::parse(&apply_effort_suffix(model, effort));
        match parsed.effort {
            Some(eff) => format!("{}({})", parsed.base_name, eff.as_str()),
            None => parsed.base_name,
        }
    };

    let mut raw = Map::new();
    raw.insert("model".into(), Value::String(normalized_model.clone()));
    raw.insert(
        "stream".into(),
        json!(if has_convertible_input {
            true
        } else {
            client_stream
        }),
    );
    if let Some(bg) = object.get("background") {
        raw.insert("background".into(), bg.clone());
    }

    let mut system = None;
    let mut messages = Vec::new();
    let mut tools = Vec::new();

    if include_inspector_fields && has_convertible_input {
        let mut sys_buf = String::new();
        if let Some(instructions) = object.get("instructions").and_then(Value::as_str)
            && !instructions.trim().is_empty()
        {
            sys_buf.extend(instructions.chars().take(4_200));
        }
        match object.get("input") {
            Some(Value::String(text)) if !text.is_empty() => {
                messages.push(crate::routing::RoutingMessage {
                    role: "user".into(),
                    content: Value::String(text.chars().take(2_048).collect()),
                });
            }
            Some(Value::Array(items)) => {
                for item in items {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or_else(|| {
                        if item.get("role").is_some() {
                            "message"
                        } else {
                            ""
                        }
                    });
                    match item_type {
                        "message" => {
                            let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                            match role {
                                "system" | "developer" => {
                                    if sys_buf.chars().count() < 4_200 {
                                        let piece =
                                            text_prefix_of_content(item.get("content"), 4_200);
                                        if !piece.is_empty() {
                                            if !sys_buf.is_empty() {
                                                sys_buf.push_str("\n\n");
                                            }
                                            sys_buf.push_str(&piece);
                                        }
                                    }
                                }
                                "user" | "assistant" => {
                                    let piece = text_prefix_of_content(item.get("content"), 2_048);
                                    messages.push(crate::routing::RoutingMessage {
                                        role: role.to_string(),
                                        content: Value::String(piece),
                                    });
                                }
                                _ => {}
                            }
                        }
                        "function_call" => {
                            if item
                                .get("name")
                                .and_then(Value::as_str)
                                .is_some_and(|n| !n.is_empty())
                            {
                                messages.push(crate::routing::RoutingMessage {
                                    role: "assistant".into(),
                                    content: Value::String(String::new()),
                                });
                            }
                        }
                        "function_call_output" => {
                            messages.push(crate::routing::RoutingMessage {
                                role: "user".into(),
                                content: Value::String(String::new()),
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if !sys_buf.is_empty() {
            system = Some(Value::String(sys_buf));
        }
        if let Some(items) = object.get("tools").and_then(Value::as_array) {
            for t in items {
                if t.get("type").and_then(Value::as_str).unwrap_or("function") == "function"
                    && let Some(name) = t
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                {
                    let mut stub = Map::new();
                    stub.insert("name".into(), Value::String(name.to_string()));
                    tools.push(stub);
                }
            }
        }
        if let Some(choice) =
            tool_choice_with_parallel(object.get("tool_choice"), object.get("parallel_tool_calls"))
        {
            raw.insert("tool_choice".into(), choice);
        }
    }

    Ok(crate::routing::RoutingRequest {
        model: normalized_model,
        system,
        messages,
        tools,
        raw,
    })
}

fn has_empty_normalized_blocks(content: Option<&Value>) -> bool {
    match content {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(parts)) => !parts.iter().any(|part| {
            let Some(obj) = part.as_object() else {
                return false;
            };
            match obj.get("type").and_then(Value::as_str).unwrap_or("text") {
                "text" | "input_text" | "output_text" => obj
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.is_empty()),
                "refusal" => obj
                    .get("refusal")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.is_empty()),
                "image_url" | "input_image" => image_part_url(obj).is_some_and(|url| {
                    url.starts_with("http://")
                        || url.starts_with("https://")
                        || url
                            .strip_prefix("data:")
                            .and_then(|r| r.split_once(','))
                            .is_some_and(|(m, d)| {
                                m.strip_suffix(";base64").is_some_and(|mt| !mt.is_empty())
                                    && !d.is_empty()
                            })
                }),
                _ => false,
            }
        }),
        Some(_) => true,
    }
}

fn text_prefix_of_content(content: Option<&Value>, max_chars: usize) -> String {
    let mut out = String::new();
    let mut remaining = max_chars;
    match content {
        Some(Value::String(text)) => {
            out.extend(text.chars().take(remaining));
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                if remaining == 0 {
                    break;
                }
                let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
                if matches!(part_type, "text" | "input_text" | "output_text")
                    && let Some(text) = part.get("text").and_then(Value::as_str)
                {
                    let taken: String = text.chars().take(remaining).collect();
                    remaining = remaining.saturating_sub(taken.chars().count());
                    out.push_str(&taken);
                }
            }
        }
        _ => {}
    }
    out
}

/// 上游仍发送原始 body。
pub fn chat_to_anthropic(body: &Value) -> Result<Value, String> {
    let object = body.as_object().ok_or("body is not an object")?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or("missing model")?;

    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let inbound = object
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("missing messages")?;
    for (index, message) in inbound.iter().enumerate() {
        let path = format!("messages[{index}].content");
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" | "developer" => {
                for block in normalize_blocks(message.get("content"), &path) {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        system_parts.push(text.to_string());
                    }
                }
            }
            "user" => {
                push_blocks(
                    &mut messages,
                    "user",
                    normalize_blocks(message.get("content"), &path),
                );
            }
            "assistant" => {
                push_blocks(
                    &mut messages,
                    "assistant",
                    normalize_blocks(message.get("content"), &path),
                );
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for (offset, call) in calls.iter().enumerate() {
                        if call
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("function")
                            != "function"
                        {
                            continue;
                        }
                        let function = call.get("function").cloned().unwrap_or(Value::Null);
                        let name = function
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if name.is_empty() {
                            continue;
                        }
                        let id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|v| !v.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("toolu_in_{offset}"));
                        push_block(
                            &mut messages,
                            "assistant",
                            json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": parse_tool_arguments(function.get("arguments")),
                            }),
                        );
                    }
                }
            }
            "tool" => {
                let tool_use_id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                });
                if let Some(content) =
                    tool_result_content(normalize_blocks(message.get("content"), &path))
                {
                    block["content"] = content;
                }
                push_block(&mut messages, "user", block);
            }
            _ => {}
        }
    }
    if messages.is_empty() {
        return Err("no convertible messages".into());
    }

    let effort = object.get("reasoning_effort").and_then(Value::as_str);
    let mut out = Map::new();
    out.insert("model".into(), json!(apply_effort_suffix(model, effort)));
    if !system_parts.is_empty() {
        out.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    out.insert("messages".into(), Value::Array(messages));
    out.insert(
        "max_tokens".into(),
        json!(max_tokens_of(
            object,
            &["max_completion_tokens", "max_tokens"]
        )),
    );
    out.insert("stream".into(), json!(true));
    copy_number(object, &mut out, "temperature");
    copy_number(object, &mut out, "top_p");
    if let Some(stops) = stop_sequences_of(object.get("stop")) {
        out.insert("stop_sequences".into(), stops);
    }
    // 原生请求仍用原始 body；无法转换的格式留给严格 checker 拒绝。
    if let Ok(Some(config)) = openai_output_config(object, false) {
        out.insert("output_config".into(), config);
    }
    if let Some(cache_key) = object
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("_sumpter_prompt_cache_key".into(), json!(cache_key));
    }
    let tools = chat_tools(object.get("tools"));
    if !tools.is_empty() {
        out.insert("tools".into(), Value::Array(tools));
        if let Some(choice) =
            tool_choice_with_parallel(object.get("tool_choice"), object.get("parallel_tool_calls"))
        {
            out.insert("tool_choice".into(), choice);
        }
    }
    Ok(Value::Object(out))
}

/// Responses 请求体 → Anthropic Messages body。
/// instructions → system;input string/items(message、function_call、
/// function_call_output)→ messages;reasoning 项丢弃(无法回签 thinking);
/// 扁平 function 工具 → anthropic tools;`reasoning.effort` → 模型名后缀。
///
/// 这是路由归一化所需的宽松转换；Translated 候选必须先通过
/// [`check_responses_to_anthropic`]，Native 路径不得被此 checker 拦截。
pub fn responses_to_anthropic(body: &Value) -> Result<Value, String> {
    let object = body.as_object().ok_or("body is not an object")?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or("missing model")?;

    let mut system_parts: Vec<String> = Vec::new();
    if let Some(instructions) = object.get("instructions").and_then(Value::as_str)
        && !instructions.trim().is_empty()
    {
        system_parts.push(instructions.to_string());
    }

    let mut messages: Vec<Value> = Vec::new();
    match object.get("input") {
        Some(Value::String(text)) => {
            if !text.is_empty() {
                push_block(&mut messages, "user", json!({"type": "text", "text": text}));
            }
        }
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let item_type = item
                    .get("type")
                    .and_then(Value::as_str)
                    // 无 type 但带 role 的裸消息(OpenAI SDK 简写)按 message 处理。
                    .unwrap_or_else(|| {
                        if item.get("role").is_some() {
                            "message"
                        } else {
                            ""
                        }
                    });
                match item_type {
                    "message" => {
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                        let path = format!("input[{index}].content");
                        let blocks = normalize_blocks(item.get("content"), &path);
                        match role {
                            "system" | "developer" => {
                                for block in blocks {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        system_parts.push(text.to_string());
                                    }
                                }
                            }
                            "user" | "assistant" => push_blocks(&mut messages, role, blocks),
                            _ => {}
                        }
                    }
                    "function_call" => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                        if name.is_empty() {
                            continue;
                        }
                        let id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        push_block(
                            &mut messages,
                            "assistant",
                            json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": parse_tool_arguments(item.get("arguments")),
                            }),
                        );
                    }
                    "function_call_output" => {
                        let tool_use_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let mut block = json!({
                            "type": "tool_result",
                            "tool_use_id": tool_use_id,
                        });
                        if let Some(content) = tool_result_content(normalize_blocks(
                            item.get("output"),
                            &format!("input[{index}].output"),
                        )) {
                            block["content"] = content;
                        }
                        push_block(&mut messages, "user", block);
                    }
                    "reasoning" => {
                        // 回传的是我们上一轮封装的推理:还原成 Anthropic 的 thinking / redacted_thinking 块,
                        // 历史推理与签名都保住。无签名 thinking 仅放行跳过,不向 Anthropic 发空签名块。
                        match item
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .and_then(decode_reasoning_envelope)
                        {
                            Some(DecodedReasoning::Thinking {
                                thinking,
                                signature,
                            }) => {
                                if is_valid_anthropic_signature(Some(&signature)) {
                                    push_block(
                                        &mut messages,
                                        "assistant",
                                        json!({
                                            "type": "thinking",
                                            "thinking": thinking,
                                            "signature": signature,
                                        }),
                                    );
                                }
                            }
                            Some(DecodedReasoning::Redacted { data }) => {
                                push_block(
                                    &mut messages,
                                    "assistant",
                                    json!({
                                        "type": "redacted_thinking",
                                        "data": data,
                                    }),
                                );
                            }
                            None => {}
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if messages.is_empty() {
        return Err("no convertible input".into());
    }

    let effort = object
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str);
    let mut out = Map::new();
    out.insert("model".into(), json!(apply_effort_suffix(model, effort)));
    if !system_parts.is_empty() {
        out.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    out.insert("messages".into(), Value::Array(messages));
    out.insert(
        "max_tokens".into(),
        json!(max_tokens_of(object, &["max_output_tokens"])),
    );
    out.insert("stream".into(), json!(true));
    copy_number(object, &mut out, "temperature");
    copy_number(object, &mut out, "top_p");
    if let Ok(Some(config)) = openai_output_config(object, true) {
        out.insert("output_config".into(), config);
    }
    if let Some(summary) = object
        .get("reasoning")
        .and_then(|r| r.get("summary"))
        .and_then(Value::as_str)
        .filter(|value| matches!(*value, "auto" | "concise" | "detailed"))
    {
        out.insert("_sumpter_reasoning_summary".into(), json!(summary));
    }
    if let Some(cache_key) = object
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("_sumpter_prompt_cache_key".into(), json!(cache_key));
    }
    let tools = responses_tools(object.get("tools"));
    if !tools.is_empty() {
        out.insert("tools".into(), Value::Array(tools));
        if let Some(choice) =
            tool_choice_with_parallel(object.get("tool_choice"), object.get("parallel_tool_calls"))
        {
            out.insert("tool_choice".into(), choice);
        }
    }
    Ok(Value::Object(out))
}

/// content 压平成纯文本:string 原样;数组取 text/input_text/output_text 项拼接。
fn text_of_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
                match part_type {
                    "text" | "input_text" | "output_text" => {
                        part.get("text").and_then(Value::as_str).map(str::to_string)
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// 追加内容块;与上一条同 role 时合并(Anthropic 对连续同 role 消息不保证接受,
/// tool 结果按协议必须落在 user 消息里)。
fn push_block(messages: &mut Vec<Value>, role: &str, block: Value) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.push(block);
        return;
    }
    messages.push(json!({"role": role, "content": [block]}));
}

fn push_blocks(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    for block in blocks {
        push_block(messages, role, block);
    }
}

/// OpenAI 图片部件的两种外形:chat 的 `image_url: {url}` 与 Responses 的
/// `input_image: "<url>"`(对象形式也接受)。
fn image_part_url(part: &Map<String, Value>) -> Option<&str> {
    match part.get("image_url") {
        Some(Value::String(url)) => Some(url.as_str()),
        Some(Value::Object(object)) => object.get("url").and_then(Value::as_str),
        _ => None,
    }
}

/// image URL → Anthropic image 块。
///
/// 只接受能无损表达的两类来源:data URL(base64)与 http(s) URL。provider 侧的文件
/// 引用(`file_id` 等)在目标协议里没有等价物,而且转换器不该替用户去下载内容 ——
/// 明确拒绝,不隐式取回。
fn anthropic_image_block(url: &str, path: &str) -> Result<Value, TranslationError> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',').ok_or_else(|| {
            TranslationError::InvalidInput(format!("{path} is not a valid data URL"))
        })?;
        let media_type = meta
            .strip_suffix(";base64")
            .filter(|meta| !meta.is_empty())
            .ok_or_else(|| {
                TranslationError::UnsupportedField(format!("{path} data URL is not base64"))
            })?;
        if data.is_empty() {
            return Err(TranslationError::InvalidInput(format!(
                "{path} data URL has an empty payload"
            )));
        }
        return Ok(json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data},
        }));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return Ok(json!({"type": "image", "source": {"type": "url", "url": url}}));
    }
    Err(TranslationError::UnsupportedField(format!("{path} source")))
}

/// 一段 content → Anthropic 内容块数组。
///
/// 文本与图片都能无损表达;其余部件(音频、内联文件等)没有等价位置,显式拒绝 ——
/// 压平成文本会让模型在缺少上下文的情况下作答,而客户端完全看不到原因。
fn content_blocks(content: Option<&Value>, path: &str) -> Result<Vec<Value>, TranslationError> {
    match content {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(text)) => Ok(text_block(text).into_iter().collect()),
        Some(Value::Array(parts)) => {
            let mut blocks = Vec::new();
            for (index, part) in parts.iter().enumerate() {
                let part_path = format!("{path}[{index}]");
                let object = part.as_object().ok_or_else(|| {
                    TranslationError::InvalidInput(format!("{part_path} must be an object"))
                })?;
                match object.get("type").and_then(Value::as_str).unwrap_or("text") {
                    "text" | "input_text" | "output_text" => {
                        // 引用/标注在 Anthropic 的 text 块里没有对应位置。与
                        // `bridge.rs::validate_text_content` 同一判定:丢掉它们不会
                        // 改变正文,但客户端会以为看到的回答带引用,所以显式拒绝。
                        for key in ["annotations", "citations"] {
                            if object.get(key).is_some_and(|value| {
                                !value.is_null()
                                    && value.as_array().is_none_or(|items| !items.is_empty())
                            }) {
                                return Err(TranslationError::UnsupportedField(format!(
                                    "{part_path}.{key}"
                                )));
                            }
                        }
                        let text = object.get("text").and_then(Value::as_str).ok_or_else(|| {
                            TranslationError::InvalidInput(format!(
                                "{part_path}.text must be a string"
                            ))
                        })?;
                        blocks.extend(text_block(text));
                    }
                    "image_url" | "input_image" => {
                        let url = image_part_url(object).ok_or_else(|| {
                            TranslationError::InvalidInput(format!(
                                "{part_path}.image_url is required"
                            ))
                        })?;
                        blocks.push(anthropic_image_block(url, &part_path)?);
                    }
                    other => {
                        return Err(TranslationError::UnsupportedContentBlock(other.to_string()));
                    }
                }
            }
            Ok(blocks)
        }
        Some(_) => Err(TranslationError::InvalidInput(format!(
            "{path} must be a string or content-block array"
        ))),
    }
}

fn text_block(text: &str) -> Option<Value> {
    (!text.is_empty()).then(|| json!({"type": "text", "text": text}))
}

/// 宽松转换用的内容块。
///
/// 优先走严格映射(图片这类能无损表达的部件全部保留),无法映射时才退回旧的纯文本
/// 压平 —— 这条路径只用于路由归一化,真正发往异协议上游前会先过 checker,那里会用
/// 同一份 [`content_blocks`] 拒绝掉表达不了的内容,所以不会出现「检查放行、转换丢字段」。
fn normalize_blocks(content: Option<&Value>, path: &str) -> Vec<Value> {
    match content_blocks(content, path) {
        Ok(blocks) => blocks,
        Err(_) => text_block(&text_of_content(content)).into_iter().collect(),
    }
}

/// tool_result 的 content:纯文本保持字符串形状(与既有 wire 形状一致),
/// 含图片等块时用块数组。
fn tool_result_content(blocks: Vec<Value>) -> Option<Value> {
    match blocks.len() {
        0 => None,
        1 if blocks[0].get("type").and_then(Value::as_str) == Some("text") => {
            Some(blocks[0].get("text").cloned().unwrap_or(Value::Null))
        }
        _ => Some(Value::Array(blocks)),
    }
}

/// 工具入参:JSON 字符串解析成对象;解析失败或非对象一律空对象
/// (Anthropic input 必须是 object)。
fn parse_tool_arguments(arguments: Option<&Value>) -> Value {
    match arguments {
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        Some(value @ Value::Object(_)) => value.clone(),
        _ => json!({}),
    }
}

/// 客户端 effort 参数注入模型名 `(effort)` 后缀(既有管线按后缀分发);
/// 模型名自带合法后缀时客户端参数让位。
fn apply_effort_suffix(model: &str, effort: Option<&str>) -> String {
    let Some(effort) = effort.map(str::trim).and_then(ReasoningEffort::parse) else {
        return model.to_string();
    };
    if model_name::reasoning_effort(model).is_some() {
        return model.to_string();
    }
    format!("{model}({})", effort.as_str())
}

/// Anthropic 必填 max_tokens:按候选键取首个正整数,全缺用 32000
/// (代理不知上游具体上限,取普遍安全值;上游按需自行钳制)。
fn max_tokens_of(object: &Map<String, Value>, keys: &[&str]) -> i64 {
    keys.iter()
        .filter_map(|key| object.get(*key).and_then(Value::as_i64))
        .find(|v| *v > 0)
        .unwrap_or(32000)
}

fn copy_number(from: &Map<String, Value>, to: &mut Map<String, Value>, key: &str) {
    if let Some(value) = from.get(key).and_then(Value::as_f64) {
        to.insert(key.into(), json!(value));
    }
}

fn stop_sequences_of(stop: Option<&Value>) -> Option<Value> {
    let stops: Vec<Value> = match stop {
        Some(Value::String(s)) if !s.is_empty() => vec![json!(s)],
        Some(Value::Array(items)) => items
            .iter()
            .filter(|s| s.as_str().is_some_and(|t| !t.is_empty()))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    if stops.is_empty() {
        None
    } else {
        Some(Value::Array(stops))
    }
}

/// chat 嵌套工具声明 → anthropic(仅 function 型)。
fn chat_tools(tools: Option<&Value>) -> Vec<Value> {
    let Some(items) = tools.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|t| t.get("type").and_then(Value::as_str).unwrap_or("function") == "function")
        .filter_map(|t| anthropic_tool(t.get("function").unwrap_or(t)))
        .collect()
}

/// Responses 扁平工具声明 → Anthropic(仅 function 型;内建工具保留给
/// 规划阶段识别，但不进入宽松的 Anthropic 归一化结果)。
fn responses_tools(tools: Option<&Value>) -> Vec<Value> {
    let Some(items) = tools.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|tool| {
            tool.get("type")
                .and_then(Value::as_str)
                .unwrap_or("function")
                == "function"
        })
        .filter_map(anthropic_tool)
        .collect()
}

fn anthropic_tool(function: &Value) -> Option<Value> {
    let name = function.get("name").and_then(Value::as_str)?;
    if name.is_empty() {
        return None;
    }
    let mut tool = Map::new();
    tool.insert("name".into(), json!(name));
    if let Some(description) = function.get("description").and_then(Value::as_str) {
        tool.insert("description".into(), json!(description));
    }
    let raw_schema = function
        .get("parameters")
        .filter(|p| p.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"type": "object"}));
    let schema = crate::schema_normalize::normalize_schema(
        &raw_schema,
        crate::schema_normalize::SchemaTarget::Standard,
    );
    tool.insert("input_schema".into(), schema);
    if let Some(strict) = function.get("strict").and_then(Value::as_bool) {
        tool.insert("strict".into(), Value::Bool(strict));
    }
    Some(Value::Object(tool))
}

/// tool_choice 映射:auto→auto、required→any、none→none、
/// 指名(chat 嵌套 / responses 扁平)→ {type:tool,name}。
fn map_tool_choice(choice: Option<&Value>) -> Option<Value> {
    match choice? {
        Value::String(s) => match s.as_str() {
            "auto" => Some(json!({"type": "auto"})),
            "required" => Some(json!({"type": "any"})),
            "none" => Some(json!({"type": "none"})),
            _ => None,
        },
        object @ Value::Object(_) => {
            let name = object
                .get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| object.get("name"))
                .and_then(Value::as_str)?;
            Some(json!({"type": "tool", "name": name}))
        }
        _ => None,
    }
}

/// OpenAI 的 `parallel_tool_calls: false` 与 Anthropic 的
/// `tool_choice.disable_parallel_tool_use` 是同一个约束,直接落过去。
///
/// 只有显式 `false` 才写:缺省与 `true` 都保持目标协议的默认行为,不替客户端改语义。
/// 客户端没给 tool_choice 时补一个 `auto` —— 否则这个开关没有挂载点,约束会丢失。
fn tool_choice_with_parallel(
    choice: Option<&Value>,
    parallel_tool_calls: Option<&Value>,
) -> Option<Value> {
    let mut mapped = map_tool_choice(choice);
    if parallel_tool_calls.and_then(Value::as_bool) != Some(false) {
        return mapped;
    }
    let object = mapped.get_or_insert_with(|| json!({"type": "auto"}));
    // `none` 没有并行语义,不接受这个字段。
    if object.get("type").and_then(Value::as_str) == Some("none") {
        return mapped;
    }
    if let Some(map) = object.as_object_mut() {
        map.insert("disable_parallel_tool_use".into(), json!(true));
    }
    mapped
}

// ---------------------------------------------------------------------------
// 响应侧:Anthropic SSE → 客户端方言
// ---------------------------------------------------------------------------

pub(crate) fn extract_cache_creation_tokens(usage: &Value) -> Option<i64> {
    if let Some(tokens) = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_i64)
        .filter(|&value| value >= 0)
    {
        return Some(tokens);
    }
    let nested = usage.get("cache_creation")?.as_object()?;
    let mut sum: i64 = 0;
    let mut saw_any = false;
    for key in ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"] {
        if let Some(val) = nested.get(key).and_then(Value::as_i64).filter(|&v| v >= 0) {
            sum = sum.saturating_add(val);
            saw_any = true;
        }
    }
    saw_any.then_some(sum)
}

/// 累积中的输出项(anthropic content_block index → 客户端输出项)。
enum OutItem {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        /// Anthropic 的 thinking 签名。拿到它才能把这一轮推理原样带回去。
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    Tool {
        id: String,
        name: String,
        args: String,
        call_index: usize,
    },
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// anthropic stop_reason → OpenAI finish_reason。
fn finish_reason_of(stop_reason: &str) -> &'static str {
    match stop_reason {
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        _ => "stop",
    }
}

/// `data: {json}\n\n`(chat 无 event 行)。
fn chat_frame(value: &Value) -> Vec<u8> {
    format!("data: {}\n\n", canonical_json(value)).into_bytes()
}

/// `event: {type}\ndata: {json}\n\n`(Responses 带 event 行,type 同名)。
fn responses_frame(value: &Value) -> Vec<u8> {
    let event = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    format!("event: {event}\ndata: {}\n\n", canonical_json(value)).into_bytes()
}

// ---------------------------------------------------------------------------
// chat/completions 反向桥
// ---------------------------------------------------------------------------

/// Anthropic SSE → chat.completion.chunk 序列(stream)或 chat.completion 单
/// JSON(非流式聚合)。thinking 块丢弃(chat 无对应字段);tool_use 映射为
/// delta.tool_calls 增量。
pub struct ChatClientBridge {
    stream: bool,
    id: String,
    created: i64,
    model: String,
    buffer: SseBlockBuffer,
    tool_stream: crate::bridge_tools::AnthropicToolStream,
    role_sent: bool,
    items: Vec<(i64, OutItem)>,
    tool_count: usize,
    input_tokens: i64,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    output_tokens: i64,
    stop_reason: String,
    finished: bool,
    terminal: BridgeTerminal,
}

impl ChatClientBridge {
    pub fn new(message_id: String, model: String, stream: bool) -> Self {
        Self {
            stream,
            id: format!("chatcmpl_{message_id}"),
            created: unix_now(),
            model,
            buffer: SseBlockBuffer::new(),
            tool_stream: Default::default(),
            role_sent: false,
            items: Vec::new(),
            tool_count: 0,
            input_tokens: 0,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: 0,
            stop_reason: "end_turn".into(),
            finished: false,
            terminal: BridgeTerminal::Pending,
        }
    }

    fn chunk(&self, delta: Value, finish_reason: Value) -> Value {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        })
    }

    fn item_mut(&mut self, index: i64) -> Option<&mut OutItem> {
        self.items
            .iter_mut()
            .find(|(i, _)| *i == index)
            .map(|(_, item)| item)
    }

    fn handle_block(&mut self, block: &str) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let Some(payload) = data_payload(block) else {
            return Vec::new();
        };
        let Ok(event) = serde_json::from_str::<Value>(&payload) else {
            return self.emit_failure("upstream emitted malformed Anthropic JSON");
        };
        let events = match self.tool_stream.normalize(event) {
            Ok(events) => events,
            Err(detail) => return self.emit_failure(detail),
        };
        let mut out = Vec::new();
        for event in events {
            out.extend(self.handle_event(&event));
        }
        out
    }

    fn handle_event(&mut self, event: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "error" => {
                out.extend(self.emit_failure("upstream emitted Anthropic error"));
            }
            "message_start" => {
                let message = event.get("message").cloned().unwrap_or(Value::Null);
                if let Some(model) = message.get("model").and_then(Value::as_str) {
                    self.model = model.to_string();
                }
                if let Some(usage) = message.get("usage") {
                    if let Some(tokens) = usage.get("input_tokens").and_then(Value::as_i64) {
                        self.input_tokens = tokens;
                    }
                    if let Some(tokens) = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_i64)
                        .filter(|&value| value >= 0)
                    {
                        self.cache_read_input_tokens = Some(tokens);
                    }
                    if let Some(tokens) = extract_cache_creation_tokens(usage) {
                        self.cache_creation_input_tokens = Some(tokens);
                    }
                }
                if self.stream && !self.role_sent {
                    self.role_sent = true;
                    out.extend(chat_frame(
                        &self.chunk(json!({"role": "assistant", "content": ""}), Value::Null),
                    ));
                }
            }
            "content_block_start" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let call_index = self.tool_count;
                        self.tool_count += 1;
                        if self.stream {
                            out.extend(chat_frame(&self.chunk(
                                json!({"tool_calls": [{
                                    "index": call_index,
                                    "id": id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": ""},
                                }]}),
                                Value::Null,
                            )));
                        }
                        self.items.push((
                            index,
                            OutItem::Tool {
                                id,
                                name,
                                args: String::new(),
                                call_index,
                            },
                        ));
                    }
                    "thinking" => {
                        let initial = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if self.stream && !initial.is_empty() {
                            out.extend(chat_frame(
                                &self.chunk(json!({"reasoning_content": initial}), Value::Null),
                            ));
                        }
                        self.items.push((
                            index,
                            OutItem::Thinking {
                                text: initial,
                                signature: block
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            },
                        ));
                    }
                    "redacted_thinking" => {
                        let data = block
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        self.items.push((index, OutItem::RedactedThinking { data }));
                    }
                    _ => {
                        let initial = block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if self.stream && !initial.is_empty() {
                            out.extend(chat_frame(
                                &self.chunk(json!({"content": initial}), Value::Null),
                            ));
                        }
                        self.items.push((index, OutItem::Text { text: initial }));
                    }
                }
            }
            "content_block_delta" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        let piece = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if piece.is_empty() {
                            return out;
                        }
                        if let Some(OutItem::Text { text }) = self.item_mut(index) {
                            text.push_str(&piece);
                        }
                        if self.stream {
                            out.extend(chat_frame(
                                &self.chunk(json!({"content": piece}), Value::Null),
                            ));
                        }
                    }
                    // Anthropic 把 thinking 的签名放在块末尾的单独增量里。它是这轮推理
                    // 能否原样带回的关键,必须收下。
                    "signature_delta" => {
                        let signature = delta
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !signature.is_empty()
                            && let Some(OutItem::Thinking {
                                signature: slot, ..
                            }) = self.item_mut(index)
                        {
                            slot.push_str(signature);
                        }
                    }
                    "thinking_delta" => {
                        let piece = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if piece.is_empty() {
                            return out;
                        }
                        if let Some(OutItem::Thinking { text, .. }) = self.item_mut(index) {
                            text.push_str(&piece);
                        }
                        if self.stream {
                            out.extend(chat_frame(
                                &self.chunk(json!({"reasoning_content": piece}), Value::Null),
                            ));
                        }
                    }
                    "input_json_delta" => {
                        let piece = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if piece.is_empty() {
                            return out;
                        }
                        let mut call = None;
                        if let Some(OutItem::Tool {
                            args, call_index, ..
                        }) = self.item_mut(index)
                        {
                            args.push_str(&piece);
                            call = Some(*call_index);
                        }
                        if let (true, Some(call_index)) = (self.stream, call) {
                            out.extend(chat_frame(&self.chunk(
                                json!({"tool_calls": [{
                                    "index": call_index,
                                    "function": {"arguments": piece},
                                }]}),
                                Value::Null,
                            )));
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(stop) = event
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = stop.to_string();
                }
                if let Some(usage) = event.get("usage") {
                    if let Some(tokens) = usage.get("output_tokens").and_then(Value::as_i64) {
                        self.output_tokens = tokens;
                    }
                    // 输入量只有到流末尾才确定:`message_start` 发得太早,那时上游还没报
                    // usage,值仍是 0。只读 message_start 会让双桥(如 Chat 客户端经
                    // Responses 上游)把 input 记成 0。
                    if let Some(tokens) = usage.get("input_tokens").and_then(Value::as_i64) {
                        self.input_tokens = tokens;
                    }
                    if let Some(tokens) = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_i64)
                        .filter(|&value| value >= 0)
                    {
                        self.cache_read_input_tokens = Some(tokens);
                    }
                    if let Some(tokens) = extract_cache_creation_tokens(usage) {
                        self.cache_creation_input_tokens = Some(tokens);
                    }
                }
            }
            "message_stop" => {
                self.terminal = BridgeTerminal::Completed;
                out.extend(self.emit_tail());
            }
            _ => {}
        }
        out
    }

    fn usage_json(&self) -> Value {
        let total_input = self
            .input_tokens
            .saturating_add(self.cache_read_input_tokens.unwrap_or(0))
            .saturating_add(self.cache_creation_input_tokens.unwrap_or(0));
        let mut usage = json!({
            "prompt_tokens": total_input,
            "completion_tokens": self.output_tokens,
            "total_tokens": total_input.saturating_add(self.output_tokens),
        });
        if let Some(cached) = self.cache_read_input_tokens {
            usage["prompt_tokens_details"] = json!({"cached_tokens": cached});
        }
        usage
    }

    /// 收尾:stream 出 finish chunk(带 usage)+ [DONE];非流式出完整 chat.completion。
    fn emit_tail(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let finish_reason = finish_reason_of(&self.stop_reason);
        if self.stream {
            let mut final_chunk = self.chunk(json!({}), json!(finish_reason));
            final_chunk["usage"] = self.usage_json();
            let mut out = chat_frame(&final_chunk);
            out.extend(b"data: [DONE]\n\n");
            return out;
        }
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<Value> = Vec::new();
        for (_, item) in &self.items {
            match item {
                OutItem::Text { text: piece } => text.push_str(piece),
                OutItem::Thinking { text: piece, .. } => reasoning.push_str(piece),
                OutItem::RedactedThinking { .. } => {}
                OutItem::Tool {
                    id,
                    name,
                    args,
                    call_index,
                } => tool_calls.push(json!({
                    "index": call_index,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": args},
                })),
            }
        }
        let mut message = Map::new();
        message.insert("role".into(), json!("assistant"));
        message.insert(
            "content".into(),
            if text.is_empty() {
                Value::Null
            } else {
                json!(text)
            },
        );
        if !reasoning.is_empty() {
            message.insert("reasoning_content".into(), json!(reasoning));
        }
        if !tool_calls.is_empty() {
            message.insert("tool_calls".into(), Value::Array(tool_calls));
        }
        let completion = json!({
            "id": self.id,
            "object": "chat.completion",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "message": Value::Object(message),
                "finish_reason": finish_reason,
            }],
            "usage": self.usage_json(),
        });
        canonical_json(&completion).into_bytes()
    }

    fn emit_failure(&mut self, detail: &str) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.terminal = BridgeTerminal::Failed(detail.to_string());
        if self.stream {
            chat_frame(&json!({
                "error": {"type": "api_error", "message": detail}
            }))
        } else {
            canonical_json(&json!({
                "error": {"type": "api_error", "message": detail}
            }))
            .into_bytes()
        }
    }
}

impl SseBridge for ChatClientBridge {
    fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        let blocks = match self.buffer.push(data) {
            Ok(blocks) => blocks,
            Err(detail) => return self.emit_failure(detail),
        };
        for block in blocks {
            out.extend(self.handle_block(&block));
        }
        out
    }

    fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(rest) = self.buffer.drain_rest() {
            out.extend(self.handle_block(&rest));
        }
        if matches!(self.terminal, BridgeTerminal::Pending) {
            out.extend(
                self.emit_failure("upstream response stream ended before Anthropic message_stop"),
            );
        } else {
            out.extend(self.emit_tail());
        }
        out
    }

    fn terminal(&self) -> BridgeTerminal {
        self.terminal.clone()
    }
}

// ---------------------------------------------------------------------------
// Responses 反向桥
// ---------------------------------------------------------------------------

/// Anthropic SSE → Responses SSE(stream)或 response 单 JSON(非流式聚合)。
/// text → message/output_text 事件族;tool_use → function_call 项 +
/// arguments 增量;thinking → reasoning 项 + reasoning_summary_text 增量
/// (Codex 以此显示推理摘要)。
pub struct ResponsesClientBridge {
    stream: bool,
    id: String,
    created: i64,
    model: String,
    buffer: SseBlockBuffer,
    tool_stream: crate::bridge_tools::AnthropicToolStream,
    created_sent: bool,
    items: Vec<(i64, String, OutItem)>,
    input_tokens: i64,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    output_tokens: i64,
    stop_reason: String,
    finished: bool,
    terminal: BridgeTerminal,
}

impl ResponsesClientBridge {
    pub fn new(message_id: String, model: String, stream: bool) -> Self {
        Self {
            stream,
            id: format!("resp_{message_id}"),
            created: unix_now(),
            model,
            buffer: SseBlockBuffer::new(),
            tool_stream: Default::default(),
            created_sent: false,
            items: Vec::new(),
            input_tokens: 0,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: 0,
            stop_reason: "end_turn".into(),
            finished: false,
            terminal: BridgeTerminal::Pending,
        }
    }

    fn response_json(&self, status: &str, output: Vec<Value>, with_usage: bool) -> Value {
        let mut response = json!({
            "id": self.id,
            "object": "response",
            "created_at": self.created,
            "status": status,
            "model": self.model,
            "output": output,
        });
        if status == "incomplete" {
            response["incomplete_details"] = json!({"reason": "max_output_tokens"});
        }
        if with_usage {
            let total_input = self
                .input_tokens
                .saturating_add(self.cache_read_input_tokens.unwrap_or(0))
                .saturating_add(self.cache_creation_input_tokens.unwrap_or(0));
            let mut usage = json!({
                "input_tokens": total_input,
                "output_tokens": self.output_tokens,
                "total_tokens": total_input.saturating_add(self.output_tokens),
            });
            if let Some(cached) = self.cache_read_input_tokens {
                usage["input_tokens_details"] = json!({"cached_tokens": cached});
            }
            response["usage"] = usage;
        }
        response
    }

    fn output_index_of(&self, index: i64) -> usize {
        self.items
            .iter()
            .position(|(i, _, _)| *i == index)
            .unwrap_or(self.items.len())
    }

    fn item_json(item_id: &str, item: &OutItem, completed: bool, phase: Option<&str>) -> Value {
        let status = if completed {
            "completed"
        } else {
            "in_progress"
        };
        match item {
            OutItem::Text { text } => {
                let mut msg = json!({
                    "type": "message",
                    "id": item_id,
                    "role": "assistant",
                    "status": status,
                    "content": if completed {
                        json!([{"type": "output_text", "text": text, "annotations": []}])
                    } else {
                        json!([])
                    },
                });
                if let Some(phase) = phase {
                    msg["phase"] = json!(phase);
                }
                msg
            }
            OutItem::Thinking { text, signature } => {
                let mut item = json!({
                    "type": "reasoning",
                    "id": item_id,
                    "summary": if completed && !text.is_empty() {
                        json!([{"type": "summary_text", "text": text}])
                    } else {
                        json!([])
                    },
                });
                // 把这一轮推理(含空签名摘要)封成不透明载荷。Responses 客户端会把它原样回传,
                // 避免无签名的 summary_text 在下一轮被自己的入站检查拒收。
                if completed && (!signature.is_empty() || !text.is_empty()) {
                    item["encrypted_content"] = json!(encode_reasoning_envelope(text, signature));
                }
                item
            }
            OutItem::RedactedThinking { data } => {
                let mut item = json!({
                    "type": "reasoning",
                    "id": item_id,
                    "summary": [],
                });
                if completed && !data.is_empty() {
                    item["encrypted_content"] = json!(encode_redacted_thinking_envelope(data));
                }
                item
            }
            OutItem::Tool { id, name, args, .. } => json!({
                "type": "function_call",
                "id": item_id,
                "call_id": id,
                "name": name,
                "arguments": args,
                "status": status,
            }),
        }
    }

    fn handle_block(&mut self, block: &str) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let Some(payload) = data_payload(block) else {
            return Vec::new();
        };
        let Ok(event) = serde_json::from_str::<Value>(&payload) else {
            return self.emit_failure("upstream emitted malformed Anthropic JSON");
        };
        let events = match self.tool_stream.normalize(event) {
            Ok(events) => events,
            Err(detail) => return self.emit_failure(detail),
        };
        let mut out = Vec::new();
        for event in events {
            out.extend(self.handle_event(&event));
        }
        out
    }

    fn handle_event(&mut self, event: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "error" => {
                out.extend(self.emit_failure("upstream emitted Anthropic error"));
            }
            "message_start" => {
                let message = event.get("message").cloned().unwrap_or(Value::Null);
                if let Some(model) = message.get("model").and_then(Value::as_str) {
                    self.model = model.to_string();
                }
                if let Some(usage) = message.get("usage") {
                    if let Some(tokens) = usage.get("input_tokens").and_then(Value::as_i64) {
                        self.input_tokens = tokens;
                    }
                    if let Some(tokens) = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_i64)
                        .filter(|&value| value >= 0)
                    {
                        self.cache_read_input_tokens = Some(tokens);
                    }
                    if let Some(tokens) = extract_cache_creation_tokens(usage) {
                        self.cache_creation_input_tokens = Some(tokens);
                    }
                }
                if self.stream && !self.created_sent {
                    self.created_sent = true;
                    out.extend(responses_frame(&json!({
                        "type": "response.created",
                        "response": self.response_json("in_progress", Vec::new(), false),
                    })));
                }
            }
            "content_block_start" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                let output_index = self.items.len();
                let (item_id, item) = match block.get("type").and_then(Value::as_str).unwrap_or("")
                {
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        (
                            format!("fc_{}_{output_index}", self.id),
                            OutItem::Tool {
                                id,
                                name: block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                args: String::new(),
                                call_index: output_index,
                            },
                        )
                    }
                    "thinking" => (
                        format!("rs_{}_{output_index}", self.id),
                        OutItem::Thinking {
                            text: block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            signature: block
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        },
                    ),
                    "redacted_thinking" => (
                        format!("rs_{}_{output_index}", self.id),
                        OutItem::RedactedThinking {
                            data: block
                                .get("data")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        },
                    ),
                    _ => (
                        format!("msg_{}_{output_index}", self.id),
                        OutItem::Text {
                            text: block
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        },
                    ),
                };
                if self.stream {
                    let added_item = match &item {
                        OutItem::Text { .. } => OutItem::Text {
                            text: String::new(),
                        },
                        OutItem::Thinking { signature, .. } => OutItem::Thinking {
                            text: String::new(),
                            signature: signature.clone(),
                        },
                        OutItem::RedactedThinking { data } => {
                            OutItem::RedactedThinking { data: data.clone() }
                        }
                        OutItem::Tool {
                            id,
                            name,
                            args,
                            call_index,
                        } => OutItem::Tool {
                            id: id.clone(),
                            name: name.clone(),
                            args: args.clone(),
                            call_index: *call_index,
                        },
                    };
                    out.extend(responses_frame(&json!({
                        "type": "response.output_item.added",
                        "output_index": output_index,
                        "item": Self::item_json(&item_id, &added_item, false, None),
                    })));
                    if let OutItem::Text { text } = &item {
                        out.extend(responses_frame(&json!({
                            "type": "response.content_part.added",
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": 0,
                            "part": {"type": "output_text", "text": "", "annotations": []},
                        })));
                        if !text.is_empty() {
                            out.extend(responses_frame(&json!({
                                "type": "response.output_text.delta",
                                "item_id": item_id,
                                "output_index": output_index,
                                "content_index": 0,
                                "delta": text,
                            })));
                        }
                    } else if let OutItem::Thinking { text, .. } = &item
                        && !text.is_empty()
                    {
                        out.extend(responses_frame(&json!({
                            "type": "response.reasoning_summary_text.delta",
                            "item_id": item_id,
                            "output_index": output_index,
                            "summary_index": 0,
                            "delta": text,
                        })));
                    }
                }
                self.items.push((index, item_id, item));
            }
            "content_block_delta" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                let output_index = self.output_index_of(index);
                let Some((_, item_id, item)) = self.items.iter_mut().find(|(i, _, _)| *i == index)
                else {
                    return out;
                };
                let item_id = item_id.clone();
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        let piece = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if piece.is_empty() {
                            return out;
                        }
                        if let OutItem::Text { text } = item {
                            text.push_str(piece);
                        }
                        if self.stream {
                            out.extend(responses_frame(&json!({
                                "type": "response.output_text.delta",
                                "item_id": item_id,
                                "output_index": output_index,
                                "content_index": 0,
                                "delta": piece,
                            })));
                        }
                    }
                    // Anthropic 把 thinking 的签名放在块末尾的单独增量里。它是这轮推理
                    // 能否原样带回的关键,必须收下。
                    "signature_delta" => {
                        let signature = delta
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let OutItem::Thinking {
                            signature: slot, ..
                        } = item
                        {
                            slot.push_str(signature);
                        }
                    }
                    "thinking_delta" => {
                        let piece = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if piece.is_empty() {
                            return out;
                        }
                        if let OutItem::Thinking { text, .. } = item {
                            text.push_str(piece);
                        }
                        if self.stream {
                            out.extend(responses_frame(&json!({
                                "type": "response.reasoning_summary_text.delta",
                                "item_id": item_id,
                                "output_index": output_index,
                                "summary_index": 0,
                                "delta": piece,
                            })));
                        }
                    }
                    "input_json_delta" => {
                        let piece = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if piece.is_empty() {
                            return out;
                        }
                        if let OutItem::Tool { args, .. } = item {
                            args.push_str(piece);
                        }
                        if self.stream {
                            out.extend(responses_frame(&json!({
                                "type": "response.function_call_arguments.delta",
                                "item_id": item_id,
                                "output_index": output_index,
                                "delta": piece,
                            })));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                let output_index = self.output_index_of(index);
                let Some((_, item_id, item)) = self.items.iter().find(|(i, _, _)| *i == index)
                else {
                    return out;
                };
                if self.stream {
                    match item {
                        OutItem::Text { text } => {
                            out.extend(responses_frame(&json!({
                                "type": "response.output_text.done",
                                "item_id": item_id,
                                "output_index": output_index,
                                "content_index": 0,
                                "text": text,
                            })));
                        }
                        OutItem::Tool { args, .. } => {
                            out.extend(responses_frame(&json!({
                                "type": "response.function_call_arguments.done",
                                "item_id": item_id,
                                "output_index": output_index,
                                "arguments": args,
                            })));
                        }
                        OutItem::Thinking { .. } | OutItem::RedactedThinking { .. } => {}
                    }
                    out.extend(responses_frame(&json!({
                        "type": "response.output_item.done",
                        "output_index": output_index,
                        "item": Self::item_json(item_id, item, true, None),
                    })));
                }
            }
            "message_delta" => {
                if let Some(stop) = event
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = stop.to_string();
                }
                if let Some(usage) = event.get("usage") {
                    if let Some(tokens) = usage.get("output_tokens").and_then(Value::as_i64) {
                        self.output_tokens = tokens;
                    }
                    // 输入量只有到流末尾才确定:`message_start` 发得太早,那时上游还没报
                    // usage,值仍是 0。只读 message_start 会让双桥(如 Chat 客户端经
                    // Responses 上游)把 input 记成 0。
                    if let Some(tokens) = usage.get("input_tokens").and_then(Value::as_i64) {
                        self.input_tokens = tokens;
                    }
                    if let Some(tokens) = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_i64)
                        .filter(|&value| value >= 0)
                    {
                        self.cache_read_input_tokens = Some(tokens);
                    }
                    if let Some(tokens) = extract_cache_creation_tokens(usage) {
                        self.cache_creation_input_tokens = Some(tokens);
                    }
                }
            }
            "message_stop" => {
                self.terminal = if self.stop_reason == "max_tokens" {
                    BridgeTerminal::Incomplete("max_output_tokens".into())
                } else {
                    BridgeTerminal::Completed
                };
                out.extend(self.emit_tail());
            }
            _ => {}
        }
        out
    }

    /// 收尾:stream 出与状态一致的 Responses 终态;非流式出完整 response JSON。
    fn emit_tail(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        // max_tokens 截断按 Responses 语义标 incomplete,其余 completed。
        let status = if self.stop_reason == "max_tokens" {
            "incomplete"
        } else {
            "completed"
        };
        let output: Vec<Value> = self
            .items
            .iter()
            .enumerate()
            .map(|(idx, (_, item_id, item))| {
                let phase = matches!(item, OutItem::Text { .. })
                    .then(|| {
                        let has_following_tool = self.items[idx + 1..]
                            .iter()
                            .any(|(_, _, next)| matches!(next, OutItem::Tool { .. }));
                        if self.stop_reason == "tool_use" || has_following_tool {
                            Some("commentary")
                        } else if self.stop_reason == "max_tokens" {
                            None
                        } else {
                            Some("final_answer")
                        }
                    })
                    .flatten();
                Self::item_json(item_id, item, true, phase)
            })
            .collect();
        let response = self.response_json(status, output, true);
        if self.stream {
            responses_frame(&json!({
                "type": if status == "incomplete" { "response.incomplete" } else { "response.completed" },
                "response": response,
            }))
        } else {
            canonical_json(&response).into_bytes()
        }
    }

    fn emit_failure(&mut self, detail: &str) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.terminal = BridgeTerminal::Failed(detail.to_string());
        if self.stream {
            responses_frame(&json!({
                "type": "error",
                "error": {"type": "api_error", "message": detail}
            }))
        } else {
            canonical_json(&json!({
                "type": "error",
                "error": {"type": "api_error", "message": detail}
            }))
            .into_bytes()
        }
    }
}

impl SseBridge for ResponsesClientBridge {
    fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        let blocks = match self.buffer.push(data) {
            Ok(blocks) => blocks,
            Err(detail) => return self.emit_failure(detail),
        };
        for block in blocks {
            out.extend(self.handle_block(&block));
        }
        out
    }

    fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(rest) = self.buffer.drain_rest() {
            out.extend(self.handle_block(&rest));
        }
        if matches!(self.terminal, BridgeTerminal::Pending) {
            out.extend(
                self.emit_failure("upstream response stream ended before Anthropic message_stop"),
            );
        } else {
            out.extend(self.emit_tail());
        }
        out
    }

    fn terminal(&self) -> BridgeTerminal {
        self.terminal.clone()
    }
}
