use reqwest::Client;
use serde_json::{json, Value};
use std::error::Error;

use super::sse::for_each_sse_data;
use buzz_core::{ChatTurn, InferenceProvider, ProviderResponse};

// gemini-1.5-flash (the original default here) has been fully retired —
// confirmed live against /v1beta/models, a 404 even with a valid key.
// Using the "-latest" alias instead of a dated snapshot this time, so it
// tracks Google's current fast/cheap tier automatically instead of going
// stale the same way again.
const DEFAULT_MODEL: &str = "gemini-flash-latest";

pub struct GeminiProvider {
    client: Client,
    api_key: String,
    model: String,
}

impl GeminiProvider {
    pub fn new(api_key: String, model: Option<String>) -> Self {
        Self {
            client: super::http_client(),
            api_key,
            model: model.unwrap_or_else(|| DEFAULT_MODEL.to_string()),
        }
    }
}

/// Gemini's `contents` role vocabulary is "user"/"model", not OpenAI's
/// "user"/"assistant".
fn to_gemini_contents(messages: &[ChatTurn]) -> Value {
    let contents: Vec<Value> = messages
        .iter()
        .map(|m| {
            json!({
                "role": if m.role == "assistant" { "model" } else { m.role.as_str() },
                "parts": [{"text": m.content}],
            })
        })
        .collect();
    json!(contents)
}

impl InferenceProvider for GeminiProvider {
    async fn generate(
        &mut self,
        messages: &[ChatTurn],
        on_token: &mut (dyn FnMut(&str) -> bool + Send),
    ) -> Result<ProviderResponse, Box<dyn Error + Send + Sync>> {
        // streamGenerateContent + alt=sse is Gemini's documented streaming
        // endpoint — same request body as generateContent, different path
        // suffix and an SSE response instead of one JSON blob.
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent?alt=sse",
            self.model
        );

        let start = std::time::Instant::now();
        let response = self
            .client
            .post(&url)
            // Key goes in a header, never the URL — query strings leak into
            // proxy logs, reqwest debug output, and error messages.
            .header("x-goog-api-key", &self.api_key)
            .header("Content-Type", "application/json")
            .json(&json!({
                "contents": to_gemini_contents(messages),
                "generationConfig": {"temperature": 0.7, "maxOutputTokens": 1024}
            }))
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await?;
            return Err(format!("Gemini {} - {}", status, body).into());
        }

        let mut content = String::new();
        // Set when the caller's on_token returns false — the mid-stream
        // abort signal. The stream stops reading and whatever already
        // streamed is returned as a normal (partial) response.
        let mut aborted = false;
        let mut real_input_tokens: Option<u64> = None;
        let mut real_output_tokens: Option<u64> = None;

        for_each_sse_data(response, |data| {
            let Ok(chunk) = serde_json::from_str::<Value>(data) else {
                return true;
            };
            if let Some(piece) = chunk["candidates"][0]["content"]["parts"][0]["text"].as_str() {
                content.push_str(piece);
                if !on_token(piece) {
                    aborted = true;
                    return false; // caller aborted — keep what streamed, stop reading
                }
            }
            if let Some(usage) = chunk.get("usageMetadata") {
                real_input_tokens = usage["promptTokenCount"].as_u64();
                real_output_tokens = usage["candidatesTokenCount"].as_u64();
            }
            true
        })
        .await?;

        if content.is_empty() && !aborted {
            return Err("No content in Gemini response".into());
        }

        let total_chars: usize = messages.iter().map(|m| m.content.len()).sum();
        let input_tokens = real_input_tokens.unwrap_or_else(|| (total_chars as u64 / 4).max(1));
        let output_tokens = real_output_tokens.unwrap_or_else(|| (content.len() as u64 / 4).max(1));

        Ok(ProviderResponse {
            content,
            input_tokens,
            output_tokens,
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_role_maps_to_gemini_model_role() {
        let convo = vec![ChatTurn::user("hi"), ChatTurn::assistant("hello")];
        let contents = to_gemini_contents(&convo);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"][0]["text"], "hello");
    }

    #[test]
    fn unknown_roles_pass_through_as_user_shaped() {
        let convo = vec![ChatTurn {
            role: "system".to_string(),
            content: "be terse".to_string(),
        }];
        let contents = to_gemini_contents(&convo);
        assert_eq!(contents[0]["role"], "system");
    }
}
