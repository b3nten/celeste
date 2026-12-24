//! Wire conventions shared by protocols, independent of provider identity.
pub(crate) mod chat;
pub(crate) mod responses;
use base64::{Engine, engine::general_purpose::STANDARD};
use celeste_core::{
    Attachment, CompletionRequest, Message, ModelError, ModelSpec, Part, Reasoning, ResponseFormat,
    Result, Role, ToolChoice,
};
use serde_json::{Value, json};

/// Reject an unsupported attachment in the latest fresh user input. Earlier
/// messages are replayed history and stay omitted by the wire builders.
pub(crate) fn validate_input(model: &ModelSpec, req: &CompletionRequest) -> Result<()> {
    for message in req.messages.iter().rev() {
        if message.role == Role::Assistant {
            break;
        }
        if !message.is_user_input() {
            continue;
        }
        for part in &message.parts {
            let Part::Attachment(file) = part else {
                continue;
            };
            if model.input.supports(file) {
                continue;
            }
            let described = match file.name.as_deref().filter(|name| !name.trim().is_empty()) {
                Some(name) => format!("{name:?} ({})", file.media_type),
                None => format!("({})", file.media_type),
            };
            let reason = if file.is_pdf() && !model.input.pdf {
                "this model does not accept PDF input"
            } else if file.media_type.starts_with("image/") && !model.input.image {
                "this model does not accept image input"
            } else {
                "this media type is not supported"
            };
            return Err(ModelError::BadModel {
                model: model.name.clone(),
                message: format!(
                    "latest user input contains an unsupported attachment {described}: {reason}; \
                     switch to a model that supports it or remove the attachment"
                ),
            });
        }
    }
    Ok(())
}

fn same_origin(m: &Message, model: &ModelSpec) -> bool {
    m.echo.get("source").is_some_and(|v| v == &model.provider)
        && m.echo.get("model").is_some_and(|v| v == &model.name)
}

pub(crate) fn options(
    body: &mut Value,
    model: &ModelSpec,
    req: &CompletionRequest,
    responses: bool,
) {
    if let Some(t) = req.sampling.temperature
        && model.temperature != Some(false)
    {
        body["temperature"] = json!(t);
    }
    if let Some(p) = req.sampling.top_p {
        body["top_p"] = json!(p);
    }
    if let Some(n) = req.sampling.max_tokens {
        body[if responses {
            "max_output_tokens"
        } else {
            "max_tokens"
        }] = json!(model.max_output_tokens.map_or(n, |max| n.min(max)));
    }
    if !req.tools.is_empty() {
        let tools = req.tools.iter().map(|tool| {
            let mut function = json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.schema,
            });
            if responses {
                // Responses defaults to strict mode, which makes optional arguments required.
                function["type"] = json!("function");
                function["strict"] = json!(false);
                function
            } else {
                json!({"type": "function", "function": function})
            }
        });
        body["tools"] = Value::Array(tools.collect());
    }
    if let Some(choice) = &req.tool_choice {
        body["tool_choice"] = match choice {
            ToolChoice::Named(name) if responses => json!({"type":"function","name":name}),
            ToolChoice::Named(name) => json!({"type":"function","function":{"name":name}}),
            _ => json!(choice),
        };
    }
    let format = match &req.response_format {
        Some(ResponseFormat::Json) => Some(json!({"type":"json_object"})),
        Some(ResponseFormat::Schema {
            name,
            description,
            schema,
        }) => {
            let mut spec = json!({"name":name,"schema":schema,"strict":true});
            if let Some(desc) = description {
                spec["description"] = json!(desc);
            }
            if responses {
                spec["type"] = json!("json_schema");
                Some(spec)
            } else {
                Some(json!({"type":"json_schema","json_schema":spec}))
            }
        }
        _ => None,
    };
    if let Some(format) = format {
        if responses {
            body["text"]["format"] = format;
        } else {
            body["response_format"] = format;
        }
    }
    for (k, v) in &req.extra {
        body[k] = v.clone();
    }
    body["model"] = json!(model.name);
    body["stream"] = json!(true);
}

pub(crate) fn effort_for(model: &ModelSpec, level: Reasoning) -> &str {
    let desired = effort(level);
    let levels = &model.reasoning_efforts;
    if desired == "none" || levels.is_empty() || levels.iter().any(|s| s == desired) {
        return desired;
    }
    if level == Reasoning::Max && levels.iter().any(|s| s == "max") {
        return "max";
    }
    if levels.iter().any(|s| s == "high") {
        return "high";
    }
    &levels[0]
}

pub(crate) fn effort(reasoning: Reasoning) -> &'static str {
    match reasoning {
        Reasoning::Off | Reasoning::Budget(0) => "none",
        Reasoning::Low => "low",
        Reasoning::Medium => "medium",
        Reasoning::High | Reasoning::Budget(_) => "high",
        Reasoning::Max => "xhigh",
    }
}

pub(crate) fn data_url(image: &Attachment) -> String {
    format!(
        "data:{};base64,{}",
        image.media_type,
        STANDARD.encode(&image.data)
    )
}

fn arguments(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => value.to_string(),
    }
}
