pub mod bazarlink;
pub mod gemini;
pub mod groq;
pub mod huggingface;
pub mod local;
pub mod sse;

pub use bazarlink::BazaarLinkProvider;
pub use gemini::GeminiProvider;
pub use groq::GroqProvider;
pub use huggingface::HuggingFaceProvider;
pub use local::LocalProvider;

/// Shared HTTP client for every cloud provider. Bounded connect + total
/// request timeouts — without these, one hung provider stalls the session
/// (or a gateway request) indefinitely, because `Client::new()` never
/// times out. 180s total covers a full 1024-token streamed generation on
/// the slowest of the configured providers with headroom.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .expect("static reqwest client configuration is valid")
}
