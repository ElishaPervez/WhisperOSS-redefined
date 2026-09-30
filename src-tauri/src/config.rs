//! Persisted settings (spec §4). Every field has a default and the file is
//! corrupt-tolerant: a bad or missing config.json can never brick the app.
//! The API key is NOT here — it lives in Windows Credential Manager (M1).

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const DEFAULT_GROQ_MODEL: &str = "whisper-large-v3-turbo";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-3.5-transcribe-live";
pub const DEFAULT_PREROLL_MS: u32 = 500;
pub const DEFAULT_POSTROLL_MS: u32 = 250;
pub const DEFAULT_PHONON_RUNTIME_DIR: &str =
    r"C:\projects (code)\15. WhisperOSS redefined\phonon-runtime";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptionProvider {
    Groq,
    Gemini,
    /// Local GPU model served by the app-owned Phonon server ("Phonon (this PC)").
    Phonon,
}

impl Default for TranscriptionProvider {
    fn default() -> Self {
        Self::Groq
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Hold-to-dictate combo: lowercase key names, e.g. ["ctrl","win"] or
    /// ["ctrl","space"]. Validated by hotkey_logic::parse_combo.
    pub hotkey: Vec<String>,
    pub use_formatter: bool,
    pub casual_mode: bool,
    /// Input device by NAME (indexes shift between sessions). None = default.
    pub input_device: Option<String>,
    /// "auto" | "light" | "dark" (consumed by the settings window in M3b).
    pub theme: String,
    pub run_on_startup: bool,
    /// Custom vocabulary sent as the Whisper `prompt` field (spec: custom
    /// vocabulary, 2026-08-09). Empty = feature off, field omitted from the
    /// request.
    pub vocabulary: Vec<String>,
    /// Only this provider receives recorded audio. Provider-specific values
    /// remain stored when the user switches away and back.
    pub transcription_provider: TranscriptionProvider,
    pub groq_model: String,
    pub gemini_model: String,
    /// Shows interim transcribed text on the overlay pill while speaking (Google).
    pub show_live_transcript: bool,
    /// Audio buffer in ms captured before hotkey press (eliminates first-word clipping).
    pub preroll_ms: u32,
    /// Audio buffer in ms captured after hotkey release (eliminates last-word clipping).
    pub postroll_ms: u32,
    /// Folder holding the Phonon runtime (python\, server\, model\). Stored
    /// even while another provider is selected so switching back needs no
    /// re-entry.
    pub phonon_runtime_dir: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            hotkey: vec!["ctrl".into(), "win".into()],
            use_formatter: false,
            casual_mode: false,
            input_device: None,
            theme: "auto".into(),
            run_on_startup: true,
            vocabulary: Vec::new(),
            transcription_provider: TranscriptionProvider::Groq,
            groq_model: DEFAULT_GROQ_MODEL.into(),
            gemini_model: DEFAULT_GEMINI_MODEL.into(),
            show_live_transcript: true,
            preroll_ms: DEFAULT_PREROLL_MS,
            postroll_ms: DEFAULT_POSTROLL_MS,
            phonon_runtime_dir: DEFAULT_PHONON_RUNTIME_DIR.into(),
        }
    }
}

pub fn from_json(text: &str) -> Config {
    let mut config: Config = serde_json::from_str(text).unwrap_or_default();
    if config.gemini_model == "gemini-3.5-transcribe" {
        config.gemini_model = DEFAULT_GEMINI_MODEL.into();
    }
    // A blank folder can never launch the server; fall back to the known one.
    if config.phonon_runtime_dir.trim().is_empty() {
        config.phonon_runtime_dir = DEFAULT_PHONON_RUNTIME_DIR.into();
    }
    config
}

pub fn to_json(cfg: &Config) -> String {
    serde_json::to_string_pretty(cfg).expect("config serializes")
}

fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    let dir = PathBuf::from(base).join("WhisperOSS");
    fs::create_dir_all(&dir).ok()?;
    Some(dir.join("config.json"))
}

pub fn load() -> Config {
    config_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|t| from_json(&t))
        .unwrap_or_default()
}

pub fn save(cfg: &Config) {
    if let Some(p) = config_path() {
        let _ = fs::write(p, to_json(cfg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert_eq!(c.hotkey, vec!["ctrl".to_string(), "win".to_string()]);
        assert!(!c.use_formatter);
        assert!(!c.casual_mode);
        assert_eq!(c.input_device, None);
        assert_eq!(c.theme, "auto");
        assert!(c.run_on_startup);
        assert!(c.vocabulary.is_empty());
        assert_eq!(c.transcription_provider, TranscriptionProvider::Groq);
        assert_eq!(c.groq_model, DEFAULT_GROQ_MODEL);
        assert_eq!(c.gemini_model, DEFAULT_GEMINI_MODEL);
        assert_eq!(c.gemini_model, "gemini-3.5-transcribe-live");
        assert!(c.show_live_transcript);
        assert_eq!(c.preroll_ms, DEFAULT_PREROLL_MS);
        assert_eq!(c.postroll_ms, DEFAULT_POSTROLL_MS);
        assert_eq!(c.phonon_runtime_dir, DEFAULT_PHONON_RUNTIME_DIR);
    }

    #[test]
    fn partial_json_fills_missing_fields_with_defaults() {
        let c = from_json(r#"{ "use_formatter": true }"#);
        assert!(c.use_formatter);
        assert_eq!(c.hotkey, vec!["ctrl".to_string(), "win".to_string()]);
        assert_eq!(c.theme, "auto");
        assert!(c.vocabulary.is_empty());
        assert_eq!(c.transcription_provider, TranscriptionProvider::Groq);
        assert_eq!(c.gemini_model, DEFAULT_GEMINI_MODEL);
        assert!(c.show_live_transcript);
        assert_eq!(c.preroll_ms, DEFAULT_PREROLL_MS);
        assert_eq!(c.postroll_ms, DEFAULT_POSTROLL_MS);
        assert_eq!(c.phonon_runtime_dir, DEFAULT_PHONON_RUNTIME_DIR);
    }

    #[test]
    fn phonon_provider_parses() {
        let c = from_json(r#"{ "transcription_provider": "phonon" }"#);
        assert_eq!(c.transcription_provider, TranscriptionProvider::Phonon);
        assert_eq!(c.phonon_runtime_dir, DEFAULT_PHONON_RUNTIME_DIR);
    }

    #[test]
    fn empty_phonon_runtime_dir_migrates_to_default() {
        let c = from_json(r#"{ "phonon_runtime_dir": "   " }"#);
        assert_eq!(c.phonon_runtime_dir, DEFAULT_PHONON_RUNTIME_DIR);
        let c = from_json(r#"{ "phonon_runtime_dir": "" }"#);
        assert_eq!(c.phonon_runtime_dir, DEFAULT_PHONON_RUNTIME_DIR);
    }

    #[test]
    fn corrupt_json_falls_back_to_defaults() {
        let c = from_json("{ not valid json !!");
        assert_eq!(c, Config::default());
    }

    #[test]
    fn saved_completed_audio_model_migrates_to_live() {
        let c = from_json(
            r#"{
                "transcription_provider": "gemini",
                "gemini_model": "gemini-3.5-transcribe"
            }"#,
        );

        assert_eq!(c.gemini_model, "gemini-3.5-transcribe-live");
        assert!(c.show_live_transcript);
        assert_eq!(c.preroll_ms, DEFAULT_PREROLL_MS);
        assert_eq!(c.postroll_ms, DEFAULT_POSTROLL_MS);
    }

    #[test]
    fn roundtrip() {
        let mut c = Config::default();
        c.casual_mode = true;
        c.input_device = Some("Yeti Nano (WASAPI)".into());
        c.vocabulary = vec!["Codex".into(), "Claude Code".into()];
        c.transcription_provider = TranscriptionProvider::Gemini;
        c.gemini_model = "gemini-test-model".into();
        c.show_live_transcript = false;
        c.preroll_ms = 400;
        c.postroll_ms = 300;
        assert_eq!(from_json(&to_json(&c)), c);
    }

    #[test]
    fn roundtrip_phonon() {
        let mut c = Config::default();
        c.transcription_provider = TranscriptionProvider::Phonon;
        c.phonon_runtime_dir = r"D:\models\phonon-runtime".into();
        let json = to_json(&c);
        assert!(json.contains(r#""transcription_provider": "phonon""#));
        assert_eq!(from_json(&json), c);
    }
}
