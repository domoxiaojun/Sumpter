//! OpenAI(chat/completions)与 OpenAI Responses(/v1/responses)→ Anthropic SSE 桥接。
//! 对齐 Swift `OpenAIBridge.swift` / `OpenAIResponsesBridge.swift`。
//!
//! 桥接范围:system/instructions、多轮文本、图片、**工具调用**(客户端 function
//! 工具的定义、调用与结果双向映射)、max_tokens、usage、stop_reason。
//! 服务端工具(`web_search_*` 等)不映射成 function,只在 websearch 透传模式下由
//! 目标协议的内建搜索工具承接。
//! 【Rust 修正】chat 桥的 stream_options 键用规范的 `include_usage`
//! (Swift 版漏了 CodingKeys 写成 `includeUsage`,上游忽略之;修正后 usage 真正生效)。

use serde_json::{Map, Value, json};

use crate::config::ProviderProtocol;
use crate::model_name::{self, ReasoningEffort};
use crate::routing::{RoutingMessage, RoutingRequest, inspector};

/// Translator 能力检查失败。
///
/// 路由器应在选择桥接候选前调用对应的 checker；转换器不能把无法表达的
/// reasoning、引用、工具或内容块静默压平/丢弃。错误文本不包含请求正文。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TranslationError {
    #[error("unsupported translation field `{0}`")]
    UnsupportedField(String),
    #[error("unsupported content block `{0}`")]
    UnsupportedContentBlock(String),
    #[error("unsupported tool type `{0}`")]
    UnsupportedTool(String),
    #[error("invalid translation input `{0}`")]
    InvalidInput(String),
}

/// 校验一个会被压平成文本的内容值。
///
/// 允许字符串、以及指定的文本块类型；数组中的任何未知块、非对象元素、
/// 非字符串 `text`、非空 citations/annotations 都会显式拒绝。
pub(crate) fn validate_text_content(
    content: Option<&Value>,
    path: &str,
    allowed_types: &[&str],
    allow_empty: bool,
) -> Result<(), TranslationError> {
    let Some(content) = content else {
        return Ok(());
    };
    match content {
        Value::Null => Ok(()),
        Value::String(_) => Ok(()),
        Value::Array(parts) => {
            for (index, part) in parts.iter().enumerate() {
                let Some(object) = part.as_object() else {
                    return Err(TranslationError::InvalidInput(format!(
                        "{path}[{index}] must be an object"
                    )));
                };
                let part_type = object.get("type").and_then(Value::as_str).unwrap_or("text");
                if !allowed_types.contains(&part_type) {
                    return Err(TranslationError::UnsupportedContentBlock(
                        part_type.to_string(),
                    ));
                }
                if let Some(annotation) = object.get("annotations")
                    && !annotation.is_null()
                    && annotation.as_array().is_none_or(|items| !items.is_empty())
                {
                    return Err(TranslationError::UnsupportedField(format!(
                        "{path}[{index}].annotations"
                    )));
                }
                if let Some(citations) = object.get("citations")
                    && !citations.is_null()
                    && citations.as_array().is_none_or(|items| !items.is_empty())
                {
                    return Err(TranslationError::UnsupportedField(format!(
                        "{path}[{index}].citations"
                    )));
                }
                if !object.get("text").is_some_and(Value::is_string) {
                    return Err(TranslationError::InvalidInput(format!(
                        "{path}[{index}].text must be a string"
                    )));
                }
            }
            if !allow_empty && parts.is_empty() {
                return Err(TranslationError::InvalidInput(format!(
                    "{path} must not be empty"
                )));
            }
            Ok(())
        }
        _ => Err(TranslationError::InvalidInput(format!(
            "{path} must be a string or text-block array"
        ))),
    }
}

/// 校验会进入出站桥的 Anthropic 内容块。
///
/// 判据是「映射会不会丢掉客户端依赖的语义」,不是「形状是否完全对应」:
/// text / image / tool_use / tool_result 都有映射,放行;thinking 只是不回放,放行;
/// 其余块(`document` 等)承载的是模型必须看到的输入,丢了会让回答基于残缺上下文,
/// 所以显式拒绝而不是静默压平。
fn validate_anthropic_content(content: Option<&Value>, path: &str) -> Result<(), TranslationError> {
    let Some(content) = content else {
        return Ok(());
    };
    match content {
        Value::Null | Value::String(_) => Ok(()),
        Value::Array(blocks) => {
            for (index, block) in blocks.iter().enumerate() {
                let object = block.as_object().ok_or_else(|| {
                    TranslationError::InvalidInput(format!("{path}[{index}] must be an object"))
                })?;
                let block_type = object.get("type").and_then(Value::as_str).unwrap_or("text");
                match block_type {
                    "text" => {
                        if !object.get("text").is_some_and(Value::is_string) {
                            return Err(TranslationError::InvalidInput(format!(
                                "{path}[{index}].text must be a string"
                            )));
                        }
                        if object
                            .get("citations")
                            .is_some_and(|value| !value.is_null() && value != &Value::Array(vec![]))
                        {
                            return Err(TranslationError::UnsupportedField(format!(
                                "{path}[{index}].citations"
                            )));
                        }
                    }
                    // 只支持能转成 data URL 或直链的图片源。
                    "image" => {
                        let source_type = object
                            .get("source")
                            .and_then(Value::as_object)
                            .and_then(|source| source.get("type"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if source_type != "base64" && source_type != "url" {
                            return Err(TranslationError::UnsupportedContentBlock(format!(
                                "image/{source_type}"
                            )));
                        }
                    }
                    "tool_use" => {
                        if object
                            .get("id")
                            .and_then(Value::as_str)
                            .is_none_or(|id| id.is_empty())
                            || object
                                .get("name")
                                .and_then(Value::as_str)
                                .is_none_or(|name| name.is_empty())
                        {
                            return Err(TranslationError::InvalidInput(format!(
                                "{path}[{index}] tool_use requires string id and name"
                            )));
                        }
                        if !object.get("input").is_some_and(Value::is_object) {
                            return Err(TranslationError::InvalidInput(format!(
                                "{path}[{index}].input must be an object"
                            )));
                        }
                    }
                    "tool_result" => {
                        if !object.get("tool_use_id").is_some_and(Value::is_string) {
                            return Err(TranslationError::InvalidInput(format!(
                                "{path}[{index}].tool_use_id must be a string"
                            )));
                        }
                    }
                    // 历史推理不回放:两个目标协议都没有可回放它的输入字段,模型只是
                    // 少了自己上一轮的思考过程,对话本身仍然成立。
                    "thinking" | "redacted_thinking" => {}
                    other => {
                        return Err(TranslationError::UnsupportedContentBlock(other.to_string()));
                    }
                }
            }
            Ok(())
        }
        _ => Err(TranslationError::InvalidInput(format!(
            "{path} must be a string or content-block array"
        ))),
    }
}

fn validate_anthropic_request(
    request: &RoutingRequest,
    target: ProviderProtocol,
    websearch: bool,
) -> Result<(), TranslationError> {
    crate::bridge_tools::validate_tools(request, target)?;
    crate::bridge_tools::validate_choice(request)?;
    if let Some(system) = request.system.as_ref() {
        validate_text_content(Some(system), "system", &["text"], true)?;
    }
    for (index, message) in request.messages.iter().enumerate() {
        if matches!(message.role.as_str(), "system" | "developer") {
            validate_text_content(
                Some(&message.content),
                &format!("messages[{index}].content"),
                &["text"],
                true,
            )?;
            continue;
        }
        if message.role != "user" && message.role != "assistant" {
            return Err(TranslationError::UnsupportedField(format!(
                "messages[{index}].role={}",
                message.role
            )));
        }
        validate_anthropic_content(
            Some(&message.content),
            &format!("messages[{index}].content"),
        )?;
    }
    // 客户端工具已有 function 映射,不再整体拒绝。服务端工具由上游执行,只有
    // websearch 透传模式能用目标协议的内建搜索工具承接;其余情况丢弃会让模型
    // 以为自己有检索能力,却永远拿不到结果。
    for tool in &request.tools {
        let tool_type = tool.get("type").and_then(Value::as_str).unwrap_or("");
        if inspector::is_client_tool_type(tool_type) {
            if !tool.get("name").is_some_and(Value::is_string) {
                return Err(TranslationError::InvalidInput("tools[].name".into()));
            }
            continue;
        }
        if !(websearch && tool_type.starts_with("web_search")) {
            return Err(TranslationError::UnsupportedTool(tool_type.to_string()));
        }
    }
    // `thinking` 不再拒绝:见 validate_anthropic_content 对 thinking 块的说明。
    // 这类「能用但有损」的降级属于 Translated 路由的可见性问题,不是拒绝面。
    //
    // `output_config` 是复合对象,不能整块拒绝:`effort` 只是推理强度,Claude Code
    // 默认就带它;整块拒绝会把「入口协议不同」误报成「没有可用 Provider」。逐键
    // 判断见 `validate_output_config`。
    validate_output_config_for_target(request, target)?;
    let repaired = repair_bridged_messages(&request.messages);
    for (message_index, message) in repaired.iter().enumerate() {
        for (block_index, block) in message.content.as_array().into_iter().flatten().enumerate() {
            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                validate_tool_result_content(
                    block.get("content"),
                    &format!("messages[{message_index}].content[{block_index}].content"),
                    target,
                )?;
            }
        }
    }
    if target == ProviderProtocol::OpenAIResponses
        && request
            .raw
            .get("stop_sequences")
            .is_some_and(|value| value.as_array().is_some_and(|items| !items.is_empty()))
    {
        return Err(TranslationError::UnsupportedField("stop_sequences".into()));
    }
    Ok(())
}

/// Anthropic `output_config.format` 的 JSON Schema(仅当显式给出时)。
///
/// 与 checker 共用 `json_schema_format`,所以「校验放行、构造丢字段」不可能发生。
/// schema 原样前送,不裁剪关键字 —— 缺约束的 schema 会让客户端按更严的契约解析失败。
pub(crate) fn output_config_schema(request: &RoutingRequest) -> Option<Value> {
    request
        .raw
        .get("output_config")
        .and_then(|value| value.get("format"))
        .filter(|value| !value.is_null())
        .and_then(|value| json_schema_format(value).ok())
        .cloned()
}

/// OpenAI 结构化输出的 schema 名。Anthropic 侧没有等价字段,用固定名占位。
const JSON_SCHEMA_NAME: &str = "response";

/// `output_config.effort` → 规范化推理档位。
///
/// 与 `validate_output_config` 共用同一次解析结果,避免「校验放行、构造时丢字段」。
/// 未知取值按缺失处理而不拒绝:effort 是推理强度提示,不是结构化契约,为一个新档位
/// 值让整条请求失败(客户端只看到「没有可用 Provider」)比按上游默认强度执行更糟。
/// 这与同函数中 `thinking` 块的处理一致。
pub fn output_config_effort(request: &RoutingRequest) -> Option<ReasoningEffort> {
    request
        .raw
        .get("output_config")
        .and_then(|value| value.get("effort"))
        .and_then(Value::as_str)
        .and_then(ReasoningEffort::parse)
}

fn output_config_verbosity(request: &RoutingRequest) -> Option<&str> {
    request
        .raw
        .get("output_config")
        .and_then(|value| value.get("verbosity"))
        .and_then(Value::as_str)
        .filter(|verbosity| matches!(*verbosity, "low" | "medium" | "high"))
}

fn internal_reasoning_summary(request: &RoutingRequest) -> Option<&str> {
    request
        .raw
        .get("_sumpter_reasoning_summary")
        .and_then(Value::as_str)
        .filter(|summary| matches!(*summary, "auto" | "concise" | "detailed"))
}

/// 结构化输出格式(Anthropic `output_config.format`)。
///
/// 只接受 `json_schema`;`schema` 必须是对象,且对象内不出现未处理的键 —— 静默丢弃
/// 约束会让上游回自由文本,而客户端仍按 schema 解析,这种失败在客户端侧无法诊断。
pub(crate) fn json_schema_format(value: &Value) -> Result<&Value, TranslationError> {
    let object = value.as_object().ok_or_else(|| {
        TranslationError::InvalidInput("output_config.format must be an object".into())
    })?;
    let format_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    if format_type != "json_schema" {
        return Err(TranslationError::UnsupportedField(format!(
            "output_config.format.type={format_type}"
        )));
    }
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "type" | "schema" | "name" | "strict" | "description"
        ) {
            return Err(TranslationError::UnsupportedField(format!(
                "output_config.format.{key}"
            )));
        }
    }
    for key in ["name", "description"] {
        if let Some(value) = object.get(key)
            && (value.as_str().is_none()
                || (key == "name" && value.as_str().is_some_and(|name| name.trim().is_empty())))
        {
            return Err(TranslationError::InvalidInput(format!(
                "output_config.format.{key} must be a string"
            )));
        }
    }
    if object
        .get("strict")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(TranslationError::InvalidInput(
            "output_config.format.strict must be a boolean".into(),
        ));
    }
    let schema = object
        .get("schema")
        .filter(|schema| !schema.is_null())
        .ok_or_else(|| {
            TranslationError::InvalidInput("output_config.format.schema is required".into())
        })?;
    if !schema.is_object() {
        return Err(TranslationError::InvalidInput(
            "output_config.format.schema must be an object".into(),
        ));
    }
    Ok(schema)
}

/// 逐键校验 `output_config`,只拒绝真正无法表达的子字段。
fn validate_output_config(request: &RoutingRequest) -> Result<(), TranslationError> {
    let Some(output_config) = request
        .raw
        .get("output_config")
        .filter(|value| !value.is_null())
    else {
        return Ok(());
    };
    let object = output_config
        .as_object()
        .ok_or_else(|| TranslationError::InvalidInput("output_config must be an object".into()))?;
    for (key, value) in object {
        match key.as_str() {
            // 已由 `output_config_effort` 消费;非法类型按缺失处理,见该函数说明。
            "effort" => {}
            // 显式 null 与缺键同义(JSON 序列化器常把未设置的可选字段发成 null),
            // 不能因为多写了一个 null 就把整条请求判成不可转换。
            "format" => {
                if !value.is_null() {
                    json_schema_format(value)?;
                }
            }
            "verbosity" => {
                if !value.is_null()
                    && !value
                        .as_str()
                        .is_some_and(|verbosity| matches!(verbosity, "low" | "medium" | "high"))
                {
                    return Err(TranslationError::InvalidInput(
                        "output_config.verbosity must be low, medium, or high".into(),
                    ));
                }
            }
            other => {
                return Err(TranslationError::UnsupportedField(format!(
                    "output_config.{other}"
                )));
            }
        }
    }
    Ok(())
}

/// 中间格式保留 OpenAI 的 schema 名和严格度；目标不能表达时拒绝，不把扩展键
/// 塞进 Anthropic/Gemini 的请求，也不悄悄删掉客户端声明的约束。
pub(crate) fn validate_output_config_for_target(
    request: &RoutingRequest,
    target: ProviderProtocol,
) -> Result<(), TranslationError> {
    validate_output_config(request)?;
    if !matches!(
        target,
        ProviderProtocol::OpenAIResponses | ProviderProtocol::Anthropic
    ) && request
        .raw
        .get("output_config")
        .and_then(|value| value.get("verbosity"))
        .is_some_and(|value| !value.is_null())
    {
        return Err(TranslationError::UnsupportedField(
            "output_config.verbosity".into(),
        ));
    }
    if matches!(
        target,
        ProviderProtocol::Anthropic | ProviderProtocol::Gemini
    ) && let Some(format) = request
        .raw
        .get("output_config")
        .and_then(|v| v.get("format"))
    {
        for key in ["name", "strict", "description"] {
            if format.get(key).is_some() {
                return Err(TranslationError::UnsupportedField(format!(
                    "output_config.format.{key}"
                )));
            }
        }
    }
    Ok(())
}

fn openai_output_format(request: &RoutingRequest) -> Option<Value> {
    let schema = output_config_schema(request)?;
    let source = request.raw.get("output_config")?.get("format")?;
    let strict = source.get("strict").and_then(Value::as_bool) == Some(true);
    let target = if strict {
        crate::schema_normalize::SchemaTarget::OpenAIStrict
    } else {
        crate::schema_normalize::SchemaTarget::Standard
    };
    let normalized_schema = crate::schema_normalize::normalize_schema(&schema, target);
    let mut format =
        json!({"type": "json_schema", "name": JSON_SCHEMA_NAME, "schema": normalized_schema});
    for key in ["name", "strict", "description"] {
        if let Some(value) = source.get(key) {
            format[key] = value.clone();
        }
    }
    Some(format)
}

/// 工具结果只接受能完整转换的文本/图片；Responses 支持图片结果，Chat 的
/// role=tool 只支持文本。未知块与引用必须在压平前拒绝。
fn validate_tool_result_content(
    content: Option<&Value>,
    path: &str,
    target: ProviderProtocol,
) -> Result<(), TranslationError> {
    let Some(content) = content else {
        return Ok(());
    };
    match content {
        Value::Null | Value::String(_) => Ok(()),
        Value::Array(blocks) => {
            for (index, block) in blocks.iter().enumerate() {
                let block_path = format!("{path}[{index}]");
                match block.get("type").and_then(Value::as_str) {
                    // 名称和声明关系由 validate_tools 统一校验；工具定义会在本轮
                    // tools 中展开，结果正文保留发现位置和名称。
                    Some("tool_reference") => {}
                    Some("text") => validate_text_content(
                        Some(&Value::Array(vec![block.clone()])),
                        &block_path,
                        &["text"],
                        true,
                    )?,
                    Some("image") if target == ProviderProtocol::OpenAIResponses => {
                        if block.as_object().and_then(image_url).is_none() {
                            return Err(TranslationError::InvalidInput(format!(
                                "{block_path}.source requires a complete base64 or URL image"
                            )));
                        }
                    }
                    Some(kind) => {
                        return Err(TranslationError::UnsupportedContentBlock(format!(
                            "{block_path}.{kind}"
                        )));
                    }
                    None => {
                        return Err(TranslationError::InvalidInput(format!(
                            "{block_path}.type is required"
                        )));
                    }
                }
            }
            Ok(())
        }
        _ => Err(TranslationError::InvalidInput(format!(
            "{path} must be a string or content-block array"
        ))),
    }
}

fn responses_tool_result(content: Option<&Value>) -> Value {
    let Some(content) = content else {
        return json!("");
    };
    let Some(blocks) = content.as_array().filter(|blocks| {
        blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("image"))
    }) else {
        return json!(flatten_text(content));
    };
    Value::Array(
        blocks
            .iter()
            .filter_map(|block| match block.get("type")?.as_str()? {
                "text" => Some(json!({"type": "input_text", "text": block.get("text")?})),
                "tool_reference" => Some(json!({
                    "type": "input_text", "text": crate::bridge_tools::reference_text(block)?
                })),
                "image" => Some(
                    json!({"type": "input_image", "image_url": image_url(block.as_object()?)?}),
                ),
                _ => None,
            })
            .collect(),
    )
}

/// 检查 Anthropic → OpenAI Chat 的首版安全转换范围。
pub fn check_anthropic_to_openai_chat(
    request: &RoutingRequest,
    websearch: bool,
) -> Result<(), TranslationError> {
    validate_anthropic_request(request, ProviderProtocol::OpenAI, websearch)
}

/// 检查 Anthropic → OpenAI Responses 的首版安全转换范围。
pub fn check_anthropic_to_openai_responses(
    request: &RoutingRequest,
    websearch: bool,
) -> Result<(), TranslationError> {
    validate_anthropic_request(request, ProviderProtocol::OpenAIResponses, websearch)
}

/// 按真实 TargetFormat 选择对应的请求能力检查器。
pub fn check_anthropic_translation(
    request: &RoutingRequest,
    target: ProviderProtocol,
    websearch: bool,
) -> Result<(), TranslationError> {
    match target {
        ProviderProtocol::Anthropic => {
            validate_output_config_for_target(request, ProviderProtocol::Anthropic)
        }
        ProviderProtocol::OpenAI => check_anthropic_to_openai_chat(request, websearch),
        ProviderProtocol::OpenAIResponses => {
            check_anthropic_to_openai_responses(request, websearch)
        }
        // Gemini 侧有独立的会话桥(bridge_gemini)。服务端检索没有等价注入点,
        // 保留拒绝而不是把搜索工具悄悄丢掉。
        ProviderProtocol::Gemini => {
            if websearch {
                return Err(TranslationError::UnsupportedTool("web_search".into()));
            }
            crate::bridge_gemini::check_anthropic_to_gemini(request)
        }
    }
}

/// 带能力检查的 OpenAI Chat body 构造器；桥接调用方优先使用此接口。
pub fn try_make_openai_chat_body(
    request: &RoutingRequest,
    upstream_model: &str,
    reasoning_effort: Option<ReasoningEffort>,
    websearch: bool,
) -> Result<Value, TranslationError> {
    check_anthropic_to_openai_chat(request, websearch)?;
    Ok(make_openai_chat_body(
        request,
        upstream_model,
        reasoning_effort,
        websearch,
    ))
}

/// 带能力检查的 OpenAI Responses body 构造器；桥接调用方优先使用此接口。
pub fn try_make_responses_body(
    request: &RoutingRequest,
    upstream_model: &str,
    reasoning_effort: Option<ReasoningEffort>,
    websearch: bool,
) -> Result<Value, TranslationError> {
    check_anthropic_to_openai_responses(request, websearch)?;
    Ok(make_responses_body(
        request,
        upstream_model,
        reasoning_effort,
        websearch,
    ))
}

/// SSE 事件:`event: {event}\ndata: {canonical JSON}\n\n`(键按字母序,对齐 Swift sortedKeys)。
#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event: String,
    pub data: Value,
}

impl SseEvent {
    pub fn to_bytes(&self) -> Vec<u8> {
        format!(
            "event: {}\ndata: {}\n\n",
            self.event,
            canonical_json(&self.data)
        )
        .into_bytes()
    }
}

/// 键按字母序递归序列化(Swift `canonicalJSONString` 的 sortedKeys 语义)。
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            let body: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(&map[k])
                    )
                })
                .collect();
            format!("{{{}}}", body.join(","))
        }
        Value::Array(items) => {
            let body: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", body.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// 引擎侧统一的上游 SSE 桥接口:按 chunk 喂入上游 SSE,吐出 Anthropic SSE 字节。
/// 单请求任务内独占使用(&mut),无需并发原语。
/// Terminal state reported by a protocol bridge to the relay. `Pending` is
/// deliberately distinct from successful EOF: a translated stream must have
/// an actual protocol terminal before it can be counted as successful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeTerminal {
    Pending,
    Completed,
    Incomplete(String),
    Failed(String),
}

pub trait SseBridge: Send {
    fn feed(&mut self, data: &[u8]) -> Vec<u8>;
    fn finish(&mut self) -> Vec<u8>;
    fn terminal(&self) -> BridgeTerminal {
        BridgeTerminal::Pending
    }
    /// 本轮上游真实返回的 assistant parts(Gemini 的 `thoughtSignature` 只能原样
    /// 复用,不能生成)。只有需要会话回放的桥实现它,其余桥返回 None。
    fn replay_parts(&self) -> Option<Vec<Value>> {
        None
    }
}

pub fn new_message_id() -> String {
    // Swift: "msg_oai_" + UUID 去横杠。这里用 32 位随机 hex,形状等价。
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
    format!("msg_oai_{hex}")
}

// ---------------------------------------------------------------------------
// 请求侧
// ---------------------------------------------------------------------------

/// Anthropic 请求 → chat/completions 请求体。
/// system 文本 → 首条 system 消息;user/assistant 文本压平;总是流式。
/// 后缀 effort 优先于显式入参?——语义与 Swift 一致:入参(入口注入)优先,
/// 其次模型名后缀解析。
/// `websearch`:严格 WebSearch 用途且最终 TargetFormat 为 OpenAI Chat → 注入
/// `web_search_options:{}`(搜索由上游执行,桥只翻译)。
pub(crate) fn uses_max_completion_tokens(upstream_model: &str) -> bool {
    let bare = upstream_model
        .rsplit('/')
        .next()
        .unwrap_or(upstream_model)
        .to_ascii_lowercase();
    ["o1", "o3", "o4", "gpt-5"].iter().any(|prefix| {
        bare.strip_prefix(prefix).is_some_and(|rest| {
            rest.is_empty() || matches!(rest.as_bytes()[0], b'-' | b'.' | b'_' | b':' | b'(')
        })
    })
}

/// 从 Anthropic `thinking: {type: "enabled", budget_tokens: N}` 提取正向预算。
pub fn anthropic_thinking_budget(request: &RoutingRequest) -> Option<i64> {
    let thinking = request.raw.get("thinking")?.as_object()?;
    if thinking.get("type").and_then(Value::as_str) != Some("enabled") {
        return None;
    }
    thinking
        .get("budget_tokens")
        .and_then(Value::as_i64)
        .filter(|&budget| budget > 0)
}

/// 将 Anthropic `thinking.budget_tokens` 映射为 OpenAI / Responses 兼容的 effort 档位。
/// OpenAI 系列不接受 Anthropic 专有的 `"max"` 档位，上限收敛为 `High`。
pub fn anthropic_thinking_budget_to_effort(request: &RoutingRequest) -> Option<ReasoningEffort> {
    let budget = anthropic_thinking_budget(request)?;
    Some(if budget <= 4096 {
        ReasoningEffort::Low
    } else if budget <= 12_000 {
        ReasoningEffort::Medium
    } else {
        ReasoningEffort::High
    })
}

fn internal_prompt_cache_key(request: &RoutingRequest) -> Option<&str> {
    request
        .raw
        .get("_sumpter_prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn thinking_block_start_event(index: usize) -> SseEvent {
    SseEvent {
        event: "content_block_start".into(),
        data: json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {"type": "thinking", "thinking": "", "signature": ""},
        }),
    }
}

fn thinking_delta_event(text: &str, index: usize) -> SseEvent {
    SseEvent {
        event: "content_block_delta".into(),
        data: json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "thinking_delta", "thinking": text},
        }),
    }
}

/// 仅校验明显截断或损坏的 base64 图片（PNG/JPEG/GIF/WebP 魔数与结束标记），
/// 采用零堆分配流式扫描；JPEG 跳过 APPn 等段内缩略图的 `FF D9` 并容忍主图 `FF D9` 后的尾随元数据。
pub fn is_truncated_base64_image(media_type: &str, data: &str) -> bool {
    const TAIL_CAP: usize = 64;
    let mut head = [0u8; 16];
    let mut tail = [0u8; TAIL_CAP];
    let mut decoded_len: usize = 0;
    let mut non_pad_chars: usize = 0;
    let mut pad_chars: usize = 0;
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;

    // 流式 JPEG 段状态机：在进入主图 SOS (FF DA) 前按段长跳过 APP1 EXIF 缩略图等头部段，
    // 防止截断照片因头部缩略图自带 FF D9 而漏检。
    let mut jpeg_state: u8 = 0;
    let mut jpeg_skip: usize = 0;
    let mut jpeg_len_hi: usize = 0;
    let mut jpeg_saw_sos = false;
    let mut jpeg_saw_main_eoi = false;

    for b in data.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad_chars += 1;
            if pad_chars > 2 {
                return true;
            }
            continue;
        }
        if pad_chars > 0 {
            return true;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return true,
        };
        non_pad_chars += 1;
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            let byte = (buf >> bits) as u8;
            if decoded_len < head.len() {
                head[decoded_len] = byte;
            }
            tail[decoded_len % TAIL_CAP] = byte;

            if decoded_len >= 2 && head[0] == 0xFF && head[1] == 0xD8 {
                if jpeg_skip > 0 {
                    jpeg_skip -= 1;
                } else {
                    match jpeg_state {
                        0 => {
                            if byte == 0xFF {
                                jpeg_state = 1;
                            }
                        }
                        1 => match byte {
                            0xFF => {}
                            0x00 | 0x01 | 0xD0..=0xD8 => jpeg_state = 0,
                            0xD9 => {
                                if jpeg_saw_sos {
                                    jpeg_saw_main_eoi = true;
                                }
                                jpeg_state = 0;
                            }
                            _ => {
                                if byte == 0xDA {
                                    jpeg_saw_sos = true;
                                }
                                jpeg_state = 2;
                            }
                        },
                        2 => {
                            jpeg_len_hi = usize::from(byte);
                            jpeg_state = 3;
                        }
                        3 => {
                            let seg_len = (jpeg_len_hi << 8) | usize::from(byte);
                            jpeg_skip = seg_len.saturating_sub(2);
                            jpeg_state = if jpeg_saw_sos { 4 } else { 0 };
                        }
                        4 => {
                            if byte == 0xFF {
                                jpeg_state = 5;
                            }
                        }
                        5 => match byte {
                            0xFF => {}
                            0xD9 => {
                                jpeg_saw_main_eoi = true;
                                jpeg_state = 0;
                            }
                            _ => jpeg_state = 4,
                        },
                        _ => {}
                    }
                }
            }

            decoded_len += 1;
        }
    }

    if non_pad_chars % 4 == 1 {
        return true;
    }
    if pad_chars > 0 && !(non_pad_chars + pad_chars).is_multiple_of(4) {
        return true;
    }
    if decoded_len < 12 {
        return true;
    }

    let tail_len = decoded_len.min(TAIL_CAP);
    let mut ordered_tail = [0u8; TAIL_CAP];
    let start = decoded_len - tail_len;
    for (i, slot) in ordered_tail[..tail_len].iter_mut().enumerate() {
        *slot = tail[(start + i) % TAIL_CAP];
    }
    let last_bytes = &ordered_tail[..tail_len];

    let mime = media_type.trim().to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => {
            &head[..8] != b"\x89PNG\r\n\x1a\n" || !last_bytes.windows(4).any(|w| w == b"IEND")
        }
        "image/jpeg" | "image/jpg" => {
            if head[0] != 0xFF || head[1] != 0xD8 {
                return true;
            }
            if jpeg_saw_sos {
                !jpeg_saw_main_eoi
            } else {
                !last_bytes.windows(2).any(|w| w == [0xFF, 0xD9])
            }
        }
        "image/gif" => {
            (&head[..6] != b"GIF87a" && &head[..6] != b"GIF89a")
                || last_bytes
                    .iter()
                    .rev()
                    .find(|&&b| b != 0 && !b.is_ascii_whitespace())
                    != Some(&0x3B)
        }
        "image/webp" => {
            if &head[..4] != b"RIFF" || &head[8..12] != b"WEBP" {
                return true;
            }
            let riff_len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
            decoded_len < riff_len.saturating_add(8)
        }
        _ => false,
    }
}

/// 跨协议出站前的历史消息修复：
/// 1. 仅对历史轮次（非最后一条消息）中的损坏 base64 图片替换为占位文本，避免永久 400 死循环；
/// 2. 修复中断/切换导致的未答复 `tool_use`（补合成 `is_error: true` 的 `tool_result`）
///    以及无对应调用的孤儿 `tool_result`（降级为非空文本块）；跳过服务端工具（`server_tool_use` 等）。
fn orphan_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

fn sanitize_historical_tool_result_images(block: &Value) -> Value {
    let Some(obj) = block.as_object() else {
        return block.clone();
    };
    let Some(Value::Array(items)) = obj.get("content") else {
        return block.clone();
    };
    let mut changed = false;
    let next_items: Vec<Value> = items
        .iter()
        .map(|item| {
            if let Some(item_obj) = item.as_object()
                && item_obj.get("type").and_then(Value::as_str) == Some("image")
                && let Some(src) = item_obj.get("source").and_then(Value::as_object)
                && src.get("type").and_then(Value::as_str) == Some("base64")
                && let (Some(mime), Some(data)) = (
                    src.get("media_type").and_then(Value::as_str),
                    src.get("data").and_then(Value::as_str),
                )
                && is_truncated_base64_image(mime, data)
            {
                changed = true;
                json!({
                    "type": "text",
                    "text": "[Image omitted: incomplete or corrupted data]"
                })
            } else {
                item.clone()
            }
        })
        .collect();
    if !changed {
        return block.clone();
    }
    let mut next_obj = obj.clone();
    next_obj.insert("content".into(), Value::Array(next_items));
    Value::Object(next_obj)
}

pub(crate) fn repair_bridged_messages(messages: &[RoutingMessage]) -> Vec<RoutingMessage> {
    let total = messages.len();
    let mut repaired: Vec<RoutingMessage> = Vec::with_capacity(total);
    let mut pending_tool_ids: Vec<String> = Vec::new();

    for (msg_idx, message) in messages.iter().enumerate() {
        let is_historical = msg_idx + 1 < total;
        let role = message.role.as_str();

        // 若上一轮 assistant 留有未答复的 tool_use，且当前消息不是 user（无法承载 tool_result），
        // 先补一条合成 user tool_result 轮次。
        if !pending_tool_ids.is_empty() && role != "user" {
            let synthetic: Vec<Value> = pending_tool_ids
                .drain(..)
                .map(|id| {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": "[Tool execution was interrupted before a result was returned.]",
                        "is_error": true,
                    })
                })
                .collect();
            repaired.push(RoutingMessage {
                role: "user".into(),
                content: Value::Array(synthetic),
            });
        }

        let content = match &message.content {
            Value::Array(blocks) => {
                let mut next_blocks: Vec<Value> = Vec::with_capacity(blocks.len());
                if role == "assistant" {
                    for block in blocks {
                        if let Some(obj) = block.as_object() {
                            if obj.get("type").and_then(Value::as_str) == Some("tool_use")
                                && let Some(id) = obj
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|id| !id.is_empty())
                                && !pending_tool_ids.iter().any(|existing| existing == id)
                            {
                                pending_tool_ids.push(id.to_string());
                            }
                            if is_historical
                                && obj.get("type").and_then(Value::as_str) == Some("image")
                                && let Some(src) = obj.get("source").and_then(Value::as_object)
                                && src.get("type").and_then(Value::as_str) == Some("base64")
                                && let (Some(mime), Some(data)) = (
                                    src.get("media_type").and_then(Value::as_str),
                                    src.get("data").and_then(Value::as_str),
                                )
                                && is_truncated_base64_image(mime, data)
                            {
                                next_blocks.push(json!({
                                    "type": "text",
                                    "text": "[Image omitted: incomplete or corrupted data]"
                                }));
                                continue;
                            }
                        }
                        next_blocks.push(block.clone());
                    }
                } else if role == "user" {
                    let mut answered_here: Vec<String> = Vec::new();
                    for block in blocks {
                        if let Some(obj) = block.as_object() {
                            if obj.get("type").and_then(Value::as_str) == Some("tool_result") {
                                let id = obj
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("");
                                if let Some(pos) =
                                    pending_tool_ids.iter().position(|pending| pending == id)
                                {
                                    let matched = pending_tool_ids.remove(pos);
                                    answered_here.push(matched);
                                    next_blocks.push(if is_historical {
                                        sanitize_historical_tool_result_images(block)
                                    } else {
                                        block.clone()
                                    });
                                } else {
                                    // 孤儿 tool_result：降级为普通文本块，不让上游因未知 tool_call_id 报 400。
                                    let text = orphan_tool_result_text(obj.get("content"));
                                    let display = if text.is_empty() {
                                        format!("[Orphan tool result for {id}]")
                                    } else {
                                        text
                                    };
                                    next_blocks.push(json!({"type": "text", "text": display}));
                                }
                                continue;
                            }
                            if is_historical
                                && obj.get("type").and_then(Value::as_str) == Some("image")
                                && let Some(src) = obj.get("source").and_then(Value::as_object)
                                && src.get("type").and_then(Value::as_str) == Some("base64")
                                && let (Some(mime), Some(data)) = (
                                    src.get("media_type").and_then(Value::as_str),
                                    src.get("data").and_then(Value::as_str),
                                )
                                && is_truncated_base64_image(mime, data)
                            {
                                next_blocks.push(json!({
                                    "type": "text",
                                    "text": "[Image omitted: incomplete or corrupted data]"
                                }));
                                continue;
                            }
                        }
                        next_blocks.push(block.clone());
                    }
                    // 若本条 user 消息未覆盖上一轮全部 pending tool_use，且下一条不再是连续 user 消息，
                    // 在开头补齐缺失的 tool_result；若紧接另一条 user 消息则继续收集并行 tool_result。
                    let next_is_user = messages
                        .get(msg_idx + 1)
                        .is_some_and(|next| next.role == "user");
                    if !pending_tool_ids.is_empty() && !next_is_user {
                        let mut synthetic: Vec<Value> = pending_tool_ids
                            .drain(..)
                            .map(|id| {
                                json!({
                                    "type": "tool_result",
                                    "tool_use_id": id,
                                    "content": "[Tool execution was interrupted before a result was returned.]",
                                    "is_error": true,
                                })
                            })
                            .collect();
                        synthetic.append(&mut next_blocks);
                        next_blocks = synthetic;
                    }
                    let _ = answered_here;
                } else {
                    next_blocks.extend(blocks.iter().cloned());
                }
                Value::Array(next_blocks)
            }
            other => {
                // 纯字符串 user 消息紧跟未答复 tool_use：若后续不再是连续 user 消息，转为块数组并先补 tool_result。
                let next_is_user = messages
                    .get(msg_idx + 1)
                    .is_some_and(|next| next.role == "user");
                if role == "user" && !pending_tool_ids.is_empty() && !next_is_user {
                    let mut blocks: Vec<Value> = pending_tool_ids
                        .drain(..)
                        .map(|id| {
                            json!({
                                "type": "tool_result",
                                "tool_use_id": id,
                                "content": "[Tool execution was interrupted before a result was returned.]",
                                "is_error": true,
                            })
                        })
                        .collect();
                    if let Some(text) = other.as_str()
                        && !text.is_empty()
                    {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    Value::Array(blocks)
                } else {
                    other.clone()
                }
            }
        };

        // 连续 user 消息合并为同一轮次，避免并行 tool_result 拆成多条 user 时在 OpenAI 出现
        // user 文本夹断 tool 消息或在 Gemini 出现连续 user role 400。
        if role == "user"
            && let Some(prev) = repaired.last_mut().filter(|prev| prev.role == "user")
        {
            fn into_user_blocks(val: Value) -> Vec<Value> {
                match val {
                    Value::Array(blocks) => blocks,
                    Value::String(s) if !s.is_empty() => vec![json!({"type": "text", "text": s})],
                    _ => Vec::new(),
                }
            }
            let mut merged = into_user_blocks(std::mem::replace(&mut prev.content, Value::Null));
            merged.extend(into_user_blocks(content));
            prev.content = Value::Array(merged);
        } else {
            repaired.push(RoutingMessage {
                role: message.role.clone(),
                content,
            });
        }
    }

    // 末尾消息本身是未闭合的 assistant tool_use 时，必须追加合成 user tool_result 闭合配对。
    if !pending_tool_ids.is_empty() {
        let synthetic: Vec<Value> = pending_tool_ids
            .drain(..)
            .map(|id| {
                json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": "[Tool execution was interrupted before a result was returned.]",
                    "is_error": true,
                })
            })
            .collect();
        repaired.push(RoutingMessage {
            role: "user".into(),
            content: Value::Array(synthetic),
        });
    }

    repaired
}

pub fn make_openai_chat_body(
    request: &RoutingRequest,
    upstream_model: &str,
    reasoning_effort: Option<ReasoningEffort>,
    websearch: bool,
) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    let system = inspector::system_text(request);
    if !system.is_empty() {
        messages.push(json!({"role": "system", "content": system}));
    }
    let repaired = repair_bridged_messages(&request.messages);
    for message in &repaired {
        // Compatibility clients may put instructions inside messages. Keep
        // their role and position instead of dropping or promoting them.
        if matches!(
            message.role.as_str(),
            "user" | "assistant" | "system" | "developer"
        ) {
            push_chat_message(&mut messages, message);
        }
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(upstream_model));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    if let Some(max_tokens) = request.raw.get("max_tokens").and_then(Value::as_i64) {
        let key = if uses_max_completion_tokens(upstream_model) {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body.insert(key.into(), json!(max_tokens));
    }
    if let Some(temperature) = request.raw.get("temperature").and_then(Value::as_f64) {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.raw.get("top_p").and_then(Value::as_f64) {
        body.insert("top_p".into(), json!(top_p));
    }
    // stop_sequences → stop(OpenAI 限最多 4 条,超出取前 4)。分类器 stage-1 靠
    // `</block>`/`</severity>` 截停,不透传会生成到 max_tokens 才停(白烧时间和 tokens)。
    // Responses API 无对应参数(spec §9 记为该协议限制)。
    if let Some(stops) = request.raw.get("stop_sequences").and_then(Value::as_array) {
        let stops: Vec<Value> = stops
            .iter()
            .filter(|s| s.as_str().is_some_and(|t| !t.is_empty()))
            .take(4)
            .cloned()
            .collect();
        if !stops.is_empty() {
            body.insert("stop".into(), Value::Array(stops));
        }
    }
    let effort = reasoning_effort
        .or_else(|| model_name::reasoning_effort(&request.model))
        .or_else(|| output_config_effort(request))
        .or_else(|| anthropic_thinking_budget_to_effort(request));
    if let Some(effort) = effort {
        body.insert("reasoning_effort".into(), json!(effort.as_str()));
    }
    if let Some(cache_key) = internal_prompt_cache_key(request) {
        body.insert("prompt_cache_key".into(), json!(cache_key));
    }
    if let Some(mut format) = openai_output_format(request) {
        format
            .as_object_mut()
            .expect("output format is an object")
            .remove("type");
        body.insert(
            "response_format".into(),
            json!({"type": "json_schema", "json_schema": format}),
        );
    }
    // 客户端工具声明必须透传:Claude Code 的主对话恒带工具,丢掉它们会让上游
    // 只能回纯文本,客户端表现为「模型不听话」且没有任何错误可查。服务端工具
    // (`web_search_*` 等)不是 function,由下面的 websearch 分支单独注入。
    let tools = chat_tools_from_anthropic(request);
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
        if let Some(parallel) = crate::bridge_tools::parallel_tool_calls(request) {
            body.insert("parallel_tool_calls".into(), json!(parallel));
        }
        if let Some(choice) = chat_tool_choice(request) {
            body.insert("tool_choice".into(), choice);
        }
    }
    if websearch {
        body.insert("web_search_options".into(), json!({}));
    }
    Value::Object(body)
}

/// Anthropic 请求 → Responses 请求体。system → instructions;
/// user 文本 → input_text,assistant 历史 → output_text;总是流式。
/// `websearch`:注入 Responses 内建 `web_search` 工具(上游执行搜索)。
pub fn make_responses_body(
    request: &RoutingRequest,
    upstream_model: &str,
    reasoning_effort: Option<ReasoningEffort>,
    websearch: bool,
) -> Value {
    let mut input: Vec<Value> = Vec::new();
    let repaired = repair_bridged_messages(&request.messages);
    for message in &repaired {
        if !matches!(
            message.role.as_str(),
            "user" | "assistant" | "system" | "developer"
        ) {
            continue;
        }
        push_responses_input(&mut input, message);
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(upstream_model));
    body.insert("input".into(), Value::Array(input));
    body.insert("stream".into(), json!(true));
    let system = inspector::system_text(request);
    if !system.is_empty() {
        body.insert("instructions".into(), json!(system));
    }
    if let Some(max_tokens) = request.raw.get("max_tokens").and_then(Value::as_i64) {
        body.insert("max_output_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.raw.get("temperature").and_then(Value::as_f64) {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.raw.get("top_p").and_then(Value::as_f64) {
        body.insert("top_p".into(), json!(top_p));
    }
    let effort = reasoning_effort
        .or_else(|| model_name::reasoning_effort(&request.model))
        .or_else(|| output_config_effort(request))
        .or_else(|| anthropic_thinking_budget_to_effort(request));
    let mut reasoning = Map::new();
    if let Some(effort) = effort {
        reasoning.insert("effort".into(), json!(effort.as_str()));
    }
    if let Some(summary) = internal_reasoning_summary(request) {
        reasoning.insert("summary".into(), json!(summary));
    }
    if !reasoning.is_empty() {
        body.insert("reasoning".into(), Value::Object(reasoning));
    }
    if let Some(cache_key) = internal_prompt_cache_key(request) {
        body.insert("prompt_cache_key".into(), json!(cache_key));
    }
    let mut text = Map::new();
    if let Some(format) = openai_output_format(request) {
        text.insert("format".into(), format);
    }
    if let Some(verbosity) = output_config_verbosity(request) {
        text.insert("verbosity".into(), json!(verbosity));
    }
    if !text.is_empty() {
        body.insert("text".into(), Value::Object(text));
    }
    // 客户端工具与内建搜索工具共存:两者都要出现在同一个 `tools` 数组里。
    let mut tools = responses_tools_from_anthropic(request);
    if websearch {
        // 强制 tool_choice 各家支持不一,搜索工具本身不带 choice(prompt 就是搜索
        // 指令,模型会调)。
        tools.push(json!({"type": "web_search"}));
    }
    if !tools.is_empty() {
        let has_client_tools = tools
            .iter()
            .any(|tool| tool.get("type").and_then(Value::as_str) == Some("function"));
        body.insert("tools".into(), Value::Array(tools));
        if let Some(parallel) = crate::bridge_tools::parallel_tool_calls(request) {
            body.insert("parallel_tool_calls".into(), json!(parallel));
        }
        if has_client_tools && let Some(choice) = responses_tool_choice(request) {
            body.insert("tool_choice".into(), choice);
        }
    }
    Value::Object(body)
}

// ---------------------------------------------------------------------------
// 工具与多模态映射(Anthropic → OpenAI)
// ---------------------------------------------------------------------------

/// Anthropic `input` 对象 → OpenAI `arguments` 字符串。
/// 两侧的形状差异只有这一处:Anthropic 用对象,OpenAI 用 JSON 文本。
fn tool_arguments_json(input: Option<&Value>) -> String {
    input
        .map(|value| serde_json::to_string(value).unwrap_or_else(|_| "{}".into()))
        .unwrap_or_else(|| "{}".into())
}

/// 只保留客户端自定义工具。服务端工具由上游执行,其 schema 与 function 不同,
/// 映射过去会被上游拒绝或当成同名 function 误调。
fn client_tools(request: &RoutingRequest) -> impl Iterator<Item = &Map<String, Value>> {
    crate::bridge_tools::active_tools(request).into_iter()
}

/// Anthropic 工具定义 → OpenAI chat `{type:"function", function:{...}}`。
fn chat_tools_from_anthropic(request: &RoutingRequest) -> Vec<Value> {
    client_tools(request)
        .filter_map(|tool| {
            let name = tool.get("name").and_then(Value::as_str)?;
            let mut function = Map::new();
            function.insert("name".into(), json!(name));
            if let Some(description) = tool.get("description").and_then(Value::as_str) {
                function.insert("description".into(), json!(description));
            }
            function.insert("parameters".into(), tool_parameters(tool));
            function.insert(
                "strict".into(),
                json!(tool.get("strict").and_then(Value::as_bool).unwrap_or(false)),
            );
            Some(json!({"type": "function", "function": Value::Object(function)}))
        })
        .collect()
}

/// Anthropic 工具定义 → Responses 的扁平 function 形状(无 `function` 包装)。
fn responses_tools_from_anthropic(request: &RoutingRequest) -> Vec<Value> {
    client_tools(request)
        .filter_map(|tool| {
            let name = tool.get("name").and_then(Value::as_str)?;
            let mut item = Map::new();
            item.insert("type".into(), json!("function"));
            item.insert("name".into(), json!(name));
            if let Some(description) = tool.get("description").and_then(Value::as_str) {
                item.insert("description".into(), json!(description));
            }
            item.insert("parameters".into(), tool_parameters(tool));
            // Responses 缺省会尝试严格化；显式 false 才保留源工具的可选字段。
            item.insert(
                "strict".into(),
                json!(tool.get("strict").and_then(Value::as_bool).unwrap_or(false)),
            );
            Some(Value::Object(item))
        })
        .collect()
}

/// `input_schema` 缺失或不是对象时补一个空 object schema:两个目标协议都要求
/// `parameters` 存在且是 JSON Schema 对象。
fn tool_parameters(tool: &Map<String, Value>) -> Value {
    let strict = tool.get("strict").and_then(Value::as_bool) == Some(true);
    let target = if strict {
        crate::schema_normalize::SchemaTarget::OpenAIStrict
    } else {
        crate::schema_normalize::SchemaTarget::Standard
    };
    tool.get("input_schema")
        .filter(|schema| schema.is_object())
        .map(|schema| crate::schema_normalize::normalize_schema(schema, target))
        .unwrap_or_else(|| {
            let fallback = json!({"type": "object", "properties": {}});
            if strict {
                crate::schema_normalize::normalize_schema(&fallback, target)
            } else {
                fallback
            }
        })
}

/// Anthropic `tool_choice` → OpenAI chat `tool_choice`。
/// `any` 对应 OpenAI 的 `required`(两者都是「必须调一个工具」)。
fn chat_tool_choice(request: &RoutingRequest) -> Option<Value> {
    let choice = request.raw.get("tool_choice")?.as_object()?;
    match choice.get("type").and_then(Value::as_str)? {
        "auto" => Some(json!("auto")),
        "any" => Some(json!("required")),
        "none" => Some(json!("none")),
        "tool" => {
            let name = choice.get("name").and_then(Value::as_str)?;
            Some(json!({"type": "function", "function": {"name": name}}))
        }
        _ => None,
    }
}

/// Responses 的具名选择是扁平的 `{type:"function", name}`;其余档位同 chat。
fn responses_tool_choice(request: &RoutingRequest) -> Option<Value> {
    let choice = request.raw.get("tool_choice")?.as_object()?;
    match choice.get("type").and_then(Value::as_str)? {
        "auto" => Some(json!("auto")),
        "any" => Some(json!("required")),
        "none" => Some(json!("none")),
        "tool" => {
            let name = choice.get("name").and_then(Value::as_str)?;
            Some(json!({"type": "function", "name": name}))
        }
        _ => None,
    }
}

/// Anthropic image 块 → OpenAI chat `image_url` 部件;base64 源转 data URL。
fn chat_image_part(block: &Map<String, Value>) -> Option<Value> {
    Some(json!({"type": "image_url", "image_url": {"url": image_url(block)?}}))
}

fn image_url(block: &Map<String, Value>) -> Option<String> {
    let source = block.get("source")?.as_object()?;
    match source.get("type").and_then(Value::as_str)? {
        "base64" => {
            let media_type = source.get("media_type").and_then(Value::as_str)?;
            let data = source.get("data").and_then(Value::as_str)?;
            Some(format!("data:{media_type};base64,{data}"))
        }
        "url" => Some(source.get("url").and_then(Value::as_str)?.to_string()),
        _ => None,
    }
}

/// 一条 Anthropic 消息 → 一段 OpenAI chat 消息。
///
/// 两侧的消息边界不同:assistant 的工具调用与文本同属一条 OpenAI 消息
/// (`tool_calls` + `content`),而每个工具结果必须是独立的 `role:"tool"` 消息。
/// Anthropic 把 `tool_result` 放在 user 消息里,所以这里先按出现顺序展开全部
/// tool_result,再把剩余文本/图片作为一条 user 消息 —— 结果就是 tool 消息紧随
/// 触发它的 assistant 消息,满足 OpenAI 对顺序的要求。
fn push_chat_message(messages: &mut Vec<Value>, message: &RoutingMessage) {
    if let Some(text) = message.content.as_str() {
        if !text.is_empty() {
            messages.push(json!({"role": message.role, "content": text}));
        }
        return;
    }
    let Some(blocks) = message.content.as_array() else {
        return;
    };
    let mut text_parts: Vec<String> = Vec::new();
    let mut images: Vec<Value> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    for block in blocks {
        let Some(object) = block.as_object() else {
            continue;
        };
        match object.get("type").and_then(Value::as_str).unwrap_or("text") {
            "text" => {
                if let Some(text) = object.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    text_parts.push(text.to_string());
                }
            }
            "image" => {
                if let Some(part) = chat_image_part(object) {
                    images.push(part);
                }
            }
            "tool_use" => {
                if let Some(id) = object.get("id").and_then(Value::as_str)
                    && let Some(name) = object.get("name").and_then(Value::as_str)
                {
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": tool_arguments_json(object.get("input")),
                        },
                    }));
                }
            }
            "tool_result" => {
                // `is_error` 在 OpenAI chat 上没有对应字段;错误文本本身已在
                // content 里,不额外加标记以免改写模型看到的工具输出。
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": object
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    "content": object.get("content").map(flatten_text).unwrap_or_default(),
                }));
            }
            // thinking / redacted_thinking:OpenAI chat 没有可回放的推理输入字段,
            // 历史推理内容不重放(Responses 侧同样如此,它只接受自己签发的 item)。
            _ => {}
        }
    }
    let content = if images.is_empty() {
        let text = text_parts.join("\n");
        (!text.is_empty()).then(|| json!(text))
    } else {
        let mut parts: Vec<Value> = Vec::new();
        let text = text_parts.join("\n");
        if !text.is_empty() {
            parts.push(json!({"type": "text", "text": text}));
        }
        parts.extend(images);
        Some(Value::Array(parts))
    };
    if content.is_none() && tool_calls.is_empty() {
        return;
    }
    let mut out = Map::new();
    out.insert("role".into(), json!(message.role));
    // 只带 tool_calls 的 assistant 消息 content 为 null,这是 OpenAI 的规范形状。
    out.insert("content".into(), content.unwrap_or(Value::Null));
    if !tool_calls.is_empty() {
        out.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    messages.push(Value::Object(out));
}

/// 一条 Anthropic 消息 → 一段 Responses input item。
///
/// Responses 的工具项是**顶层 item**(不带 role),所以工具调用与结果都从消息里
/// 提出来单独入列,文本/图片仍作为带 role 的消息项。
fn push_responses_input(input: &mut Vec<Value>, message: &RoutingMessage) {
    let content_type = if message.role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    if let Some(text) = message.content.as_str() {
        if !text.is_empty() {
            input.push(json!({
                "role": message.role,
                "content": [{"type": content_type, "text": text}],
            }));
        }
        return;
    }
    let Some(blocks) = message.content.as_array() else {
        return;
    };
    let mut parts: Vec<Value> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();
    for block in blocks {
        let Some(object) = block.as_object() else {
            continue;
        };
        match object.get("type").and_then(Value::as_str).unwrap_or("text") {
            "text" => {
                if let Some(text) = object.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    text_parts.push(text.to_string());
                }
            }
            "image" => {
                // Responses 的图片只在输入侧有意义;assistant 历史里的图片没有
                // 对应的 output 部件,跳过。
                if message.role == "user"
                    && let Some(url) = image_url(object)
                {
                    parts.push(json!({"type": "input_image", "image_url": url}));
                }
            }
            "tool_use" => {
                if let Some(id) = object.get("id").and_then(Value::as_str)
                    && let Some(name) = object.get("name").and_then(Value::as_str)
                {
                    flush_responses_text(
                        input,
                        &message.role,
                        content_type,
                        &mut text_parts,
                        &mut parts,
                    );
                    input.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": name,
                        "arguments": tool_arguments_json(object.get("input")),
                    }));
                }
            }
            "tool_result" => {
                flush_responses_text(
                    input,
                    &message.role,
                    content_type,
                    &mut text_parts,
                    &mut parts,
                );
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": object
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    "output": responses_tool_result(object.get("content")),
                }));
            }
            _ => {}
        }
    }
    flush_responses_text(
        input,
        &message.role,
        content_type,
        &mut text_parts,
        &mut parts,
    );
}

/// 把已累积的文本/图片作为一条带 role 的消息项入列。
///
/// 工具项必须保持与文本的相对顺序:一次调用的 `function_call` 要排在解释它的
/// 文本之后,所以每遇到工具项就先 flush,而不是在消息末尾统一 flush。
fn flush_responses_text(
    input: &mut Vec<Value>,
    role: &str,
    content_type: &str,
    text_parts: &mut Vec<String>,
    parts: &mut Vec<Value>,
) {
    let text = std::mem::take(text_parts).join("\n");
    let mut content: Vec<Value> = Vec::new();
    if !text.is_empty() {
        content.push(json!({"type": content_type, "text": text}));
    }
    content.append(parts);
    if content.is_empty() {
        return;
    }
    input.push(json!({"role": role, "content": Value::Array(content)}));
}

/// 文本压平:text 块直取、tool_result 递归,非空块以 \n 连接。
fn flatten_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| {
                let Some(object) = block.as_object() else {
                    return String::new();
                };
                match object.get("type").and_then(Value::as_str) {
                    Some("tool_reference") => {
                        crate::bridge_tools::reference_text(block).unwrap_or_default()
                    }
                    Some("text") => object
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    Some("tool_result") => {
                        object.get("content").map(flatten_text).unwrap_or_default()
                    }
                    _ => String::new(),
                }
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// 响应侧共用件
// ---------------------------------------------------------------------------

pub(crate) fn message_start_event(message_id: &str, model: &str) -> SseEvent {
    SseEvent {
        event: "message_start".into(),
        data: json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0},
            },
        }),
    }
}

pub(crate) fn text_block_start_event(index: usize) -> SseEvent {
    SseEvent {
        event: "content_block_start".into(),
        data: json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {"type": "text", "text": ""},
        }),
    }
}

pub(crate) fn start_events(message_id: &str, model: &str) -> Vec<SseEvent> {
    vec![
        message_start_event(message_id, model),
        text_block_start_event(0),
    ]
}

pub(crate) fn content_block_stop_event(index: usize) -> SseEvent {
    SseEvent {
        event: "content_block_stop".into(),
        data: json!({"type": "content_block_stop", "index": index}),
    }
}

/// 工具参数增量。Anthropic 用 `input_json_delta` 传 JSON 文本片段,与 OpenAI 的
/// `function.arguments` 增量是一一对应的(两侧都不保证片段本身是合法 JSON)。
pub(crate) fn input_json_delta_event(partial_json: &str, index: usize) -> SseEvent {
    SseEvent {
        event: "content_block_delta".into(),
        data: json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "input_json_delta", "partial_json": partial_json},
        }),
    }
}

fn anthropic_usage_json(
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: Option<i64>,
) -> Value {
    if let Some(cached) = cache_read_input_tokens {
        json!({
            "input_tokens": input_tokens.saturating_sub(cached).max(0),
            "output_tokens": output_tokens,
            "cache_read_input_tokens": cached,
        })
    } else {
        json!({"input_tokens": input_tokens, "output_tokens": output_tokens})
    }
}

/// 消息收尾,不含任何 `content_block_stop`:块的关闭由调用方按开启顺序自己负责
/// (有工具块时不止一个块要关)。
///
/// `message_delta` 一并带上 `input_tokens`:上游的 prompt/input 用量只在流末尾
/// 才确定,而 `message_start` 早已发出(那时只能是 0)。客户端方言桥(以及双桥的
/// 第二跳)靠这里才能拿到真实输入量;只写 output 会让客户端看到 input=0。
pub(crate) fn message_stop_events_with_cache(
    stop_reason: &str,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: Option<i64>,
) -> Vec<SseEvent> {
    vec![
        SseEvent {
            event: "message_delta".into(),
            data: json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                "usage": anthropic_usage_json(input_tokens, output_tokens, cache_read_input_tokens),
            }),
        },
        SseEvent {
            event: "message_stop".into(),
            data: json!({"type": "message_stop"}),
        },
    ]
}

/// Anthropic error event used when a translated upstream response has an
/// explicit failure or ends before its protocol terminal.  Do not synthesize
/// `message_stop` in these cases: doing so makes an HTTP 200 failure look like
/// a successful model response to both the client and the runtime tracker.
pub(crate) fn error_event(detail: &str) -> SseEvent {
    SseEvent {
        event: "error".into(),
        data: json!({
            "type": "error",
            "error": {"type": "api_error", "message": detail},
        }),
    }
}

fn error_json(detail: &str) -> Value {
    json!({
        "type": "error",
        "error": {"type": "api_error", "message": detail},
    })
}

const MAX_SSE_BUFFER_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn text_delta_event(text: &str, index: usize) -> SseEvent {
    SseEvent {
        event: "content_block_delta".into(),
        data: json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "text_delta", "text": text},
        }),
    }
}

fn map_openai_stop_reason(finish_reason: &str) -> &'static str {
    match finish_reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        "content_filter" => "end_turn",
        _ => "end_turn",
    }
}

/// SSE 事件块缓冲:按 `\n\n` 切块,抽取 `data:` 行(多行以 \n 连接)。
pub(crate) struct SseBlockBuffer {
    buffer: Vec<u8>,
    previous_cr: bool,
    failed: bool,
}

impl SseBlockBuffer {
    pub(crate) fn new() -> Self {
        Self {
            buffer: Vec::new(),
            previous_cr: false,
            failed: false,
        }
    }

    pub(crate) fn push(&mut self, data: &[u8]) -> Result<Vec<String>, &'static str> {
        const TOO_LARGE: &str = "upstream SSE frame exceeds buffer limit";
        if self.failed {
            return Err(TOO_LARGE);
        }
        // 先按字节跨网络分片收集完整帧，再解码 UTF-8；逐 chunk lossy 解码会
        // 把横跨两个 chunk 的中文字符替换成 U+FFFD。CRLF 也可跨 chunk。
        let mut blocks = Vec::new();
        for &byte in data {
            if byte != b'\n' || !self.previous_cr {
                self.buffer.push(if byte == b'\r' { b'\n' } else { byte });
                if self.buffer.len() > MAX_SSE_BUFFER_BYTES {
                    self.buffer.clear();
                    self.failed = true;
                    return Err(TOO_LARGE);
                }
                if self.buffer.ends_with(b"\n\n") {
                    let end = self.buffer.len() - 2;
                    blocks.push(String::from_utf8_lossy(&self.buffer[..end]).into_owned());
                    self.buffer.clear();
                }
            }
            self.previous_cr = byte == b'\r';
        }
        Ok(blocks)
    }

    pub(crate) fn drain_rest(&mut self) -> Option<String> {
        if self.buffer.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&std::mem::take(&mut self.buffer)).into_owned())
    }
}

pub(crate) fn data_payload(block: &str) -> Option<String> {
    let payload: String = block
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed
                .strip_prefix("data:")
                .map(|rest| rest.trim().to_string())
        })
        .collect::<Vec<_>>()
        .join("\n");
    if payload.is_empty() {
        None
    } else {
        Some(payload)
    }
}

// ---------------------------------------------------------------------------
// chat/completions 流式桥
// ---------------------------------------------------------------------------

/// 一次 chat 工具调用的累积状态。
///
/// OpenAI 把 `id`/`name` 放在首个增量里,后续增量只带 `function.arguments` 片段,
/// 靠 `index` 关联;而 Anthropic 的 `content_block_start` 必须一次给出 name。所以
/// 这里攒到 name 齐了才开块,`emitted` 记住已发出的参数前缀,开块后一次补齐。
#[derive(Default)]
struct ChatToolCallState {
    seen: bool,
    id: String,
    name: String,
    arguments: String,
    emitted: usize,
    block_index: Option<usize>,
    closed: bool,
}

pub struct OpenAiStreamBridge {
    message_id: String,
    buffer: SseBlockBuffer,
    stream: bool,
    started: bool,
    finished: bool,
    terminal: BridgeTerminal,
    json_emitted: bool,
    model: String,
    text: String,
    thinking: String,
    thinking_block_index: Option<usize>,
    streamed_thinking_len: usize,
    input_tokens: i64,
    cache_read_input_tokens: Option<i64>,
    output_tokens: i64,
    stop_reason: &'static str,
    /// 请求侧声明过 stop_sequences:上游 finish_reason=stop 回映射为
    /// `stop_reason: "stop_sequence"`(chat API 不区分自然结束与 stop 命中,
    /// 按分类器 stage-1 的设计意图取 stop 命中;哪条序列命中不可知,置 null)。
    declared_stop_sequences: bool,
    /// websearch 透传模式:收集 url_citation 注解,流尾以引用清单追加到文本
    /// (chat 的搜索在服务端隐式发生,无独立结果事件可映射成结果块)。
    websearch: bool,
    /// (url, title) 去重收集。
    citations: Vec<(String, String)>,
    /// 上游 `delta.tool_calls` 按 `index` 累积的调用状态。
    tool_calls: Vec<ChatToolCallState>,
    /// 下一个可用的内容块索引:首个文本块占 0,之后的文本块与工具块共用这一个
    /// 计数器,保证索引单调递增(客户端按开启顺序配对块)。
    next_block_index: usize,
    /// 文本块是否已关闭。开工具块前必须先关它 —— Anthropic 的内容块不交错。
    /// 关掉之后文本再来的话另开一个新块补发,而不是丢弃。
    text_block_closed: bool,
    /// 当前文本块的索引(`text_block_closed` 为 false 时有效)。
    text_block_index: usize,
    /// `self.text` 中已作为增量发出的字节数;收尾时补发剩余尾巴。
    streamed_len: usize,
}

impl OpenAiStreamBridge {
    /// `upstream_model`:message_start 的初始模型名(上游 chunk 带 model 时覆盖)。
    pub fn new(
        message_id: String,
        upstream_model: String,
        declared_stop_sequences: bool,
        websearch: bool,
    ) -> Self {
        Self {
            message_id,
            buffer: SseBlockBuffer::new(),
            stream: true,
            started: false,
            finished: false,
            terminal: BridgeTerminal::Pending,
            json_emitted: false,
            model: if upstream_model.is_empty() {
                "unknown".into()
            } else {
                upstream_model
            },
            text: String::new(),
            thinking: String::new(),
            thinking_block_index: None,
            streamed_thinking_len: 0,
            input_tokens: 0,
            cache_read_input_tokens: None,
            output_tokens: 0,
            stop_reason: "end_turn",
            declared_stop_sequences,
            websearch,
            citations: Vec::new(),
            tool_calls: Vec::new(),
            next_block_index: 0,
            text_block_closed: true,
            text_block_index: 0,
            streamed_len: 0,
        }
    }

    pub fn new_with_stream(
        message_id: String,
        upstream_model: String,
        declared_stop_sequences: bool,
        websearch: bool,
        stream: bool,
    ) -> Self {
        let mut bridge = Self::new(
            message_id,
            upstream_model,
            declared_stop_sequences,
            websearch,
        );
        bridge.stream = stream;
        bridge
    }

    fn render_non_stream(&mut self) -> Vec<u8> {
        if self.stream || self.json_emitted {
            return Vec::new();
        }
        // terminal 未定型时不渲染,**也不能**把 json_emitted 置位:feed() 会在每个
        // SSE block 之后调用这里,提前置位会让真正完成时直接返回空,非流式客户端
        // 拿到 0 字节响应。
        let rendered = match &self.terminal {
            BridgeTerminal::Failed(detail) | BridgeTerminal::Incomplete(detail) => {
                canonical_json(&error_json(detail)).into_bytes()
            }
            BridgeTerminal::Completed => canonical_json(&json!({
                "id": self.message_id,
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": self.non_stream_content(),
                "stop_reason": self.stop_reason,
                "stop_sequence": null,
                "usage": anthropic_usage_json(
                    self.input_tokens,
                    self.output_tokens,
                    self.cache_read_input_tokens,
                ),
            }))
            .into_bytes(),
            BridgeTerminal::Pending => return Vec::new(),
        };
        self.json_emitted = true;
        rendered
    }

    /// 非流式响应体的 content 数组:文本块(若有)在前,工具调用块按上游 index 顺序
    /// 在后 —— 与流式下的块顺序一致。
    fn non_stream_content(&self) -> Value {
        let mut content: Vec<Value> = Vec::new();
        if !self.thinking.is_empty() {
            content.push(json!({"type": "thinking", "thinking": self.thinking, "signature": ""}));
        }
        if !self.text.is_empty() {
            content.push(json!({"type": "text", "text": self.text}));
        }
        for state in &self.tool_calls {
            if state.name.is_empty() {
                continue;
            }
            content.push(json!({
                "type": "tool_use",
                "id": state.id,
                "name": state.name,
                "input": crate::bridge_tools::parse_arguments(&state.arguments)
                    .expect("completed chat tool arguments were validated"),
            }));
        }
        Value::Array(content)
    }

    /// 累积上游 `delta.tool_calls`,并在 name 齐备后开块、补发参数增量。
    fn handle_tool_call_deltas(
        &mut self,
        choice: Option<&Value>,
        events: &mut Vec<SseEvent>,
    ) -> Result<(), &'static str> {
        if choice
            .and_then(|choice| choice.pointer("/delta/tool_calls"))
            .is_some_and(|calls| !calls.is_array())
        {
            return Err("chat tool calls must be an array");
        }
        let Some(deltas) = choice
            .and_then(|choice| choice.get("delta"))
            .and_then(|delta| delta.get("tool_calls"))
            .and_then(Value::as_array)
            .cloned()
        else {
            return Ok(());
        };
        for delta in &deltas {
            if !delta.is_object()
                || delta.get("id").is_some_and(|id| !id.is_string())
                || delta
                    .pointer("/function/name")
                    .is_some_and(|name| !name.is_string())
            {
                return Err("invalid chat tool call identity");
            }
            // 缺索引只在唯一调用时兼容，不能把并行调用的参数混进第一个工具。
            let slot = match delta.get("index") {
                Some(index) => index.as_u64().ok_or("invalid chat tool call index")?,
                None if deltas.len() == 1 && self.tool_calls.len() <= 1 => 0,
                None => return Err("ambiguous chat tool call index"),
            };
            if slot >= 4096 {
                return Err("chat tool call index exceeds limit");
            }
            let slot = slot as usize;
            while self.tool_calls.len() <= slot {
                self.tool_calls.push(ChatToolCallState::default());
            }
            self.tool_calls[slot].seen = true;
            if let Some(id) = delta.get("id").and_then(Value::as_str)
                && !id.is_empty()
            {
                if self
                    .tool_calls
                    .iter()
                    .enumerate()
                    .any(|(index, state)| index != slot && state.id == id)
                {
                    return Err("duplicate chat tool call id");
                }
                if self.tool_calls[slot].block_index.is_some() && self.tool_calls[slot].id != id {
                    return Err("chat tool call id changed after emission");
                }
                self.tool_calls[slot].id = id.to_string();
            }
            if let Some(name) = delta.pointer("/function/name").and_then(Value::as_str)
                && !name.is_empty()
            {
                if self.tool_calls[slot].block_index.is_some() && self.tool_calls[slot].name != name
                {
                    return Err("chat tool name changed after emission");
                }
                self.tool_calls[slot].name = name.to_string();
            }
            if delta
                .pointer("/function/arguments")
                .is_some_and(|arguments| !arguments.is_string())
            {
                return Err("chat tool argument delta must be a string");
            }
            if let Some(fragment) = delta
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .filter(|fragment| !fragment.is_empty())
            {
                self.tool_calls[slot].arguments.push_str(fragment);
            }
            self.open_tool_block(slot, events);
            self.flush_tool_arguments(slot, events);
        }
        Ok(())
    }

    fn has_open_tool_block(&self) -> bool {
        self.tool_calls
            .iter()
            .any(|call| call.block_index.is_some() && !call.closed)
    }

    fn close_tool_slot(&mut self, slot: usize, events: &mut Vec<SseEvent>) {
        self.flush_tool_arguments(slot, events);
        if let Some(index) = self.tool_calls[slot].block_index
            && !self.tool_calls[slot].closed
        {
            self.tool_calls[slot].closed = true;
            if self.stream {
                events.push(content_block_stop_event(index));
            }
        }
    }

    /// name 齐备时开工具块。开块前先关思考/文本块及已完整收束的上一工具块，避免并行块重叠交错。
    fn open_tool_block(&mut self, slot: usize, events: &mut Vec<SseEvent>) {
        if self.tool_calls[slot].block_index.is_some() || self.tool_calls[slot].name.is_empty() {
            return;
        }
        let open_slots: Vec<usize> = self
            .tool_calls
            .iter()
            .enumerate()
            .filter_map(|(idx, state)| {
                (idx != slot && state.block_index.is_some() && !state.closed).then_some(idx)
            })
            .collect();
        for prev in open_slots {
            if !self.tool_calls[prev].arguments.is_empty()
                && crate::bridge_tools::parse_arguments(&self.tool_calls[prev].arguments).is_ok()
            {
                self.close_tool_slot(prev, events);
            }
        }
        if self.has_open_tool_block() {
            return;
        }
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.tool_calls[slot].block_index = Some(index);
        // 上游偶尔省略 id;合成一个稳定占位,否则客户端无法把结果配回调用。
        if self.tool_calls[slot].id.is_empty() {
            self.tool_calls[slot].id = format!("toolu_bridge_{slot}");
        }
        if !self.stream {
            return;
        }
        self.close_thinking_block(events);
        self.close_text_block(events);
        events.push(SseEvent {
            event: "content_block_start".into(),
            data: json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": "tool_use",
                    "id": self.tool_calls[slot].id,
                    "name": self.tool_calls[slot].name,
                    "input": {},
                },
            }),
        });
    }

    /// 把尚未发出的参数尾巴作为一次 `input_json_delta` 发出。
    fn flush_tool_arguments(&mut self, slot: usize, events: &mut Vec<SseEvent>) {
        if !self.stream {
            return;
        }
        let Some(index) = self.tool_calls[slot].block_index else {
            return;
        };
        let state = &mut self.tool_calls[slot];
        if state.emitted >= state.arguments.len() {
            return;
        }
        let pending = state.arguments[state.emitted..].to_string();
        state.emitted = state.arguments.len();
        events.push(input_json_delta_event(&pending, index));
    }

    /// 取得当前文本块索引;文本块已关闭(工具块开过)时另开一个新块。
    ///
    /// 直接丢弃工具之后的文字会让流式客户端看不到它们 —— 而这类交错在带旁白
    /// 的并行工具调用里很常见。
    fn open_thinking_block(&mut self, events: &mut Vec<SseEvent>) -> usize {
        if let Some(index) = self.thinking_block_index {
            return index;
        }
        self.close_text_block(events);
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.thinking_block_index = Some(index);
        events.push(thinking_block_start_event(index));
        index
    }

    fn close_thinking_block(&mut self, events: &mut Vec<SseEvent>) {
        let Some(index) = self.thinking_block_index else {
            return;
        };
        self.thinking_block_index = None;
        if self.stream {
            events.push(content_block_stop_event(index));
        }
    }

    fn open_text_block(&mut self, events: &mut Vec<SseEvent>) -> usize {
        self.close_thinking_block(events);
        if !self.text_block_closed {
            return self.text_block_index;
        }
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.text_block_index = index;
        self.text_block_closed = false;
        events.push(text_block_start_event(index));
        index
    }

    fn close_text_block(&mut self, events: &mut Vec<SseEvent>) {
        if self.text_block_closed {
            return;
        }
        self.text_block_closed = true;
        if self.stream {
            events.push(content_block_stop_event(self.text_block_index));
        }
    }

    /// 收尾补发:`self.thinking` / `self.text` 里在工具块开启期间暂存的尾巴。
    /// 调用点必须在工具块全部关闭**之后**,新开的块才不会与工具块交错。
    fn flush_unstreamed_thinking(&mut self, events: &mut Vec<SseEvent>) {
        if !self.stream || self.streamed_thinking_len >= self.thinking.len() {
            return;
        }
        let tail = self.thinking[self.streamed_thinking_len..].to_string();
        self.streamed_thinking_len = self.thinking.len();
        let index = self.open_thinking_block(events);
        events.push(thinking_delta_event(&tail, index));
    }

    fn flush_unstreamed_text(&mut self, events: &mut Vec<SseEvent>) {
        if !self.stream || self.streamed_len >= self.text.len() {
            return;
        }
        let tail = self.text[self.streamed_len..].to_string();
        self.streamed_len = self.text.len();
        let index = self.open_text_block(events);
        events.push(text_delta_event(&tail, index));
    }

    /// 按槽位顺序闭合已开工具块，并补发因避免交错而延后开启的并行工具块。
    fn close_tool_blocks(&mut self, events: &mut Vec<SseEvent>) {
        for slot in 0..self.tool_calls.len() {
            if !self.tool_calls[slot].seen || self.tool_calls[slot].name.is_empty() {
                continue;
            }
            if self.tool_calls[slot].block_index.is_some() {
                self.close_tool_slot(slot, events);
            }
        }
        for slot in 0..self.tool_calls.len() {
            if !self.tool_calls[slot].seen || self.tool_calls[slot].name.is_empty() {
                continue;
            }
            if self.tool_calls[slot].block_index.is_none() {
                self.open_tool_block(slot, events);
                self.close_tool_slot(slot, events);
            }
        }
    }

    fn collect_citations(&mut self, choice: Option<&Value>) {
        let Some(annotations) = choice
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("annotations"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for annotation in annotations {
            let cite = annotation.get("url_citation").unwrap_or(annotation);
            let Some(url) = cite.get("url").and_then(Value::as_str) else {
                continue;
            };
            if self.citations.iter().any(|(u, _)| u == url) {
                continue;
            }
            let title = cite
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            self.citations.push((url.to_string(), title.to_string()));
        }
    }

    fn complete(&mut self) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        for state in &self.tool_calls {
            if !state.seen {
                continue;
            }
            if state.name.is_empty() {
                return self.fail("upstream tool call is missing its name");
            }
            if let Err(detail) = crate::bridge_tools::parse_arguments(&state.arguments) {
                return self.fail(detail);
            }
        }
        self.finished = true;
        self.terminal = BridgeTerminal::Completed;
        if self.stop_reason == "end_turn"
            && self.tool_calls.iter().any(|call| !call.name.is_empty())
        {
            self.stop_reason = "tool_use";
        }
        let mut events = Vec::new();
        if !self.started {
            events.push(message_start_event(&self.message_id, &self.model));
            self.started = true;
        }
        if self.websearch && !self.citations.is_empty() {
            let mut lines = String::from("\n\n引用:\n");
            for (url, title) in &self.citations {
                if title.is_empty() {
                    lines.push_str(&format!("- {url}\n"));
                } else {
                    lines.push_str(&format!("- {title} — {url}\n"));
                }
            }
            self.text.push_str(&lines);
        }
        // 先关思考块和文本块再关工具块,最后才补发尾巴 —— 顺序反了会开出与工具块交错的块。
        self.close_thinking_block(&mut events);
        self.close_text_block(&mut events);
        self.close_tool_blocks(&mut events);
        self.flush_unstreamed_thinking(&mut events);
        self.close_thinking_block(&mut events);
        self.flush_unstreamed_text(&mut events);
        if self.next_block_index == 0 {
            self.open_text_block(&mut events);
        }
        self.close_text_block(&mut events);
        events.extend(message_stop_events_with_cache(
            self.stop_reason,
            self.input_tokens,
            self.output_tokens,
            self.cache_read_input_tokens,
        ));
        events
    }

    fn fail(&mut self, detail: impl Into<String>) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        let detail = detail.into();
        self.finished = true;
        self.terminal = BridgeTerminal::Failed(detail.clone());
        let mut events = Vec::new();
        if !self.started {
            events.extend(start_events(&self.message_id, &self.model));
            self.started = true;
        }
        events.push(error_event(&detail));
        events
    }

    fn handle_block(&mut self, block: &str) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        let Some(payload) = data_payload(block) else {
            return Vec::new();
        };
        if payload == "[DONE]" {
            return self.complete();
        }
        let Ok(chunk) = serde_json::from_str::<Value>(&payload) else {
            return self.fail("upstream emitted malformed chat JSON");
        };
        if chunk.get("error").is_some_and(|value| !value.is_null()) {
            return self.fail("upstream emitted chat stream error");
        }
        let mut events = Vec::new();
        if !self.started {
            if let Some(model) = chunk.get("model").and_then(Value::as_str) {
                self.model = model.to_string();
            }
            events.push(message_start_event(&self.message_id, &self.model));
            self.started = true;
        }
        let choice = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first());
        if self.websearch {
            self.collect_citations(choice);
        }
        if let Some(reasoning) = choice
            .and_then(|c| c.get("delta"))
            .and_then(|d| {
                d.get("reasoning_content")
                    .or_else(|| d.get("reasoning"))
                    .or_else(|| d.get("thinking"))
            })
            .and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            self.thinking.push_str(reasoning);
            if !self.has_open_tool_block() {
                let index = self.open_thinking_block(&mut events);
                self.streamed_thinking_len = self.thinking.len();
                events.push(thinking_delta_event(reasoning, index));
            }
        }
        if let Some(text) = choice
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(Value::as_str)
            && !text.is_empty()
        {
            self.output_tokens += 1;
            self.text.push_str(text);
            // 工具块还开着时不能插一个新文本块:Anthropic 的内容块必须先关后开,
            // 客户端按开闭配对解析。文字先攒着,收尾由 `flush_unstreamed_text` 在
            // 工具块关闭之后补发 —— 直接丢弃才会让这段文字彻底消失。
            if !self.has_open_tool_block() {
                let index = self.open_text_block(&mut events);
                self.streamed_len = self.text.len();
                events.push(text_delta_event(text, index));
            }
        }
        if let Err(detail) = self.handle_tool_call_deltas(choice, &mut events) {
            events.extend(self.fail(detail));
            return events;
        }
        if let Some(finish) = choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
        {
            self.stop_reason = if finish == "stop" && self.declared_stop_sequences {
                "stop_sequence"
            } else {
                map_openai_stop_reason(finish)
            };
        }
        if let Some(tokens) = chunk
            .get("usage")
            .and_then(|u| u.get("completion_tokens"))
            .and_then(Value::as_i64)
        {
            self.output_tokens = tokens;
        }
        if let Some(tokens) = chunk
            .get("usage")
            .and_then(|u| u.get("prompt_tokens"))
            .and_then(Value::as_i64)
        {
            self.input_tokens = tokens;
        }
        if let Some(cached) = chunk
            .pointer("/usage/prompt_tokens_details/cached_tokens")
            .or_else(|| chunk.pointer("/usage/prompt_cache_hit_tokens"))
            .and_then(Value::as_i64)
            .filter(|&value| value >= 0)
        {
            self.cache_read_input_tokens = Some(cached);
        }
        events
    }
}

impl SseBridge for OpenAiStreamBridge {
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
            for event in self.handle_block(&block) {
                if self.stream {
                    output.extend(event.to_bytes());
                }
            }
            output.extend(self.render_non_stream());
        }
        output
    }

    fn finish(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut output = Vec::new();
        if let Some(rest) = self.buffer.drain_rest() {
            for event in self.handle_block(&rest) {
                if self.stream {
                    output.extend(event.to_bytes());
                }
            }
            output.extend(self.render_non_stream());
        }
        // EOF without `[DONE]` is a truncated upstream response. Emit an
        // explicit error event instead of manufacturing a successful tail.
        for event in self.fail("upstream response stream ended before [DONE]") {
            if self.stream {
                output.extend(event.to_bytes());
            }
        }
        output.extend(self.render_non_stream());
        output
    }

    fn terminal(&self) -> BridgeTerminal {
        self.terminal.clone()
    }
}

// ---------------------------------------------------------------------------
// Responses 流式桥
// ---------------------------------------------------------------------------

/// 一次 Responses function_call 的累积状态。
///
/// Responses 用 `item_id` 关联 `output_item.added` 与后续的
/// `function_call_arguments.delta`,而回给客户端的工具调用 id 是 `call_id`
/// (客户端要用它把 tool_result 配回来),两者不能混用。
#[derive(Default)]
struct ResponsesToolCallState {
    item_id: String,
    output_index: Option<u64>,
    call_id: String,
    name: String,
    arguments: String,
    /// 允许发出的稳定前缀；闭合 JSON 的整个分片留给结束快照确认。
    ready_len: usize,
    progress: ToolJsonProgress,
    emitted: usize,
    block_index: Option<usize>,
    finalized: bool,
    closed: bool,
}

/// 只识别对象的词法闭合位置，逐字节扫描一次；JSON 合法性仍由 serde 校验。
#[derive(Default)]
struct ToolJsonProgress {
    depth: usize,
    started: bool,
    in_string: bool,
    escaped: bool,
    invalid: bool,
}

impl ToolJsonProgress {
    fn complete(&self) -> bool {
        self.started && self.depth == 0 && !self.in_string && !self.invalid
    }

    fn feed(&mut self, fragment: &str) {
        for byte in fragment.bytes() {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => {
                    self.invalid |= self.depth == 0;
                    self.in_string = true;
                }
                b'{' | b'[' => {
                    if self.depth == 0 {
                        self.invalid |= self.started || byte != b'{';
                        self.started = true;
                    }
                    self.depth += 1;
                }
                b'}' | b']' => {
                    if self.depth == 0 {
                        self.invalid = true;
                    } else {
                        self.depth -= 1;
                    }
                }
                b' ' | b'\t' | b'\n' | b'\r' => {}
                _ => self.invalid |= self.depth == 0,
            }
        }
    }
}

impl ResponsesToolCallState {
    fn append_arguments(&mut self, fragment: &str) -> Result<(), &'static str> {
        let was_complete = self.progress.complete();
        if was_complete
            && !fragment
                .bytes()
                .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return Err("Responses tool argument delta follows a complete JSON object");
        }
        self.arguments.push_str(fragment);
        self.progress.feed(fragment);
        if self.progress.complete() {
            if !was_complete {
                crate::bridge_tools::parse_arguments(&self.arguments)?;
            }
        } else {
            self.ready_len = self.arguments.len();
        }
        Ok(())
    }
}

/// 事件识别以 data JSON 里的 `type` 字段为准(比依赖 `event:` 行更稳)。
pub struct ResponsesStreamBridge {
    message_id: String,
    buffer: SseBlockBuffer,
    stream: bool,
    message_started: bool,
    finished: bool,
    terminal: BridgeTerminal,
    json_emitted: bool,
    model: String,
    text: String,
    thinking: String,
    thinking_block_index: Option<usize>,
    streamed_thinking_len: usize,
    input_tokens: i64,
    cache_read_input_tokens: Option<i64>,
    output_tokens: i64,
    stop_reason: &'static str,
    saw_current_message_text_delta: bool,
    /// websearch 透传模式:web_search_call 结果项合成 Anthropic 的
    /// `server_tool_use` + `web_search_tool_result` 块(content 允许空,结果以
    /// text+引用为主 —— 对齐 ccc 实测形状);文本块索引随之后移。
    websearch: bool,
    next_block_index: usize,
    /// 当前**开着**的文本块;为 None 表示已关闭(工具块开过)。之后再来的文本
    /// 另开一个新块补发,而不是丢掉 —— 丢弃会让流式客户端看不到工具之后的文字。
    text_block_index: Option<usize>,
    /// `self.text` 中已作为增量发出的字节数;收尾时补发剩余尾巴。
    streamed_len: usize,
    /// 按 `item_id` 累积的 function_call 状态。
    tool_calls: Vec<ResponsesToolCallState>,
}

impl ResponsesStreamBridge {
    /// `upstream_model`:message_start 的初始模型名(Responses 流早期事件常不带
    /// model,老实现恒显示 "unknown";response.created/completed 带 model 时仍覆盖)。
    pub fn new(message_id: String, upstream_model: String, websearch: bool) -> Self {
        Self {
            message_id,
            buffer: SseBlockBuffer::new(),
            stream: true,
            message_started: false,
            finished: false,
            terminal: BridgeTerminal::Pending,
            json_emitted: false,
            model: if upstream_model.is_empty() {
                "unknown".into()
            } else {
                upstream_model
            },
            text: String::new(),
            thinking: String::new(),
            thinking_block_index: None,
            streamed_thinking_len: 0,
            input_tokens: 0,
            cache_read_input_tokens: None,
            output_tokens: 0,
            stop_reason: "end_turn",
            saw_current_message_text_delta: false,
            websearch,
            next_block_index: 0,
            text_block_index: None,
            streamed_len: 0,
            tool_calls: Vec::new(),
        }
    }

    pub fn new_with_stream(
        message_id: String,
        upstream_model: String,
        websearch: bool,
        stream: bool,
    ) -> Self {
        let mut bridge = Self::new(message_id, upstream_model, websearch);
        bridge.stream = stream;
        bridge
    }

    fn render_non_stream(&mut self) -> Vec<u8> {
        if self.stream || self.json_emitted {
            return Vec::new();
        }
        // 同 chat 桥:terminal 未定型时不置位 json_emitted,否则完成时会渲染成空。
        let rendered = match &self.terminal {
            BridgeTerminal::Failed(detail) | BridgeTerminal::Incomplete(detail) => {
                canonical_json(&error_json(detail)).into_bytes()
            }
            BridgeTerminal::Completed => canonical_json(&json!({
                "id": self.message_id,
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": self.non_stream_content(),
                "stop_reason": self.stop_reason,
                "stop_sequence": null,
                "usage": anthropic_usage_json(
                    self.input_tokens,
                    self.output_tokens,
                    self.cache_read_input_tokens,
                ),
            }))
            .into_bytes(),
            BridgeTerminal::Pending => return Vec::new(),
        };
        self.json_emitted = true;
        rendered
    }

    fn fail(&mut self, detail: impl Into<String>) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        let detail = detail.into();
        self.finished = true;
        self.terminal = BridgeTerminal::Failed(detail.clone());
        let mut events = Vec::new();
        self.ensure_message_started(&mut events);
        events.push(error_event(&detail));
        events
    }

    fn ensure_message_started(&mut self, events: &mut Vec<SseEvent>) {
        if !self.message_started {
            events.push(message_start_event(&self.message_id, &self.model));
            self.message_started = true;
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
        events.push(thinking_block_start_event(index));
        index
    }

    fn close_thinking_block(&mut self, events: &mut Vec<SseEvent>) {
        let Some(index) = self.thinking_block_index else {
            return;
        };
        self.thinking_block_index = None;
        if self.stream {
            events.push(content_block_stop_event(index));
        }
    }

    fn open_text_block(&mut self, events: &mut Vec<SseEvent>) -> usize {
        self.close_thinking_block(events);
        if let Some(index) = self.text_block_index {
            return index;
        }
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

    fn has_open_tool_block(&self) -> bool {
        self.tool_calls
            .iter()
            .any(|call| call.block_index.is_some() && !call.closed)
    }

    fn emit_tool_block_start(&mut self, slot: usize, events: &mut Vec<SseEvent>) {
        if self.tool_calls[slot].block_index.is_some() {
            return;
        }
        self.close_thinking_block(events);
        self.close_text_block(events);
        let index = self.next_block_index;
        self.next_block_index += 1;
        self.tool_calls[slot].block_index = Some(index);
        if self.stream {
            events.push(SseEvent {
                event: "content_block_start".into(),
                data: json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "tool_use",
                        "id": self.tool_calls[slot].call_id,
                        "name": self.tool_calls[slot].name,
                        "input": {},
                    },
                }),
            });
        }
        self.flush_tool_arguments(slot, events);
    }

    fn close_tool_slot(&mut self, slot: usize, events: &mut Vec<SseEvent>) {
        self.flush_tool_arguments(slot, events);
        if let Some(index) = self.tool_calls[slot].block_index
            && !self.tool_calls[slot].closed
        {
            self.tool_calls[slot].closed = true;
            if self.stream {
                events.push(content_block_stop_event(index));
            }
        }
    }

    fn close_finalized_tool_blocks(&mut self, events: &mut Vec<SseEvent>) {
        for slot in 0..self.tool_calls.len() {
            if self.tool_calls[slot].block_index.is_some()
                && self.tool_calls[slot].finalized
                && !self.tool_calls[slot].closed
            {
                self.close_tool_slot(slot, events);
            }
        }
    }

    /// 当前打开的工具块已 finalized 且存在排队中的后续并行工具块时，先闭合当前块再按槽位顺序开启下一块。
    fn promote_queued_tool_blocks(&mut self, events: &mut Vec<SseEvent>) {
        let has_queued = self.tool_calls.iter().any(|c| c.block_index.is_none());
        if !has_queued {
            return;
        }
        self.close_finalized_tool_blocks(events);
        for slot in 0..self.tool_calls.len() {
            if self.has_open_tool_block() {
                break;
            }
            if self.tool_calls[slot].block_index.is_none() {
                self.emit_tool_block_start(slot, events);
                let more_queued = self.tool_calls[slot + 1..]
                    .iter()
                    .any(|c| c.block_index.is_none());
                if self.tool_calls[slot].finalized && more_queued {
                    self.close_tool_slot(slot, events);
                }
            }
        }
    }

    /// 收尾补发:`self.thinking` / `self.text` 里还没作为增量发出去的部分。
    /// 调用点必须在工具块关闭**之后**,新开的块才不会与仍开着的工具块交错。
    fn flush_unstreamed_thinking(&mut self, events: &mut Vec<SseEvent>) {
        if !self.stream || self.streamed_thinking_len >= self.thinking.len() {
            return;
        }
        let tail = self.thinking[self.streamed_thinking_len..].to_string();
        self.streamed_thinking_len = self.thinking.len();
        let index = self.open_thinking_block(events);
        events.push(thinking_delta_event(&tail, index));
    }

    fn flush_unstreamed_text(&mut self, events: &mut Vec<SseEvent>) {
        if !self.stream || self.streamed_len >= self.text.len() {
            return;
        }
        let tail = self.text[self.streamed_len..].to_string();
        self.streamed_len = self.text.len();
        let index = self.open_text_block(events);
        events.push(text_delta_event(&tail, index));
    }

    /// `response.output_item.added` / `.done`(function_call)→ 开 tool_use 块。
    /// 同一个 `item_id` 只开一次,所以 added 与 done 都能安全调用(非流式聚合的
    /// 上游只发 done)。同一时刻最多保持一个工具块处于打开态，避免并行调用块交错。
    fn open_function_call_block(
        &mut self,
        item: &Value,
        output_index: Option<u64>,
        finalized: bool,
        events: &mut Vec<SseEvent>,
    ) -> Result<(), &'static str> {
        for field in ["id", "call_id", "name"] {
            if item.get(field).is_some_and(|value| !value.is_string()) {
                return Err("invalid Responses tool call identity");
            }
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if name.is_empty() {
            return Err("upstream tool call is missing its name");
        }
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // 客户端用 call_id 把 tool_result 配回调用;上游省略时退到 item_id。
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|id| !id.is_empty())
            .or_else(|| (!item_id.is_empty()).then(|| item_id.clone()))
            .unwrap_or_else(|| format!("toolu_bridge_{}", self.tool_calls.len()));
        let mut matching = self
            .tool_calls
            .iter()
            .enumerate()
            .filter(|(_, state)| {
                (!item_id.is_empty() && state.item_id == item_id)
                    || (output_index.is_some() && state.output_index == output_index)
                    || item.get("call_id").and_then(Value::as_str) == Some(state.call_id.as_str())
            })
            .map(|(index, _)| index);
        let slot = matching.next();
        if matching.next().is_some() {
            return Err("conflicting Responses tool call identity");
        }
        if let Some(slot) = slot {
            let state = &self.tool_calls[slot];
            if state.name != name
                || item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id != state.call_id)
                || (!item_id.is_empty() && !state.item_id.is_empty() && item_id != state.item_id)
                || (output_index.is_some()
                    && state.output_index.is_some()
                    && output_index != state.output_index)
            {
                return Err("Responses tool identity changed after emission");
            }
            let state = &mut self.tool_calls[slot];
            if state.item_id.is_empty() {
                state.item_id = item_id;
            }
            if state.output_index.is_none() {
                state.output_index = output_index;
            }
            if finalized {
                let arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .ok_or("final Responses tool arguments must be a string")?;
                self.reconcile_function_arguments(slot, arguments, true, events)?;
                if self.tool_calls[slot].block_index.is_none() {
                    self.close_finalized_tool_blocks(events);
                    if !self.has_open_tool_block() {
                        self.emit_tool_block_start(slot, events);
                    }
                }
                self.promote_queued_tool_blocks(events);
            }
            return Ok(());
        }
        if self.tool_calls.len() >= 4096 {
            return Err("Responses tool call count exceeds limit");
        }
        if item
            .get("arguments")
            .is_some_and(|arguments| !arguments.is_string())
        {
            return Err("Responses tool arguments must be a string");
        }
        let arguments = item
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if finalized {
            crate::bridge_tools::parse_arguments(arguments)?;
        }
        self.close_finalized_tool_blocks(events);
        let mut state = ResponsesToolCallState {
            item_id,
            output_index,
            call_id,
            name,
            block_index: None,
            finalized,
            closed: false,
            ..Default::default()
        };
        state.append_arguments(arguments)?;
        if finalized {
            state.ready_len = state.arguments.len();
        }
        self.tool_calls.push(state);
        let slot = self.tool_calls.len() - 1;
        if !self.has_open_tool_block() {
            self.emit_tool_block_start(slot, events);
            self.promote_queued_tool_blocks(events);
        }
        Ok(())
    }

    fn function_call_slot(&self, object: &Value) -> Result<usize, &'static str> {
        if object
            .get("item_id")
            .is_some_and(|value| !value.is_string())
            || object
                .get("output_index")
                .is_some_and(|value| value.as_u64().is_none())
        {
            return Err("invalid Responses tool call identity");
        }
        let item_id = object
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let output_index = object.get("output_index").and_then(Value::as_u64);
        let slot = self
            .tool_calls
            .iter()
            .position(|state| {
                if !item_id.is_empty() {
                    state.item_id == item_id
                } else if output_index.is_some() {
                    state.output_index == output_index
                } else {
                    self.tool_calls.len() == 1
                }
            })
            .ok_or("Responses tool arguments have no unambiguous call identity")?;
        if let (Some(given), Some(expected)) = (output_index, self.tool_calls[slot].output_index)
            && given != expected
        {
            return Err("conflicting Responses tool call identity");
        }
        Ok(slot)
    }

    fn push_function_call_arguments(
        &mut self,
        object: &Value,
        events: &mut Vec<SseEvent>,
    ) -> Result<(), &'static str> {
        let fragment = object
            .get("delta")
            .and_then(Value::as_str)
            .ok_or("Responses tool argument delta must be a string")?;
        let slot = self.function_call_slot(object)?;
        if fragment.is_empty() {
            return Ok(());
        }
        if self.tool_calls[slot].finalized {
            return Err("Responses tool arguments changed after completion");
        }
        self.tool_calls[slot].append_arguments(fragment)?;
        self.flush_tool_arguments(slot, events);
        Ok(())
    }

    /// 快照可替换未发出的闭合尾部，但不能修改稳定前缀或已有对象字段。
    fn reconcile_function_arguments(
        &mut self,
        slot: usize,
        arguments: &str,
        commit: bool,
        events: &mut Vec<SseEvent>,
    ) -> Result<(), &'static str> {
        let complete = crate::bridge_tools::parse_arguments(arguments)?;
        let state = &mut self.tool_calls[slot];
        let previous = crate::bridge_tools::parse_arguments(&state.arguments).ok();
        if previous.as_ref() == Some(&complete) {
            // 仅空白或键顺序不同，保留原序列化，避免改变已发送的前缀。
        } else if arguments.starts_with(&state.arguments[..state.ready_len])
            && previous.as_ref().is_none_or(|value| {
                value.as_object().is_some_and(|object| {
                    object
                        .iter()
                        .all(|(key, value)| complete.get(key) == Some(value))
                })
            })
        {
            state.arguments = arguments.to_string();
        } else {
            return Err("final Responses tool arguments conflict with emitted deltas");
        }
        state.finalized = true;
        if commit {
            state.ready_len = state.arguments.len();
        }
        self.flush_tool_arguments(slot, events);
        Ok(())
    }

    /// 把尚未发出的参数尾巴作为一次 `input_json_delta` 发出。
    fn flush_tool_arguments(&mut self, slot: usize, events: &mut Vec<SseEvent>) {
        if !self.stream {
            return;
        }
        let Some(index) = self.tool_calls[slot].block_index else {
            return;
        };
        let state = &mut self.tool_calls[slot];
        if state.emitted >= state.ready_len {
            return;
        }
        let pending = state.arguments[state.emitted..state.ready_len].to_string();
        state.emitted = state.ready_len;
        events.push(input_json_delta_event(&pending, index));
    }

    /// 按槽位顺序关闭未闭合的工具块，并补发尚未开启的排队工具块。
    fn close_tool_blocks(&mut self, events: &mut Vec<SseEvent>) {
        for slot in 0..self.tool_calls.len() {
            if self.tool_calls[slot].block_index.is_some() {
                self.close_tool_slot(slot, events);
            }
        }
        for slot in 0..self.tool_calls.len() {
            if self.tool_calls[slot].block_index.is_none() {
                self.emit_tool_block_start(slot, events);
                self.close_tool_slot(slot, events);
            }
        }
    }

    /// 非流式 content 数组:文本块(若有)在前,工具块按发出顺序在后。
    fn non_stream_content(&self) -> Value {
        let mut content: Vec<Value> = Vec::new();
        if !self.thinking.is_empty() {
            content.push(json!({"type": "thinking", "thinking": self.thinking, "signature": ""}));
        }
        if !self.text.is_empty() {
            content.push(json!({"type": "text", "text": self.text}));
        }
        for state in &self.tool_calls {
            content.push(json!({
                "type": "tool_use",
                "id": state.call_id,
                "name": state.name,
                "input": crate::bridge_tools::parse_arguments(&state.arguments)
                    .expect("completed Responses tool arguments were validated"),
            }));
        }
        Value::Array(content)
    }

    /// websearch:`response.output_item.done`(web_search_call)→ 合成两个已完成块。
    /// 只在文本块尚未打开时合成(Responses 语义里搜索先于回答文本)。
    fn synthesize_search_blocks(&mut self, item: &Value, events: &mut Vec<SseEvent>) {
        if self.text_block_index.is_some() {
            return;
        }
        self.close_finalized_tool_blocks(events);
        if self.has_open_tool_block() {
            return;
        }
        self.close_thinking_block(events);
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("srvtoolu_bridge")
            .to_string();
        let input = item
            .get("action")
            .and_then(|a| a.get("query"))
            .and_then(Value::as_str)
            .map(|q| json!({"query": q}))
            .unwrap_or_else(|| json!({}));
        let tool_index = self.next_block_index;
        self.next_block_index += 1;
        events.push(SseEvent {
            event: "content_block_start".into(),
            data: json!({
                "type": "content_block_start",
                "index": tool_index,
                "content_block": {
                    "type": "server_tool_use",
                    "id": id,
                    "name": "web_search",
                    "input": input,
                },
            }),
        });
        events.push(SseEvent {
            event: "content_block_stop".into(),
            data: json!({"type": "content_block_stop", "index": tool_index}),
        });
        let result_index = self.next_block_index;
        self.next_block_index += 1;
        events.push(SseEvent {
            event: "content_block_start".into(),
            data: json!({
                "type": "content_block_start",
                "index": result_index,
                "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": id,
                    "content": [],
                },
            }),
        });
        events.push(SseEvent {
            event: "content_block_stop".into(),
            data: json!({"type": "content_block_stop", "index": result_index}),
        });
    }

    fn handle_block(&mut self, block: &str) -> Vec<SseEvent> {
        if self.finished {
            return Vec::new();
        }
        let Some(payload) = data_payload(block) else {
            return Vec::new();
        };
        if payload == "[DONE]" {
            return Vec::new();
        }
        let Ok(object) = serde_json::from_str::<Value>(&payload) else {
            return self.fail("upstream emitted malformed Responses JSON");
        };
        let mut events = Vec::new();
        match object.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.created" | "response.in_progress" => {
                if let Some(model) = object
                    .get("response")
                    .and_then(|r| r.get("model"))
                    .and_then(Value::as_str)
                {
                    self.model = model.to_string();
                }
                self.ensure_message_started(&mut events);
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = object.get("item").cloned().unwrap_or(Value::Null);
                let item_type = item
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if item_type == "function_call" {
                    self.ensure_message_started(&mut events);
                    if object
                        .get("output_index")
                        .is_some_and(|index| index.as_u64().is_none())
                    {
                        events.extend(self.fail("invalid Responses tool output index"));
                        return events;
                    }
                    if let Err(detail) = self.open_function_call_block(
                        &item,
                        object.get("output_index").and_then(Value::as_u64),
                        object.get("type").and_then(Value::as_str)
                            == Some("response.output_item.done"),
                        &mut events,
                    ) {
                        events.extend(self.fail(detail));
                    }
                } else if item_type == "message" {
                    if object.get("type").and_then(Value::as_str)
                        == Some("response.output_item.added")
                    {
                        self.saw_current_message_text_delta = false;
                    } else {
                        if !self.saw_current_message_text_delta
                            && let Some(parts) = item.get("content").and_then(Value::as_array)
                        {
                            let fallback_text: String = parts
                                .iter()
                                .filter(|part| {
                                    matches!(
                                        part.get("type").and_then(Value::as_str),
                                        Some("output_text" | "text")
                                    )
                                })
                                .filter_map(|part| part.get("text").and_then(Value::as_str))
                                .collect();
                            if !fallback_text.is_empty() {
                                self.ensure_message_started(&mut events);
                                self.text.push_str(&fallback_text);
                                self.close_finalized_tool_blocks(&mut events);
                                if !self.has_open_tool_block() {
                                    let index = self.open_text_block(&mut events);
                                    self.streamed_len = self.text.len();
                                    events.push(text_delta_event(&fallback_text, index));
                                }
                            }
                        }
                        self.saw_current_message_text_delta = false;
                    }
                } else if self.websearch
                    && item_type == "web_search_call"
                    && object.get("type").and_then(Value::as_str)
                        == Some("response.output_item.done")
                {
                    // 搜索块只在 done 时合成:added 阶段还没有 query 和结果。
                    self.ensure_message_started(&mut events);
                    self.synthesize_search_blocks(&item, &mut events);
                }
            }
            "response.function_call_arguments.delta" => {
                self.ensure_message_started(&mut events);
                if let Err(detail) = self.push_function_call_arguments(&object, &mut events) {
                    events.extend(self.fail(detail));
                }
            }
            "response.function_call_arguments.done" => {
                let result = self.function_call_slot(&object).and_then(|slot| {
                    let arguments = object
                        .get("arguments")
                        .and_then(Value::as_str)
                        .ok_or("final Responses tool arguments must be a string")?;
                    self.reconcile_function_arguments(slot, arguments, false, &mut events)
                });
                if let Err(detail) = result {
                    events.extend(self.fail(detail));
                }
            }
            "response.output_text.delta" => {
                let Some(delta) = object.get("delta").and_then(Value::as_str) else {
                    return Vec::new();
                };
                if delta.is_empty() {
                    return Vec::new();
                }
                self.ensure_message_started(&mut events);
                self.saw_current_message_text_delta = true;
                self.output_tokens += 1;
                self.text.push_str(delta);
                // 同上:工具块开着时先攒着,收尾在工具块关闭之后补发；已 finalized 的工具块可立即收束。
                self.close_finalized_tool_blocks(&mut events);
                if !self.has_open_tool_block() {
                    let index = self.open_text_block(&mut events);
                    self.streamed_len = self.text.len();
                    events.push(text_delta_event(delta, index));
                }
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                let event_type = object.get("type").and_then(Value::as_str).unwrap_or("");
                let response = object.get("response").unwrap_or(&object);
                let status = response.get("status").and_then(Value::as_str).unwrap_or(
                    if event_type == "response.incomplete" {
                        "incomplete"
                    } else {
                        "completed"
                    },
                );
                let incomplete_reason = response
                    .pointer("/incomplete_details/reason")
                    .or_else(|| response.pointer("/incompleteDetails/reason"))
                    .or_else(|| object.pointer("/incomplete_details/reason"))
                    .or_else(|| object.pointer("/incompleteDetails/reason"))
                    .and_then(Value::as_str);
                if status == "failed"
                    || (status == "incomplete" && incomplete_reason != Some("max_output_tokens"))
                {
                    let detail = if status == "incomplete" {
                        incomplete_reason
                            .map(|reason| {
                                if event_type == "response.incomplete" {
                                    format!("upstream emitted response.incomplete ({reason})")
                                } else {
                                    format!("upstream response incomplete ({reason})")
                                }
                            })
                            .unwrap_or_else(|| "upstream response incomplete".into())
                    } else {
                        "upstream response failed".into()
                    };
                    return self.fail(detail);
                }
                self.ensure_message_started(&mut events);
                if let Some(output) = response.get("output").and_then(Value::as_array) {
                    for (index, item) in output.iter().enumerate() {
                        if item.get("type").and_then(Value::as_str) == Some("function_call")
                            && let Err(detail) = self.open_function_call_block(
                                item,
                                Some(index as u64),
                                true,
                                &mut events,
                            )
                        {
                            events.extend(self.fail(detail));
                            return events;
                        }
                    }
                }
                for call in &self.tool_calls {
                    if let Err(detail) = crate::bridge_tools::parse_arguments(&call.arguments) {
                        events.extend(self.fail(detail));
                        return events;
                    }
                }
                for slot in 0..self.tool_calls.len() {
                    self.tool_calls[slot].ready_len = self.tool_calls[slot].arguments.len();
                    self.tool_calls[slot].finalized = true;
                    self.flush_tool_arguments(slot, &mut events);
                }
                if let Some(model) = response.get("model").and_then(Value::as_str) {
                    self.model = model.to_string();
                }
                if let Some(tokens) = response
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_i64)
                {
                    self.output_tokens = tokens;
                }
                if let Some(tokens) = response
                    .pointer("/usage/input_tokens")
                    .and_then(Value::as_i64)
                {
                    self.input_tokens = tokens;
                }
                if let Some(cached) = response
                    .pointer("/usage/input_tokens_details/cached_tokens")
                    .or_else(|| response.pointer("/usage/prompt_cache_hit_tokens"))
                    .and_then(Value::as_i64)
                    .filter(|&value| value >= 0)
                {
                    self.cache_read_input_tokens = Some(cached);
                }
                self.stop_reason = if status == "incomplete" {
                    if incomplete_reason == Some("max_output_tokens") {
                        "max_tokens"
                    } else {
                        "end_turn"
                    }
                } else if !self.tool_calls.is_empty() {
                    // 模型请求调用工具时 Anthropic 的终止原因是 tool_use;回 end_turn
                    // 会让客户端以为轮次结束,不去执行工具。
                    "tool_use"
                } else {
                    "end_turn"
                };
                self.ensure_message_started(&mut events);
                if !self.finished {
                    // 先关思考块和文本块再关工具块,最后才补发尾巴 —— 顺序反了会开出与
                    // 工具块交错的块。
                    self.close_thinking_block(&mut events);
                    self.close_text_block(&mut events);
                    self.close_tool_blocks(&mut events);
                    self.flush_unstreamed_thinking(&mut events);
                    self.close_thinking_block(&mut events);
                    self.flush_unstreamed_text(&mut events);
                    // 一个块都没有时才补一个空文本块(客户端总要收到至少一个 content_block)。
                    if self.next_block_index == 0 {
                        self.open_text_block(&mut events);
                    }
                    self.close_text_block(&mut events);
                    events.extend(message_stop_events_with_cache(
                        self.stop_reason,
                        self.input_tokens,
                        self.output_tokens,
                        self.cache_read_input_tokens,
                    ));
                    self.finished = true;
                    self.terminal = BridgeTerminal::Completed;
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = object.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.ensure_message_started(&mut events);
                    self.thinking.push_str(delta);
                    self.close_finalized_tool_blocks(&mut events);
                    if !self.has_open_tool_block() {
                        let index = self.open_thinking_block(&mut events);
                        self.streamed_thinking_len = self.thinking.len();
                        events.push(thinking_delta_event(delta, index));
                    }
                }
            }
            "response.failed" | "error" => {
                events.extend(self.fail("upstream emitted response.failed"));
            }
            _ => {}
        }
        events
    }
}

impl SseBridge for ResponsesStreamBridge {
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
            for event in self.handle_block(&block) {
                if self.stream {
                    output.extend(event.to_bytes());
                }
            }
            output.extend(self.render_non_stream());
        }
        output
    }

    /// 上游没发 completed(连接中断等)时兜底补齐结束事件,客户端不至于挂流。
    fn finish(&mut self) -> Vec<u8> {
        if self.finished {
            return Vec::new();
        }
        let mut output = Vec::new();
        if let Some(rest) = self.buffer.drain_rest() {
            for event in self.handle_block(&rest) {
                if self.stream {
                    output.extend(event.to_bytes());
                }
            }
            output.extend(self.render_non_stream());
        }
        let events = self.fail("upstream response stream ended before response.completed");
        for event in events {
            if self.stream {
                output.extend(event.to_bytes());
            }
        }
        output.extend(self.render_non_stream());
        output
    }

    fn terminal(&self) -> BridgeTerminal {
        self.terminal.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(value: Value) -> RoutingRequest {
        RoutingRequest::from_value(&value).unwrap()
    }

    fn parse_events(bytes: &[u8]) -> Vec<(String, Value)> {
        String::from_utf8_lossy(bytes)
            .split("\n\n")
            .filter(|b| !b.trim().is_empty())
            .map(|block| {
                let mut event = String::new();
                let mut data = Value::Null;
                for line in block.lines() {
                    if let Some(rest) = line.strip_prefix("event: ") {
                        event = rest.to_string();
                    } else if let Some(rest) = line.strip_prefix("data: ") {
                        data = serde_json::from_str(rest).unwrap();
                    }
                }
                (event, data)
            })
            .collect()
    }

    #[test]
    fn chat_request_body_shape() {
        let req = request(json!({
            "model": "gpt-5.4(high)",
            "system": [{"type": "text", "text": "sys"}],
            "messages": [
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": [{"type": "text", "text": "hi"}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": "result"}]}
                ]}
            ],
            "max_tokens": 1024,
            "temperature": 0.5,
            "stop_sequences": ["</block>", "</severity>", "a", "b", "c", ""],
        }));
        let body = make_openai_chat_body(&req, "gpt-upstream", None, false);
        assert_eq!(body["model"], "gpt-upstream");
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["max_tokens"], json!(1024));
        assert_eq!(body["reasoning_effort"], json!("high")); // 模型名后缀解析
        // stop_sequences → stop:剔空串、限前 4 条(分类器 stage-1 截停的关键)。
        assert_eq!(body["stop"], json!(["</block>", "</severity>", "a", "b"]));
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4); // system + 3
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[3]["content"], "result"); // tool_result 压平

        // 未声明 stop_sequences 时不产 stop 键。
        let plain = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "x"}],
        }));
        let body = make_openai_chat_body(&plain, "up", None, false);
        assert!(body.get("stop").is_none());
    }

    #[test]
    fn chat_request_maps_client_tools_and_tool_turns() {
        let req = request(json!({
            "model": "m",
            "system": "sys",
            "messages": [
                {"role": "user", "content": "读一下 Cargo.toml"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "好"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Read",
                     "input": {"path": "Cargo.toml"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1",
                     "content": [{"type": "text", "text": "[package]"}]},
                    {"type": "text", "text": "继续"}
                ]}
            ],
            "tools": [
                {"name": "Read", "description": "读文件",
                 "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}},
                {"name": "Custom", "type": "custom", "input_schema": {"type": "object"}},
                {"name": "web_search", "type": "web_search_20250305"}
            ],
            "tool_choice": {"type": "auto"},
        }));
        let body = make_openai_chat_body(&req, "up", None, false);

        // 客户端工具(含显式 `type:"custom"`)映射成 function;服务端 web_search
        // 由上游执行,不能当 function 声明。
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "Read");
        assert_eq!(tools[0]["function"]["description"], "读文件");
        assert_eq!(
            tools[0]["function"]["parameters"]["properties"]["path"]["type"],
            "string"
        );
        assert_eq!(tools[1]["function"]["name"], "Custom");
        assert_eq!(body["tool_choice"], json!("auto"));

        let messages = body["messages"].as_array().unwrap();
        // system + user + assistant(text + tool_calls) + tool + user(剩余文本)
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "好");
        let calls = messages[2]["tool_calls"].as_array().unwrap();
        assert_eq!(calls[0]["id"], "toolu_1");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "Read");
        // OpenAI 的 arguments 是 JSON 文本,不是对象。
        assert_eq!(
            calls[0]["function"]["arguments"],
            json!(r#"{"path":"Cargo.toml"}"#)
        );
        // tool_result 成为独立的 tool 消息,且排在触发它的 assistant 之后。
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "toolu_1");
        assert_eq!(messages[3]["content"], "[package]");
        // 同一条 Anthropic 消息里剩下的文本另起一条 user 消息。
        assert_eq!(messages[4]["role"], "user");
        assert_eq!(messages[4]["content"], "继续");
    }

    #[test]
    fn assistant_tool_call_only_message_keeps_null_content() {
        let req = request(json!({
            "model": "m",
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Read", "input": {}}
            ]}],
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        }));
        let body = make_openai_chat_body(&req, "up", None, false);
        let messages = body["messages"].as_array().unwrap();
        // 末尾未闭合的 assistant tool_use 会自动补齐合成 tool 消息，避免 OpenAI 400。
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["content"], Value::Null);
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            json!("{}")
        );
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "t1");
    }

    #[test]
    fn tool_choice_maps_to_each_protocol_shape() {
        let with_choice = |choice: Value| {
            request(json!({
                "model": "m",
                "messages": [{"role": "user", "content": "x"}],
                "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
                "tool_choice": choice,
            }))
        };
        assert_eq!(
            make_openai_chat_body(&with_choice(json!({"type": "any"})), "up", None, false)["tool_choice"],
            json!("required")
        );
        assert_eq!(
            make_openai_chat_body(&with_choice(json!({"type": "none"})), "up", None, false)["tool_choice"],
            json!("none")
        );
        assert_eq!(
            make_openai_chat_body(
                &with_choice(json!({"type": "tool", "name": "Read"})),
                "up",
                None,
                false
            )["tool_choice"],
            json!({"type": "function", "function": {"name": "Read"}})
        );
        // Responses 的具名选择是扁平形状,没有 function 包装。
        assert_eq!(
            make_responses_body(
                &with_choice(json!({"type": "tool", "name": "Read"})),
                "up",
                None,
                false
            )["tool_choice"],
            json!({"type": "function", "name": "Read"})
        );
    }

    #[test]
    fn chat_request_maps_base64_image_to_data_url() {
        let req = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "这是什么"},
                {"type": "image",
                 "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}],
        }));
        let body = make_openai_chat_body(&req, "up", None, false);
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0], json!({"type": "text", "text": "这是什么"}));
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn responses_request_maps_tool_turns_as_top_level_items() {
        let req = request(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "text", "text": "先读文件"},
                    {"type": "tool_use", "id": "call_1", "name": "Read", "input": {"path": "a"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "内容"}
                ]}
            ],
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        }));
        let body = make_responses_body(&req, "up", None, false);
        // Responses 工具定义是扁平的。
        assert_eq!(
            body["tools"],
            json!([{"type": "function", "name": "Read", "parameters": {"type": "object"}, "strict": false}])
        );
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        // 解释文本先入列,再是 function_call —— 顺序反了模型会看错因果。
        assert_eq!(input[0]["content"][0]["type"], "output_text");
        assert_eq!(input[0]["content"][0]["text"], "先读文件");
        assert_eq!(
            input[1],
            json!({"type": "function_call", "call_id": "call_1", "name": "Read",
                   "arguments": r#"{"path":"a"}"#})
        );
        assert_eq!(
            input[2],
            json!({"type": "function_call_output", "call_id": "call_1", "output": "内容"})
        );
    }

    #[test]
    fn responses_request_body_shape() {
        let req = request(json!({
            "model": "codex-x",
            "system": "sys",
            "messages": [
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": "a1"},
            ],
            "max_tokens": 64,
        }));
        let body = make_responses_body(&req, "codex-up", Some(ReasoningEffort::Max), false);
        assert_eq!(body["model"], "codex-up");
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["max_output_tokens"], json!(64));
        assert_eq!(body["reasoning"], json!({"effort": "max"}));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert!(body.get("messages").is_none());
    }

    #[test]
    fn translation_checker_rejects_lossy_anthropic_shapes() {
        let plain = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
        }));
        assert!(check_anthropic_to_openai_chat(&plain, false).is_ok());
        assert!(check_anthropic_to_openai_responses(&plain, false).is_ok());

        // 工具轮次现在有完整映射,不再是拒绝面。
        let tool_turn = request(json!({
            "model": "m",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "Read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "result"}
                ]}
            ],
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        }));
        assert!(check_anthropic_to_openai_chat(&tool_turn, false).is_ok());
        assert!(check_anthropic_to_openai_responses(&tool_turn, false).is_ok());

        // thinking 只是不回放历史推理,对话仍成立 → 放行。
        let thinking = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "enabled", "budget_tokens": 1024},
        }));
        assert!(check_anthropic_to_openai_responses(&thinking, false).is_ok());

        // output_config 是复合对象:`effort` 只是推理强度(Claude Code 默认就带),
        // 整块拒绝会把「入口协议不同」误报成「没有可用 Provider」。
        let effort_only = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
            "output_config": {"effort": "high"},
        }));
        assert!(check_anthropic_to_openai_chat(&effort_only, false).is_ok());
        assert!(check_anthropic_to_openai_responses(&effort_only, false).is_ok());
        assert_eq!(
            output_config_effort(&effort_only),
            Some(ReasoningEffort::High)
        );

        // 结构化输出有目标协议表达 → 放行,并由构造器原样前送 schema。
        let structured = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
            "output_config": {"format": {"type": "json_schema", "schema": {"type": "object"}}},
        }));
        assert!(check_anthropic_to_openai_chat(&structured, false).is_ok());
        let schema = json!({"type": "object"});
        assert_eq!(
            make_openai_chat_body(&structured, "up", None, false)["response_format"],
            json!({"type": "json_schema",
                   "json_schema": {"name": "response", "schema": schema}})
        );
        assert_eq!(
            make_responses_body(&structured, "up", None, false)["text"],
            json!({"format": {"type": "json_schema", "name": "response", "schema": schema}})
        );

        // 没有目标表达的子字段必须报出字段路径,不能被笼统的 output_config 吞掉。
        let unknown = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
            "output_config": {"verbosity": "low"},
        }));
        assert!(
            check_anthropic_to_openai_chat(&unknown, false)
                .unwrap_err()
                .to_string()
                .contains("output_config.verbosity")
        );

        // 未知格式类型不能悄悄退化成自由文本。
        let bad_format = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
            "output_config": {"format": {"type": "regex"}},
        }));
        assert!(
            check_anthropic_to_openai_chat(&bad_format, false)
                .unwrap_err()
                .to_string()
                .contains("output_config.format.type")
        );

        // 服务端工具在非 websearch 模式下无处承接 → 拒绝,不静默丢掉。
        let server_tool = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
            "tools": [{"name": "web_search", "type": "web_search_20250305"}],
        }));
        assert!(
            check_anthropic_to_openai_chat(&server_tool, false)
                .unwrap_err()
                .to_string()
                .contains("web_search_20250305")
        );
        assert!(check_anthropic_to_openai_chat(&server_tool, true).is_ok());

        // 模型必须看到的输入块(document)丢了会让回答基于残缺上下文 → 拒绝。
        let document = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "base64", "data": "AAAA"}}
            ]}],
        }));
        assert!(
            check_anthropic_to_openai_chat(&document, false)
                .unwrap_err()
                .to_string()
                .contains("document")
        );

        let stop_sequences = request(json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hello"}],
            "stop_sequences": ["STOP"],
        }));
        assert!(check_anthropic_to_openai_chat(&stop_sequences, false).is_ok());
        assert!(
            check_anthropic_to_openai_responses(&stop_sequences, false)
                .unwrap_err()
                .to_string()
                .contains("stop_sequences")
        );
    }

    #[test]
    fn openai_stream_bridged_incrementally_across_split_chunks() {
        let mut bridge =
            OpenAiStreamBridge::new("msg_oai_TEST".into(), String::new(), false, false);
        // 一个事件被拆成两次 feed(跨 chunk 拼装)。
        let part1 = b"data: {\"model\":\"m1\",\"choices\":[{\"delta\":{\"content\":\"He";
        let part2 = b"llo\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}\n\n";
        let out1 = bridge.feed(part1);
        assert!(out1.is_empty()); // 未见 \n\n,不输出
        let events = parse_events(&bridge.feed(part2));
        // message_start + content_block_start + 两个 delta
        assert_eq!(events[0].0, "message_start");
        assert_eq!(events[0].1["message"]["model"], "m1");
        assert_eq!(events[1].0, "content_block_start");
        assert_eq!(events[2].1["delta"]["text"], "Hello");
        assert_eq!(events[3].1["delta"]["text"], " world");

        let tail = bridge.feed(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"completion_tokens\":42}}\n\ndata: [DONE]\n\n",
        );
        let done = parse_events(&tail);
        assert_eq!(done[0].0, "content_block_stop");
        assert_eq!(done[1].1["delta"]["stop_reason"], "max_tokens");
        assert_eq!(done[1].1["usage"]["output_tokens"], json!(42));
        assert_eq!(done[2].0, "message_stop");
        assert!(bridge.finish().is_empty());
    }

    /// 上游的输入用量只在流末尾才到,`message_start` 早已发出;收尾事件必须带上它,
    /// 否则客户端方言桥(以及双桥的第二跳)只能读到 0。
    #[test]
    fn stream_bridge_reports_input_tokens_on_message_delta() {
        let mut bridge = OpenAiStreamBridge::new("msg_u".into(), String::new(), false, false);
        let tail = bridge.feed(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":37,\"completion_tokens\":5}}\n\ndata: [DONE]\n\n",
        );
        let done = parse_events(&tail);
        assert_eq!(done.last().unwrap().0, "message_stop");
        let delta = done
            .iter()
            .find(|(event, _)| event == "message_delta")
            .expect("message_delta");
        assert_eq!(delta.1["usage"]["input_tokens"], json!(37));
        assert_eq!(delta.1["usage"]["output_tokens"], json!(5));

        let mut responses = ResponsesStreamBridge::new("msg_r".into(), String::new(), false);
        let tail = responses.feed(
            b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":41,\"output_tokens\":9}}}\n\n",
        );
        let done = parse_events(&tail);
        let delta = done
            .iter()
            .find(|(event, _)| event == "message_delta")
            .expect("message_delta");
        assert_eq!(delta.1["usage"]["input_tokens"], json!(41));
        assert_eq!(delta.1["usage"]["output_tokens"], json!(9));
    }

    /// 工具调用之后的文本必须照样发给客户端。旧行为是把它们只留在非流式响应体里,
    /// 流式客户端看不到模型在工具之后写的任何话。
    ///
    /// 但也不能为此插出一个交错的块:工具块还开着时先攒着,收尾在它关闭之后补发。
    #[test]
    fn chat_bridge_streams_text_after_tool_calls() {
        let mut bridge = OpenAiStreamBridge::new("msg_ta".into(), "up".into(), false, false);
        let mut chunk =
            |body: &str| parse_events(&bridge.feed(format!("data: {body}\n\n").as_bytes()));

        let opening = chunk(r#"{"choices":[{"delta":{"content":"先读"}}]}"#);
        assert_eq!(opening[2].1["delta"]["text"], "先读");

        let start = chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"Read","arguments":"{}"}}]}}]}"#,
        );
        assert_eq!(start[0].1["index"], json!(0)); // 关文本块(索引 0)
        assert_eq!(start[1].1["index"], json!(1)); // 开工具块

        // 工具块还开着:此刻不能开新文本块(内容块必须先关后开),文字先攒着。
        let after = chunk(r#"{"choices":[{"delta":{"content":"再写"}}]}"#);
        assert!(after.is_empty(), "工具块开着时不得插出新块: {after:?}");

        let done = parse_events(&bridge.feed(b"data: [DONE]\n\n"));
        let shape: Vec<(String, Value)> = done
            .iter()
            .map(|(event, data)| (event.clone(), data["index"].clone()))
            .collect();
        // 先关工具块,再补发新文本块 —— 顺序不会交错。
        assert_eq!(shape[0], ("content_block_stop".into(), json!(1)));
        assert_eq!(shape[1], ("content_block_start".into(), json!(2)));
        assert_eq!(shape[2], ("content_block_delta".into(), json!(2)));
        assert_eq!(done[2].1["delta"]["text"], "再写");
        assert_eq!(shape[3], ("content_block_stop".into(), json!(2)));
        assert_eq!(done.last().unwrap().0, "message_stop");

        // 非流式聚合里两段文字都在,顺序与增量一致。
        let mut aggregated =
            OpenAiStreamBridge::new_with_stream("msg_agg".into(), "up".into(), false, false, false);
        let out = aggregated.feed(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"Read\",\"arguments\":\"{}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"B\"},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
        );
        let body: Value = serde_json::from_slice(&out).unwrap();
        let content = body["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "AB");
        assert_eq!(content[1]["type"], "tool_use");
    }

    #[test]
    fn chat_bridge_maps_tool_calls_to_tool_use_blocks() {
        let mut bridge = OpenAiStreamBridge::new("msg_tc".into(), "up".into(), false, false);
        let mut chunk =
            |body: &str| parse_events(&bridge.feed(format!("data: {body}\n\n").as_bytes()));

        let opening = chunk(r#"{"choices":[{"delta":{"content":"我来读"}}]}"#);
        assert_eq!(opening[0].0, "message_start");
        assert_eq!(opening[1].0, "content_block_start");
        assert_eq!(opening[2].1["delta"]["text"], "我来读");

        // 首个工具增量带 id/name:先关文本块,再开 index 1 的 tool_use 块。
        let start = chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"Read","arguments":""}}]}}]}"#,
        );
        assert_eq!(start[0].0, "content_block_stop");
        assert_eq!(start[0].1["index"], json!(0));
        assert_eq!(start[1].0, "content_block_start");
        assert_eq!(start[1].1["index"], json!(1));
        assert_eq!(start[1].1["content_block"]["type"], "tool_use");
        assert_eq!(start[1].1["content_block"]["id"], "call_a");
        assert_eq!(start[1].1["content_block"]["name"], "Read");

        // 后续增量只带 arguments 片段,逐片转成 input_json_delta。
        let first = chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\""}}]}}]}"#,
        );
        assert_eq!(first[0].0, "content_block_delta");
        assert_eq!(first[0].1["index"], json!(1));
        assert_eq!(first[0].1["delta"]["type"], "input_json_delta");
        assert_eq!(first[0].1["delta"]["partial_json"], "{\"path\"");
        let second = chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"a\"}"}}]}}]}"#,
        );
        assert_eq!(second[0].1["delta"]["partial_json"], ":\"a\"}");

        assert!(chunk(r#"{"choices":[{"finish_reason":"tool_calls"}]}"#).is_empty());

        let done = parse_events(&bridge.feed(b"data: [DONE]\n\n"));
        // 文本块已经关过,收尾只关工具块。
        assert_eq!(done[0].0, "content_block_stop");
        assert_eq!(done[0].1["index"], json!(1));
        assert_eq!(done[1].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(done[2].0, "message_stop");
    }

    #[test]
    fn chat_bridge_non_stream_emits_tool_use_content() {
        let mut bridge =
            OpenAiStreamBridge::new_with_stream("msg_ns".into(), "up".into(), false, false, false);
        let mut out = Vec::new();
        for body in [
            r#"{"choices":[{"delta":{"content":"读文件"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"Read","arguments":"{\"path\":\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"finish_reason":"tool_calls"}]}"#,
        ] {
            out.extend(bridge.feed(format!("data: {body}\n\n").as_bytes()));
        }
        out.extend(bridge.feed(b"data: [DONE]\n\n"));
        let body: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            body["content"][0],
            json!({"type": "text", "text": "读文件"})
        );
        assert_eq!(body["content"][1]["type"], "tool_use");
        assert_eq!(body["content"][1]["id"], "call_a");
        assert_eq!(body["content"][1]["name"], "Read");
        assert_eq!(body["content"][1]["input"], json!({"path": "a"}));
        assert_eq!(body["stop_reason"], "tool_use");
    }

    #[test]
    fn chat_bridge_rejects_truncated_parallel_arguments() {
        let mut bridge =
            OpenAiStreamBridge::new_with_stream("msg_p".into(), "up".into(), false, false, false);
        let mut out = Vec::new();
        for body in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"Read","arguments":"{\"path\":\"a\"}"}},{"index":1,"id":"c1","function":{"name":"Grep","arguments":"{\"q\":"}}]}}]}"#,
            r#"{"choices":[{"finish_reason":"tool_calls"}]}"#,
        ] {
            out.extend(bridge.feed(format!("data: {body}\n\n").as_bytes()));
        }
        out.extend(bridge.feed(b"data: [DONE]\n\n"));
        let body: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(body["type"], "error");
        assert!(matches!(bridge.terminal(), BridgeTerminal::Failed(_)));
    }

    #[test]
    fn openai_stream_empty_body_is_reported_as_error() {
        let mut bridge = OpenAiStreamBridge::new("msg_oai_E".into(), String::new(), false, false);
        let events = parse_events(&bridge.finish());
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(names, vec!["message_start", "content_block_start", "error"]);
        assert_eq!(events[0].1["message"]["model"], "unknown");
    }

    #[test]
    fn responses_stream_full_cycle() {
        let mut bridge = ResponsesStreamBridge::new("msg_oai_R".into(), "seed-model".into(), false);
        let mut all = Vec::new();
        all.extend(bridge.feed(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"codex-9\"}}\n\n",
        ));
        all.extend(
            bridge.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n"),
        );
        all.extend(bridge.feed(
            b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"output_tokens\":7}}}\n\n",
        ));
        all.extend(bridge.finish());
        let events = parse_events(&all);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(events[0].1["message"]["model"], "codex-9");
        assert_eq!(events[4].1["usage"]["output_tokens"], json!(7));
        // completed 之后 finish 不重复补尾。
    }

    #[test]
    fn responses_incomplete_maps_max_tokens_and_dropped_stream_gets_fallback_tail() {
        let mut bridge = ResponsesStreamBridge::new("m".into(), "seed-model".into(), false);
        bridge.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n");
        let events = parse_events(
            &bridge.feed(b"data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n"),
        );
        let delta = events.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(delta.1["delta"]["stop_reason"], "max_tokens");
        assert!(events.iter().any(|(e, _)| e == "message_stop"));
        assert_eq!(bridge.terminal(), BridgeTerminal::Completed);

        // response.done 同样视为正常完成；非 max_output_tokens 的 incomplete 仍报错。
        let mut done_bridge =
            ResponsesStreamBridge::new("m_done".into(), "seed-model".into(), false);
        done_bridge.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n");
        let done_events = parse_events(
            &done_bridge.feed(b"data: {\"type\":\"response.done\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}}\n\n"),
        );
        assert!(done_events.iter().any(|(e, _)| e == "message_stop"));
        assert_eq!(done_bridge.terminal(), BridgeTerminal::Completed);

        let mut filtered = ResponsesStreamBridge::new("m_cf".into(), "seed-model".into(), false);
        let cf_events = parse_events(
            &filtered.feed(b"data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"}}}\n\n"),
        );
        assert!(cf_events.iter().any(|(e, _)| e == "error"));

        // Chat stream `"error": null` 不得误判为流错误。
        let mut chat = OpenAiStreamBridge::new("m_null".into(), "seed".into(), false, false);
        let chat_events = parse_events(
            &chat.feed(b"data: {\"error\":null,\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
        );
        assert!(chat_events.iter().any(|(e, _)| e == "message_stop"));

        // 上游中断没发 completed:finish 兜底补齐。
        let mut dropped = ResponsesStreamBridge::new("m2".into(), String::new(), false);
        dropped.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n");
        let tail = parse_events(&dropped.finish());
        let names: Vec<&str> = tail.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(names, vec!["error"]);
    }

    #[test]
    fn stop_mapping_and_seed_model() {
        // 声明过 stop_sequences:finish_reason=stop 回映射 stop_sequence;
        // 上游 chunk 不带 model 时 message_start 用构造种子而非 "unknown"。
        let mut bridge = OpenAiStreamBridge::new("m".into(), "qwen-up".into(), true, false);
        let first = parse_events(&bridge.feed(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"<block>false</block>\"},\"finish_reason\":null}]}\n\n",
        ));
        assert_eq!(first[0].1["message"]["model"], "qwen-up");
        let tail = parse_events(&bridge.feed(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ));
        let delta = tail.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(delta.1["delta"]["stop_reason"], "stop_sequence");

        // 未声明 stop:finish_reason=stop 维持 end_turn。
        let mut plain = OpenAiStreamBridge::new("m2".into(), String::new(), false, false);
        let tail = parse_events(&plain.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"));
        let delta = tail.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(delta.1["delta"]["stop_reason"], "end_turn");

        // responses 桥:流内始终不带 model → 种子模型生效(修 "unknown" 展示)。
        let mut responses = ResponsesStreamBridge::new("m3".into(), "qwen-up".into(), false);
        let out = parse_events(
            &responses.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n"),
        );
        assert_eq!(out[0].1["message"]["model"], "qwen-up");
    }

    #[test]
    fn websearch_request_injection() {
        let req = request(json!({
            "model": "gpt-5.6-luna",
            "messages": [{"role": "user", "content": "Perform a web search for the query: x"}],
            "tools": [{"name": "web_search", "type": "web_search_20250305"}],
            "tool_choice": {"type": "tool", "name": "web_search"},
        }));
        // chat:注入 web_search_options(Anthropic 工具声明不透传——chat 桥本就不带 tools)。
        let body = make_openai_chat_body(&req, "up", None, true);
        assert_eq!(body["web_search_options"], json!({}));
        assert!(body.get("tools").is_none());
        // responses:注入内建 web_search 工具。
        let body = make_responses_body(&req, "up", None, true);
        assert_eq!(body["tools"], json!([{"type": "web_search"}]));
        // 非搜索模式两者都不注入。
        assert!(
            make_openai_chat_body(&req, "up", None, false)
                .get("web_search_options")
                .is_none()
        );
        assert!(
            make_responses_body(&req, "up", None, false)
                .get("tools")
                .is_none()
        );
    }

    #[test]
    fn chat_bridge_websearch_appends_citation_annotations() {
        let mut bridge = OpenAiStreamBridge::new("m".into(), "up".into(), false, true);
        let mut all = Vec::new();
        all.extend(bridge.feed(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"Tokio 1.49 released.\",\"annotations\":[{\"type\":\"url_citation\",\"url_citation\":{\"url\":\"https://github.com/tokio-rs/tokio\",\"title\":\"tokio releases\"}}]}}]}\n\n",
        ));
        all.extend(bridge.feed(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ));
        all.extend(bridge.finish());
        let text: String = parse_events(&all)
            .iter()
            .filter(|(e, _)| e == "content_block_delta")
            .filter_map(|(_, d)| d["delta"]["text"].as_str().map(str::to_string))
            .collect();
        assert!(text.contains("Tokio 1.49 released."));
        assert!(text.contains("引用:"));
        assert!(text.contains("tokio releases — https://github.com/tokio-rs/tokio"));
    }

    /// 与 chat 桥同一约束:function_call 之后的文本必须另开新块发出去,不能只留在
    /// 非流式响应体里。
    #[test]
    fn responses_bridge_streams_text_after_function_calls() {
        let mut bridge = ResponsesStreamBridge::new("msg_ta".into(), "up".into(), false);
        let mut chunk =
            |body: &str| parse_events(&bridge.feed(format!("data: {body}\n\n").as_bytes()));

        chunk(r#"{"type":"response.created","response":{"model":"codex-9"}}"#);
        let text = chunk(r#"{"type":"response.output_text.delta","delta":"先读"}"#);
        assert_eq!(text[0].0, "content_block_start");
        assert_eq!(text[1].1["delta"]["text"], "先读");
        let added = chunk(
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_x","name":"Read","arguments":"{}"}}"#,
        );
        assert_eq!(added[0].1["index"], json!(0)); // 关文本块
        assert_eq!(added[1].1["index"], json!(1)); // 开工具块

        let after = chunk(r#"{"type":"response.output_text.delta","delta":"再写"}"#);
        assert!(after.is_empty(), "工具块开着时不得插出新块: {after:?}");

        let done = chunk(
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"output_tokens":7}}}"#,
        );
        let shape: Vec<(String, Value)> = done
            .iter()
            .filter(|(event, _)| {
                matches!(event.as_str(), "content_block_start" | "content_block_stop")
            })
            .map(|(event, data)| (event.clone(), data["index"].clone()))
            .collect();
        // 先关工具块,再补发新文本块。
        assert_eq!(shape[0], ("content_block_stop".into(), json!(1)));
        assert_eq!(shape[1], ("content_block_start".into(), json!(2)));
        assert_eq!(done[0].1["delta"]["partial_json"], "{}");
        let delta = done
            .iter()
            .find(|(_, data)| data["delta"]["type"] == "text_delta")
            .expect("补发的文本增量");
        assert_eq!(delta.1["index"], json!(2));
        assert_eq!(delta.1["delta"]["text"], "再写");
    }

    #[test]
    fn responses_bridge_maps_function_calls_to_tool_use_blocks() {
        let mut bridge = ResponsesStreamBridge::new("msg_rf".into(), "up".into(), false);
        let mut chunk =
            |body: &str| parse_events(&bridge.feed(format!("data: {body}\n\n").as_bytes()));

        let created = chunk(r#"{"type":"response.created","response":{"model":"codex-9"}}"#);
        assert_eq!(created[0].0, "message_start");
        assert_eq!(created.len(), 1);
        let text = chunk(r#"{"type":"response.output_text.delta","delta":"先读"}"#);
        assert_eq!(text[0].0, "content_block_start"); // 文本块 index 0（懒开，不抢占 thinking 槽位）
        assert_eq!(text[1].1["delta"]["text"], "先读");

        // function_call 项:先关文本块,再开 tool_use 块,块 id 用 call_id。
        let added = chunk(
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_x","name":"Read","arguments":""}}"#,
        );
        assert_eq!(added[0].0, "content_block_stop");
        assert_eq!(added[0].1["index"], json!(0));
        assert_eq!(added[1].0, "content_block_start");
        assert_eq!(added[1].1["index"], json!(1));
        assert_eq!(added[1].1["content_block"]["type"], "tool_use");
        assert_eq!(added[1].1["content_block"]["id"], "call_x");
        assert_eq!(added[1].1["content_block"]["name"], "Read");

        let args = chunk(
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":\"a\"}"}"#,
        );
        assert!(args.is_empty(), "闭合分片须等待结束快照");

        // done 只补发参数，不再开一个工具块。
        let item_done = chunk(
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_x","name":"Read","arguments":"{\"path\":\"a\"}"}}"#,
        );
        assert_eq!(item_done.len(), 1);
        assert_eq!(item_done[0].1["delta"]["type"], "input_json_delta");
        assert_eq!(item_done[0].1["delta"]["partial_json"], "{\"path\":\"a\"}");

        let done = chunk(
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"output_tokens":7}}}"#,
        );
        // 文本块已关,收尾只关工具块;终止原因必须是 tool_use。
        assert_eq!(done[0].0, "content_block_stop");
        assert_eq!(done[0].1["index"], json!(1));
        assert_eq!(done[1].1["delta"]["stop_reason"], "tool_use");
        assert_eq!(done[1].1["usage"]["output_tokens"], json!(7));
        assert_eq!(done[2].0, "message_stop");
    }

    #[test]
    fn responses_bridge_non_stream_emits_tool_use_content() {
        let mut bridge =
            ResponsesStreamBridge::new_with_stream("msg_rn".into(), "up".into(), false, false);
        let mut out = Vec::new();
        for body in [
            r#"{"type":"response.created","response":{"model":"c"}}"#,
            r#"{"type":"response.output_text.delta","delta":"读"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc","call_id":"cx","name":"Read","arguments":"{\"path\":\"a\"}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ] {
            out.extend(bridge.feed(format!("data: {body}\n\n").as_bytes()));
        }
        let body: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(body["content"][0], json!({"type": "text", "text": "读"}));
        assert_eq!(body["content"][1]["type"], "tool_use");
        assert_eq!(body["content"][1]["id"], "cx");
        assert_eq!(body["content"][1]["name"], "Read");
        assert_eq!(body["content"][1]["input"], json!({"path": "a"}));
        assert_eq!(body["stop_reason"], "tool_use");
    }

    #[test]
    fn responses_bridge_websearch_synthesizes_tool_blocks() {
        let mut bridge = ResponsesStreamBridge::new("m".into(), "gpt-5.6-luna".into(), true);
        let mut all = Vec::new();
        all.extend(bridge.feed(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-5.6-luna\"}}\n\n",
        ));
        all.extend(bridge.feed(
            b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"query\":\"tokio 1.49\"}}}\n\n",
        ));
        all.extend(
            bridge
                .feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Answer.\"}\n\n"),
        );
        all.extend(bridge.feed(
            b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"output_tokens\":2}}}\n\n",
        ));
        all.extend(bridge.finish());
        let events = parse_events(&all);
        let names: Vec<&str> = events.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start", // 0: server_tool_use
                "content_block_stop",
                "content_block_start", // 1: web_search_tool_result(content 空,对齐 ccc 形状)
                "content_block_stop",
                "content_block_start", // 2: text
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        assert_eq!(events[1].1["content_block"]["type"], "server_tool_use");
        assert_eq!(
            events[1].1["content_block"]["input"],
            json!({"query": "tokio 1.49"})
        );
        assert_eq!(
            events[3].1["content_block"]["type"],
            "web_search_tool_result"
        );
        assert_eq!(events[3].1["content_block"]["tool_use_id"], "ws_1");
        assert_eq!(events[3].1["content_block"]["content"], json!([]));
        assert_eq!(events[5].1["index"], json!(2)); // 文本块顺延到 2
        assert_eq!(events[6].1["delta"]["text"], "Answer.");
        assert_eq!(events[7].1["index"], json!(2));
    }

    #[test]
    fn sse_bytes_canonical_key_order() {
        let event = SseEvent {
            event: "content_block_delta".into(),
            data: json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "a/b"}}),
        };
        let text = String::from_utf8(event.to_bytes()).unwrap();
        // 键按字母序;斜杠不转义。
        assert_eq!(
            text,
            "event: content_block_delta\ndata: {\"delta\":{\"text\":\"a/b\",\"type\":\"text_delta\"},\"index\":0,\"type\":\"content_block_delta\"}\n\n"
        );
    }

    #[test]
    fn max_completion_tokens_switches_by_upstream_model_series() {
        for model in ["gpt-5", "gpt-5.4", "openai/o3-mini", "o4-mini", "o1"] {
            assert!(uses_max_completion_tokens(model), "expected {model}");
            let req = request(json!({
                "model": "claude-opus-4-6",
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 2048,
            }));
            let body = make_openai_chat_body(&req, model, None, false);
            assert_eq!(body["max_completion_tokens"], json!(2048));
            assert!(body.get("max_tokens").is_none());
        }
        for model in ["gpt-4o", "gpt-upstream", "o10-custom"] {
            assert!(!uses_max_completion_tokens(model), "unexpected {model}");
            let req = request(json!({
                "model": "gpt-5.4",
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 1024,
            }));
            let body = make_openai_chat_body(&req, model, None, false);
            assert_eq!(body["max_tokens"], json!(1024));
            assert!(body.get("max_completion_tokens").is_none());
        }
    }

    #[test]
    fn output_config_verbosity_and_reasoning_summary_map_for_responses() {
        let req = request(json!({
            "model": "gpt-5",
            "messages": [{"role": "user", "content": "hi"}],
            "_sumpter_reasoning_summary": "concise",
            "output_config": {
                "effort": "high",
                "verbosity": "medium",
                "format": {"type": "json_schema", "schema": {"type": "object"}}
            }
        }));
        assert!(check_anthropic_to_openai_responses(&req, false).is_ok());
        assert!(check_anthropic_translation(&req, ProviderProtocol::Anthropic, false).is_ok());
        assert!(
            check_anthropic_to_openai_chat(&req, false)
                .unwrap_err()
                .to_string()
                .contains("output_config.verbosity")
        );
        assert!(
            check_anthropic_translation(&req, ProviderProtocol::Gemini, false)
                .unwrap_err()
                .to_string()
                .contains("output_config.verbosity")
        );

        let body = make_responses_body(&req, "gpt-5", None, false);
        assert_eq!(
            body["reasoning"],
            json!({"effort": "high", "summary": "concise"})
        );
        assert_eq!(body["text"]["verbosity"], json!("medium"));
        assert_eq!(body["text"]["format"]["type"], json!("json_schema"));

        let invalid = request(json!({
            "model": "gpt-5",
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"verbosity": "extreme"}
        }));
        assert!(matches!(
            check_anthropic_to_openai_responses(&invalid, false),
            Err(TranslationError::InvalidInput(_))
        ));
    }

    #[test]
    fn cache_control_is_accepted_without_leaking_to_openai_or_gemini() {
        let req = request(json!({
            "model": "gpt-5",
            "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}},
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_1",
                            "content": [{"type": "text", "text": "ok", "cache_control": {"type": "ephemeral"}}]
                        }
                    ]
                }
            ],
            "tools": [{
                "name": "lookup",
                "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}},
                "cache_control": {"type": "ephemeral"}
            }]
        }));
        for target in [
            ProviderProtocol::OpenAI,
            ProviderProtocol::OpenAIResponses,
            ProviderProtocol::Gemini,
        ] {
            assert!(check_anthropic_translation(&req, target, false).is_ok());
        }
        let chat_body = make_openai_chat_body(&req, "gpt-4o", None, false);
        let resp_body = make_responses_body(&req, "gpt-5", None, false);
        let gemini_body = crate::bridge_gemini::try_make_gemini_body(&req, None, None).unwrap();
        for body in [&chat_body, &resp_body, &gemini_body] {
            assert!(!body.to_string().contains("cache_control"));
        }
    }

    #[test]
    fn openai_and_responses_cached_tokens_deduct_from_anthropic_input_tokens() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":180,\"completion_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":60}}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut chat = OpenAiStreamBridge::new("msg_c2".into(), "gpt-4o".into(), false, false);
        let events = parse_events(&chat.feed(sse.as_bytes()));
        let delta = events.iter().find(|(e, _)| e == "message_delta").unwrap();
        assert_eq!(
            delta.1["usage"],
            json!({"input_tokens": 120, "output_tokens": 15, "cache_read_input_tokens": 60})
        );

        // 带 phase 的 message output_item.done 即使无 delta 也能产出正文，且不丢 usage.cached_tokens。
        let resp_sse = concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"phase\":\"commentary\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"step\"}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":180,\"output_tokens\":15,\"input_tokens_details\":{\"cached_tokens\":60}}}}\n\n"
        );
        let mut resp = ResponsesStreamBridge::new("msg_r2".into(), "gpt-5".into(), false);
        let resp_events = parse_events(&resp.feed(resp_sse.as_bytes()));
        let text: String = resp_events
            .iter()
            .filter(|(e, _)| e == "content_block_delta")
            .filter_map(|(_, d)| d["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "step");
        let resp_delta = resp_events
            .iter()
            .find(|(e, _)| e == "message_delta")
            .unwrap();
        assert_eq!(
            resp_delta.1["usage"],
            json!({"input_tokens": 120, "output_tokens": 15, "cache_read_input_tokens": 60})
        );
    }
}
