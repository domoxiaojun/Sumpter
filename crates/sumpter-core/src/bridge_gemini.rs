//! Gemini Developer API(`interactions` / `generateContent` / `streamGenerateContent`)与会话协议的
//! 互转。
//!
//! 方向:
//! - 入站 Gemini 会话请求 → Anthropic Messages 归一化(路由用宽松转换;
//!   Translated 候选先过 [`check_gemini_to_anthropic`])。
//! - 出站 Anthropic 中间格式 → Gemini 请求体([`try_make_gemini_body`])。
//! - 上游 Gemini SSE → Anthropic SSE([`GeminiStreamBridge`])。
//! - Anthropic SSE → 客户端 Gemini SSE / 非流式 JSON([`GeminiClientBridge`])。
//!
//! 只有会话操作走这里;`countTokens` / `embedContent` 仍是原生透传 —— 它们没有会话
//! 语义,混进来会把「转换」变成对未知契约的猜测。
//!
//! **thoughtSignature** 是 Gemini 侧的原生字段,必须在多轮工具调用里原样回传。本模块
//! 不伪造签名:入站转换把签名留在原始 part 里交由调用方(engine 的回放状态)决定是否
//! 复用,出站转换只在拿得到真实签名时才写入。

mod interactions;
pub use interactions::{interaction_to_anthropic, make_interaction};

use std::collections::{HashMap, VecDeque};

use serde_json::{Map, Value, json};

use crate::bridge::{
    BridgeTerminal, SseBlockBuffer, SseBridge, SseEvent, TranslationError,
    content_block_stop_event, data_payload, error_event, input_json_delta_event,
    message_start_event, message_stop_events_with_cache, text_block_start_event, text_delta_event,
};
use crate::model_name::ReasoningEffort;
use crate::routing::RoutingRequest;

/// Gemini 会话操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiOperation {
    Generate,
    StreamGenerate,
    /// `countTokens` / `embedContent` 等辅助操作:不参与会话转换。
    Auxiliary,
}

/// 从路径判定 Gemini 操作。`model` 由路径给出(Google 的 REST 形状把模型放在
/// `/v1beta/models/{model}:{action}`),请求体里没有。
pub fn gemini_operation(path: &str) -> GeminiOperation {
    let action = path.rsplit(':').next().unwrap_or_default();
    match action {
        "generateContent" => GeminiOperation::Generate,
        "streamGenerateContent" => GeminiOperation::StreamGenerate,
        _ => GeminiOperation::Auxiliary,
    }
}

/// 模型名去掉 `models/` 前缀:`models/gemini-2.5-pro` → `gemini-2.5-pro`。
fn bare_model(model: &str) -> &str {
    model.strip_prefix("models/").unwrap_or(model)
}

// ---------------------------------------------------------------------------
// 请求:Gemini → Anthropic
// ---------------------------------------------------------------------------

/// Gemini `parts` → Anthropic 内容块。
///
/// `thought` 为 true 的 part 是模型的思考摘要,没有可回放给 Anthropic 的签名格式,
/// 转换时跳过(与 bridge.rs 对历史 thinking 块的处理一致:不回放,但不是拒绝面)。
fn parts_to_blocks(
    parts: &[Value],
    path: &str,
    pending_calls: &mut HashMap<String, VecDeque<String>>,
    call_seq: &mut usize,
) -> Result<Vec<Value>, TranslationError> {
    let mut blocks = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let part_path = format!("{path}[{index}]");
        let object = part.as_object().ok_or_else(|| {
            TranslationError::InvalidInput(format!("{part_path} must be an object"))
        })?;
        if object.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(text) = object.get("text").and_then(Value::as_str) {
            if !text.is_empty() {
                blocks.push(json!({"type": "text", "text": text}));
            }
            continue;
        }
        if let Some(inline) = object.get("inlineData").and_then(Value::as_object) {
            let mime = inline
                .get("mimeType")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    TranslationError::InvalidInput(format!("{part_path}.mimeType is required"))
                })?;
            if !matches!(
                mime.trim().to_ascii_lowercase().as_str(),
                "image/jpeg" | "image/png" | "image/gif" | "image/webp"
            ) {
                return Err(TranslationError::UnsupportedContentBlock(format!(
                    "inlineData:{mime}"
                )));
            }
            let data = inline.get("data").and_then(Value::as_str).ok_or_else(|| {
                TranslationError::InvalidInput(format!("{part_path}.data is required"))
            })?;
            blocks.push(json!({
                "type": "image",
                "source": {"type": "base64", "media_type": mime, "data": data},
            }));
            continue;
        }
        if let Some(call) = object.get("functionCall").and_then(Value::as_object) {
            let name = call.get("name").and_then(Value::as_str).ok_or_else(|| {
                TranslationError::InvalidInput(format!("{part_path}.name is required"))
            })?;
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let seq = *call_seq;
                    *call_seq += 1;
                    format!("{name}_{seq}")
                });
            pending_calls
                .entry(name.to_string())
                .or_default()
                .push_back(id.clone());
            blocks.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": call.get("args").cloned().unwrap_or_else(|| json!({})),
            }));
            continue;
        }
        if let Some(response) = object.get("functionResponse").and_then(Value::as_object) {
            let name = response
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    TranslationError::InvalidInput(format!("{part_path}.name is required"))
                })?;
            let raw_content = response
                .get("response")
                .map(|value| {
                    // Gemini 的 response 是对象(常见 `{"output": ...}`);Anthropic 的
                    // tool_result content 收字符串或块数组。
                    value
                        .get("output")
                        .or_else(|| value.get("content"))
                        .cloned()
                        .unwrap_or_else(|| value.clone())
                })
                .unwrap_or(Value::Null);
            let content = match raw_content {
                Value::String(s) => Value::String(s),
                Value::Array(arr) => Value::Array(arr),
                Value::Null => Value::String(String::new()),
                other => Value::String(
                    serde_json::to_string(&other).unwrap_or_else(|_| other.to_string()),
                ),
            };
            let explicit_id = response
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
            let tool_use_id = if let Some(id) = explicit_id {
                if let Some(queue) = pending_calls.get_mut(name)
                    && let Some(pos) = queue.iter().position(|queued| queued == &id)
                {
                    queue.remove(pos);
                }
                id
            } else if let Some(id) = pending_calls.get_mut(name).and_then(|q| q.pop_front()) {
                id
            } else {
                name.to_string()
            };
            blocks.push(json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content,
            }));
            continue;
        }
        // `fileData` 是 provider 侧的文件引用,目标协议没有等价物,且转换器不该替
        // 用户取回内容;其余未知 part 同理。
        let kind = if object.contains_key("fileData") {
            "fileData".to_string()
        } else {
            object
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "unknown".into())
        };
        return Err(TranslationError::UnsupportedContentBlock(kind));
    }
    Ok(blocks)
}

/// Gemini 请求 → Anthropic Messages body(宽松归一化,仅用于路由与出站构造)。
///
/// `model` 由路径给出;`systemInstruction` → system;`contents` → messages
/// (assistant→`model` 换算成 Anthropic 的 `assistant`);functionDeclarations →
/// tools;generationConfig → max_tokens / temperature / top_p / stop_sequences。
/// 归一化 Gemini proto `snake_case` 字段别名到标准 REST `camelCase`，
/// 同时保留调用方自有对象（`args` / `response` / `parameters*` / `response*Schema`）原样不动。
fn normalize_gemini_keys(value: &Value) -> Value {
    fn map_key(key: &str) -> &str {
        match key {
            "system_instruction" => "systemInstruction",
            "generation_config" => "generationConfig",
            "inline_data" => "inlineData",
            "mime_type" => "mimeType",
            "function_call" => "functionCall",
            "function_response" => "functionResponse",
            "file_data" => "fileData",
            "function_declarations" => "functionDeclarations",
            "parameters_json_schema" => "parametersJsonSchema",
            "max_output_tokens" => "maxOutputTokens",
            "top_p" => "topP",
            "top_k" => "topK",
            "stop_sequences" => "stopSequences",
            "response_mime_type" => "responseMimeType",
            "response_json_schema" => "responseJsonSchema",
            "response_schema" => "responseSchema",
            "thinking_config" => "thinkingConfig",
            "tool_config" => "toolConfig",
            "safety_settings" => "safetySettings",
            "cached_content" => "cachedContent",
            "thought_signature" => "thoughtSignature",
            other => other,
        }
    }
    fn is_opaque_map_key(key: &str) -> bool {
        matches!(
            key,
            "args"
                | "response"
                | "parameters"
                | "parametersJsonSchema"
                | "responseSchema"
                | "responseJsonSchema"
        )
    }
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let mapped = map_key(k);
                let next_val = if is_opaque_map_key(mapped) {
                    v.clone()
                } else {
                    normalize_gemini_keys(v)
                };
                // 若同时出现 camelCase 与 snake_case，以显式 camelCase 优先。
                if !out.contains_key(mapped) || mapped == k {
                    out.insert(mapped.to_string(), next_val);
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize_gemini_keys).collect()),
        other => other.clone(),
    }
}

pub fn gemini_to_anthropic(body: &Value, model: &str) -> Result<Value, TranslationError> {
    let normalized = normalize_gemini_keys(body);
    let object = normalized
        .as_object()
        .ok_or_else(|| TranslationError::InvalidInput("body is not an object".into()))?;
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_calls: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut call_seq: usize = 0;
    let contents = object
        .get("contents")
        .and_then(Value::as_array)
        .ok_or_else(|| TranslationError::InvalidInput("contents is required".into()))?;
    for (index, content) in contents.iter().enumerate() {
        let content = content.as_object().ok_or_else(|| {
            TranslationError::InvalidInput(format!("contents[{index}] must be an object"))
        })?;
        let role = match content.get("role").and_then(Value::as_str) {
            Some("model") => "assistant",
            // Gemini 允许省略 role,按 user 处理。
            _ => "user",
        };
        let parts = content
            .get("parts")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                TranslationError::InvalidInput(format!("contents[{index}].parts is required"))
            })?;
        let blocks = parts_to_blocks(
            parts,
            &format!("contents[{index}].parts"),
            &mut pending_calls,
            &mut call_seq,
        )?;
        if blocks.is_empty() {
            continue;
        }
        if let Some(last) = messages.last_mut()
            && last.get("role").and_then(Value::as_str) == Some(role)
            && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            arr.extend(blocks);
        } else {
            messages.push(json!({"role": role, "content": blocks}));
        }
    }
    if messages.is_empty() {
        return Err(TranslationError::InvalidInput(
            "no convertible contents".into(),
        ));
    }

    let mut out = Map::new();
    out.insert("model".into(), json!(bare_model(model)));
    out.insert("messages".into(), Value::Array(messages));
    out.insert("stream".into(), json!(true));
    out.insert("max_tokens".into(), json!(generation_max_tokens(object)));

    if let Some(system) = object.get("systemInstruction")
        && let Some(text) = system_instruction_text(system)?
    {
        out.insert("system".into(), json!(text));
    }
    let config = object.get("generationConfig").and_then(Value::as_object);
    if let Some(config) = config {
        for (key, target) in [("temperature", "temperature"), ("topP", "top_p")] {
            if let Some(value) = config.get(key).and_then(Value::as_f64) {
                out.insert(target.into(), json!(value));
            }
        }
        if let Some(stops) = config.get("stopSequences").and_then(Value::as_array) {
            let stops: Vec<Value> = stops
                .iter()
                .filter(|stop| stop.as_str().is_some_and(|text| !text.is_empty()))
                .cloned()
                .collect();
            if !stops.is_empty() {
                out.insert("stop_sequences".into(), Value::Array(stops));
            }
        }
        if let Some(schema) = gemini_output_schema(config)? {
            out.insert(
                "output_config".into(),
                json!({"format": {"type": "json_schema", "schema": schema}}),
            );
        }
    }
    let tools = gemini_tools_to_anthropic(object.get("tools"))?;
    if !tools.is_empty() {
        out.insert("tools".into(), Value::Array(tools));
    }
    Ok(Value::Object(out))
}

fn generation_max_tokens(object: &Map<String, Value>) -> i64 {
    object
        .get("generationConfig")
        .and_then(|config| config.get("maxOutputTokens"))
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(32000)
}

fn system_instruction_text(system: &Value) -> Result<Option<String>, TranslationError> {
    if system.is_null() {
        return Ok(None);
    }
    let parts = system
        .get("parts")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            TranslationError::InvalidInput("systemInstruction.parts is required".into())
        })?;
    let text = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok((!text.is_empty()).then_some(text))
}

/// Gemini 的结构化输出:`responseMimeType: application/json` 搭配
/// `responseJsonSchema`(新形状)或 `responseSchema`(OpenAPI 子集)。
fn gemini_output_schema(config: &Map<String, Value>) -> Result<Option<Value>, TranslationError> {
    let mime = config.get("responseMimeType").and_then(Value::as_str);
    let schema = config
        .get("responseJsonSchema")
        .or_else(|| config.get("responseSchema"))
        .filter(|value| !value.is_null());
    match (mime, schema) {
        (None, None) => Ok(None),
        (Some("application/json"), Some(schema)) => {
            if !schema.is_object() {
                return Err(TranslationError::InvalidInput(
                    "responseJsonSchema must be an object".into(),
                ));
            }
            Ok(Some(schema.clone()))
        }
        // 声明了 JSON 契约却给不出 schema,或给了 schema 却没声明 JSON —— 两种都
        // 说明客户端期望的解析契约无法被 Anthropic 侧表达,不能静默降级成自由文本。
        (Some("application/json"), None) => Err(TranslationError::UnsupportedField(
            "generationConfig.responseMimeType without a schema".into(),
        )),
        (Some(other), _) => Err(TranslationError::UnsupportedField(format!(
            "generationConfig.responseMimeType={other}"
        ))),
        (None, Some(_)) => Err(TranslationError::UnsupportedField(
            "generationConfig.responseSchema without responseMimeType".into(),
        )),
    }
}

fn gemini_tools_to_anthropic(tools: Option<&Value>) -> Result<Vec<Value>, TranslationError> {
    let Some(tools) = tools.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let tools = tools
        .as_array()
        .ok_or_else(|| TranslationError::InvalidInput("tools must be an array".into()))?;
    let mut out = Vec::new();
    for (index, tool) in tools.iter().enumerate() {
        let declarations = tool
            .get("functionDeclarations")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                TranslationError::UnsupportedTool(format!(
                    "tools[{index}] without functionDeclarations"
                ))
            })?;
        for (decl_index, declaration) in declarations.iter().enumerate() {
            let path = format!("tools[{index}].functionDeclarations[{decl_index}]");
            let declaration = declaration.as_object().ok_or_else(|| {
                TranslationError::InvalidInput(format!("{path} must be an object"))
            })?;
            let name = declaration
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    TranslationError::InvalidInput(format!("{path}.name is required"))
                })?;
            let mut entry = Map::new();
            entry.insert("name".into(), json!(name));
            if let Some(description) = declaration.get("description").and_then(Value::as_str) {
                entry.insert("description".into(), json!(description));
            }
            // `parameters` 是 OpenAPI 子集,`parametersJsonSchema` 是完整 JSON Schema;
            // Anthropic 的 input_schema 收完整 JSON Schema,所以后者优先。
            let schema = declaration
                .get("parametersJsonSchema")
                .or_else(|| declaration.get("parameters"))
                .filter(|value| !value.is_null());
            if let Some(schema) = schema {
                if !schema.is_object() {
                    return Err(TranslationError::InvalidInput(format!(
                        "{path}.parameters must be an object"
                    )));
                }
                entry.insert("input_schema".into(), normalize_object_schema(schema));
            }
            out.push(Value::Object(entry));
        }
    }
    Ok(out)
}

/// 工具入参为空对象时补上 `{"type":"object"}`:Anthropic 要求 input_schema 是对象
/// schema,缺 type 会被上游拒绝。
fn normalize_object_schema(schema: &Value) -> Value {
    crate::schema_normalize::normalize_schema(
        schema,
        crate::schema_normalize::SchemaTarget::Standard,
    )
}

/// Gemini 会话请求 → Anthropic 的可转换能力检查。与 [`gemini_to_anthropic`] 共用
/// 同一份映射,所以「检查放行、转换丢字段」不会发生。
pub fn check_gemini_to_anthropic(body: &Value, model: &str) -> Result<(), TranslationError> {
    let normalized = normalize_gemini_keys(body);
    gemini_to_anthropic(&normalized, model).map(|_| ())?;
    let object = normalized.as_object().expect("validated as object");
    // 生成配置里没有等价位置的键(安全设置、缓存、思考预算以外的采样项)显式拒绝,
    // 不静默丢弃 —— 安全过滤被悄悄取消是最不该发生的一类静默降级。
    if let Some(config) = object.get("generationConfig").and_then(Value::as_object) {
        for key in config.keys() {
            if !matches!(
                key.as_str(),
                "maxOutputTokens"
                    | "temperature"
                    | "topP"
                    | "stopSequences"
                    | "responseMimeType"
                    | "responseJsonSchema"
                    | "responseSchema"
            ) {
                return Err(TranslationError::UnsupportedField(format!(
                    "generationConfig.{key}"
                )));
            }
        }
    }
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "contents" | "systemInstruction" | "tools" | "generationConfig"
        ) {
            return Err(TranslationError::UnsupportedField(key.to_string()));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 请求:Anthropic → Gemini
// ---------------------------------------------------------------------------

/// 上一轮真实收到的 Gemini assistant parts(含 `thoughtSignature`)。
///
/// 签名只能**原样复用**:伪造的签名会被上游拒绝或静默改变行为,所以拿不到就不写这个
/// 字段,而不是生成占位值。复用前必须确认这条历史轮次就是产出这些 parts 的那一轮 ——
/// 把签名配到别的调用上比没有签名更糟。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeminiReplay {
    pub parts: Vec<Value>,
}

impl GeminiReplay {
    /// 这条 assistant 消息是否就是产出 [`Self::parts`] 的那一轮。
    ///
    /// 判据是 functionCall 的**名称与入参**按顺序一一对应:客户端回传的正是上一轮
    /// 我们发出的内容,所以入参必须逐字相同。数量或内容对不上就不复用。
    pub fn matches_tool_use(&self, content: &Value) -> bool {
        let Some(blocks) = content.as_array() else {
            return false;
        };
        let empty_args = Value::Object(Map::new());
        fn normalize_args<'a>(val: Option<&'a Value>, empty: &'a Value) -> &'a Value {
            match val {
                None | Some(Value::Null) => empty,
                Some(v) => v,
            }
        }
        let calls: Vec<(&str, &Value)> = self
            .parts
            .iter()
            .filter_map(|part| part.get("functionCall").and_then(Value::as_object))
            .filter_map(|call| {
                let name = call.get("name").and_then(Value::as_str)?;
                Some((name, normalize_args(call.get("args"), &empty_args)))
            })
            .collect();
        let uses: Vec<(&str, &Value)> = blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            .filter_map(|block| {
                let name = block.get("name").and_then(Value::as_str)?;
                Some((name, normalize_args(block.get("input"), &empty_args)))
            })
            .collect();
        !uses.is_empty() && calls == uses
    }
}

/// Anthropic 中间格式 → Gemini 请求体。
///
/// `replay` 给出本次会话此前真实收到过的 Gemini assistant parts(含
/// `thoughtSignature`)。签名只能原样复用,不能生成;拿不到就省略该字段,而不是
/// 伪造一个 —— 伪造的签名会让上游校验失败或静默改变行为。
/// 目标模型名走 URL(`/v1beta/models/{model}:generateContent`),所以请求体里不带
/// model —— 与 OpenAI/Anthropic 的 body 形状不同,由 `request_build` 单独拼路径。
pub fn try_make_gemini_body(
    request: &RoutingRequest,
    effort: Option<ReasoningEffort>,
    replay: Option<&GeminiReplay>,
) -> Result<Value, TranslationError> {
    try_make_gemini_body_with_history(
        request,
        effort,
        replay.map(std::slice::from_ref).unwrap_or(&[]),
    )
}

/// Anthropic 中间格式 → Gemini 请求体（支持多轮 `thoughtSignature` 历史回放）。
pub fn try_make_gemini_body_with_history(
    request: &RoutingRequest,
    effort: Option<ReasoningEffort>,
    history: &[GeminiReplay],
) -> Result<Value, TranslationError> {
    crate::bridge_tools::validate_tools(request, crate::config::ProviderProtocol::Gemini)?;
    crate::bridge_tools::validate_choice(request)?;
    crate::bridge::validate_output_config_for_target(
        request,
        crate::config::ProviderProtocol::Gemini,
    )?;
    let repaired_messages = crate::bridge::repair_bridged_messages(&request.messages);
    // 从最新一轮带工具调用的 assistant 消息开始往回配对每轮对应的真实 Gemini replay，
    // 确保多轮/并行工具调用都能拿到准确且未过期的签名，同时兼容单条 replay 只回放最后一轮的语义。
    let mut matched_replays: Vec<Option<&GeminiReplay>> = vec![None; repaired_messages.len()];
    if !history.is_empty() {
        let mut history_end = history.len();
        for msg_idx in (0..repaired_messages.len()).rev() {
            let message = &repaired_messages[msg_idx];
            if message.role == "assistant"
                && has_tool_use(&message.content)
                && let Some(pos) = history[..history_end]
                    .iter()
                    .rposition(|replay| replay.matches_tool_use(&message.content))
            {
                matched_replays[msg_idx] = Some(&history[pos]);
                history_end = pos;
                if history_end == 0 {
                    break;
                }
            }
        }
    }
    let mut contents: Vec<Value> = Vec::new();
    // Gemini only has a top-level instruction field. Keep every instruction
    // in source order, including compatibility messages, without turning it
    // into a user message or silently discarding it.
    let mut instructions = Vec::new();
    if let Some(system) = request.system.as_ref() {
        instructions.push(system_text(system)?);
    }
    let mut tool_names: ToolNames = ToolNames::new();
    for (index, message) in repaired_messages.iter().enumerate() {
        let path = format!("messages[{index}].content");
        if matches!(message.role.as_str(), "system" | "developer") {
            crate::bridge::validate_text_content(Some(&message.content), &path, &["text"], true)?;
            instructions.push(system_text(&message.content)?);
            continue;
        }
        let role = match message.role.as_str() {
            "assistant" => "model",
            "user" => "user",
            other => {
                return Err(TranslationError::UnsupportedField(format!(
                    "messages[{index}].role={other}"
                )));
            }
        };
        let mut parts = anthropic_blocks_to_parts(&message.content, &path, &tool_names)?;
        if let Some(replay) = matched_replays[index] {
            apply_replay_signatures(&mut parts, replay);
        }
        if parts.is_empty() {
            continue;
        }
        // 先登记本轮的 id→name,后面 user 消息里的 tool_result 才能取到函数名。
        for block in message.content.as_array().into_iter().flatten() {
            if block.get("type").and_then(Value::as_str) == Some("tool_use")
                && let (Some(id), Some(name)) = (
                    block.get("id").and_then(Value::as_str),
                    block.get("name").and_then(Value::as_str),
                )
            {
                tool_names.insert(id.to_string(), name.to_string());
            }
        }
        contents.push(json!({"role": role, "parts": parts}));
    }
    if contents.is_empty() {
        return Err(TranslationError::InvalidInput(
            "no convertible messages".into(),
        ));
    }

    let mut body = Map::new();
    body.insert("contents".into(), Value::Array(contents));
    let text = instructions
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !text.is_empty() {
        body.insert(
            "systemInstruction".into(),
            json!({"parts": [{"text": text}]}),
        );
    }
    let tools = anthropic_tools_to_gemini(request)?;
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(choice) = anthropic_tool_choice_to_gemini(request)? {
        body.insert(
            "toolConfig".into(),
            json!({"functionCallingConfig": choice}),
        );
    }
    let mut config = Map::new();
    if let Some(max_tokens) = request.raw.get("max_tokens").and_then(Value::as_i64) {
        config.insert("maxOutputTokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.raw.get("temperature").and_then(Value::as_f64) {
        config.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.raw.get("top_p").and_then(Value::as_f64) {
        config.insert("topP".into(), json!(top_p));
    }
    if let Some(stops) = request.raw.get("stop_sequences").and_then(Value::as_array) {
        let stops: Vec<Value> = stops
            .iter()
            .filter(|stop| stop.as_str().is_some_and(|text| !text.is_empty()))
            .cloned()
            .collect();
        if !stops.is_empty() {
            config.insert("stopSequences".into(), Value::Array(stops));
        }
    }
    if let Some(schema) = crate::bridge::output_config_schema(request) {
        config.insert("responseMimeType".into(), json!("application/json"));
        config.insert(
            "responseJsonSchema".into(),
            crate::schema_normalize::normalize_schema(
                &schema,
                crate::schema_normalize::SchemaTarget::Standard,
            ),
        );
    }
    if let Some(effort) = effort {
        // Gemini 的思考预算以 token 计;这里只做档位到预算的映射,不假设具体模型
        // 支持哪些档位 —— 不支持时上游会回明确错误,比代理侧猜测更可诊断。
        config.insert(
            "thinkingConfig".into(),
            json!({"thinkingBudget": thinking_budget(effort)?, "includeThoughts": true}),
        );
    } else if let Some(budget) = crate::bridge::anthropic_thinking_budget(request) {
        config.insert(
            "thinkingConfig".into(),
            json!({"thinkingBudget": budget.clamp(128, 32_768), "includeThoughts": true}),
        );
    }
    if !config.is_empty() {
        body.insert("generationConfig".into(), Value::Object(config));
    }
    Ok(Value::Object(body))
}

fn anthropic_tool_choice_to_gemini(
    request: &RoutingRequest,
) -> Result<Option<Value>, TranslationError> {
    let Some(choice) = request
        .raw
        .get("tool_choice")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let choice = choice
        .as_object()
        .ok_or_else(|| TranslationError::InvalidInput("tool_choice must be an object".into()))?;
    for key in choice.keys() {
        if !matches!(key.as_str(), "type" | "name" | "disable_parallel_tool_use") {
            return Err(TranslationError::UnsupportedField(format!(
                "tool_choice.{key}"
            )));
        }
    }
    let kind = choice.get("type").and_then(Value::as_str).unwrap_or("");
    let mode = match kind {
        "none" => "NONE",
        "auto" => "AUTO",
        "any" | "tool" => "ANY",
        _ => {
            return Err(TranslationError::UnsupportedField(
                "tool_choice.type".into(),
            ));
        }
    };
    if let Some(parallel) = choice.get("disable_parallel_tool_use") {
        if !parallel.is_boolean() {
            return Err(TranslationError::InvalidInput(
                "tool_choice.disable_parallel_tool_use must be a boolean".into(),
            ));
        }
        if parallel == &json!(true) && kind != "none" {
            return Err(TranslationError::UnsupportedField(
                "tool_choice.disable_parallel_tool_use".into(),
            ));
        }
    }
    if request.tools.is_empty() && matches!(kind, "any" | "tool") {
        return Err(TranslationError::InvalidInput(
            "tool_choice requires tools".into(),
        ));
    }
    let mut config = json!({"mode": mode});
    if kind == "tool" {
        let name = choice
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| TranslationError::InvalidInput("tool_choice.name is required".into()))?;
        if !request
            .tools
            .iter()
            .any(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
        {
            return Err(TranslationError::InvalidInput(
                "tool_choice.name must name a declared tool".into(),
            ));
        }
        config["allowedFunctionNames"] = json!([name]);
    } else if choice.get("name").is_some() {
        return Err(TranslationError::UnsupportedField(
            "tool_choice.name".into(),
        ));
    }
    Ok(Some(config))
}

fn thinking_budget(effort: ReasoningEffort) -> Result<i64, TranslationError> {
    Ok(match effort {
        ReasoningEffort::Persistent | ReasoningEffort::Other(_) => {
            return Err(TranslationError::UnsupportedField(
                "reasoning.effort".into(),
            ));
        }
        ReasoningEffort::None => 0,
        ReasoningEffort::Minimal | ReasoningEffort::Low => 2048,
        ReasoningEffort::Auto | ReasoningEffort::Medium => 8192,
        ReasoningEffort::High | ReasoningEffort::Max => 16384,
        ReasoningEffort::Xhigh | ReasoningEffort::Ultra => 24576,
    })
}

fn system_text(system: &Value) -> Result<String, TranslationError> {
    crate::bridge::validate_text_content(Some(system), "system", &["text"], true)?;
    match system {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for (index, part) in parts.iter().enumerate() {
                let text = part.get("text").and_then(Value::as_str).ok_or_else(|| {
                    TranslationError::UnsupportedContentBlock(format!(
                        "system[{index}] is not a text block"
                    ))
                })?;
                out.push(text.to_string());
            }
            Ok(out.join("\n\n"))
        }
        _ => Err(TranslationError::InvalidInput(
            "system must be a string or text-block array".into(),
        )),
    }
}

/// 历史工具调用 id → 函数名。
///
/// Gemini 的 `functionResponse.name` 必须是被调用**函数的名字**(要与
/// `functionDeclarations` 对得上),而不是 Anthropic 那边的 `tool_use_id` —— 转换面
/// 合成的 id 形如 `gemini_call_1`,拿它当名字上游会把结果挂到不存在的函数上。
type ToolNames = std::collections::HashMap<String, String>;

fn anthropic_blocks_to_parts(
    content: &Value,
    path: &str,
    tool_names: &ToolNames,
) -> Result<Vec<Value>, TranslationError> {
    match content {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(text_part(text).into_iter().collect()),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            for (index, block) in blocks.iter().enumerate() {
                let block_path = format!("{path}[{index}]");
                let object = block.as_object().ok_or_else(|| {
                    TranslationError::InvalidInput(format!("{block_path} must be an object"))
                })?;
                match object.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if object
                            .get("citations")
                            .and_then(Value::as_array)
                            .is_some_and(|citations| !citations.is_empty())
                        {
                            return Err(TranslationError::UnsupportedField(format!(
                                "{block_path}.citations"
                            )));
                        }
                        let text = object.get("text").and_then(Value::as_str).ok_or_else(|| {
                            TranslationError::InvalidInput(format!(
                                "{block_path}.text must be a string"
                            ))
                        })?;
                        parts.extend(text_part(text));
                    }
                    "image" => {
                        let source =
                            object
                                .get("source")
                                .and_then(Value::as_object)
                                .ok_or_else(|| {
                                    TranslationError::InvalidInput(format!(
                                        "{block_path}.source is required"
                                    ))
                                })?;
                        // Gemini 只接受内联字节;URL 源需要代理先取回内容,而转换器
                        // 不该替用户发起网络请求 —— 明确拒绝。
                        let source_type = source.get("type").and_then(Value::as_str).unwrap_or("");
                        if source_type != "base64" {
                            return Err(TranslationError::UnsupportedField(format!(
                                "{block_path}.source.type={source_type}"
                            )));
                        }
                        let mime = source
                            .get("media_type")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                TranslationError::InvalidInput(format!(
                                    "{block_path}.source.media_type is required"
                                ))
                            })?;
                        let data = source.get("data").and_then(Value::as_str).ok_or_else(|| {
                            TranslationError::InvalidInput(format!(
                                "{block_path}.source.data is required"
                            ))
                        })?;
                        parts.push(json!({"inlineData": {"mimeType": mime, "data": data}}));
                    }
                    "tool_use" => {
                        let name = object.get("name").and_then(Value::as_str).ok_or_else(|| {
                            TranslationError::InvalidInput(format!("{block_path}.name is required"))
                        })?;
                        let input = object
                            .get("input")
                            .filter(|input| input.is_object())
                            .ok_or_else(|| {
                                TranslationError::InvalidInput(format!(
                                    "{block_path}.input must be an object"
                                ))
                            })?;
                        let mut call = Map::new();
                        call.insert("name".into(), json!(name));
                        call.insert("args".into(), input.clone());
                        if let Some(id) = object.get("id").and_then(Value::as_str) {
                            call.insert("id".into(), json!(id));
                        }
                        parts.push(json!({"functionCall": Value::Object(call)}));
                    }
                    "tool_result" => {
                        let tool_use_id = object
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                TranslationError::InvalidInput(format!(
                                    "{block_path}.tool_use_id is required"
                                ))
                            })?;
                        // 名字取自前面那条 assistant 里对应的 tool_use;查不到就退回 id
                        // (单轮、无历史的调用仍能走通),但绝不凭 id 编造函数名。
                        let name = tool_names
                            .get(tool_use_id)
                            .map(String::as_str)
                            .unwrap_or(tool_use_id);
                        let output = tool_result_text(object.get("content"))?;
                        let mut response = Map::new();
                        response.insert("name".into(), json!(name));
                        response.insert("response".into(), json!({"output": output}));
                        response.insert("id".into(), json!(tool_use_id));
                        parts.push(json!({"functionResponse": Value::Object(response)}));
                    }
                    // 历史推理摘要无法回签:与 bridge.rs 对 thinking 块的同一口径,
                    // 不回放历史推理(对话仍成立)而不是拒绝整条请求。
                    "thinking" | "redacted_thinking" => {}
                    other => {
                        return Err(TranslationError::UnsupportedContentBlock(other.to_string()));
                    }
                }
            }
            Ok(parts)
        }
        _ => Err(TranslationError::InvalidInput(format!(
            "{path} must be a string or content-block array"
        ))),
    }
}

/// 把回放里的真实签名贴到重建出的 functionCall 上。
///
/// 按各 `functionCall` 的槽位严格一一对齐，不跨槽错位；若本轮所有 `functionCall`
/// 都没有独立签名但上游在前置 `thought` part 中携带了 `thoughtSignature`，则保留该
/// 带签名的 `thought` part 供多轮校验通过。签名只搬不造，缺失槽位留空。
fn apply_replay_signatures(parts: &mut Vec<Value>, replay: &GeminiReplay) {
    let call_signatures: Vec<Option<&Value>> = replay
        .parts
        .iter()
        .filter(|part| part.get("functionCall").is_some())
        .map(|part| {
            part.get("thoughtSignature").filter(|sig| {
                !sig.is_null()
                    && sig.as_str().is_none_or(|s| {
                        crate::thinking_compat::is_valid_gemini_thought_signature(Some(s))
                    })
            })
        })
        .collect();
    let mut call_index = 0usize;
    let mut applied_call_signature = false;
    for part in parts.iter_mut() {
        if part.get("functionCall").is_none() {
            continue;
        }
        if let Some(Some(signature)) = call_signatures.get(call_index) {
            part["thoughtSignature"] = (*signature).clone();
            applied_call_signature = true;
        }
        call_index += 1;
    }
    if !applied_call_signature {
        let signed_thoughts: Vec<Value> = replay
            .parts
            .iter()
            .filter(|part| {
                part.get("functionCall").is_none()
                    && part.get("thought").and_then(Value::as_bool) == Some(true)
                    && part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .is_some_and(|sig| {
                            crate::thinking_compat::is_valid_gemini_thought_signature(Some(sig))
                        })
            })
            .cloned()
            .collect();
        if !signed_thoughts.is_empty() {
            parts.splice(0..0, signed_thoughts);
        }
    }
}

fn has_tool_use(content: &Value) -> bool {
    content.as_array().is_some_and(|blocks| {
        blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
    })
}

fn text_part(text: &str) -> Option<Value> {
    (!text.is_empty()).then(|| json!({"text": text}))
}

/// tool_result 内容 → 文本。Gemini 的 functionResponse.response 是 JSON 对象;
/// 非文本块(图片等)没有等价位置,压平会丢信息,所以显式拒绝。
fn tool_result_text(content: Option<&Value>) -> Result<Value, TranslationError> {
    let Some(content) = content.filter(|value| !value.is_null()) else {
        return Ok(json!(""));
    };
    match content {
        Value::String(text) => Ok(json!(text)),
        Value::Array(blocks) => {
            let blocks: Vec<Value> = blocks
                .iter()
                .map(|block| {
                    crate::bridge_tools::reference_text(block)
                        .map(|text| json!({"type": "text", "text": text}))
                        .unwrap_or_else(|| block.clone())
                })
                .collect();
            crate::bridge::validate_text_content(
                Some(&Value::Array(blocks.clone())),
                "tool_result.content",
                &["text"],
                true,
            )?;
            let mut out = String::new();
            for (index, block) in blocks.iter().enumerate() {
                let text = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                    TranslationError::UnsupportedContentBlock(format!(
                        "tool_result.content[{index}] is not a text block"
                    ))
                })?;
                out.push_str(text);
            }
            Ok(json!(out))
        }
        other => Ok(other.clone()),
    }
}

fn anthropic_tools_to_gemini(request: &RoutingRequest) -> Result<Vec<Value>, TranslationError> {
    if request.tools.is_empty() {
        return Ok(Vec::new());
    }
    for tool in &request.tools {
        // 服务端工具(web_search 等)由上游执行,不是 function。把它们伪装成
        // functionDeclaration 会让模型以为自己有检索能力却永远拿不到结果 —— 与
        // bridge.rs 对同一字段的口径一致:没有等价位置就拒绝。
        let tool_type = tool.get("type").and_then(Value::as_str).unwrap_or("");
        if !crate::routing::inspector::is_client_tool_type(tool_type) {
            return Err(TranslationError::UnsupportedTool(tool_type.to_string()));
        }
    }
    let mut declarations = Vec::new();
    for tool in crate::bridge_tools::active_tools(request) {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| TranslationError::InvalidInput("tools[].name is required".into()))?;
        let mut declaration = Map::new();
        declaration.insert("name".into(), json!(name));
        if let Some(description) = tool.get("description").and_then(Value::as_str) {
            declaration.insert("description".into(), json!(description));
        }
        if let Some(schema) = tool
            .get("input_schema")
            .filter(|value| !value.is_null())
            .map(normalize_object_schema)
        {
            // 完整 JSON Schema 走 parametersJsonSchema;`parameters` 只接受 OpenAPI
            // 子集,塞进去会被上游拒绝或静默裁掉关键字。
            declaration.insert("parametersJsonSchema".into(), schema);
        }
        declarations.push(Value::Object(declaration));
    }
    if declarations.is_empty() {
        Ok(Vec::new())
    } else {
        Ok(vec![json!({"functionDeclarations": declarations})])
    }
}

/// Anthropic → Gemini 的可转换能力检查。
pub fn check_anthropic_to_gemini(request: &RoutingRequest) -> Result<(), TranslationError> {
    try_make_gemini_body(request, None, None).map(|_| ())
}

// ---------------------------------------------------------------------------
// 响应:Gemini 上游 SSE → Anthropic SSE
// ---------------------------------------------------------------------------

/// 上游 Gemini SSE → Anthropic SSE。
///
/// Gemini 的文本 part 按增量追加；网络分片只影响 SSE 分帧，不改变正文语义。
pub struct GeminiStreamBridge {
    interactions: interactions::Decoder,
    message_id: String,
    model: String,
    stream: bool,
    buffer: SseBlockBuffer,
    started: bool,
    finished: bool,
    terminal: BridgeTerminal,
    json_emitted: bool,
    text: String,
    raw_prompt_tokens: i64,
    cache_read_input_tokens: Option<i64>,
    output_tokens: i64,
    output_includes_reasoning: bool,
    reasoning_tokens: i64,
    stop_reason: &'static str,
    /// 是否见过上游的 finishReason。没见过的 EOF 是截断,不是完成。
    saw_finish: bool,
    /// 当前开着的文本块索引。
    text_block_index: Option<usize>,
    /// 当前开着的 thinking 块索引。
    thinking_block_index: Option<usize>,
    /// 已收到的 thinking 块 `(thinking, signature)`，供非流式输出与签名闭合。
    thinking_blocks: Vec<(String, String)>,
    next_block_index: usize,
    /// 已开出的工具块(按声明顺序)。
    tool_blocks: Vec<ToolBlock>,
    /// 本轮上游真实返回的 `functionCall` 或含 `thoughtSignature` 的 parts,供 engine 回放。
    replay_parts: Vec<Value>,
}

struct ToolBlock {
    index: usize,
    id: String,
    name: String,
    args: String,
    closed: bool,
}

impl GeminiStreamBridge {
    pub fn new(message_id: String, model: String, stream: bool) -> Self {
        Self {
            interactions: Default::default(),
            message_id,
            model,
            stream,
            buffer: SseBlockBuffer::new(),
            started: false,
            finished: false,
            terminal: BridgeTerminal::Pending,
            json_emitted: false,
            text: String::new(),
            raw_prompt_tokens: 0,
            cache_read_input_tokens: None,
            output_tokens: 0,
            output_includes_reasoning: false,
            reasoning_tokens: 0,
            stop_reason: "end_turn",
            saw_finish: false,
            text_block_index: None,
            thinking_block_index: None,
            thinking_blocks: Vec::new(),
            next_block_index: 0,
            tool_blocks: Vec::new(),
            replay_parts: Vec::new(),
        }
    }

    /// 本轮 Gemini assistant parts 的真实副本(含 `thoughtSignature`)。engine 用它
    /// 作为下轮工具回放的依据;没有真实签名时这里就是上游给的原样内容。
    pub fn replay_parts(&self) -> &[Value] {
        &self.replay_parts
    }

    /// 逐块累积本轮的 functionCall 及携带 `thoughtSignature` 的思考/正文 parts。
    /// 保留同一分片内的并行相同调用，只对完全相同的连续分片快照去重。
    fn collect_replay_calls(&mut self, parts: &[Value]) {
        let chunk_replay: Vec<Value> = parts
            .iter()
            .filter(|part| {
                let has_call = part.get("functionCall").is_some();
                let has_signature = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .is_some_and(|sig| {
                        crate::thinking_compat::is_valid_gemini_thought_signature(Some(sig))
                    });
                has_call || has_signature
            })
            .cloned()
            .collect();
        if chunk_replay.is_empty() {
            return;
        }
        if self.replay_parts.len() >= chunk_replay.len()
            && self.replay_parts[self.replay_parts.len() - chunk_replay.len()..] == chunk_replay[..]
        {
            return;
        }
        self.replay_parts.extend(chunk_replay);
    }

    fn ensure_started(&mut self, events: &mut Vec<SseEvent>) {
        if !self.started {
            events.push(message_start_event(&self.message_id, &self.model));
            self.started = true;
        }
    }

    fn open_thinking_block(&mut self, events: &mut Vec<SseEvent>) -> usize {
        if let Some(index) = self.thinking_block_index {
            return index;
        }
        self.close_text_block(events);
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.thinking_block_index = Some(index);
        self.thinking_blocks.push((String::new(), String::new()));
        if self.stream {
            events.push(SseEvent {
                event: "content_block_start".into(),
                data: json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {"type": "thinking", "thinking": ""},
                }),
            });
        }
        index
    }

    fn close_thinking_block(&mut self, events: &mut Vec<SseEvent>) {
        let Some(index) = self.thinking_block_index.take() else {
            return;
        };
        if self.stream {
            if let Some((_, sig)) = self.thinking_blocks.last()
                && !sig.is_empty()
            {
                events.push(SseEvent {
                    event: "content_block_delta".into(),
                    data: json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": {"type": "signature_delta", "signature": sig},
                    }),
                });
            }
            events.push(content_block_stop_event(index));
        }
    }

    fn push_thinking(&mut self, delta: &str, signature: Option<&str>, events: &mut Vec<SseEvent>) {
        let sig = signature
            .map(str::trim)
            .filter(|s| crate::thinking_compat::is_valid_gemini_thought_signature(Some(s)))
            .map(crate::thinking_compat::wrap_gemini_thought_signature);
        if delta.is_empty() && sig.is_none() {
            return;
        }
        let index = self.open_thinking_block(events);
        if let Some((stored_text, stored_sig)) = self.thinking_blocks.last_mut() {
            if !delta.is_empty() {
                stored_text.push_str(delta);
            }
            if let Some(sig) = sig {
                *stored_sig = sig;
            }
        }
        if self.stream && !delta.is_empty() {
            events.push(SseEvent {
                event: "content_block_delta".into(),
                data: json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "thinking_delta", "thinking": delta},
                }),
            });
        }
    }

    fn open_text_block(&mut self, events: &mut Vec<SseEvent>) -> usize {
        if let Some(index) = self.text_block_index {
            return index;
        }
        self.close_thinking_block(events);
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.text_block_index = Some(index);
        events.push(text_block_start_event(index));
        index
    }

    fn close_text_block(&mut self, events: &mut Vec<SseEvent>) {
        let Some(index) = self.text_block_index else {
            return;
        };
        self.text_block_index = None;
        if self.stream {
            events.push(content_block_stop_event(index));
        }
    }

    /// Gemini 文本分片是增量；重复片段也是真实正文，不能按前缀去重。
    fn push_text(&mut self, delta: &str, events: &mut Vec<SseEvent>) {
        if delta.is_empty() {
            return;
        }
        self.text.push_str(delta);
        let index = self.open_text_block(events);
        events.push(text_delta_event(delta, index));
    }

    fn open_tool_block(
        &mut self,
        call_id: Option<&str>,
        name: &str,
        args: &Value,
        events: &mut Vec<SseEvent>,
    ) -> usize {
        self.close_thinking_block(events);
        self.close_text_block(events);
        let index = self.next_block_index;
        self.next_block_index += 1;
        // 优先保留上游 functionCall.id；缺失时按声明顺序合成稳定 id。
        let id = call_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("gemini_call_{index}"));
        let arguments = serde_json::to_string(args).unwrap_or_else(|_| "{}".into());
        if self.stream {
            events.push(SseEvent {
                event: "content_block_start".into(),
                data: json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}},
                }),
            });
            events.push(input_json_delta_event(&arguments, index));
            events.push(content_block_stop_event(index));
        }
        self.tool_blocks.push(ToolBlock {
            index,
            id: id.clone(),
            name: name.to_string(),
            args: arguments,
            closed: self.stream,
        });
        index
    }

    fn close_all_blocks(&mut self, events: &mut Vec<SseEvent>) {
        self.close_thinking_block(events);
        self.close_text_block(events);
        if !self.stream {
            return;
        }
        let mut indexes: Vec<usize> = self
            .tool_blocks
            .iter_mut()
            .filter(|block| !block.closed)
            .map(|block| {
                block.closed = true;
                block.index
            })
            .collect();
        indexes.sort_unstable();
        for index in indexes {
            events.push(content_block_stop_event(index));
        }
    }

    fn anthropic_output_tokens(&self) -> i64 {
        if self.output_includes_reasoning {
            self.output_tokens
        } else {
            self.output_tokens.saturating_add(self.reasoning_tokens)
        }
    }

    fn complete(&mut self) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        // 上游没给 finishReason 就结束 = 截断。把片段当完整回答回给客户端比报错更糟:
        // 客户端会拿半截结果继续跑,而且没有任何可诊断的迹象。
        if !self.saw_finish {
            return self.fail("upstream stream ended without a finish reason");
        }
        self.finished = true;
        self.terminal = BridgeTerminal::Completed;
        let mut events = Vec::new();
        self.ensure_started(&mut events);
        if self.text_block_index.is_none()
            && self.thinking_blocks.is_empty()
            && self.tool_blocks.is_empty()
        {
            // 没有块时补一个空文本块:客户端总要收到至少一个 content_block。
            self.open_text_block(&mut events);
        }
        // 正常工具轮次报 tool_use；达到 token 上限或被拒绝时保留真实停止原因。
        if !self.tool_blocks.is_empty() && self.stop_reason == "end_turn" {
            self.stop_reason = "tool_use";
        }
        self.close_all_blocks(&mut events);
        events.extend(message_stop_events_with_cache(
            self.stop_reason,
            self.raw_prompt_tokens,
            self.anthropic_output_tokens(),
            self.cache_read_input_tokens,
        ));
        events
    }

    fn fresh_input_tokens(&self) -> i64 {
        self.raw_prompt_tokens
            .saturating_sub(self.cache_read_input_tokens.unwrap_or(0))
            .max(0)
    }

    /// `(input, output, reasoning)` 用量。Gemini 把思考 token 单列,Anthropic 的
    /// usage 里没有对应字段,所以单独暴露给 engine 记账。
    pub fn usage(&self) -> (i64, i64, i64) {
        (
            self.fresh_input_tokens(),
            self.output_tokens,
            self.reasoning_tokens,
        )
    }

    fn fail(&mut self, detail: impl Into<String>) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        let detail = detail.into();
        self.finished = true;
        self.terminal = BridgeTerminal::Failed(detail.clone());
        let mut events = Vec::new();
        self.ensure_started(&mut events);
        // 已经发出去的块必须收尾,否则客户端会停在未关闭的块上。
        self.close_all_blocks(&mut events);
        events.push(error_event(&detail));
        events
    }

    fn handle_chunk(&mut self, payload: &str) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
            // 畸形 JSON 不能假装成功:上游的流契约已经破了。
            return self.fail("upstream emitted malformed JSON");
        };
        let chunk = match self.interactions.decode(chunk) {
            Ok(chunk) => chunk,
            Err(reason) => return self.fail(reason),
        };
        if let Some(feedback) = chunk.get("promptFeedback")
            && let Some(reason) = feedback
                .get("blockReason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|r| !r.is_empty() && *r != "BLOCK_REASON_UNSPECIFIED")
        {
            return self.fail(format!("upstream blocked the prompt: {reason}"));
        }
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream returned an error");
            return self.fail(format!("upstream error: {message}"));
        }
        let mut events = Vec::new();
        if chunk.get("candidates").is_some() || chunk.get("usageMetadata").is_some() {
            self.ensure_started(&mut events);
        }
        if let Some(model) = chunk.get("modelVersion").and_then(Value::as_str) {
            self.model = model.to_string();
        }
        if let Some(usage) = chunk.get("usageMetadata") {
            self.capture_usage(usage);
        }
        let candidate = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|items| items.first());
        if let Some(candidate) = candidate {
            if let Some(content) = candidate.get("content")
                && let Some(parts) = content.get("parts").and_then(Value::as_array)
            {
                for part in parts {
                    self.handle_part(part, &mut events);
                    if self.finished {
                        return events;
                    }
                }
                // 保留前面分片里的调用；文本不属于工具签名回放状态。
                self.collect_replay_calls(parts);
            }
            if let Some(reason) = candidate
                .get("finishReason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|r| !r.is_empty() && *r != "FINISH_REASON_UNSPECIFIED")
            {
                self.stop_reason = map_finish_reason(reason);
                self.saw_finish = true;
                // finishReason 之后还可能有 usage-only 帧,完成留到流结束时再定。
            }
        }
        events
    }

    fn handle_part(&mut self, part: &Value, events: &mut Vec<SseEvent>) {
        if self.finished {
            return;
        }
        let Some(object) = part.as_object() else {
            return;
        };
        if object.get("thought").and_then(Value::as_bool) == Some(true) {
            let delta = object
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let signature = object.get("thoughtSignature").and_then(Value::as_str);
            self.push_thinking(delta, signature, events);
            return;
        }
        if let Some(text) = object.get("text").and_then(Value::as_str) {
            self.push_text(text, events);
            return;
        }
        if let Some(call) = object.get("functionCall") {
            let Some(call) = call.as_object() else {
                events.extend(self.fail("upstream functionCall must be an object"));
                return;
            };
            let call_id = call.get("id").and_then(Value::as_str);
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if name.is_empty() {
                events.extend(self.fail("upstream tool call is missing its name"));
                return;
            }
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            if !args.is_object() {
                events.extend(self.fail("upstream tool arguments must be a JSON object"));
                return;
            }
            self.open_tool_block(call_id, &name, &args, events);
        }
    }

    fn capture_usage(&mut self, usage: &Value) {
        let prompt_base = usage
            .get("promptTokenCount")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0);
        let tool_prompt = usage
            .get("toolUsePromptTokenCount")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
            .unwrap_or(0);
        let prompt = prompt_base.map(|p| p.saturating_add(tool_prompt));
        if let Some(cached) = usage
            .get("cachedContentTokenCount")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
        {
            self.cache_read_input_tokens = Some(cached);
        }
        let total = usage.get("totalTokenCount").and_then(Value::as_i64);
        if let Some(thoughts) = usage
            .get("thoughtsTokenCount")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
        {
            self.reasoning_tokens = thoughts;
        }
        if let Some(prompt) = prompt {
            // 保存含缓存的总输入量，统一在收尾/usage 渲染时扣减一次 cachedContentTokenCount，
            // 避免 promptTokenCount 与 cachedContentTokenCount 分属不同帧时重复累加。
            self.raw_prompt_tokens = prompt;
        }
        // 输出优先用 candidatesTokenCount(它不含思考 token);缺失时才用
        // total-prompt 兜底(已包含思考 token)。
        if let Some(candidates) = usage.get("candidatesTokenCount").and_then(Value::as_i64) {
            self.output_tokens = candidates.max(0);
            self.output_includes_reasoning = false;
        } else if let (Some(total), Some(prompt)) = (total, prompt) {
            self.output_tokens = total.saturating_sub(prompt).max(0);
            self.output_includes_reasoning = true;
        }
    }

    fn render_non_stream(&mut self) -> Vec<u8> {
        if self.stream || self.json_emitted {
            return Vec::new();
        }
        let rendered = match &self.terminal {
            BridgeTerminal::Failed(detail) | BridgeTerminal::Incomplete(detail) => {
                crate::bridge::canonical_json(&json!({
                    "type": "error",
                    "error": {"type": "api_error", "message": detail},
                }))
                .into_bytes()
            }
            BridgeTerminal::Completed => {
                let mut content: Vec<Value> = Vec::new();
                for (thinking, sig) in &self.thinking_blocks {
                    if !thinking.is_empty() || !sig.is_empty() {
                        let mut block = json!({"type": "thinking", "thinking": thinking});
                        if !sig.is_empty() {
                            block["signature"] = json!(sig);
                        }
                        content.push(block);
                    }
                }
                if !self.text.is_empty() {
                    content.push(json!({"type": "text", "text": self.text}));
                }
                for block in &self.tool_blocks {
                    content.push(json!({
                        "type": "tool_use",
                        "id": block.id,
                        "name": block.name,
                        "input": serde_json::from_str::<Value>(&block.args)
                            .expect("Gemini tool arguments were serialized from an object"),
                    }));
                }
                let mut usage = json!({
                    "input_tokens": self.fresh_input_tokens(),
                    "output_tokens": self.anthropic_output_tokens(),
                });
                if let Some(cached) = self.cache_read_input_tokens {
                    usage["cache_read_input_tokens"] = json!(cached);
                }
                crate::bridge::canonical_json(&json!({
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": content,
                    "stop_reason": self.stop_reason,
                    "stop_sequence": null,
                    "usage": usage,
                }))
                .into_bytes()
            }
            BridgeTerminal::Pending => return Vec::new(),
        };
        self.json_emitted = true;
        rendered
    }
}

fn map_finish_reason(reason: &str) -> &'static str {
    match reason {
        "STOP" => "end_turn",
        "MAX_TOKENS" => "max_tokens",
        // 工具调用在 Gemini 里靠 parts 体现,finishReason 不是 tool_use;
        // 其余(SAFETY、RECITATION、OTHER 等)按 Anthropic 的 refusal 语义收口。
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => "refusal",
        _ => "end_turn",
    }
}

impl SseBridge for GeminiStreamBridge {
    fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut output = Vec::new();
        let blocks = match self.buffer.push(data) {
            Ok(blocks) => blocks,
            Err(detail) => {
                for event in self.fail(detail) {
                    if self.stream {
                        output.extend(event.to_bytes());
                    }
                }
                output.extend(self.render_non_stream());
                return output;
            }
        };
        for block in blocks {
            let Some(payload) = data_payload(&block) else {
                continue;
            };
            if self.stream {
                for event in self.handle_chunk(&payload) {
                    output.extend(event.to_bytes());
                }
            } else {
                // 非流式客户端:继续吸收上游事件,收尾时一次性渲染。
                self.handle_chunk(&payload);
            }
            output.extend(self.render_non_stream());
        }
        output
    }

    fn finish(&mut self) -> Vec<u8> {
        if self.finished && self.json_emitted {
            return Vec::new();
        }
        let mut output = Vec::new();
        if !self.finished
            && let Some(rest) = self.buffer.drain_rest()
            && let Some(payload) = data_payload(&rest)
        {
            if self.stream {
                for event in self.handle_chunk(&payload) {
                    output.extend(event.to_bytes());
                }
            } else {
                self.handle_chunk(&payload);
            }
            output.extend(self.render_non_stream());
        }
        if self.stream {
            for event in self.complete() {
                output.extend(event.to_bytes());
            }
        } else {
            if !self.finished {
                self.complete();
            }
            output.extend(self.render_non_stream());
        }
        output
    }

    fn terminal(&self) -> BridgeTerminal {
        self.terminal.clone()
    }

    fn replay_parts(&self) -> Option<Vec<Value>> {
        (!self.replay_parts.is_empty()).then(|| self.replay_parts.clone())
    }
}

// ---------------------------------------------------------------------------
// 响应:Anthropic SSE → 客户端 Gemini
// ---------------------------------------------------------------------------

/// Anthropic SSE → 客户端 Gemini SSE / 非流式 JSON。
pub struct GeminiClientBridge {
    interactions: Option<interactions::Encoder>,
    buffer: SseBlockBuffer,
    tool_stream: crate::bridge_tools::AnthropicToolStream,
    stream: bool,
    finished: bool,
    terminal: BridgeTerminal,
    json_emitted: bool,
    model: String,
    input_tokens: i64,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    output_tokens: i64,
    /// 已发出的 parts;工具块按 index 累积,收尾时统一落成 functionCall。
    parts: Vec<Value>,
    /// anthropic content_block index → 累积中的工具调用。
    tools: Vec<(usize, ToolBlock)>,
    stop_reason: &'static str,
}

impl GeminiClientBridge {
    pub fn interactions(model: String, stream: bool, id: String) -> Self {
        let mut bridge = Self::new(model, stream);
        bridge.interactions = Some(interactions::Encoder::new(id));
        bridge
    }

    pub fn new(model: String, stream: bool) -> Self {
        Self {
            buffer: SseBlockBuffer::new(),
            interactions: None,
            tool_stream: Default::default(),
            stream,
            finished: false,
            terminal: BridgeTerminal::Pending,
            json_emitted: false,
            model,
            input_tokens: 0,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: 0,
            parts: Vec::new(),
            tools: Vec::new(),
            stop_reason: "STOP",
        }
    }

    fn event_json(&self, parts: Vec<Value>, finish_reason: Option<&str>) -> Value {
        let mut candidate = Map::new();
        candidate.insert("content".into(), json!({"role": "model", "parts": parts}));
        candidate.insert("index".into(), json!(0));
        if let Some(reason) = finish_reason {
            candidate.insert("finishReason".into(), json!(reason));
        }
        let mut out = Map::new();
        out.insert("candidates".into(), json!([Value::Object(candidate)]));
        if !self.model.is_empty() {
            out.insert("modelVersion".into(), json!(self.model));
        }
        if finish_reason.is_some() {
            let prompt_tokens = self
                .input_tokens
                .saturating_add(self.cache_read_input_tokens.unwrap_or(0))
                .saturating_add(self.cache_creation_input_tokens.unwrap_or(0));
            let mut usage = json!({
                "promptTokenCount": prompt_tokens,
                "candidatesTokenCount": self.output_tokens,
                "totalTokenCount": prompt_tokens.saturating_add(self.output_tokens),
            });
            if let Some(cached) = self.cache_read_input_tokens {
                usage["cachedContentTokenCount"] = json!(cached);
            }
            out.insert("usageMetadata".into(), usage);
        }
        Value::Object(out)
    }

    fn frame(&mut self, value: &Value) -> Vec<u8> {
        if let Some(encoder) = &mut self.interactions {
            return encoder.render(value, self.stream);
        }
        format!("data: {}\n\n", crate::bridge::canonical_json(value)).into_bytes()
    }

    /// 流式收尾:把累积的 functionCall 一次性发出(与 Gemini 官方流的行为一致 ——
    /// 工具参数不在流中分片)。
    fn emit_tail(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.terminal = BridgeTerminal::Completed;
        let mut parts = std::mem::take(&mut self.parts);
        for (_, tool) in std::mem::take(&mut self.tools) {
            let mut call = Map::new();
            if !tool.id.is_empty() {
                call.insert("id".into(), json!(tool.id));
            }
            call.insert("name".into(), json!(tool.name));
            call.insert(
                "args".into(),
                crate::bridge_tools::parse_arguments(&tool.args)
                    .expect("Anthropic tool arguments were validated before message_stop"),
            );
            parts.push(json!({"functionCall": Value::Object(call)}));
        }
        if parts.is_empty() && (self.interactions.is_none() || !self.stream) {
            // Gemini 要求 candidate.content.parts 非空。
            parts.push(json!({"text": ""}));
        }
        let value = self.event_json(parts, Some(self.stop_reason));
        if self.stream || self.interactions.is_some() {
            self.frame(&value)
        } else {
            self.json_emitted = true;
            crate::bridge::canonical_json(&value).into_bytes()
        }
    }

    fn handle_event(&mut self, event: &Value) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let events = match self.tool_stream.normalize(event.clone()) {
            Ok(events) => events,
            Err(detail) => {
                return self.handle_normalized_event(
                    &json!({"type": "error", "error": {"message": detail}}),
                );
            }
        };
        let mut out = Vec::new();
        for event in events {
            out.extend(self.handle_normalized_event(&event));
        }
        out
    }

    fn handle_normalized_event(&mut self, event: &Value) -> Vec<u8> {
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "error" => {
                let detail = event
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream error");
                self.finished = true;
                self.terminal = BridgeTerminal::Failed(detail.to_string());
                let body = json!({
                    "error": {"code": 502, "message": detail, "status": "UNAVAILABLE"},
                });
                // 非流式客户端收到的是 application/json,SSE 帧在那边不是合法 JSON。
                if self.stream {
                    self.frame(&body)
                } else {
                    self.json_emitted = true;
                    crate::bridge::canonical_json(&body).into_bytes()
                }
            }
            "message_start" => {
                if let Some(model) = event.pointer("/message/model").and_then(Value::as_str) {
                    self.model = model.to_string();
                }
                if let Some(usage) = event.pointer("/message/usage") {
                    self.capture_anthropic_usage(usage);
                }
                Vec::new()
            }
            "content_block_start" => {
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    "tool_use" => {
                        let index =
                            event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        self.tools.push((
                            index,
                            ToolBlock {
                                index,
                                id: block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                name: block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                args: String::new(),
                                closed: false,
                            },
                        ));
                    }
                    "thinking" => {
                        if let Some(thinking) = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            let value = self
                                .event_json(vec![json!({"thought": true, "text": thinking})], None);
                            return if self.stream {
                                self.frame(&value)
                            } else {
                                self.append_thought(thinking);
                                Vec::new()
                            };
                        }
                    }
                    "text" => {
                        if let Some(text) = block
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            self.output_tokens = self.output_tokens.saturating_add(1);
                            let value = self.event_json(vec![json!({"text": text})], None);
                            return if self.stream {
                                self.frame(&value)
                            } else {
                                self.append_text(text);
                                Vec::new()
                            };
                        }
                    }
                    _ => {}
                }
                Vec::new()
            }
            "content_block_delta" => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => {
                        let Some(text) = delta.get("text").and_then(Value::as_str) else {
                            return Vec::new();
                        };
                        if text.is_empty() {
                            return Vec::new();
                        }
                        self.output_tokens = self.output_tokens.saturating_add(1);
                        // 文本是增量语义,直接作为 Gemini 的 text part 发出(客户端按
                        // 增量拼接,与官方流一致)。
                        let value = self.event_json(vec![json!({"text": text})], None);
                        return if self.stream {
                            self.frame(&value)
                        } else {
                            self.append_text(text);
                            Vec::new()
                        };
                    }
                    "thinking_delta" => {
                        let Some(thinking) = delta.get("thinking").and_then(Value::as_str) else {
                            return Vec::new();
                        };
                        if thinking.is_empty() {
                            return Vec::new();
                        }
                        let value =
                            self.event_json(vec![json!({"thought": true, "text": thinking})], None);
                        return if self.stream {
                            self.frame(&value)
                        } else {
                            self.append_thought(thinking);
                            Vec::new()
                        };
                    }
                    "input_json_delta" => {
                        if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str)
                            && let Some((_, tool)) =
                                self.tools.iter_mut().find(|(slot, _)| *slot == index)
                        {
                            tool.args.push_str(fragment);
                        }
                    }
                    _ => {}
                }
                Vec::new()
            }
            "message_delta" => {
                if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = match reason {
                        "max_tokens" => "MAX_TOKENS",
                        "refusal" => "SAFETY",
                        // Gemini 没有 tool_use 终止原因:工具调用由 parts 体现。
                        _ => "STOP",
                    };
                }
                if let Some(usage) = event.get("usage") {
                    self.capture_anthropic_usage(usage);
                }
                Vec::new()
            }
            "message_stop" => self.emit_tail(),
            _ => Vec::new(),
        }
    }

    fn capture_anthropic_usage(&mut self, usage: &Value) {
        if let Some(tokens) = usage.get("input_tokens").and_then(Value::as_i64) {
            self.input_tokens = tokens;
        }
        if let Some(tokens) = usage.get("output_tokens").and_then(Value::as_i64) {
            self.output_tokens = tokens;
        }
        if let Some(tokens) = usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 0)
        {
            self.cache_read_input_tokens = Some(tokens);
        }
        if let Some(tokens) = crate::bridge_in::extract_cache_creation_tokens(usage) {
            self.cache_creation_input_tokens = Some(tokens);
        }
    }

    fn append_thought(&mut self, text: &str) {
        match self.parts.last_mut() {
            Some(part)
                if part.get("thought").and_then(Value::as_bool) == Some(true)
                    && part.get("text").is_some() =>
            {
                let merged = format!(
                    "{}{}",
                    part.get("text").and_then(Value::as_str).unwrap_or_default(),
                    text
                );
                *part = json!({"thought": true, "text": merged});
            }
            _ => self.parts.push(json!({"thought": true, "text": text})),
        }
    }

    fn append_text(&mut self, text: &str) {
        match self.parts.last_mut() {
            Some(part)
                if part.get("thought").and_then(Value::as_bool) != Some(true)
                    && part.get("text").is_some() =>
            {
                let merged = format!(
                    "{}{}",
                    part.get("text").and_then(Value::as_str).unwrap_or_default(),
                    text
                );
                *part = json!({"text": merged});
            }
            _ => self.parts.push(json!({"text": text})),
        }
    }
}

impl SseBridge for GeminiClientBridge {
    fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut output = Vec::new();
        let blocks = match self.buffer.push(data) {
            Ok(blocks) => blocks,
            Err(detail) => {
                return self.handle_event(&json!({"type":"error","error":{"message":detail}}));
            }
        };
        for block in blocks {
            let Some(payload) = data_payload(&block) else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(&payload) else {
                output.extend(self.handle_event(&json!({"type": "error", "error": {
                    "message": "upstream emitted malformed Anthropic JSON"
                }})));
                break;
            };
            output.extend(self.handle_event(&event));
        }
        output
    }

    fn finish(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(rest) = self.buffer.drain_rest()
            && let Some(payload) = data_payload(&rest)
        {
            if let Ok(event) = serde_json::from_str::<Value>(&payload) {
                out.extend(self.handle_event(&event));
            } else {
                out.extend(self.handle_event(&json!({
                    "type": "error",
                    "error": {"message": "upstream emitted malformed Anthropic JSON"}
                })));
            }
        }
        if self.finished {
            return out;
        }
        // 上游没给 message_stop 也算截断:不能把不完整的流当成功尾,需返回标准错误体而非 0 字节。
        out.extend(self.handle_normalized_event(&json!({
            "type": "error",
            "error": {"message": "upstream stream ended without a terminal"}
        })));
        out
    }

    fn terminal(&self) -> BridgeTerminal {
        self.terminal.clone()
    }
}
