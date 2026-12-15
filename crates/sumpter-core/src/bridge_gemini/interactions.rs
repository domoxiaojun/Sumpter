//! Interactions uses typed steps instead of generateContent turns. Keep provider
//! state on native routes; translated conversations always carry their history.
use super::*;
use std::collections::BTreeMap;

fn steps(parts: &[Value], model: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut content = Vec::new();
    let flush = |out: &mut Vec<Value>, content: &mut Vec<Value>| {
        if !content.is_empty() {
            out.push(json!({"type":if model {"model_output"} else {"user_input"},"content":std::mem::take(content)}));
        }
    };
    for part in parts {
        if part.get("thoughtSignature").is_some() || part["thought"] == true {
            flush(&mut out, &mut content);
            let mut thought = json!({"type":"thought"});
            if let Some(sig) = part.get("thoughtSignature") {
                thought["signature"] = sig.clone();
            }
            if part["thought"] == true
                && let Some(text) = part["text"].as_str().filter(|s| !s.is_empty())
            {
                thought["summary"] = json!([{"type":"text","text":text}]);
            }
            out.push(thought);
            if part["thought"] == true {
                continue;
            }
        }
        if let Some(text) = part["text"].as_str() {
            content.push(json!({"type":"text","text":text}));
        } else if let Some(image) = part.get("inlineData") {
            content
                .push(json!({"type":"image","mime_type":image["mimeType"],"data":image["data"]}));
        } else if let Some(call) = part.get("functionCall") {
            flush(&mut out, &mut content);
            out.push(json!({"type":"function_call","id":call["id"],"name":call["name"],"arguments":call["args"]}));
        } else if let Some(result) = part.get("functionResponse") {
            flush(&mut out, &mut content);
            let value = &result["response"]["output"];
            let text = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            out.push(json!({"type":"function_result","call_id":result["id"],"name":result["name"],"result":text}));
        }
    }
    flush(&mut out, &mut content);
    out
}

pub fn make_interaction(
    body: &Value,
    model: &str,
    effort: Option<ReasoningEffort>,
) -> Option<Value> {
    let mut input = Vec::new();
    for turn in body["contents"].as_array()? {
        input.extend(steps(turn["parts"].as_array()?, turn["role"] == "model"));
    }
    if input
        .iter()
        .any(|s| s["type"] == "function_call" && s["id"].as_str().is_none_or(str::is_empty))
    {
        return None;
    }
    let mut out = json!({"model":model,"stream":true,"store":false,"input":input});
    if let Some(system) = body.pointer("/systemInstruction/parts/0/text") {
        out["system_instruction"] = system.clone();
    }
    if let Some(tools) = body
        .pointer("/tools/0/functionDeclarations")
        .and_then(Value::as_array)
    {
        out["tools"] = Value::Array(
            tools
                .iter()
                .map(|tool| {
                    let mut t = tool.clone();
                    t["type"] = json!("function");
                    if let Some(params) = t.as_object_mut().unwrap().remove("parametersJsonSchema")
                    {
                        t["parameters"] = params;
                    }
                    t
                })
                .collect(),
        );
    }
    let mut config = json!({});
    let g = &body["generationConfig"];
    for (src, dest) in [
        ("maxOutputTokens", "max_output_tokens"),
        ("temperature", "temperature"),
        ("topP", "top_p"),
        ("stopSequences", "stop_sequences"),
    ] {
        if let Some(value) = g.get(src) {
            config[dest] = value.clone();
        }
    }
    if let Some(schema) = g.get("responseJsonSchema") {
        out["response_format"] =
            json!({"type":"text","mime_type":"application/json","schema":schema});
    }
    if let Some(choice) = body.pointer("/toolConfig/functionCallingConfig") {
        let mode = choice["mode"].as_str()?.to_ascii_lowercase();
        config["tool_choice"] = match choice.get("allowedFunctionNames") {
            Some(names) => json!({"allowed_tools":{"mode":mode,"tools":names}}),
            None => json!(mode),
        };
    }
    if let Some(effort) = effort {
        use ReasoningEffort::*;
        let level = match effort {
            None | Persistent | Other(_) => return Option::None,
            Auto => "",
            Minimal => "minimal",
            Low => "low",
            Medium => "medium",
            High | Max => "high",
            Xhigh | Ultra => "xhigh",
        };
        if !level.is_empty() {
            config["thinking_level"] = json!(level);
        }
        config["thinking_summaries"] = json!("auto");
    } else if let Some(thinking_cfg) = g.get("thinkingConfig").and_then(Value::as_object) {
        if let Some(budget) = thinking_cfg
            .get("thinkingBudget")
            .and_then(Value::as_i64)
            .filter(|&b| b > 0)
        {
            let level = if budget <= 2048 {
                "low"
            } else if budget <= 8192 {
                "medium"
            } else if budget <= 16_384 {
                "high"
            } else {
                "xhigh"
            };
            config["thinking_level"] = json!(level);
        }
        if thinking_cfg.get("includeThoughts").and_then(Value::as_bool) == Some(true) {
            config["thinking_summaries"] = json!("auto");
        }
    }
    if config != json!({}) {
        out["generation_config"] = config;
    }
    Some(out)
}

fn unsupported(field: &str) -> TranslationError {
    TranslationError::UnsupportedField(format!("interactions.{field}"))
}
fn blocks(content: &Value) -> Result<Vec<Value>, TranslationError> {
    if let Some(s) = content.as_str() {
        return Ok(vec![json!({"type":"text","text":s})]);
    }
    let mut out = vec![];
    for item in content.as_array().ok_or_else(|| unsupported("content"))? {
        match item["type"].as_str() {
            Some("text") if item["text"].is_string() => {
                out.push(json!({"type":"text","text":item["text"]}))
            }
            Some("image") if item["data"].is_string() && item["mime_type"].is_string() => {
                let mime = item["mime_type"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if !matches!(
                    mime.as_str(),
                    "image/jpeg" | "image/png" | "image/gif" | "image/webp"
                ) {
                    return Err(TranslationError::UnsupportedContentBlock(format!(
                        "image/{mime}"
                    )));
                }
                out.push(json!({
                    "type":"image",
                    "source":{"type":"base64","media_type":mime,"data":item["data"]},
                }));
            }
            _ => return Err(unsupported("content.type")),
        }
    }
    Ok(out)
}

pub fn interaction_to_anthropic(body: &Value, model: &str) -> Result<Value, TranslationError> {
    // A synthetic interaction ID cannot be retrieved from another provider.
    if body["store"] != false {
        return Err(unsupported("store (translation requires store:false)"));
    }
    for key in body.as_object().ok_or_else(|| unsupported("body"))?.keys() {
        if !matches!(
            key.as_str(),
            "model"
                | "input"
                | "stream"
                | "store"
                | "system_instruction"
                | "generation_config"
                | "tools"
                | "response_format"
        ) {
            return Err(unsupported(key));
        }
    }
    let input = &body["input"];
    let mut messages: Vec<Value> = vec![];
    if let Some(items) = input.as_array().filter(|a| {
        a.first()
            .is_some_and(|i| !matches!(i["type"].as_str(), Some("text" | "image")))
    }) {
        for step in items {
            let (role, mut content) = match step["type"].as_str() {
                Some("user_input") => ("user", blocks(&step["content"])?),
                Some("model_output") => ("assistant", blocks(&step["content"])?),
                Some("function_call")
                    if step["arguments"].is_object()
                        && step["id"].is_string()
                        && step["name"].is_string() =>
                {
                    (
                        "assistant",
                        vec![
                            json!({"type":"tool_use","id":step["id"],"name":step["name"],"input":step["arguments"]}),
                        ],
                    )
                }
                Some("function_result") if step["call_id"].is_string() => (
                    "user",
                    vec![
                        json!({"type":"tool_result","tool_use_id":step["call_id"],"content":blocks(&step["result"])?,"is_error":step["is_error"]==true}),
                    ],
                ),
                Some("thought") => continue,
                _ => return Err(unsupported("input.step")),
            };
            if let Some(last) = messages.last_mut().filter(|m| m["role"] == role) {
                last["content"].as_array_mut().unwrap().append(&mut content);
            } else {
                messages.push(json!({"role":role,"content":content}));
            }
        }
    } else {
        messages.push(json!({"role":"user","content":blocks(input)?}));
    }
    if messages.is_empty() || messages.iter().any(|m| m["content"] == json!([])) {
        return Err(unsupported("input"));
    }
    let mut out =
        json!({"model":bare_model(model),"messages":messages,"stream":true,"max_tokens":32000});
    if let Some(system) = body.get("system_instruction").filter(|v| !v.is_null()) {
        if !system.is_string() && !system.is_array() {
            return Err(unsupported("system_instruction"));
        }
        out["system"] = system.clone();
    }
    if let Some(tools) = body.get("tools").filter(|v| !v.is_null()) {
        let mut mapped = vec![];
        for tool in tools.as_array().ok_or_else(|| unsupported("tools"))? {
            if tool["type"] != "function" || !tool["name"].is_string() {
                return Err(unsupported("tools.type"));
            }
            let raw_params = tool.get("parameters").filter(|v| !v.is_null());
            if raw_params.is_some_and(|v| !v.is_object()) {
                return Err(unsupported("tools.parameters"));
            }
            let schema = raw_params
                .map(|p| {
                    crate::schema_normalize::normalize_schema(
                        p,
                        crate::schema_normalize::SchemaTarget::Standard,
                    )
                })
                .unwrap_or_else(|| json!({"type":"object","properties":{}}));
            let mut t = json!({"name":tool["name"],"input_schema":schema});
            if let Some(desc) = tool.get("description").filter(|v| !v.is_null()) {
                if !desc.is_string() {
                    return Err(unsupported("tools.description"));
                }
                t["description"] = desc.clone();
            }
            mapped.push(t);
        }
        out["tools"] = Value::Array(mapped);
    }
    if let Some(g) = body.get("generation_config").filter(|v| !v.is_null()) {
        for (key, v) in g
            .as_object()
            .ok_or_else(|| unsupported("generation_config"))?
        {
            if v.is_null() {
                continue;
            }
            match key.as_str() {
                "temperature" | "top_p" => {
                    if !v.as_f64().is_some_and(f64::is_finite) {
                        return Err(unsupported(key));
                    }
                    out[key] = v.clone();
                }
                "stop_sequences" => {
                    if !v
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string))
                    {
                        return Err(unsupported(key));
                    }
                    out[key] = v.clone();
                }
                "max_output_tokens" => {
                    if !v.as_i64().is_some_and(|n| n > 0) {
                        return Err(unsupported(key));
                    }
                    out["max_tokens"] = v.clone();
                }
                "thinking_level"
                    if matches!(
                        v.as_str(),
                        Some("minimal" | "low" | "medium" | "high" | "xhigh")
                    ) =>
                {
                    out["output_config"]["effort"] = v.clone()
                }
                "tool_choice" if matches!(v.as_str(), Some("auto" | "none" | "any")) => {
                    out["tool_choice"] = json!({"type":v})
                }
                "tool_choice"
                    if v["allowed_tools"]["mode"] == "any"
                        && v["allowed_tools"]["tools"]
                            .as_array()
                            .is_some_and(|a| a.len() == 1) =>
                {
                    out["tool_choice"] =
                        json!({"type":"tool","name":v["allowed_tools"]["tools"][0]})
                }
                "thinking_summaries" if matches!(v.as_str(), Some("auto" | "none")) => {}
                _ => return Err(unsupported(key)),
            }
        }
    }
    if let Some(fmt) = body.get("response_format").filter(|v| !v.is_null()) {
        if fmt["type"] != "text"
            || fmt["mime_type"] != "application/json"
            || !fmt["schema"].is_object()
        {
            return Err(unsupported("response_format"));
        }
        out["output_config"]["format"] = json!({"type":"json_schema","schema":fmt["schema"]});
    }
    Ok(out)
}

#[derive(Default)]
pub(super) struct Decoder {
    calls: BTreeMap<u64, (Value, String)>,
    emitted: bool,
}
fn output_parts(item: &Value, parts: &mut Vec<Value>) -> Result<(), &'static str> {
    match item["type"].as_str() {
        Some("model_output") => {
            for c in item["content"].as_array().into_iter().flatten() {
                output_parts(c, parts)?;
            }
        }
        Some("text") => {
            if let Some(text) = item["text"].as_str() {
                parts.push(json!({"text":text}));
            }
        }
        Some("thought_summary" | "thought" | "thought_signature") => {
            let text = item["text"]
                .as_str()
                .or_else(|| item.pointer("/content/text").and_then(Value::as_str))
                .or_else(|| item["thought"].as_str())
                .unwrap_or_default();
            for c in item["summary"].as_array().into_iter().flatten() {
                parts.push(json!({"thought":true,"text":c["text"]}));
            }
            if !text.is_empty() || item["signature"].is_string() {
                parts
                    .push(json!({"thought":true,"text":text,"thoughtSignature":item["signature"]}));
            }
        }
        Some("function_call") => {
            let args = match item.get("arguments") {
                Some(Value::String(s)) => {
                    serde_json::from_str(s).map_err(|_| "invalid interaction arguments")?
                }
                Some(v) if !v.is_null() => v.clone(),
                _ => json!({}),
            };
            parts.push(json!({"functionCall":{"id":item["id"],"name":item["name"],"args":args}}));
        }
        _ => return Err("unsupported interaction output"),
    }
    Ok(())
}
impl Decoder {
    fn close(&mut self, index: u64, parts: &mut Vec<Value>) -> Result<(), &'static str> {
        if let Some((mut call, args)) = self.calls.remove(&index) {
            if !args.is_empty() {
                call["arguments"] = json!(args);
            }
            output_parts(&call, parts)?;
        }
        Ok(())
    }
    pub(super) fn decode(&mut self, event: Value) -> Result<Value, &'static str> {
        let Some(kind) = event["event_type"].as_str() else {
            return Ok(event);
        };
        if event.get("error").is_some_and(|v| !v.is_null()) {
            return Ok(event);
        }
        let index = event["index"].as_u64().unwrap_or(0);
        let mut parts = vec![];
        let mut chunk = json!({});
        let interaction = event.get("interaction").unwrap_or(&event);
        if let Some(u) = interaction.get("usage").or_else(|| event.get("usage")) {
            let mut usage = json!({});
            for (src, dst) in [
                ("total_output_tokens", "candidatesTokenCount"),
                ("total_cached_tokens", "cachedContentTokenCount"),
                ("total_thought_tokens", "thoughtsTokenCount"),
                ("total_tokens", "totalTokenCount"),
            ] {
                if let Some(n) = u[src].as_u64() {
                    usage[dst] = json!(n);
                }
            }
            if let Some(n) = u["total_input_tokens"].as_u64() {
                usage["promptTokenCount"] =
                    json!(n.saturating_add(u["total_tool_use_tokens"].as_u64().unwrap_or(0)));
            }
            chunk["usageMetadata"] = usage;
        }
        match kind {
            "step.start" | "content.start" => {
                let step = event.get("step").unwrap_or(&event["content"]);
                if step["type"] == "function_call" {
                    if self.calls.len() >= 128 || self.calls.contains_key(&index) {
                        return Err("invalid interaction call index or too many pending calls");
                    }
                    self.calls.insert(index, (step.clone(), String::new()));
                } else if step["type"].is_string() {
                    output_parts(step, &mut parts)?;
                }
            }
            "step.delta" | "content.delta" => {
                let d = &event["delta"];
                if d["type"] == "arguments_delta"
                    || (d["type"] == "function_call" && self.calls.contains_key(&index))
                {
                    let (call, args) = self
                        .calls
                        .get_mut(&index)
                        .ok_or("interaction arguments without call")?;
                    if let Some(s) = d["arguments"].as_str() {
                        if args.len().saturating_add(s.len()) > 8 * 1024 * 1024 {
                            return Err("interaction arguments too large");
                        }
                        args.push_str(s);
                    } else if d["arguments"].is_object() {
                        call["arguments"] = d["arguments"].clone();
                    } else {
                        return Err("invalid interaction arguments");
                    }
                } else {
                    output_parts(d, &mut parts)?;
                }
            }
            "step.stop" | "content.stop" => self.close(index, &mut parts)?,
            "interaction.completed" => {
                if !matches!(
                    interaction["status"].as_str(),
                    Some("completed" | "requires_action")
                ) {
                    return Err("interaction did not complete");
                }
                while let Some(i) = self.calls.keys().next().copied() {
                    self.close(i, &mut parts)?;
                }
                if !self.emitted && parts.is_empty() {
                    for step in interaction
                        .get("steps")
                        .or_else(|| interaction.get("outputs"))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        output_parts(step, &mut parts)?;
                    }
                }
                chunk["candidates"] = json!([{"finishReason":"STOP"}]);
            }
            "error" | "interaction.failed" | "interaction.cancelled" | "interaction.incomplete" => {
                return Err("interaction failed or incomplete");
            }
            "interaction.status_update"
                if matches!(
                    interaction["status"].as_str(),
                    Some("failed" | "cancelled" | "incomplete")
                ) =>
            {
                return Err("interaction failed or incomplete");
            }
            _ => (),
        }
        if !parts.is_empty() {
            self.emitted = true;
            if chunk.get("candidates").is_none() {
                chunk["candidates"] = json!([{}]);
            }
            chunk["candidates"][0]["content"] = json!({"parts":parts});
        }
        Ok(chunk)
    }
}

// UTC seconds are sufficient for the wire format, including the synthetic
// timestamps of stateless replies. No local timezone or platform APIs.
fn timestamp() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut days = seconds / 86400;
    let leap = |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let mut year = 1970;
    loop {
        let n = if leap(year) { 366 } else { 365 };
        if days < n {
            break;
        }
        days -= n;
        year += 1;
    }
    let mut month = 1;
    for n in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if days < n {
            break;
        }
        days -= n;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        days + 1,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub(super) struct Encoder {
    id: String,
    created: String,
    index: usize,
    started: bool,
    open: Option<&'static str>,
    tool: bool,
}
fn emit(out: &mut Vec<u8>, event: Value) {
    out.extend(
        format!(
            "event: {}\ndata: {}\n\n",
            event["event_type"].as_str().unwrap(),
            event
        )
        .as_bytes(),
    );
}
impl Encoder {
    pub(super) fn new(id: String) -> Self {
        Self {
            id,
            created: timestamp(),
            index: 0,
            started: false,
            open: None,
            tool: false,
        }
    }
    fn close(&mut self, out: &mut Vec<u8>) {
        if self.open.take().is_some() {
            emit(out, json!({"event_type":"step.stop","index":self.index}));
            self.index += 1;
        }
    }
    pub(super) fn render(&mut self, value: &Value, stream: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(error) = value.get("error") {
            if !stream {
                return value.to_string().into_bytes();
            }
            self.close(&mut out);
            emit(&mut out, json!({"event_type":"error","error":error}));
            return out;
        }
        let candidate = &value["candidates"][0];
        let mut interaction = json!({"object":"interaction","id":self.id,"model":value["modelVersion"],"status":"in_progress","created":self.created,"updated":self.created});
        if stream && !self.started {
            emit(
                &mut out,
                json!({"event_type":"interaction.created","interaction":interaction}),
            );
            self.started = true;
        }
        let items = steps(candidate["content"]["parts"].as_array().unwrap(), true);
        self.tool |= items.iter().any(|s| s["type"] == "function_call");
        if stream {
            for step in &items {
                let kind = match step["type"].as_str() {
                    Some("function_call") => "function_call",
                    Some("thought") => "thought",
                    _ => "model_output",
                };
                if self.open != Some(kind) {
                    self.close(&mut out);
                    self.open = Some(kind);
                    let start = if kind == "function_call" {
                        step.clone()
                    } else {
                        json!({"type":kind})
                    };
                    emit(
                        &mut out,
                        json!({"event_type":"step.start","index":self.index,"step":start}),
                    );
                }
                for content in step
                    .get("content")
                    .or_else(|| step.get("summary"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let delta = if kind == "thought" {
                        json!({"type":"thought_summary","content":content})
                    } else {
                        content.clone()
                    };
                    emit(
                        &mut out,
                        json!({"event_type":"step.delta","index":self.index,"delta":delta}),
                    );
                }
                if kind == "function_call" {
                    self.close(&mut out);
                }
            }
        } else {
            interaction["steps"] = json!(items);
        }
        if let Some(reason) = candidate.get("finishReason") {
            self.close(&mut out);
            interaction["updated"] = json!(timestamp());
            interaction["status"] = json!(if reason != "STOP" {
                "incomplete"
            } else if self.tool {
                "requires_action"
            } else {
                "completed"
            });
            let u = &value["usageMetadata"];
            interaction["usage"] = json!({"total_input_tokens":u["promptTokenCount"],"total_output_tokens":u["candidatesTokenCount"],"total_tokens":u["totalTokenCount"]});
            if let Some(n) = u.get("cachedContentTokenCount") {
                interaction["usage"]["total_cached_tokens"] = n.clone();
            }
            if !stream {
                return interaction.to_string().into_bytes();
            }
            emit(
                &mut out,
                json!({"event_type":"interaction.completed","interaction":interaction}),
            );
        }
        out
    }
}
