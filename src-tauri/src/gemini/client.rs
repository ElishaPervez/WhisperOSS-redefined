use std::time::Duration;

use base64::Engine;

use super::GeminiError;

pub struct GeminiClient {
    http: reqwest::blocking::Client,
    base: String,
    key: String,
    model: String,
}

impl GeminiClient {
    pub fn new(key: String, model: String, base_url: String, timeout: Duration) -> GeminiClient {
        let http = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .no_proxy()
            .build()
            .expect("http client");
        GeminiClient {
            http,
            base: base_url.trim_end_matches('/').to_string(),
            key,
            model,
        }
    }

    pub fn validate_key(&self) -> Result<(), GeminiError> {
        let response = self
            .http
            .get(format!("{}/v1beta/models/{}", self.base, self.model))
            .header("x-goog-api-key", &self.key)
            .send()
            .map_err(|err| GeminiError::Network(err.to_string()))?;
        match response.status().as_u16() {
            200 => Ok(()),
            401 | 403 => Err(GeminiError::Unauthorized),
            status => Err(response_error(status, response)),
        }
    }

    /// Transcribe one finished recording. Same retry discipline as Groq: one
    /// retry on network/server failures, none on a rejected key or request.
    pub fn transcribe(
        &self,
        wav: &[u8],
        vocabulary: &[String],
        smart: bool,
    ) -> Result<String, GeminiError> {
        let body = transcribe_request(&self.model, wav, vocabulary, smart);
        match self.transcribe_attempt(&body) {
            Err((_, true)) => self.transcribe_attempt(&body),
            result => result,
        }
        .map_err(|(error, _)| error)
    }

    /// The bool in the error says whether trying again could help.
    fn transcribe_attempt(&self, body: &serde_json::Value) -> Result<String, (GeminiError, bool)> {
        let network = |err: reqwest::Error| (GeminiError::Network(err.to_string()), true);
        let response = self
            .http
            .post(format!("{}/v1beta/interactions", self.base))
            .header("x-goog-api-key", &self.key)
            .json(body)
            .send()
            .map_err(network)?;
        match response.status().as_u16() {
            200 => {
                let value: serde_json::Value = response.json().map_err(network)?;
                if value["status"] != "completed" {
                    return Err((
                        GeminiError::Server(format!("transcription status {}", value["status"])),
                        false,
                    ));
                }
                Ok(transcript_text(&value))
            }
            401 | 403 => Err((GeminiError::Unauthorized, false)),
            status => Err((response_error(status, response), status >= 500)),
        }
    }
}

fn transcribe_request(
    model: &str,
    wav: &[u8],
    vocabulary: &[String],
    smart: bool,
) -> serde_json::Value {
    let mut transcription = serde_json::json!({});
    if smart {
        transcription["mode"] = serde_json::json!("smart");
    }
    if !vocabulary.is_empty() {
        transcription["custom_vocabulary"] = serde_json::json!(vocabulary);
    }
    serde_json::json!({
        "model": model,
        // Interactions are kept on Google's side unless this is off.
        "store": false,
        "input": [{
            "type": "audio",
            "data": base64::engine::general_purpose::STANDARD.encode(wav),
            "mime_type": "audio/wav",
        }],
        "generation_config": { "transcription_config": transcription },
    })
}

/// All text parts of the model's output, in order.
fn transcript_text(interaction: &serde_json::Value) -> String {
    let empty = Vec::new();
    interaction["steps"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|step| step["type"] == "model_output")
        .flat_map(|step| step["content"].as_array().unwrap_or(&empty))
        .filter_map(|content| content["text"].as_str())
        .collect::<String>()
        .trim()
        .to_string()
}

fn response_error(status: u16, response: reqwest::blocking::Response) -> GeminiError {
    let detail = response_detail(status, response);
    let normalized = detail.to_ascii_lowercase();
    if status == 400
        && (normalized.contains("api_key_invalid")
            || normalized.contains("api key not valid")
            || normalized.contains("invalid api key"))
    {
        GeminiError::Unauthorized
    } else {
        GeminiError::Server(detail)
    }
}

fn response_detail(status: u16, response: reqwest::blocking::Response) -> String {
    let body = response.text().unwrap_or_default();
    if body.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {body}")
    }
}
