//! Reasoning ("thinking") text returned by OpenAI-compatible providers.
//!
//! Providers disagree on the field name: `reasoning_content` (DeepSeek, vLLM,
//! many gateways) or `reasoning` (Groq, OpenRouter). Some send both with the
//! same text, so the two are deserialized as separate fields and one is picked
//! here, never concatenated.

/// The reasoning a message or delta carries: `reasoning_content` first, then
/// `reasoning`; empty text counts as absent.
pub(crate) fn pick(reasoning_content: Option<&str>, reasoning: Option<&str>) -> Option<String> {
    reasoning_content
        .filter(|r| !r.is_empty())
        .or_else(|| reasoning.filter(|r| !r.is_empty()))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::pick;

    #[test]
    fn prefers_reasoning_content_and_never_concatenates() {
        assert_eq!(pick(Some("a"), Some("a")).as_deref(), Some("a"));
        assert_eq!(pick(None, Some("b")).as_deref(), Some("b"));
        assert_eq!(pick(Some(""), Some("b")).as_deref(), Some("b"));
        assert_eq!(pick(Some(""), None), None);
        assert_eq!(pick(None, None), None);
    }
}
