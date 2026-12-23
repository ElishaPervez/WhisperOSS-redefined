use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use super::client::GeminiClient;
use super::live::GeminiLive;
use super::protocol::{audio_message, setup_message};
use super::transcript_buffer::{ServerSignal, TranscriptBuffer};
use super::{is_live_model, GeminiError, LiveConfig, PROD_WS_URL};

fn client(base: String) -> GeminiClient {
    GeminiClient::new(
        "test-key".into(),
        crate::config::DEFAULT_GEMINI_MODEL.into(),
        base,
        Duration::from_secs(2),
    )
}

/// Answers each connection with the next response; returns the request bodies.
fn serve_http(
    responses: Vec<(&'static str, &'static str)>,
) -> (String, thread::JoinHandle<Vec<serde_json::Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        responses
            .into_iter()
            .map(|(status, body)| {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let json = loop {
                    let read = socket.read(&mut buffer).unwrap();
                    assert!(read > 0, "request ended early");
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        if let Ok(json) = serde_json::from_str(body) {
                            assert!(head.starts_with("POST /v1beta/interactions "));
                            assert!(head.contains("x-goog-api-key: test-key"));
                            break json;
                        }
                    }
                };
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                json
            })
            .collect()
    });
    (format!("http://{address}"), server)
}

const COMPLETED: &str = r#"{"status":"completed","steps":[{"type":"model_output","content":[{"type":"text","text":" Hello world. "}]}]}"#;

fn recorded_client(base: String) -> GeminiClient {
    GeminiClient::new(
        "test-key".into(),
        "gemini-transcribe-1".into(),
        base,
        Duration::from_secs(2),
    )
}

#[test]
fn only_live_models_stream() {
    assert!(is_live_model("gemini-transcribe-live-1"));
    assert!(is_live_model("gemini-3.5-transcribe-live"));
    assert!(!is_live_model("gemini-transcribe-1"));
    assert!(!is_live_model("gemini-3.5-transcribe"));
}

#[test]
fn recorded_transcription_sends_whole_wav_and_preferences() {
    let (base, server) = serve_http(vec![("200 OK", COMPLETED)]);
    let text = recorded_client(base)
        .transcribe(b"RIFF", &["WhisperOSS".into()], true)
        .unwrap();
    assert_eq!(text, "Hello world.");

    let request = &server.join().unwrap()[0];
    assert_eq!(request["model"], "gemini-transcribe-1");
    assert_eq!(request["store"], false);
    assert_eq!(
        request["input"],
        serde_json::json!([{ "type": "audio", "data": "UklGRg==", "mime_type": "audio/wav" }])
    );
    assert_eq!(
        request["generation_config"]["transcription_config"],
        serde_json::json!({ "mode": "smart", "custom_vocabulary": ["WhisperOSS"] })
    );
}

#[test]
fn recorded_transcription_retries_a_server_error_once() {
    let (base, server) = serve_http(vec![
        ("503 Service Unavailable", "{}"),
        ("200 OK", COMPLETED),
    ]);
    let text = recorded_client(base).transcribe(b"RIFF", &[], false).unwrap();
    assert_eq!(text, "Hello world.");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
fn recorded_transcription_reports_a_bad_key_without_retrying() {
    // Only one response is served, so a retry would surface as Network.
    let (base, _server) = serve_http(vec![(
        "400 Bad Request",
        r#"{"error":{"message":"API key not valid."}}"#,
    )]);
    assert!(matches!(
        recorded_client(base).transcribe(b"RIFF", &[], false),
        Err(GeminiError::Unauthorized)
    ));
}

#[test]
fn recorded_transcription_rejects_an_unfinished_interaction() {
    let (base, _server) = serve_http(vec![("200 OK", r#"{"status":"failed"}"#)]);
    assert!(matches!(
        recorded_client(base).transcribe(b"RIFF", &[], false),
        Err(GeminiError::Server(_))
    ));
}

#[test]
fn setup_selects_live_text_transcription_with_user_preferences() {
    let message = setup_message(
        "gemini-3.5-transcribe-live",
        &["WhisperOSS".into(), "Tauri".into()],
        true,
    );

    assert_eq!(
        message["setup"]["model"],
        "models/gemini-3.5-transcribe-live"
    );
    assert_eq!(
        message["setup"]["generationConfig"]["responseModalities"],
        serde_json::json!(["TEXT"])
    );
    assert_eq!(message["setup"]["inputAudioTranscription"]["mode"], "SMART");
    assert_eq!(
        message["setup"]["inputAudioTranscription"]["customVocabulary"],
        serde_json::json!(["WhisperOSS", "Tauri"])
    );
    assert_eq!(
        message["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
        true
    );
}

#[test]
fn default_verbatim_setup_matches_minimal_live_sdk_request() {
    let message = setup_message("gemini-3.5-transcribe-live", &[], false);

    assert_eq!(
        message["setup"]["inputAudioTranscription"],
        serde_json::json!({})
    );
    assert_eq!(
        message["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
        true
    );
}

#[test]
fn audio_frame_is_little_endian_pcm_at_16khz() {
    let message = audio_message(&[0, 1, -1]);

    assert_eq!(
        message["realtimeInput"]["audio"]["mimeType"],
        "audio/pcm;rate=16000"
    );
    assert_eq!(message["realtimeInput"]["audio"]["data"], "AAABAP__");
}

#[test]
fn final_transcript_supersedes_interim_text() {
    let mut transcript = TranscriptBuffer::default();
    assert_eq!(
        transcript.ingest(&serde_json::json!({
            "serverContent": { "interimInputTranscription": { "text": "streaming phrase" } }
        })),
        ServerSignal::Continue
    );
    assert_eq!(transcript.text(), "streaming phrase");

    transcript.ingest(&serde_json::json!({
        "serverContent": {
            "inputTranscription": { "text": "finalized complete sentence" },
            "turnComplete": true
        }
    }));
    assert_eq!(transcript.text(), "finalized complete sentence");
}

#[test]
fn unfinished_interim_is_not_lost_at_stream_end() {
    let mut transcript = TranscriptBuffer::default();
    transcript.ingest(&serde_json::json!({
        "serverContent": { "interimInputTranscription": { "text": "trailing words" } }
    }));

    assert_eq!(transcript.text(), "trailing words");
}

#[test]
fn generation_complete_does_not_beat_late_transcription() {
    let mut transcript = TranscriptBuffer::default();

    assert_eq!(
        transcript.ingest(&serde_json::json!({
            "serverContent": { "generationComplete": true }
        })),
        ServerSignal::GenerationComplete
    );
    transcript.ingest(&serde_json::json!({
        "serverContent": {
            "inputTranscription": { "text": "arrived after generation" },
            "turnComplete": true
        }
    }));
    assert_eq!(transcript.text(), "arrived after generation");
}

#[test]
fn live_manager_streams_two_utterances_over_one_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut websocket = tokio_tungstenite::tungstenite::accept_hdr(
            tcp,
            |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
             response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                assert_eq!(request.headers()["x-goog-api-key"], "test-key");
                Ok(response)
            },
        )
        .unwrap();
        let setup: serde_json::Value =
            serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                .unwrap();
        assert_eq!(setup["setup"]["model"], "models/gemini-3.5-transcribe-live");
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Binary(
                br#"{"setupComplete":{}}"#.to_vec().into(),
            ))
            .unwrap();

        for (index, expected) in ["first result", "second result"].into_iter().enumerate() {
            let mut audio_frames = 0;
            let mut activity_started = false;
            loop {
                let value: serde_json::Value = serde_json::from_str(
                    websocket.read().unwrap().into_text().unwrap().as_str(),
                )
                .unwrap();
                if value["realtimeInput"]["activityStart"].is_object() {
                    activity_started = true;
                }
                if value["realtimeInput"]["audio"].is_object() {
                    audio_frames += 1;
                }
                if value["realtimeInput"]["activityEnd"].is_object() {
                    break;
                }
            }
            assert!(activity_started);
            assert!(audio_frames >= 1);
            if index == 0 {
                websocket
                    .send(tokio_tungstenite::tungstenite::Message::Binary(
                        serde_json::json!({
                            "serverContent": { "generationComplete": true }
                        })
                        .to_string()
                        .into_bytes()
                        .into(),
                    ))
                    .unwrap();
                std::thread::sleep(Duration::from_millis(20));
                websocket
                    .send(tokio_tungstenite::tungstenite::Message::Binary(
                        serde_json::json!({
                            "serverContent": {
                                "inputTranscription": { "text": expected }
                            }
                        })
                        .to_string()
                        .into_bytes()
                        .into(),
                    ))
                    .unwrap();
            } else {
                websocket
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        serde_json::json!({
                            "serverContent": {
                                "inputTranscription": { "text": expected },
                                "turnComplete": true
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .unwrap();
            }
        }
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(2));
    let config = LiveConfig {
        key: "test-key".into(),
        model: "gemini-3.5-transcribe-live".into(),
        vocabulary: vec!["WhisperOSS".into()],
        smart: false,
    };
    for expected in ["first result", "second result"] {
        let sink = live.begin(config.clone(), None).unwrap();
        sink.push(vec![700; 1_600], 16_000);
        let result = live
            .finish(sink.id())
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .result
            .unwrap();
        assert_eq!(result, expected);
    }
    server.join().unwrap();
}

#[test]
fn live_manager_streams_interim_chunks() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let _ = websocket.read().unwrap();
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"setupComplete":{}}"#.into(),
            ))
            .unwrap();
        let first_val: serde_json::Value =
            serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                .unwrap();
        assert!(first_val["realtimeInput"]["activityStart"].is_object());
        let _ = websocket.read().unwrap();
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"hello"}}}"#.into(),
            ))
            .unwrap();
        let _ = websocket.read().unwrap();
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"hello world"}}}"#.into(),
            ))
            .unwrap();
        loop {
            let value: serde_json::Value =
                serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                    .unwrap();
            if value["realtimeInput"]["activityEnd"].is_object() {
                break;
            }
        }
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "serverContent": {
                        "inputTranscription": { "text": "hello world" },
                        "turnComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .unwrap();
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(2));
    let (stream_tx, stream_rx) = std::sync::mpsc::channel();
    let sink = live
        .begin(
            LiveConfig {
                key: "test-key".into(),
                model: "gemini-3.5-transcribe-live".into(),
                vocabulary: Vec::new(),
                smart: false,
            },
            Some(stream_tx),
        )
        .unwrap();
    sink.push(vec![700; 1_600], 16_000);
    let first = stream_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(first, "hello");
    sink.push(vec![700; 1_600], 16_000);
    let second = stream_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(second, "hello world");
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .result
        .unwrap();
    assert_eq!(result, "hello world");
    server.join().unwrap();
}

#[test]
fn live_manager_reports_when_final_transcript_never_arrives() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let _ = websocket.read().unwrap();
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"setupComplete":{}}"#.into(),
            ))
            .unwrap();
        loop {
            let value: serde_json::Value =
                serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                    .unwrap();
            if value["realtimeInput"]["activityEnd"].is_object() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(1_500));
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_millis(100));
    let sink = live
        .begin(
            LiveConfig {
                key: "test-key".into(),
                model: "gemini-3.5-transcribe-live".into(),
                vocabulary: Vec::new(),
                smart: false,
            },
            None,
        )
        .unwrap();
    sink.push(vec![700; 1_600], 16_000);
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_millis(500))
        .unwrap()
        .result;

    assert!(matches!(result, Err(GeminiError::Network(_))));
    server.join().unwrap();
}

#[test]
fn live_manager_retries_quickly_when_server_stalls_after_speech() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let accept_until_activity_end = |listener: &TcpListener| {
            let (tcp, _) = listener.accept().unwrap();
            let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
            let _ = websocket.read().unwrap();
            websocket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    r#"{"setupComplete":{}}"#.into(),
                ))
                .unwrap();
            loop {
                let value: serde_json::Value = serde_json::from_str(
                    websocket.read().unwrap().into_text().unwrap().as_str(),
                )
                .unwrap();
                if value["realtimeInput"]["activityEnd"].is_object() {
                    break;
                }
            }
            websocket
        };

        // First session stays connected but never answers, like an overloaded server.
        let _stalled = accept_until_activity_end(&listener);
        let mut retry = accept_until_activity_end(&listener);
        retry
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "serverContent": {
                        "inputTranscription": { "text": "recovered" },
                        "turnComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(15));
    let sink = live
        .begin(
            LiveConfig {
                key: "test-key".into(),
                model: "gemini-3.5-transcribe-live".into(),
                vocabulary: Vec::new(),
                smart: false,
            },
            None,
        )
        .unwrap();
    sink.push(vec![700; 1_600], 16_000);
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .expect("retry should start well before the 15 s request timeout")
        .result
        .unwrap();

    assert_eq!(result, "recovered");
    server.join().unwrap();
}

#[test]
fn setup_failure_is_preserved_until_recording_finishes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let _ = websocket.read().unwrap();
        websocket.close(None).unwrap();
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_millis(200));
    let sink = live
        .begin(
            LiveConfig {
                key: "test-key".into(),
                model: "gemini-3.5-transcribe-live".into(),
                vocabulary: Vec::new(),
                smart: false,
            },
            None,
        )
        .unwrap();
    sink.push(vec![700; 1_600], 16_000);
    std::thread::sleep(Duration::from_millis(250));
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .result;

    assert!(matches!(
        result,
        Err(GeminiError::Network(detail))
            if detail == "Live connection closed during setup"
    ));
}

#[test]
fn rejected_key_is_reported_during_validation() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf);
        socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nconnection: close\r\n\r\n{}")
            .unwrap();
    });
    assert!(matches!(
        client(format!("http://{addr}")).validate_key(),
        Err(GeminiError::Unauthorized)
    ));
}

#[test]
fn live_manager_handles_speech_pauses_without_splitting_session() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let _ = websocket.read().unwrap(); // setup
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"setupComplete":{}}"#.into(),
            ))
            .unwrap();
        let _ = websocket.read().unwrap(); // activityStart
        let _ = websocket.read().unwrap(); // first audio chunk
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"speaking part one"}}}"#.into(),
            ))
            .unwrap();
        // Server receives pause audio and subsequent speech until activityEnd
        loop {
            let msg = websocket.read().unwrap();
            if let Ok(text) = msg.into_text() {
                let val: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                if val["realtimeInput"]["activityEnd"].is_object() {
                    break;
                }
            }
        }
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "serverContent": {
                        "inputTranscription": { "text": "speaking part one and then continuing seamlessly" },
                        "turnComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .unwrap();
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(5));
    let sink = live
        .begin(
            LiveConfig {
                key: "test-key".into(),
                model: "gemini-3.5-transcribe-live".into(),
                vocabulary: Vec::new(),
                smart: false,
            },
            None,
        )
        .unwrap();
    sink.push(vec![700; 1_600], 16_000);
    // Wait long enough for interim processing while still recording
    std::thread::sleep(Duration::from_millis(150));
    // Push 2 more seconds of silence (pause)
    sink.push(vec![0; 1_600], 16_000);
    // Push subsequent speech
    sink.push(vec![700; 1_600], 16_000);
    // Release key (finish)
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_millis(800))
        .unwrap()
        .result
        .unwrap();

    assert_eq!(result, "speaking part one and then continuing seamlessly");
    server.join().unwrap();
}

#[test]
fn google_style_400_invalid_key_is_unauthorized() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf);
        socket
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nconnection: close\r\n\r\n{\"error\":{\"status\":\"API_KEY_INVALID\"}}",
            )
            .unwrap();
    });
    assert!(matches!(
        client(format!("http://{addr}")).validate_key(),
        Err(GeminiError::Unauthorized)
    ));
}

#[test]
fn live_manager_sends_activity_start_and_end_wrapping_speech() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let setup: serde_json::Value =
            serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                .unwrap();
        assert_eq!(
            setup["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            true
        );
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"setupComplete":{}}"#.into(),
            ))
            .unwrap();

        // 1. ActivityStart
        let start_msg: serde_json::Value =
            serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                .unwrap();
        assert!(start_msg["realtimeInput"]["activityStart"].is_object());

        // 2. Audio chunks until activityEnd
        let mut audio_chunks = 0;
        loop {
            let msg: serde_json::Value =
                serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                    .unwrap();
            if msg["realtimeInput"]["audio"].is_object() {
                audio_chunks += 1;
            }
            if msg["realtimeInput"]["activityEnd"].is_object() {
                break;
            }
        }
        assert!(audio_chunks >= 1);

        // Respond with full finalized transcript
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "serverContent": {
                        "inputTranscription": {
                            "text": "Okay, I am now testing whether after I stop speaking and then I start speaking again it's going to be fixed."
                        },
                        "turnComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .unwrap();
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(2));
    let sink = live
        .begin(
            LiveConfig {
                key: "test-key".into(),
                model: "gemini-3.5-transcribe-live".into(),
                vocabulary: Vec::new(),
                smart: false,
            },
            None,
        )
        .unwrap();

    sink.push(vec![700; 1_600], 16_000);
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .result
        .unwrap();

    assert_eq!(
        result,
        "Okay, I am now testing whether after I stop speaking and then I start speaking again it's going to be fixed."
    );
    server.join().unwrap();
}

/// Manual service-contract check. It is ignored during ordinary tests so
/// the suite never requires a key or sends audio unless explicitly asked.
#[test]
#[ignore]
fn live_service_transcribes_pcm_fixture() {
    let key = std::env::var("WHISPEROSS_TEST_GEMINI_KEY").expect("test key missing");
    let pcm_path = std::env::var("WHISPEROSS_TEST_PCM_PATH").expect("PCM fixture path missing");
    let pcm = std::fs::read(pcm_path).expect("PCM fixture unreadable");
    assert_eq!(pcm.len() % 2, 0, "PCM fixture must contain 16-bit samples");
    let samples = pcm
        .chunks_exact(2)
        .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
        .collect::<Vec<_>>();
    let live = GeminiLive::spawn(PROD_WS_URL.into(), Duration::from_secs(30));
    let sink = live
        .begin(
            LiveConfig {
                key,
                model: crate::config::DEFAULT_GEMINI_MODEL.into(),
                vocabulary: Vec::new(),
                smart: false,
            },
            None,
        )
        .unwrap();
    for chunk in samples.chunks(640) {
        sink.push(chunk.to_vec(), 16_000);
        std::thread::sleep(Duration::from_millis(100));
    }
    let transcript = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(30))
        .unwrap()
        .result
        .unwrap();
    assert!(!transcript.is_empty(), "Google returned no transcript");
}

#[test]
fn live_manager_prewarms_connection_before_recording() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        // 1. Should receive setup message upon pre-warming (BEFORE any begin/start call)
        let setup: serde_json::Value =
            serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                .unwrap();
        assert_eq!(setup["setup"]["model"], "models/gemini-3.5-transcribe-live");
        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"setupComplete":{}}"#.into(),
            ))
            .unwrap();

        // 2. Now when begin() is called, the first message read MUST be activityStart
        let start_msg: serde_json::Value =
            serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                .unwrap();
        assert!(start_msg["realtimeInput"]["activityStart"].is_object());

        let mut audio_chunks = 0;
        loop {
            let msg: serde_json::Value =
                serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                    .unwrap();
            if msg["realtimeInput"]["audio"].is_object() {
                audio_chunks += 1;
            }
            if msg["realtimeInput"]["activityEnd"].is_object() {
                break;
            }
        }
        assert!(audio_chunks >= 1);

        websocket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({
                    "serverContent": {
                        "inputTranscription": { "text": "prewarmed instant text" },
                        "turnComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .unwrap();
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(2));
    let config = LiveConfig {
        key: "test-key".into(),
        model: "gemini-3.5-transcribe-live".into(),
        vocabulary: Vec::new(),
        smart: false,
    };

    // Pre-warm the connection
    live.warm(Some(config.clone()));

    // Give a brief moment for the background prewarm handshake to complete
    std::thread::sleep(Duration::from_millis(100));

    // Now start recording - it should use the pre-warmed connection directly
    let sink = live.begin(config, None).unwrap();
    sink.push(vec![700; 1_600], 16_000);
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .result
        .unwrap();

    assert_eq!(result, "prewarmed instant text");
    server.join().unwrap();
}

#[test]
fn live_manager_prewarm_reconnects_when_config_changes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        // First connection with config 1 (smart: false)
        let (tcp1, _) = listener.accept().unwrap();
        let mut ws1 = tokio_tungstenite::tungstenite::accept(tcp1).unwrap();
        let setup1: serde_json::Value =
            serde_json::from_str(ws1.read().unwrap().into_text().unwrap().as_str()).unwrap();
        assert_eq!(
            setup1["setup"]["inputAudioTranscription"]["mode"],
            serde_json::Value::Null
        );
        ws1.send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"setupComplete":{}}"#.into(),
        ))
        .unwrap();

        // Config changes to smart: true -> closes first connection and opens second
        let (tcp2, _) = listener.accept().unwrap();
        let mut ws2 = tokio_tungstenite::tungstenite::accept(tcp2).unwrap();
        let setup2: serde_json::Value =
            serde_json::from_str(ws2.read().unwrap().into_text().unwrap().as_str()).unwrap();
        assert_eq!(
            setup2["setup"]["inputAudioTranscription"]["mode"],
            "SMART"
        );
        ws2.send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"setupComplete":{}}"#.into(),
        ))
        .unwrap();

        // Recording begins on ws2
        let start_msg: serde_json::Value =
            serde_json::from_str(ws2.read().unwrap().into_text().unwrap().as_str()).unwrap();
        assert!(start_msg["realtimeInput"]["activityStart"].is_object());
        let mut audio_chunks = 0;
        loop {
            let msg: serde_json::Value =
                serde_json::from_str(ws2.read().unwrap().into_text().unwrap().as_str())
                    .unwrap();
            if msg["realtimeInput"]["audio"].is_object() {
                audio_chunks += 1;
            }
            if msg["realtimeInput"]["activityEnd"].is_object() {
                break;
            }
        }
        assert!(audio_chunks >= 1);
        ws2.send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "serverContent": {
                    "inputTranscription": { "text": "smart formatted text" },
                    "turnComplete": true
                }
            })
            .to_string()
            .into(),
        ))
        .unwrap();
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(2));
    let config1 = LiveConfig {
        key: "test-key".into(),
        model: "gemini-3.5-transcribe-live".into(),
        vocabulary: Vec::new(),
        smart: false,
    };

    live.warm(Some(config1));
    std::thread::sleep(Duration::from_millis(80));

    let config2 = LiveConfig {
        key: "test-key".into(),
        model: "gemini-3.5-transcribe-live".into(),
        vocabulary: Vec::new(),
        smart: true,
    };
    live.warm(Some(config2.clone()));
    std::thread::sleep(Duration::from_millis(80));

    let sink = live.begin(config2, None).unwrap();
    sink.push(vec![700; 1_600], 16_000);
    let result = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .result
        .unwrap();

    assert_eq!(result, "smart formatted text");
    server.join().unwrap();
}

fn accept_setup_then_answer(
    listener: &TcpListener,
    setup_delay: Duration,
    answer: &str,
) -> tokio_tungstenite::tungstenite::WebSocket<std::net::TcpStream> {
    let (tcp, _) = listener.accept().unwrap();
    let mut websocket = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
    let _ = websocket.read().unwrap(); // setup
    std::thread::sleep(setup_delay);
    websocket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"setupComplete":{}}"#.into(),
        ))
        .unwrap();
    loop {
        let value: serde_json::Value =
            serde_json::from_str(websocket.read().unwrap().into_text().unwrap().as_str())
                .unwrap();
        if value["realtimeInput"]["activityEnd"].is_object() {
            break;
        }
    }
    websocket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            serde_json::json!({
                "serverContent": {
                    "inputTranscription": { "text": answer },
                    "turnComplete": true
                }
            })
            .to_string()
            .into(),
        ))
        .unwrap();
    websocket
}

fn test_config() -> LiveConfig {
    LiveConfig {
        key: "test-key".into(),
        model: "gemini-3.5-transcribe-live".into(),
        vocabulary: Vec::new(),
        smart: false,
    }
}

#[test]
fn live_report_says_reused_for_prewarmed_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let _ws = accept_setup_then_answer(&listener, Duration::ZERO, "prewarmed");
        std::thread::sleep(Duration::from_millis(200));
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(2));
    live.warm(Some(test_config()));
    std::thread::sleep(Duration::from_millis(150));

    let sink = live.begin(test_config(), None).unwrap();
    sink.push(vec![700; 1_600], 16_000);
    let released = std::time::Instant::now();
    let outcome = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    assert_eq!(outcome.result.unwrap(), "prewarmed");
    assert!(outcome.report.connection.is_some(), "the connection used is reported");
    assert_eq!(outcome.report.connect_after(released), None, "pre-warmed = already open");
    assert!(outcome.report.retry.is_none());
    server.join().unwrap();
}

#[test]
fn live_report_says_opened_when_connection_finishes_after_release() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        // Setup is slow, so the connection is still opening when the key is released.
        let _ws = accept_setup_then_answer(&listener, Duration::from_millis(300), "cold start");
        std::thread::sleep(Duration::from_millis(200));
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(2));
    let sink = live.begin(test_config(), None).unwrap();
    let released = std::time::Instant::now();
    sink.push(vec![700; 1_600], 16_000);
    let outcome = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    assert_eq!(outcome.result.unwrap(), "cold start");
    let opened = outcome
        .report
        .connect_after(released)
        .expect("connection was opened after release");
    assert!(
        opened >= Duration::from_millis(200) && opened < Duration::from_millis(1_500),
        "connection time after release was {opened:?}"
    );
    assert!(outcome.report.retry.is_none());
    server.join().unwrap();
}

#[test]
fn live_report_says_retried_with_silence_when_first_session_stalls() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        // First session swallows the utterance and never answers.
        let (tcp, _) = listener.accept().unwrap();
        let mut stalled = tokio_tungstenite::tungstenite::accept(tcp).unwrap();
        let _ = stalled.read().unwrap();
        stalled
            .send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"setupComplete":{}}"#.into(),
            ))
            .unwrap();
        loop {
            let value: serde_json::Value =
                serde_json::from_str(stalled.read().unwrap().into_text().unwrap().as_str())
                    .unwrap();
            if value["realtimeInput"]["activityEnd"].is_object() {
                break;
            }
        }
        let _retry = accept_setup_then_answer(&listener, Duration::ZERO, "recovered");
        std::thread::sleep(Duration::from_millis(200));
    });

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(15));
    let sink = live.begin(test_config(), None).unwrap();
    sink.push(vec![700; 1_600], 16_000);
    let outcome = live
        .finish(sink.id())
        .unwrap()
        .recv_timeout(Duration::from_secs(6))
        .unwrap();

    assert_eq!(outcome.result.unwrap(), "recovered");
    let retry = outcome.report.retry.expect("retry is reported");
    assert!(retry.stalled, "retry was caused by Google going quiet");
    assert!(
        retry.silence >= Duration::from_millis(2_900) && retry.silence < Duration::from_secs(5),
        "silence before retry was {:?}",
        retry.silence
    );
    let took = retry.took.expect("retry's own time is reported");
    assert!(took < Duration::from_secs(2), "retry took {took:?}");
    server.join().unwrap();
}

/// Mock Live server for two-utterance tests. Audio is told apart by its
/// first sample: utterance A speaks 700, B speaks 300. With `answer_a` false,
/// turns carrying A's audio are never answered (like Google with a
/// speech-free clip), and when B's turn ends on a connection that also
/// carried unanswered A audio, the server first sends a late answer for A
/// ("ghost from A"), then B's own answer ("B words"). With `answer_a` true,
/// A's turn is answered "A words".
/// Returns (number of times A's audio was transmitted as a turn, a signal
/// fired when A's first audio frame arrives).
fn spawn_ab_mock_server(
    listener: TcpListener,
    answer_a: bool,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::mpsc::Receiver<()>,
) {
    use base64::Engine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let a_turns = std::sync::Arc::new(AtomicUsize::new(0));
    let (a_heard_tx, a_heard_rx) = std::sync::mpsc::channel();
    let counter = a_turns.clone();
    thread::spawn(move || loop {
        let Ok((tcp, _)) = listener.accept() else { return };
        let counter = counter.clone();
        let a_heard_tx = a_heard_tx.clone();
        thread::spawn(move || {
            let Ok(mut websocket) = tokio_tungstenite::tungstenite::accept(tcp) else { return };
            if websocket.read().is_err() {
                return;
            }
            let _ = websocket.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"setupComplete":{}}"#.into(),
            ));
            let mut turn_kind: Option<i16> = None;
            let mut a_unanswered = false;
            let mut b_in_turn = false;
            loop {
                let Ok(message) = websocket.read() else { return };
                let Ok(text) = message.into_text() else { continue };
                let value: serde_json::Value =
                    serde_json::from_str(text.as_str()).unwrap_or_default();
                if value["realtimeInput"]["activityStart"].is_object() {
                    turn_kind = None;
                }
                if let Some(data) = value["realtimeInput"]["audio"]["data"].as_str() {
                    let bytes = base64::engine::general_purpose::URL_SAFE
                        .decode(data)
                        .unwrap();
                    let first = i16::from_le_bytes([bytes[0], bytes[1]]);
                    if turn_kind.is_none() && (first == 700 || first == 300) {
                        turn_kind = Some(first);
                        if first == 700 {
                            counter.fetch_add(1, Ordering::SeqCst);
                            let _ = a_heard_tx.send(());
                        }
                    }
                    if first == 700 {
                        a_unanswered = true;
                    }
                    if first == 300 {
                        b_in_turn = true;
                    }
                }
                if value["realtimeInput"]["activityEnd"].is_object()
                    && answer_a
                    && turn_kind == Some(700)
                {
                    a_unanswered = false;
                    let _ = websocket.send(tokio_tungstenite::tungstenite::Message::Text(
                        serde_json::json!({
                            "serverContent": {
                                "inputTranscription": { "text": "A words" },
                                "turnComplete": true
                            }
                        })
                        .to_string()
                        .into(),
                    ));
                }
                if value["realtimeInput"]["activityEnd"].is_object() && b_in_turn {
                    b_in_turn = false;
                    if a_unanswered {
                        let _ = websocket.send(tokio_tungstenite::tungstenite::Message::Text(
                            serde_json::json!({
                                "serverContent": {
                                    "inputTranscription": { "text": "ghost from A" },
                                    "turnComplete": true
                                }
                            })
                            .to_string()
                            .into(),
                        ));
                    }
                    let _ = websocket.send(tokio_tungstenite::tungstenite::Message::Text(
                        serde_json::json!({
                            "serverContent": {
                                "inputTranscription": { "text": "B words" },
                                "turnComplete": true
                            }
                        })
                        .to_string()
                        .into(),
                    ));
                }
            }
        });
    });
    (a_turns, a_heard_rx)
}

#[test]
fn cancelled_silent_utterance_does_not_delay_the_next_one() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (a_turns, a_heard) = spawn_ab_mock_server(listener, false);

    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(15));

    // A: a silent tap. Its audio reaches Google, then the pipeline cancels it.
    let sink_a = live.begin(test_config(), None).unwrap();
    sink_a.push(vec![700; 1_600], 16_000);
    a_heard
        .recv_timeout(Duration::from_secs(2))
        .expect("A's audio reached the server before the cancel");
    live.cancel(sink_a.id());

    // B: the real dictation, started right after.
    std::thread::sleep(Duration::from_millis(100));
    let sink_b = live.begin(test_config(), None).unwrap();
    sink_b.push(vec![300; 1_600], 16_000);
    let outcome = live
        .finish(sink_b.id())
        .unwrap()
        .recv_timeout(Duration::from_millis(1_500))
        .expect("B's result must not wait behind the cancelled utterance");

    let text = outcome.result.unwrap();
    assert_eq!(text, "B words");
    assert!(!text.contains("ghost"), "B got A's late answer: {text}");
    assert_eq!(
        a_turns.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the cancelled utterance was resent"
    );
}

#[test]
fn abandoned_utterance_does_not_block_the_one_behind_it() {
    // The pipeline's stale-after-postroll case: A's key was released, but a
    // new press started B before A's post-roll ended, so A's worker gives up
    // on A (cancelling it) after B is already queued behind it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (a_turns, a_heard) = spawn_ab_mock_server(listener, false);
    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(15));

    let sink_a = live.begin(test_config(), None).unwrap();
    sink_a.push(vec![700; 1_600], 16_000);
    a_heard
        .recv_timeout(Duration::from_secs(2))
        .expect("A's audio reached the server");
    let sink_b = live.begin(test_config(), None).unwrap();
    live.cancel(sink_a.id());
    sink_b.push(vec![300; 1_600], 16_000);
    let outcome = live
        .finish(sink_b.id())
        .unwrap()
        .recv_timeout(Duration::from_millis(1_500))
        .expect("B's result must not wait behind the abandoned utterance");

    let text = outcome.result.unwrap();
    assert_eq!(text, "B words");
    assert_eq!(
        a_turns.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the abandoned utterance was resent"
    );
}

#[test]
fn finish_and_audio_reach_their_own_utterance_after_a_newer_start() {
    // A's worker can send its last audio and its finish after a new press
    // has already started B. They must go to A, not to the newest utterance.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (_a_turns, _a_heard) = spawn_ab_mock_server(listener, true);
    let live = GeminiLive::spawn(format!("ws://{address}/"), Duration::from_secs(15));

    let sink_a = live.begin(test_config(), None).unwrap();
    let sink_b = live.begin(test_config(), None).unwrap();
    sink_a.push(vec![700; 1_600], 16_000);
    let a_result = live.finish(sink_a.id()).unwrap();
    sink_b.push(vec![300; 1_600], 16_000);
    let b_result = live.finish(sink_b.id()).unwrap();

    let a_text = a_result
        .recv_timeout(Duration::from_secs(2))
        .expect("A got its own result")
        .result
        .unwrap();
    let b_text = b_result
        .recv_timeout(Duration::from_secs(2))
        .expect("B got its own result")
        .result
        .unwrap();
    assert_eq!(a_text, "A words");
    assert_eq!(b_text, "B words");
}
