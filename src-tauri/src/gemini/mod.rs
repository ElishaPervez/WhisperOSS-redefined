//! Gemini Live transcription & REST client modules.
//!
//! Submodules:
//! - `client`: REST client for key validation and whole-recording transcription.
//! - `protocol`: Wire formats, message serialization, and WebSocket decoding.
//! - `transcript_buffer`: State machine tracking interim vs finalized text tokens.
//! - `live`: Streaming WebSocket actor, connection lifecycle, pre-warming, and queueing.

mod client;
mod live;
mod protocol;
mod transcript_buffer;

#[cfg(test)]
mod tests;

pub use client::GeminiClient;
pub use live::GeminiLive;
pub use live::LiveReport;
pub use live::UtteranceId;
#[allow(unused_imports)]
pub use live::GeminiAudioSink;
pub use protocol::{PROD_BASE_URL, PROD_WS_URL};
#[cfg(test)]
#[allow(unused_imports)]
pub use transcript_buffer::{ServerSignal, TranscriptBuffer};

/// Live models stream over the WebSocket; every other model gets the whole
/// recording in one request after release. Google names them `...-live...`.
/// Settings (settings.js) uses the same rule to show the selected mode.
pub fn is_live_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("-live")
}

#[derive(Debug)]
pub enum GeminiError {
    Unauthorized,
    Network(String),
    Server(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveConfig {
    pub key: String,
    pub model: String,
    pub vocabulary: Vec<String>,
    pub smart: bool,
}
