//! API request and response types for Groq provider.

use serde::{Deserialize, Serialize};

/// Groq chat completion request (OpenAI-compatible)
#[derive(Debug, Serialize)]
pub(super) struct GroqChatRequest {
    pub model: String,
    pub messages: Vec<GroqMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<GroqToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<GroqToolChoice>,
    /// Response format for structured output (json_object mode)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<GroqResponseFormat>,
    /// Whether to stream the response
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    /// Streaming only: ask for the token usage on the final chunk. OpenAI and
    /// the gateways that follow it (the custom provider) send none on a stream
    /// unless asked, so every streamed turn was metered as zero tokens and a
    /// run's token budget counted nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<GroqStreamOptions>,
}

/// `stream_options` of an OpenAI-shaped streaming request.
#[derive(Debug, Serialize)]
pub(super) struct GroqStreamOptions {
    pub include_usage: bool,
}

/// Response format for Groq (OpenAI-compatible json_object mode)
#[derive(Debug, Serialize)]
pub(super) struct GroqResponseFormat {
    #[serde(rename = "type")]
    pub format_type: String,
}

/// Tool choice for Groq (OpenAI-compatible).
///
/// Can be a simple string like `"auto"` / `"none"` / `"required"`,
/// or an object that forces a specific function.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(super) enum GroqToolChoice {
    /// A simple string value: "auto", "none", or "required"
    Mode(String),
    /// Force a specific tool by name
    Specific(GroqToolChoiceSpecific),
}

/// Forces the model to call a specific function.
#[derive(Debug, Serialize)]
pub(super) struct GroqToolChoiceSpecific {
    #[serde(rename = "type")]
    pub choice_type: String,
    pub function: GroqToolChoiceFunction,
}

/// Function name inside a specific tool choice.
#[derive(Debug, Serialize)]
pub(super) struct GroqToolChoiceFunction {
    pub name: String,
}

/// Groq message format (OpenAI-compatible)
///
/// `content` is the plain-text form every response uses. A REQUEST message that
/// carries images sets `parts` as well, and then serializes `content` as the
/// Chat Completions array form (`text` / `image_url` parts); with no `parts` the
/// wire shape is byte-identical to what it always was.
#[derive(Debug, Deserialize)]
pub(super) struct GroqMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, skip_deserializing)]
    pub parts: Option<Vec<GroqContentPart>>,
    #[serde(default)]
    pub tool_calls: Option<Vec<GroqToolCall>>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Reasoning returned by a reasoning model (`reasoning_content` or `reasoning`);
    /// response only, never serialized into a request.
    #[serde(default)]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
}

/// One part of a multimodal Chat Completions message.
#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum GroqContentPart {
    Text { text: String },
    ImageUrl { image_url: GroqImageUrl },
}

/// `{"url": "data:<media>;base64,<data>"}` or a remote URL.
#[derive(Debug, Serialize, PartialEq)]
pub(super) struct GroqImageUrl {
    pub url: String,
}

impl Serialize for GroqMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("role", &self.role)?;
        if let Some(parts) = &self.parts {
            map.serialize_entry("content", parts)?;
        } else if let Some(content) = &self.content {
            map.serialize_entry("content", content)?;
        }
        if let Some(v) = &self.tool_calls {
            map.serialize_entry("tool_calls", v)?;
        }
        if let Some(v) = &self.tool_call_id {
            map.serialize_entry("tool_call_id", v)?;
        }
        if let Some(v) = &self.name {
            map.serialize_entry("name", v)?;
        }
        map.end()
    }
}

/// Tool call in Groq format
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct GroqToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: GroqFunctionCall,
}

/// Function call details
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct GroqFunctionCall {
    pub name: String,
    pub arguments: String,
}

/// Tool definition for Groq (OpenAI-compatible)
#[derive(Debug, Serialize)]
pub(super) struct GroqToolDefinition {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: GroqFunctionDefinition,
}

/// Function definition for tools
#[derive(Debug, Serialize)]
pub(super) struct GroqFunctionDefinition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<serde_json::Value>,
}

/// Groq chat completion response (OpenAI-compatible)
#[derive(Debug, Deserialize)]
pub(super) struct GroqChatResponse {
    pub id: String,
    pub model: String,
    pub choices: Vec<GroqChoice>,
    pub usage: GroqUsage,
}

/// Response choice
#[derive(Debug, Deserialize)]
pub(super) struct GroqChoice {
    pub index: usize,
    pub message: GroqMessage,
    pub finish_reason: Option<String>,
}

/// Usage statistics
#[derive(Debug, Deserialize)]
pub(super) struct GroqUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

/// Groq models list response
#[derive(Debug, Deserialize)]
pub(super) struct GroqModelsResponse {
    pub data: Vec<GroqModel>,
}

/// Groq model object.
///
/// This client also serves `AIProvider::Custom` — any OpenAI-shaped gateway —
/// so it carries the two extension keys such a gateway may publish alongside
/// OpenAI's four standard ones:
///
/// - `kind`: `"chat"` | `"embedding"`. An OPEN set to us: an unrecognised
///   value is an unknown, never an error.
/// - `dimensions`: the embedding output width, present iff `kind ==
///   "embedding"`.
///
/// Both are `Option` + `#[serde(default)]`, and this struct must never gain
/// `deny_unknown_fields` — that attribute is what turns an additive change on
/// either side of the wire into an outage. Real Groq publishes neither key, so
/// `AIProvider::Groq` behaviour is unchanged.
#[derive(Debug, Deserialize)]
pub(super) struct GroqModel {
    pub id: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub owned_by: String,
    #[serde(default)]
    pub active: Option<bool>,
    /// Gateway extension: what the model is for.
    #[serde(default)]
    pub kind: Option<String>,
    /// Gateway extension: embedding output width. Hashed into the embedder
    /// identity downstream, so it is never guessed when absent.
    #[serde(default)]
    pub dimensions: Option<u64>,
}

// --- Streaming types (OpenAI-compatible SSE format) ---

/// A single SSE chunk from Groq's streaming chat completions endpoint.
#[derive(Debug, Deserialize)]
pub(super) struct GroqStreamChunk {
    #[serde(default)]
    pub id: String,
    pub choices: Vec<GroqStreamChoice>,
    #[serde(default)]
    pub usage: Option<GroqUsage>,
    #[serde(default)]
    pub model: Option<String>,
    /// Groq-specific metadata. In streaming mode Groq does NOT put `usage` at
    /// the top level — it arrives nested in `x_groq.usage` on the final chunk.
    #[serde(default)]
    pub x_groq: Option<GroqXGroq>,
}

/// The `x_groq` payload attached to the final streaming chunk.
#[derive(Debug, Deserialize)]
pub(super) struct GroqXGroq {
    #[serde(default)]
    pub usage: Option<GroqUsage>,
}

/// A choice inside a streaming chunk.
#[derive(Debug, Deserialize)]
pub(super) struct GroqStreamChoice {
    #[serde(default)]
    pub index: usize,
    pub delta: GroqStreamDelta,
    pub finish_reason: Option<String>,
}

/// The delta payload inside a streaming choice.
#[derive(Debug, Deserialize)]
pub(super) struct GroqStreamDelta {
    pub role: Option<String>,
    pub content: Option<String>,
    /// Reasoning delta (`reasoning_content` on most providers, `reasoning` on Groq).
    #[serde(default)]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    pub tool_calls: Option<Vec<GroqStreamToolCall>>,
}

/// A tool call delta in a streaming chunk.
#[derive(Debug, Deserialize)]
pub(super) struct GroqStreamToolCall {
    pub index: usize,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub call_type: Option<String>,
    pub function: Option<GroqStreamFunctionCall>,
}

/// Function call delta in a streaming tool call.
#[derive(Debug, Deserialize)]
pub(super) struct GroqStreamFunctionCall {
    pub name: Option<String>,
    pub arguments: Option<String>,
}
