//! The overlay's state contract. Rust owns ALL timing and wording; the
//! webview only renders. States: listening | processing | success | error
//! | hidden. Durations come from the approved design (art2-pill.png).

use crate::gemini::GeminiError;
use crate::groq::GroqError;
use crate::phonon::PhononError;

pub const FADE_MS: u64 = 240;
pub const SUCCESS_HOLD_MS: u64 = 400;
pub const ERROR_HOLD_MS: u64 = 2000;

pub fn ui_payload(state: &str, message: &str) -> serde_json::Value {
    serde_json::json!({ "state": state, "message": message })
}

/// Spec §6 error table: (short pill message, detail for the log).
/// Reading the detail here is also what finally consumes the error
/// payloads M1 left unread (the old dead-code warnings).
pub fn describe_groq_error(err: &GroqError) -> (&'static str, String) {
    match err {
        GroqError::Unauthorized => ("Invalid API key", String::new()),
        GroqError::Network(detail) => ("Couldn't reach Groq", detail.clone()),
        GroqError::Server(detail) => ("Groq error", detail.clone()),
    }
}

pub fn describe_gemini_error(err: &GeminiError) -> (&'static str, String) {
    match err {
        GeminiError::Unauthorized => ("Invalid Google key", String::new()),
        GeminiError::Network(detail) => ("Couldn't reach Google", detail.clone()),
        GeminiError::Server(detail) => ("Google error", detail.clone()),
    }
}

/// Unreachable/Crashed trigger a server restart in the pipeline, so the pill
/// says so rather than asking the user to do anything.
pub fn describe_phonon_error(err: &PhononError) -> (&'static str, String) {
    match err {
        PhononError::Unreachable(detail) | PhononError::Crashed(detail) => {
            ("Local model restarting", detail.clone())
        }
        PhononError::Busy(detail) => ("Local model busy", detail.clone()),
        PhononError::Rejected(detail) => ("Local model error", detail.clone()),
    }
}

/// Why the local model couldn't take a dictation. The pipeline picks one;
/// the wording lives here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhononUnavailable {
    /// Launched, still loading the model (~30-60 s).
    Loading,
    /// The last launch died before it finished loading; one more try is on.
    FailedToStart,
    /// Launches keep dying while loading; no more tries until the provider
    /// or folder changes in Settings, which shows the detail.
    GaveUp,
    /// The runtime folder is missing or incomplete.
    Missing,
    /// Another provider was selected mid-take, so the server was shut down.
    Stopped,
}

impl PhononUnavailable {
    /// Shown when the take is refused.
    pub fn message(self) -> &'static str {
        match self {
            PhononUnavailable::Loading => "Local model loading…",
            PhononUnavailable::FailedToStart => "Local model failed to start",
            PhononUnavailable::GaveUp => "Local model failed to start · see Settings",
            PhononUnavailable::Missing => "Phonon runtime not found",
            PhononUnavailable::Stopped => "Local model stopped",
        }
    }

    /// Shown at the release of a press refused for this reason: the first
    /// pill has faded by then while the user was still talking.
    pub fn not_recorded_message(self) -> &'static str {
        match self {
            PhononUnavailable::Loading => "Not recorded · local model loading",
            PhononUnavailable::FailedToStart | PhononUnavailable::GaveUp => {
                "Not recorded · local model failed to start"
            }
            PhononUnavailable::Missing => "Not recorded · Phonon runtime not found",
            PhononUnavailable::Stopped => "Not recorded · local model stopped",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groq::GroqError;

    #[test]
    fn payload_shape() {
        let p = ui_payload("error", "Couldn't reach Groq");
        assert_eq!(p["state"], "error");
        assert_eq!(p["message"], "Couldn't reach Groq");
        let p = ui_payload("listening", "");
        assert_eq!(p["message"], "");
    }

    #[test]
    fn error_descriptions_match_spec() {
        let (msg, detail) = describe_groq_error(&GroqError::Unauthorized);
        assert_eq!(msg, "Invalid API key");
        assert_eq!(detail, "");

        let (msg, detail) = describe_groq_error(&GroqError::Network("dns fail".into()));
        assert_eq!(msg, "Couldn't reach Groq");
        assert_eq!(detail, "dns fail");

        let (msg, detail) = describe_groq_error(&GroqError::Server("HTTP 500".into()));
        assert_eq!(msg, "Groq error");
        assert_eq!(detail, "HTTP 500");

        let (msg, detail) = describe_gemini_error(&GeminiError::Network("dns fail".into()));
        assert_eq!(msg, "Couldn't reach Google");
        assert_eq!(detail, "dns fail");

        let (msg, detail) =
            describe_phonon_error(&PhononError::Unreachable("connection refused".into()));
        assert_eq!(msg, "Local model restarting");
        assert_eq!(detail, "connection refused");

        let (msg, detail) = describe_phonon_error(&PhononError::Crashed("HTTP 500".into()));
        assert_eq!(msg, "Local model restarting");
        assert_eq!(detail, "HTTP 500");

        let (msg, detail) = describe_phonon_error(&PhononError::Busy("HTTP 503".into()));
        assert_eq!(msg, "Local model busy");
        assert_eq!(detail, "HTTP 503");

        let (msg, detail) = describe_phonon_error(&PhononError::Rejected("HTTP 413".into()));
        assert_eq!(msg, "Local model error");
        assert_eq!(detail, "HTTP 413");
    }

    #[test]
    fn phonon_unavailable_messages_fit_the_pill() {
        use crate::position::{pill_width_for, PILL_MAX_LOGICAL_W};
        let all = [
            PhononUnavailable::Loading,
            PhononUnavailable::FailedToStart,
            PhononUnavailable::GaveUp,
            PhononUnavailable::Missing,
            PhononUnavailable::Stopped,
        ];
        for reason in all {
            for message in [reason.message(), reason.not_recorded_message()] {
                assert!(pill_width_for(message) < PILL_MAX_LOGICAL_W, "{message}");
            }
        }
        assert_eq!(PhononUnavailable::Loading.message(), "Local model loading…");
        assert_eq!(
            PhononUnavailable::GaveUp.message(),
            "Local model failed to start · see Settings"
        );
        assert_eq!(
            PhononUnavailable::FailedToStart.not_recorded_message(),
            "Not recorded · local model failed to start"
        );
    }

    #[test]
    fn durations_match_design() {
        assert_eq!(FADE_MS, 240);
        assert_eq!(SUCCESS_HOLD_MS, 400);
        assert_eq!(ERROR_HOLD_MS, 2000);
    }
}
