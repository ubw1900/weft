use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, anyhow, bail};
use language_model::{
    CompactedContext, GeminiReplayContent, LanguageModelRequest, LanguageModelRequestToolInput,
    LanguageModelToolChoice, LanguageModelToolUseId, MessageContent, Role,
};
use serde_json::{Map, Value, json};

use super::gemini_compatible::{AvailableModel, ReplaySource, split_thinking_variant};

pub(super) fn generate_body(
    request: &LanguageModelRequest,
    config: &AvailableModel,
    source: &ReplaySource,
) -> anyhow::Result<Map<String, Value>> {
    let mut body = Map::new();
    let mut system_parts = Vec::new();
    let mut contents = Vec::new();
    // The local ID is for tool execution. Only an ID received from Gemini is
    // sent in the corresponding native functionResponse.
    let mut calls = HashMap::<LanguageModelToolUseId, (String, Option<Value>)>::new();

    for message in &request.messages {
        if message.role == Role::Assistant
            && let Some(mut replay) = message
                .reasoning_details
                .as_deref()
                .and_then(GeminiReplayContent::from_details)
            && replay.provider_id == source.provider_id
            && replay.api_url == source.api_url
            && (replay.model_id == source.model_id
                || (!config.thinking_levels.is_empty()
                    && split_thinking_variant(&replay.model_id)
                        .is_some_and(|(base, _)| base == source.model_id)))
            && let Some(parts) = replay
                .content
                .get_mut("parts")
                .and_then(Value::as_array_mut)
        {
            // Agent history can omit calls whose results were discarded.
            let retained: HashSet<_> = message
                .content
                .iter()
                .filter_map(|content| match content {
                    MessageContent::ToolUse(call) => Some(&call.id),
                    _ => None,
                })
                .collect();
            let mut remove = HashSet::new();
            for call in &replay.tool_calls {
                if !retained.contains(&call.id) {
                    remove.insert(call.part_index);
                } else if let Some(function) = parts
                    .get(call.part_index)
                    .and_then(|part| part.get("functionCall"))
                    && let Some(name) = function.get("name").and_then(Value::as_str)
                {
                    calls.insert(
                        call.id.clone(),
                        (name.to_owned(), function.get("id").cloned()),
                    );
                }
            }
            let mut index = 0;
            parts.retain(|_| {
                let keep = !remove.contains(&index);
                index += 1;
                keep
            });
            if !parts.is_empty() {
                contents.push(replay.content);
            }
            continue;
        }

        let mut parts = Vec::new();
        let mut imported_call = false;
        for content in &message.content {
            match content {
                MessageContent::Text(text) => parts.push(json!({"text": text})),
                MessageContent::Image(image) => parts.push(png(image.source.as_ref())),
                MessageContent::ToolUse(call) => {
                    let input = call
                        .input
                        .as_json()
                        .ok_or_else(|| anyhow!("Gemini 不支持自定义文本工具调用"))?;
                    calls.insert(call.id.clone(), (call.name.to_string(), None));
                    let mut part =
                        json!({"functionCall": {"name": call.name.as_ref(), "args": input}});
                    if !imported_call {
                        // Google defines this marker for imported tool history only.
                        part["thoughtSignature"] = json!("skip_thought_signature_validator");
                        imported_call = true;
                    }
                    parts.push(part);
                }
                MessageContent::ToolResult(result) => {
                    let Some((name, id)) = calls.remove(&result.tool_use_id) else {
                        continue;
                    };
                    let mut response =
                        json!({"name": name, "response": {"output": result.text_contents()}});
                    if let Some(id) = id {
                        response["id"] = id;
                    }
                    let images: Vec<_> = result
                        .images()
                        .map(|image| png(image.source.as_ref()))
                        .collect();
                    if !images.is_empty() {
                        response["parts"] = Value::Array(images);
                    }
                    parts.push(json!({"functionResponse": response}));
                }
                MessageContent::Compaction(CompactedContext::Summary { content, .. }) => {
                    parts.push(json!({"text": content.as_ref()}));
                }
                MessageContent::Thinking { .. }
                | MessageContent::RedactedThinking(_)
                | MessageContent::Compaction(_)
                | MessageContent::ReasoningEffort { .. } => {}
            }
        }
        if parts.is_empty() {
            continue;
        }
        if message.role == Role::System {
            system_parts.extend(parts);
        } else {
            let role = if message.role == Role::Assistant {
                "model"
            } else {
                "user"
            };
            contents.push(json!({"role": role, "parts": parts}));
        }
    }
    body.insert("contents".into(), Value::Array(contents));
    if !system_parts.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts": system_parts}));
    }

    let mut generation = match &config.generation_config {
        Some(value) => value
            .as_object()
            .context("Gemini generation_config 必须是 JSON 对象")?
            .clone(),
        None => Map::new(),
    };
    if let Some(limit) = request.effective_max_output_tokens(config.max_output_tokens) {
        let limit = generation
            .get("maxOutputTokens")
            .and_then(Value::as_u64)
            .map_or(limit, |configured| configured.min(limit));
        generation.insert("maxOutputTokens".into(), json!(limit));
    }
    if !request.stop.is_empty() {
        generation.insert("stopSequences".into(), json!(request.stop));
    }
    if let Some(temperature) = request.temperature {
        generation.insert("temperature".into(), json!(temperature));
    }
    let grouped = !config.thinking_levels.is_empty();
    if grouped || config.thinking_level.is_some() {
        let thinking = generation
            .entry("thinkingConfig")
            .or_insert_with(|| json!({}));
        let thinking = thinking
            .as_object_mut()
            .context("Gemini thinkingConfig 必须是 JSON 对象")?;
        if grouped {
            // The concrete model ID already selects the effort.
            thinking.remove("thinkingLevel");
            thinking.remove("thinking_level");
        } else if let Some(level) = &config.thinking_level {
            thinking.insert("thinkingLevel".into(), json!(level.to_ascii_uppercase()));
        }
        thinking
            .entry("includeThoughts")
            .or_insert(json!(request.thinking_allowed));
    }
    if !generation.is_empty() {
        body.insert("generationConfig".into(), Value::Object(generation));
    }

    let mut tools = config.native_tools.clone().unwrap_or_default();
    if !request.tools.is_empty() {
        let mut declarations = Vec::new();
        for tool in &request.tools {
            let LanguageModelRequestToolInput::Function { input_schema, .. } = &tool.input else {
                bail!("Gemini 不支持自定义文本工具");
            };
            declarations.push(json!({
                "name": tool.name, "description": tool.description, "parametersJsonSchema": input_schema,
            }));
        }
        tools.push(json!({"functionDeclarations": declarations}));
    }
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
        if let Some(choice) = &request.tool_choice {
            let mode = match choice {
                LanguageModelToolChoice::Auto => "AUTO",
                LanguageModelToolChoice::Any => "ANY",
                LanguageModelToolChoice::None => "NONE",
            };
            body.insert(
                "toolConfig".into(),
                json!({"functionCallingConfig": {"mode": mode}}),
            );
        }
    }
    Ok(body)
}

fn png(data: &str) -> Value {
    json!({"inlineData": {"mimeType": "image/png", "data": data}})
}
