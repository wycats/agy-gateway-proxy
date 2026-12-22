use super::TurnSignature;
use crate::catalog::split_effort_suffix;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    contents: Vec<Content>,
    system_instruction: Option<Content>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    tool_config: Value,
    #[serde(default)]
    generation_config: Value,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default)]
    role: String,
    #[serde(default)]
    parts: Vec<Value>,
}

fn take(obj: &mut Value, key: &str) -> Value {
    obj.get_mut(key).map(Value::take).unwrap_or_default()
}

fn name(obj: &Value) -> Result<&str, String> {
    obj["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing function name".into())
}

fn id(obj: &Value) -> Option<&str> {
    obj["id"].as_str().filter(|s| !s.is_empty())
}

fn message(role: &str, parts: Vec<Value>) -> Value {
    let mut item = json!({"type":"message", "role":role});
    item["content"] = Value::Array(parts);
    item
}

fn media(mut part: Value) -> Result<Value, String> {
    let inline = part.get("inlineData").is_some();
    let mut file = take(&mut part, if inline { "inlineData" } else { "fileData" });
    let mime = file["mimeType"]
        .as_str()
        .unwrap_or("application/octet-stream")
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_ascii_lowercase();
    let Some((kind, subtype)) = mime.split_once('/') else {
        return Err("Invalid media mimeType".into());
    };
    if kind.is_empty() || subtype.is_empty() || mime.contains([',', ' ', '\n', '\r']) {
        return Err("Invalid media mimeType".into());
    }
    let url = if inline {
        let Value::String(mut data) = take(&mut file, "data") else {
            return Err("Missing inlineData.data".into());
        };
        if data.is_empty() {
            return Err("Empty inlineData.data".into());
        }
        data.insert_str(0, &format!("data:{mime};base64,"));
        data
    } else {
        let Value::String(url) = take(&mut file, "fileUri") else {
            return Err("Missing fileData.fileUri".into());
        };
        if !(url.starts_with("http://") || url.starts_with("https://"))
            || reqwest::Url::parse(&url).is_err()
        {
            return Err("Unsupported fileData.fileUri: expected an HTTP or HTTPS URL".into());
        }
        url
    };
    let (mut item, key) = if kind == "image" {
        (json!({"type":"input_image"}), "image_url")
    } else {
        let extension = match subtype {
            "plain" => "txt",
            "mpeg" if kind == "audio" => "mp3",
            "quicktime" => "mov",
            s if s.chars().all(|c| c.is_ascii_alphanumeric()) => s,
            _ => "bin",
        };
        (
            json!({"type":"input_file", "filename":format!("attachment.{extension}")}),
            if inline { "file_data" } else { "file_url" },
        )
    };
    item[key] = Value::String(url);
    Ok(item)
}

fn user_part(mut part: Value) -> Result<Option<Value>, String> {
    if let Some(text) = part["text"].as_str() {
        if text.is_empty() {
            return Ok(None);
        }
        let mut item = json!({"type":"input_text"});
        item["text"] = take(&mut part, "text");
        Ok(Some(item))
    } else if part.get("inlineData").is_some() || part.get("fileData").is_some() {
        media(part).map(Some)
    } else {
        Err("Unsupported Gemini user part".into())
    }
}

fn tool_output(mut result: Value, call_id: &str) -> Result<Value, String> {
    let mut response = take(&mut result, "response");
    let text = if response.is_null() {
        None
    } else if response.as_object().is_some_and(|o| o.len() == 1) && response["output"].is_string() {
        let s = take(&mut response, "output");
        if s.as_str().is_some_and(|t| !t.is_empty()) {
            Some(s)
        } else {
            None
        }
    } else {
        Some(Value::String(response.to_string()))
    };
    let mut output = Vec::new();
    if let Some(text) = text {
        let mut part = json!({"type":"input_text"});
        part["text"] = text;
        output.push(part);
    }
    if let Value::Array(parts) = take(&mut result, "parts") {
        for part in parts {
            if let Some(item) = user_part(part)? {
                output.push(item);
            }
        }
    }
    if output.is_empty() {
        output.push(json!({"type":"input_text","text":"{}"}));
    }
    let mut item = json!({"type":"function_call_output", "call_id":call_id});
    item["output"] = Value::Array(output);
    Ok(item)
}

#[derive(Default)]
struct CallIds {
    reserved: HashSet<String>,
    next: usize,
}

impl CallIds {
    fn allocate(&mut self, call: &Value) -> String {
        if let Some(id) = id(call) {
            return id.to_owned();
        }
        loop {
            let candidate = format!("call_agy_{}", self.next);
            self.next += 1;
            if !self.reserved.contains(&candidate) {
                return candidate;
            }
        }
    }
}

fn reasoning(text: &str, encrypted: Option<&str>) -> Value {
    let mut item = json!({"type":"reasoning", "content":[{"type":"reasoning_text","text":text}]});
    if let Some(encrypted) = encrypted {
        item["encrypted_content"] = encrypted.into();
    }
    item
}

fn assistant(parts: Vec<Value>, ids: &mut CallIds) -> Result<Vec<Value>, String> {
    // A surviving per-call fallback on a later part must never sign call zero.
    let mut signature = TurnSignature::default();
    let mut preceding_calls = 0;
    for part in &parts {
        if let Some(mut decoded) = TurnSignature::unpack(&part["thoughtSignature"]) {
            if preceding_calls == 0 {
                signature = decoded;
                break;
            }
            if let Some(Some(encrypted)) = decoded.calls.pop() {
                signature.calls.resize(preceding_calls, None);
                signature.calls.push(Some(encrypted));
            }
        }
        if part.get("functionCall").is_some() {
            preceding_calls += 1;
        }
    }
    let mut items = Vec::new();
    let mut call_index = 0usize;
    let mut non_thought_count = 0usize;
    let mut reasoning_cursor = 0usize;
    let flush_reasoning = |items: &mut Vec<Value>, cursor: &mut usize, count: usize| {
        while let Some(block) = signature.reasoning.get(*cursor) {
            if block.before_non_thought <= count {
                items.push(reasoning(&block.text, block.encrypted.as_deref()));
                *cursor += 1;
            } else {
                break;
            }
        }
    };
    for part in parts {
        let thought = part["thought"] == true;
        let call = &part["functionCall"];
        if !call.is_null() {
            flush_reasoning(&mut items, &mut reasoning_cursor, non_thought_count);
            let args = &call["args"];
            if !args.is_null() && !args.is_object() {
                return Err("Expected functionCall.args object".into());
            }
            let arguments = if args.is_null() {
                "{}".into()
            } else {
                args.to_string()
            };
            let mut item = json!({
                "type": "function_call",
                "call_id": ids.allocate(call),
                "name": name(call)?,
                "arguments": arguments,
            });
            if let Some(Some(encrypted)) = signature.calls.get(call_index) {
                item["encrypted_content"] = encrypted.as_str().into();
            }
            call_index += 1;
            non_thought_count += 1;
            items.push(item);
        } else if let Some(text) = part["text"].as_str() {
            if thought {
                if signature.reasoning.is_empty() && !text.is_empty() {
                    items.push(reasoning(text, None));
                }
            } else {
                flush_reasoning(&mut items, &mut reasoning_cursor, non_thought_count);
                if !text.is_empty() {
                    non_thought_count += 1;
                    items.push(message(
                        "assistant",
                        vec![json!({"type":"output_text","text":text})],
                    ));
                }
            }
        } else if !thought {
            return Err("Unsupported Gemini model part".into());
        }
    }
    // Emit any remaining packed reasoning blocks (e.g. text-only turn with trailing
    // signature or blocks recorded at the end of the turn).
    flush_reasoning(&mut items, &mut reasoning_cursor, usize::MAX);
    Ok(items)
}

#[derive(Default)]
struct Batch {
    assistant: Vec<Value>,
    results: Vec<Value>,
}

impl Batch {
    fn flush(self, input: &mut Vec<Value>) -> Result<(), String> {
        let calls: Vec<_> = self
            .assistant
            .iter()
            .filter(|v| v["type"] == "function_call")
            .collect();
        let mut remaining: HashMap<_, _> = calls
            .iter()
            .map(|c| (c["call_id"].as_str().unwrap(), &c["name"]))
            .collect();
        // Reserve explicit matches before an earlier ID-less result can consume them.
        for result in &self.results {
            if let Some(id) = id(result)
                && remaining.remove(id) != Some(&result["name"])
            {
                return Err(format!(
                    "Orphan, duplicate or mismatched functionResponse id: {id}"
                ));
            }
        }
        let mut queues: HashMap<&str, VecDeque<&str>> = HashMap::new();
        for call in &calls {
            let id = call["call_id"].as_str().unwrap();
            if remaining.contains_key(id) {
                queues.entry(name(call)?).or_default().push_back(id);
            }
        }
        let mut outputs = Vec::new();
        let mut answered = HashSet::new();
        let mut implicit = HashSet::new();
        for result in self.results {
            let tool = name(&result)?;
            let matched = if let Some(explicit) = id(&result) {
                explicit.to_owned()
            } else {
                implicit.insert(tool.to_owned());
                queues
                    .get_mut(tool)
                    .and_then(VecDeque::pop_front)
                    .ok_or_else(|| format!("Orphan functionResponse for {tool}"))?
                    .to_owned()
            };
            outputs.push(tool_output(result, &matched)?);
            answered.insert(matched);
        }
        for tool in implicit {
            if !queues[tool.as_str()].is_empty() {
                return Err(format!(
                    "Ambiguous partial functionResponse batch for {tool}: supply explicit IDs"
                ));
            }
        }
        if !calls.is_empty()
            && answered.is_empty()
            && !self.assistant.iter().any(|i| i["type"] == "message")
        {
            return Ok(());
        }
        input.extend(self.assistant.into_iter().filter(|i| {
            i["type"] != "function_call" || answered.contains(i["call_id"].as_str().unwrap())
        }));
        input.extend(outputs);
        Ok(())
    }
}

fn history(contents: Vec<Content>, input: &mut Vec<Value>) -> Result<(), String> {
    let mut ids = CallIds::default();
    for part in contents.iter().flat_map(|c| &c.parts) {
        if let Some(id) = id(&part["functionCall"])
            && !ids.reserved.insert(id.to_owned())
        {
            return Err(format!("Duplicate functionCall id: {id}"));
        }
    }
    let mut pending = Batch::default();
    for content in contents {
        match content.role.as_str() {
            "model" => {
                pending.flush(input)?;
                pending = Batch {
                    assistant: assistant(content.parts, &mut ids)?,
                    results: Vec::new(),
                };
            }
            "" | "user" | "function" => {
                let mut ordinary = Vec::new();
                for mut part in content.parts {
                    if part.get("functionResponse").is_some() {
                        pending.results.push(take(&mut part, "functionResponse"));
                    } else if let Some(item) = user_part(part)? {
                        ordinary.push(item);
                    }
                }
                if !ordinary.is_empty() {
                    std::mem::take(&mut pending).flush(input)?;
                    input.push(message("user", ordinary));
                }
            }
            other => return Err(format!("Unsupported Gemini content role: {other}")),
        }
    }
    pending.flush(input)
}

fn normalize_gemini_schema(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    obj.remove("propertyOrdering");
    if obj.get("format").and_then(Value::as_str) == Some("enum") {
        obj.remove("format");
    }
    let nullable = obj.remove("nullable") == Some(Value::Bool(true));
    if let Some(Value::String(ty)) = obj.get_mut("type") {
        ty.make_ascii_lowercase();
        let ty = ty.clone();
        if let Some(Value::Array(values)) = obj.get_mut("enum") {
            for v in values.iter_mut() {
                if let Some(s) = v.as_str()
                    && let Some(parsed) = match ty.as_str() {
                        "integer" => s.parse::<i64>().ok().map(Value::from),
                        "number" => s.parse::<serde_json::Number>().ok().map(Value::Number),
                        "boolean" => s.parse::<bool>().ok().map(Value::from),
                        _ => None,
                    }
                {
                    *v = parsed;
                }
            }
            if nullable && !values.contains(&Value::Null) {
                values.push(Value::Null);
            }
        }
        if nullable && ty != "null" {
            obj.insert("type".into(), json!([ty, "null"]));
        }
    } else if let Some(Value::Array(types)) = obj.get_mut("type") {
        for entry in types.iter_mut() {
            if let Some(s) = entry.as_str() {
                *entry = Value::String(s.to_ascii_lowercase());
            }
        }
        if nullable && !types.iter().any(|t| t.as_str() == Some("null")) {
            types.push(Value::String("null".into()));
        }
    }
    for key in [
        "minItems",
        "maxItems",
        "minLength",
        "maxLength",
        "minProperties",
        "maxProperties",
    ] {
        if let Some(value) = obj.get_mut(key)
            && let Some(n) = value.as_str().and_then(|v| v.parse::<i64>().ok())
        {
            *value = n.into();
        }
    }
    for key in ["properties", "$defs"] {
        if let Some(Value::Object(map)) = obj.get_mut(key) {
            for child in map.values_mut() {
                normalize_gemini_schema(child);
            }
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = obj.get_mut(key) {
            normalize_gemini_schema(child);
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(Value::Array(children)) = obj.get_mut(key) {
            for child in children {
                normalize_gemini_schema(child);
            }
        }
    }
}

fn tools(declarations: Vec<Value>) -> Result<Vec<Value>, String> {
    let mut tools = Vec::new();
    for mut group in declarations {
        if group.get("googleSearch").is_some() || group.get("googleSearchRetrieval").is_some() {
            tools.push(json!({"type":"web_search"}));
        }
        if let Value::Array(functions) = take(&mut group, "functionDeclarations") {
            for mut f in functions {
                let parameters = if let Some(schema) =
                    f.get_mut("parametersJsonSchema").filter(|s| !s.is_null())
                {
                    schema.take()
                } else if let Some(schema) = f.get_mut("parameters").filter(|s| !s.is_null()) {
                    normalize_gemini_schema(schema);
                    schema.take()
                } else {
                    json!({"type":"object","properties":{}})
                };
                tools.push(json!({
                    "type": "function",
                    "name": name(&f)?,
                    "description": f["description"].as_str().unwrap_or_default(),
                    "parameters": parameters,
                    "strict": false,
                }));
            }
        }
    }
    Ok(tools)
}

fn tool_choice(config: &Value) -> Option<Value> {
    let mode = match config["mode"].as_str()? {
        "NONE" => return Some(json!("none")),
        "ANY" => "required",
        "AUTO" => "auto",
        _ => return None,
    };
    let tools: Vec<_> = config["allowedFunctionNames"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|name| json!({"type":"function", "name":name}))
        .collect();
    Some(match tools.len() {
        0 => mode.into(),
        1 if mode == "required" => tools.into_iter().next()?,
        _ => json!({"type":"allowed_tools", "mode":mode, "tools":tools}),
    })
}

pub fn gemini_to_responses_request(
    model: &str,
    streaming: bool,
    raw: &[u8],
) -> Result<Value, String> {
    let req: Request =
        serde_json::from_slice(raw).map_err(|e| format!("Invalid Gemini request: {e}"))?;
    let (model, suffix) = split_effort_suffix(model);
    let mut out = json!({
        "model": model,
        "stream": streaming,
        "include": ["reasoning.encrypted_content"],
        "store": false,
        "caching": "auto",
    });
    let mut input = Vec::new();
    if let Some(system) = req.system_instruction {
        let mut sys_parts = Vec::new();
        for part in system.parts {
            if let Some(item) = user_part(part)? {
                sys_parts.push(item);
            }
        }
        if !sys_parts.is_empty() {
            input.push(message("developer", sys_parts));
        }
    }
    history(req.contents, &mut input)?;
    out["input"] = Value::Array(input);
    let tools = tools(req.tools)?;
    if !tools.is_empty() {
        out["tools"] = Value::Array(tools);
    }
    if let Some(choice) = tool_choice(&req.tool_config["functionCallingConfig"]) {
        out["tool_choice"] = choice;
    }
    let mut config = req.generation_config;
    let thinking = &config["thinkingConfig"];
    let level = thinking["thinkingLevel"]
        .as_str()
        .map(str::to_ascii_lowercase);
    let effort = suffix
        .or_else(|| {
            level.as_deref().filter(|s| {
                matches!(
                    *s,
                    "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "none"
                )
            })
        })
        .or_else(|| (thinking["thinkingBudget"] == 0).then_some("none"));
    if let Some(effort) = effort {
        out["reasoning"] = json!({"effort":effort,"summary":"auto"});
    }
    for (key, target) in [
        ("maxOutputTokens", "max_output_tokens"),
        ("temperature", "temperature"),
        ("topP", "top_p"),
    ] {
        if let Some(value) = config.get_mut(key).filter(|v| !v.is_null()) {
            out[target] = value.take();
        }
    }
    if config["responseMimeType"] == "application/json" {
        let schema = if let Some(schema) = config.get_mut("responseJsonSchema") {
            schema.take()
        } else {
            let mut schema = take(&mut config, "responseSchema");
            normalize_gemini_schema(&mut schema);
            schema
        };
        out["text"]["format"] = if schema.is_null() {
            json!({"type":"json_object"})
        } else {
            json!({"type":"json_schema","name":"response","schema":schema,"strict":false})
        };
    }
    Ok(out)
}
