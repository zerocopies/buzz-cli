use reqwest::Client;
use serde_json::{json, Value};
use std::error::Error;

use super::sse::for_each_sse_data;
use buzz_core::{ChatTurn, InferenceProvider, ProviderResponse};

const GROQ_ENDPOINT: &str = "https://api.groq.com/openai/v1/chat/completions";

pub struct GroqProvider {
    client: Client,
    api_key: String,
    model: String,
}

impl GroqProvider {
    pub fn new(api_key: String, model: Option<String>) -> Self {
        Self {
            client: super::http_client(),
            api_key,
            model: model.unwrap_or_else(|| "llama-3.3-70b-versatile".to_string()),
        }
    }

    #[allow(dead_code)] // reserved for a future "test API key" command
    pub async fn test_connection(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        let response = self
            .client
            .post(GROQ_ENDPOINT)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&json!({
                "model": self.model,
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 1
            }))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(format!("Groq auth failed: {}", response.status()).into());
        }
        Ok(())
    }
}

impl InferenceProvider for GroqProvider {
    async fn generate(
        &mut self,
        messages: &[ChatTurn],
        on_token: &mut (dyn FnMut(&str) -> bool + Send),
    ) -> Result<ProviderResponse, Box<dyn Error + Send + Sync>> {
        let start = std::time::Instant::now();
        let response = self
            .client
            .post(GROQ_ENDPOINT)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&json!({
                "model": self.model,
                "messages": messages,
                "temperature": 0.7,
                "max_tokens": 1024,
                "stream": true
            }))
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await?;
            return Err(format!("Groq {} - {}", status, body).into());
        }

        let mut content = String::new();
        // Set when the caller's on_token returns false — the mid-stream
        // abort signal. The stream stops reading and whatever already
        // streamed is returned as a normal (partial) response.
        let mut aborted = false;
        // Real usage, if a chunk happens to include it (OpenAI-compatible
        // APIs vary on this); falls back to a length-based estimate below
        // if never populated, same conservative approach already used for
        // Gemini/HuggingFace rather than depending on an unconfirmed field.
        let mut real_input_tokens: Option<u64> = None;
        let mut real_output_tokens: Option<u64> = None;

        for_each_sse_data(response, |data| {
            let Ok(chunk) = serde_json::from_str::<Value>(data) else {
                return true; // skip a malformed chunk rather than aborting the whole stream
            };
            if let Some(piece) = chunk["choices"][0]["delta"]["content"].as_str() {
                content.push_str(piece);
                if !on_token(piece) {
                    aborted = true;
                    return false; // caller aborted — keep what streamed, stop reading
                }
            }
            if let Some(usage) = chunk.get("usage") {
                real_input_tokens = usage["prompt_tokens"].as_u64();
                real_output_tokens = usage["completion_tokens"].as_u64();
            }
            true
        })
        .await?;

        if content.is_empty() && !aborted {
            return Err("No content in Groq response".into());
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
