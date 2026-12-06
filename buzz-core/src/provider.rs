/// One turn of a conversation — the unit `InferenceProvider::generate`
/// receives. `role` is `"user"` or `"assistant"` (OpenAI convention; the
/// Gemini provider maps `"assistant"` to Gemini's `"model"` role).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

impl ChatTurn {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
        }
    }
}

/// Render a conversation the way string-prompt backends (HuggingFace's
/// `inputs`, the sensitivity scanner's view of what would leave the
/// machine) need it: `role: content` per line, oldest first.
pub fn render_conversation(messages: &[ChatTurn]) -> String {
    messages
        .iter()
        .map(|m| format!("{}: {}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Response from any inference provider, local or cloud. Token counts are
/// kept split (not pre-priced) so cost is always computed in exactly one
/// place — `crate::core::cost::calculate_cost` — instead of each provider
/// hardcoding its own per-token rate.
#[derive(Debug, Clone)]
pub struct ProviderResponse {
    pub content: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Total wall-clock time the request took, in milliseconds — local
    /// reports the engine's own real prefill+generate timing; cloud
    /// providers measure the HTTP round trip.
    pub elapsed_ms: f64,
}

impl ProviderResponse {
    /// Output tokens per second. 0.0 if elapsed_ms is 0 (e.g. a mocked or
    /// instant response) rather than dividing by zero.
    pub fn tokens_per_second(&self) -> f64 {
        if self.elapsed_ms <= 0.0 {
            0.0
        } else {
            self.output_tokens as f64 / (self.elapsed_ms / 1000.0)
        }
    }
}

/// Common contract for every inference backend — the local on-device engine
/// and every cloud provider implement the same trait, so callers dispatch
/// through one code path instead of branching on "is this local or cloud."
///
/// `messages` is the FULL conversation, oldest first, ending with the
/// message being answered now. Each backend consumes it the way that
/// backend keeps context:
///   - local: the engine's KV cache already holds every earlier turn, so
///     only the last message is fed in — feeding the full history would
///     duplicate it.
///   - cloud (OpenAI/Gemini-shaped): the HTTP API is stateless, so the
///     whole conversation is sent as the request's message array.
///
/// Callers that want a one-shot, memoryless exchange pass a single-element
/// slice — identical to the old single-prompt behavior.
///
/// `on_token` is called for each incrementally decoded piece, for providers
/// that support streaming (currently the local engine and Groq/Gemini);
/// providers that only return a full response at once simply never call
/// it. Returning `false` from `on_token` asks the provider to stop
/// generating — the mid-stream abort signal (ESC in the TUI). Providers
/// keep whatever has already streamed and return it as a normal response;
/// providers that cannot observe per-token delivery (HuggingFace's
/// non-streaming API, the local engine's blocking callback) simply ignore
/// the return value and run to completion.
///
/// `Send` bound on both `on_token` and the error type: buzz-gateway calls
/// this from Axum handlers on a multi-threaded Tokio runtime, where the
/// whole handler future (and anything `tokio::spawn`ed for streaming) must
/// be `Send`. Costs buzz-cli nothing — its own closures (capturing a bool
/// flag, a stdout handle, etc.) and error sources (`String`, `reqwest`,
/// `serde_json`) already satisfy `Send`/`Send + Sync`.
///
/// The local engine itself is a separate story: `qfz3_engine::Engine` wraps
/// ggml raw pointers and is not `Send`/`Sync` at all, trait bound or not.
/// buzz-gateway never calls `LocalProvider::generate` directly — it runs
/// the engine on one dedicated thread behind `local_engine::LocalEngine`,
/// per qfz3-engine's own documented safety invariant (see that module).
#[allow(async_fn_in_trait)]
pub trait InferenceProvider {
    async fn generate(
        &mut self,
        messages: &[ChatTurn],
        on_token: &mut (dyn FnMut(&str) -> bool + Send),
    ) -> Result<ProviderResponse, Box<dyn std::error::Error + Send + Sync>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(output_tokens: u64, elapsed_ms: f64) -> ProviderResponse {
        ProviderResponse {
            content: String::new(),
            input_tokens: 0,
            output_tokens,
            elapsed_ms,
        }
    }

    #[test]
    fn tokens_per_second_computes_rate() {
        let resp = response(100, 2000.0); // 100 tokens in 2 seconds
        assert!((resp.tokens_per_second() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn tokens_per_second_is_zero_when_elapsed_is_zero() {
        assert_eq!(response(100, 0.0).tokens_per_second(), 0.0);
        assert_eq!(response(100, -5.0).tokens_per_second(), 0.0);
    }

    #[test]
    fn render_conversation_preserves_order_and_roles() {
        let convo = vec![
            ChatTurn::user("hi"),
            ChatTurn::assistant("hello"),
            ChatTurn::user("bye"),
        ];
        assert_eq!(
            render_conversation(&convo),
            "user: hi\nassistant: hello\nuser: bye"
        );
    }

    #[test]
    fn render_conversation_empty_is_empty() {
        assert_eq!(render_conversation(&[]), "");
    }
}
