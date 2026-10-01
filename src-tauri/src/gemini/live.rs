use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::protocol::{
    activity_end_message, activity_start_message, audio_message, decode_server_message,
    setup_message, websocket_error,
};
use super::transcript_buffer::{ServerSignal, TranscriptBuffer};
use super::{GeminiError, LiveConfig};

const LIVE_FRAME_SAMPLES: usize = 640; // 40 ms at 16 kHz
const LIVE_CHANNEL_CAPACITY: usize = 1_024;
const SESSION_REFRESH_AFTER: Duration = Duration::from_secs(9 * 60);
const FINAL_TRANSCRIPT_GRACE: Duration = Duration::from_millis(250);
// A healthy session answers ~0.5 s after activityEnd; an overloaded one can go
// silent indefinitely. Give up on a session after this much silence and let the
// one-shot retry resend the utterance, instead of waiting the full request timeout.
const FINAL_TRANSCRIPT_STALL: Duration = Duration::from_secs(3);
const PREWARM_RETRY_INTERVAL: Duration = Duration::from_secs(3);

static NEXT_UTTERANCE: AtomicU64 = AtomicU64::new(1);

/// Names one utterance, so its audio, finish and cancel reach it even after
/// a newer utterance has been started behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtteranceId(u64);

enum LiveCommand {
    Warm(Option<LiveConfig>),
    Start(UtteranceId, LiveConfig, Option<std_mpsc::Sender<String>>),
    Audio(UtteranceId, Vec<i16>, u32),
    Finish(UtteranceId, std_mpsc::Sender<LiveOutcome>),
    Cancel(UtteranceId),
}

/// What the waiter gets when an utterance finishes: the transcript (or
/// error) plus how the connection behaved, for the timings panel.
#[derive(Debug)]
pub struct LiveOutcome {
    pub result: Result<String, GeminiError>,
    pub report: LiveReport,
}

#[derive(Clone, Debug, Default)]
pub struct LiveReport {
    /// When the connection this utterance was sent on was being opened
    /// (start, ready) -- by pre-warm or on demand. For a failed connect, the
    /// span of the failed attempt.
    pub connection: Option<(Instant, Instant)>,
    pub retry: Option<LiveRetry>,
}

#[derive(Clone, Debug)]
pub struct LiveRetry {
    /// True when the retry was triggered by Google going silent after the
    /// end of speech; false for a dropped or broken connection.
    pub stalled: bool,
    /// Silence from Google since the end of speech (or its last message)
    /// when the retry started. Zero if speech had not ended yet.
    pub silence: Duration,
    /// The retry's own time, from starting it to its answer or failure.
    pub took: Option<Duration>,
    started: Instant,
}

impl LiveReport {
    /// How much of the connection opening happened after `released`.
    /// None = it was already open by then.
    pub fn connect_after(&self, released: Instant) -> Option<Duration> {
        let (started, ready) = self.connection?;
        let from = started.max(released);
        (ready > from).then(|| ready - from)
    }
}

#[derive(Clone)]
pub struct GeminiAudioSink {
    tx: mpsc::Sender<LiveCommand>,
    id: UtteranceId,
}

impl GeminiAudioSink {
    pub fn push(&self, samples: Vec<i16>, source_rate: u32) {
        let _ = self
            .tx
            .try_send(LiveCommand::Audio(self.id, samples, source_rate));
    }

    /// The utterance this sink feeds, for `finish` and `cancel`.
    pub fn id(&self) -> UtteranceId {
        self.id
    }
}

impl crate::audio::AudioStreamSink for GeminiAudioSink {
    fn push(&self, samples: Vec<i16>, source_rate: u32) {
        GeminiAudioSink::push(self, samples, source_rate);
    }
}

#[derive(Clone)]
pub struct GeminiLive {
    tx: mpsc::Sender<LiveCommand>,
}

impl GeminiLive {
    pub fn spawn(websocket_url: String, timeout: Duration) -> Self {
        let (tx, rx) = mpsc::channel(LIVE_CHANNEL_CAPACITY);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Gemini Live runtime");
            runtime.block_on(run_live_manager(rx, websocket_url, timeout));
        });
        Self { tx }
    }

    pub fn warm(&self, config: Option<LiveConfig>) {
        let _ = self.tx.try_send(LiveCommand::Warm(config));
    }

    pub fn begin(
        &self,
        config: LiveConfig,
        stream_tx: Option<std_mpsc::Sender<String>>,
    ) -> Result<GeminiAudioSink, GeminiError> {
        let id = UtteranceId(NEXT_UTTERANCE.fetch_add(1, Ordering::Relaxed));
        self.tx
            .blocking_send(LiveCommand::Start(id, config, stream_tx))
            .map_err(|_| GeminiError::Network("live transcription worker stopped".into()))?;
        Ok(GeminiAudioSink {
            tx: self.tx.clone(),
            id,
        })
    }

    pub fn finish(
        &self,
        id: UtteranceId,
    ) -> Result<std_mpsc::Receiver<LiveOutcome>, GeminiError> {
        let (result_tx, result_rx) = std_mpsc::channel();
        self.tx
            .blocking_send(LiveCommand::Finish(id, result_tx))
            .map_err(|_| GeminiError::Network("live transcription worker stopped".into()))?;
        Ok(result_rx)
    }

    pub fn cancel(&self, id: UtteranceId) {
        let _ = self.tx.blocking_send(LiveCommand::Cancel(id));
    }
}

struct Utterance {
    id: UtteranceId,
    config: LiveConfig,
    resampler: crate::dsp::StreamingResampler,
    pcm: Vec<i16>,
    sent_samples: usize,
    start_sent: bool,
    end_requested: bool,
    end_sent: bool,
    final_wait_since: Option<Instant>,
    completion_seen_at: Option<Instant>,
    retry_count: usize,
    transcript: TranscriptBuffer,
    stream_tx: Option<std_mpsc::Sender<String>>,
    result: Option<std_mpsc::Sender<LiveOutcome>>,
    terminal_result: Option<LiveOutcome>,
    report: LiveReport,
}

impl Utterance {
    fn new(
        id: UtteranceId,
        config: LiveConfig,
        stream_tx: Option<std_mpsc::Sender<String>>,
    ) -> Self {
        Self {
            id,
            config,
            resampler: crate::dsp::StreamingResampler::new(),
            pcm: Vec::new(),
            sent_samples: 0,
            start_sent: false,
            end_requested: false,
            end_sent: false,
            final_wait_since: None,
            completion_seen_at: None,
            retry_count: 0,
            transcript: TranscriptBuffer::default(),
            stream_tx,
            result: None,
            terminal_result: None,
            report: LiveReport::default(),
        }
    }
}

type LiveSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct LiveSession {
    socket: LiveSocket,
    config: LiveConfig,
    connect_started: Instant,
    opened_at: Instant,
}

async fn run_live_manager(
    mut commands: mpsc::Receiver<LiveCommand>,
    websocket_url: String,
    timeout: Duration,
) {
    let mut queue = VecDeque::<Utterance>::new();
    let mut session: Option<LiveSession> = None;
    let mut warm_config: Option<LiveConfig> = None;
    let mut last_prewarm_attempt: Option<Instant> = None;
    let mut maintenance_tick = tokio::time::interval(Duration::from_millis(25));

    loop {
        pump_front(&mut session, &mut queue, &websocket_url, timeout).await;

        if queue.is_empty() {
            if let Some(target) = warm_config.as_ref() {
                if !target.key.is_empty() {
                    let needs_refresh = session
                        .as_ref()
                        .map(|open| {
                            open.config != *target
                                || open.opened_at.elapsed() >= SESSION_REFRESH_AFTER
                        })
                        .unwrap_or(true);

                    if needs_refresh {
                        let can_attempt = last_prewarm_attempt
                            .map(|t| t.elapsed() >= PREWARM_RETRY_INTERVAL)
                            .unwrap_or(true);

                        if can_attempt {
                            session = None;
                            last_prewarm_attempt = Some(Instant::now());
                            if let Ok(open) = connect_live(&websocket_url, target, timeout).await {
                                session = Some(open);
                                last_prewarm_attempt = None;
                            }
                        }
                    }
                }
            }
        }

        if let Some(open) = session.as_mut() {
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    handle_command(
                        command,
                        &mut queue,
                        &mut warm_config,
                        &mut session,
                        &mut last_prewarm_attempt,
                    );
                }
                message = open.socket.next() => {
                    handle_server_message(message, &mut session, &mut queue);
                }
                _ = maintenance_tick.tick() => {
                    if queue.front().and_then(|front| front.completion_seen_at)
                        .is_some_and(|seen_at| seen_at.elapsed() >= FINAL_TRANSCRIPT_GRACE)
                    {
                        let text = queue.front().unwrap().transcript.text();
                        complete_front(&mut queue, Ok(text));
                    } else if queue.front().and_then(|front| front.final_wait_since)
                        .is_some_and(|since| since.elapsed() >= timeout.min(FINAL_TRANSCRIPT_STALL))
                    {
                        retry_or_complete(
                            &mut session,
                            &mut queue,
                            GeminiError::Network("Live finalization timed out".into()),
                            true,
                        );
                    } else if queue.is_empty() && open.opened_at.elapsed() >= SESSION_REFRESH_AFTER {
                        session = None;
                    }
                }
            }
        } else {
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    handle_command(
                        command,
                        &mut queue,
                        &mut warm_config,
                        &mut session,
                        &mut last_prewarm_attempt,
                    );
                }
                _ = maintenance_tick.tick() => {}
            }
        }
    }
}

fn handle_command(
    command: LiveCommand,
    queue: &mut VecDeque<Utterance>,
    warm_config: &mut Option<LiveConfig>,
    session: &mut Option<LiveSession>,
    last_prewarm_attempt: &mut Option<Instant>,
) {
    match command {
        LiveCommand::Warm(config) => {
            if *warm_config != config {
                *warm_config = config;
                *last_prewarm_attempt = None;
                if queue.is_empty() {
                    if let Some(open) = session {
                        if Some(&open.config) != warm_config.as_ref() {
                            *session = None;
                        }
                    }
                }
            }
        }
        LiveCommand::Start(id, config, stream_tx) => {
            queue.push_back(Utterance::new(id, config, stream_tx))
        }
        LiveCommand::Audio(id, samples, rate) => {
            if let Some(utterance) = queue
                .iter_mut()
                .find(|item| item.id == id && !item.end_requested)
            {
                utterance
                    .pcm
                    .extend(utterance.resampler.push(&samples, rate));
            }
        }
        LiveCommand::Finish(id, result) => match queue.iter().position(|item| item.id == id) {
            Some(index) if queue[index].terminal_result.is_some() => {
                let terminal = queue.remove(index).and_then(|item| item.terminal_result);
                let _ = result.send(terminal.expect("checked above"));
            }
            Some(index) if !queue[index].end_requested => {
                let utterance = &mut queue[index];
                utterance.end_requested = true;
                utterance.result = Some(result);
                // Append synthetic trailing silence (200 ms at 16 kHz = 3200 samples)
                // so Gemini Live streaming ASR decoder has lookahead acoustic context
                // to finalize trailing phonemes and avoid clipping the last word.
                if !utterance.pcm.is_empty() {
                    utterance.pcm.extend(vec![0i16; 3200]);
                }
            }
            _ => {
                let _ = result.send(LiveOutcome {
                    result: Err(GeminiError::Network(
                        "live transcription was not recording".into(),
                    )),
                    report: LiveReport::default(),
                });
            }
        },
        LiveCommand::Cancel(id) => {
            // Only the front utterance is ever sent, so one further back can
            // simply be dropped. A cancelled front is dropped at once too: it
            // must never be retried or make the next utterance wait for an
            // answer Google may never send (it is silent for a speech-free
            // turn). If any of it already went out, the session goes with it,
            // so a late reply about it cannot be read as the next one's text;
            // the pre-warm (or the next utterance) reconnects.
            if let Some(index) = queue.iter().position(|item| item.id == id) {
                if index == 0 && queue[0].start_sent {
                    *session = None;
                }
                queue.remove(index);
            }
        }
    }
}

async fn pump_front(
    session: &mut Option<LiveSession>,
    queue: &mut VecDeque<Utterance>,
    websocket_url: &str,
    timeout: Duration,
) {
    let Some(front) = queue.front() else { return };
    if front.terminal_result.is_some() {
        return;
    }
    let needs_connection = session
        .as_ref()
        .map(|open| {
            open.config != front.config || open.opened_at.elapsed() >= SESSION_REFRESH_AFTER
        })
        .unwrap_or(true);
    if needs_connection {
        *session = None;
        let attempt_started = Instant::now();
        match connect_live(websocket_url, &front.config, timeout).await {
            Ok(open) => *session = Some(open),
            Err(error) => {
                if let Some(front) = queue.front_mut() {
                    if front.retry_count == 0 {
                        front.report.connection = Some((attempt_started, Instant::now()));
                    }
                }
                complete_front(queue, Err(error));
                return;
            }
        }
    }
    if let (Some(front), Some(open)) = (queue.front_mut(), session.as_ref()) {
        // The first connection the utterance goes out on; a retry's
        // reconnect is counted in the retry's own time instead.
        if front.retry_count == 0 && front.report.connection.is_none() {
            front.report.connection = Some((open.connect_started, open.opened_at));
        }
    }

    loop {
        let message = {
            let front = queue.front_mut().expect("front exists");
            if !front.start_sent {
                front.start_sent = true;
                Some(activity_start_message())
            } else if front.sent_samples + LIVE_FRAME_SAMPLES <= front.pcm.len() {
                let end = front.sent_samples + LIVE_FRAME_SAMPLES;
                let message = audio_message(&front.pcm[front.sent_samples..end]);
                front.sent_samples = end;
                Some(message)
            } else if front.end_requested && !front.end_sent {
                if front.sent_samples < front.pcm.len() {
                    let message = audio_message(&front.pcm[front.sent_samples..]);
                    front.sent_samples = front.pcm.len();
                    Some(message)
                } else {
                    front.end_sent = true;
                    front.final_wait_since = Some(Instant::now());
                    front.completion_seen_at = None;
                    Some(activity_end_message())
                }
            } else {
                None
            }
        };
        let Some(message) = message else { break };
        let send_result = session
            .as_mut()
            .expect("session was connected")
            .socket
            .send(tungstenite::Message::Text(message.to_string().into()))
            .await;
        if let Err(error) = send_result {
            recover_or_complete(session, queue, websocket_error(error));
            break;
        }
    }
}

async fn connect_live(
    websocket_url: &str,
    config: &LiveConfig,
    timeout: Duration,
) -> Result<LiveSession, GeminiError> {
    let connect_started = Instant::now();
    let mut request = websocket_url
        .into_client_request()
        .map_err(|_| GeminiError::Network("invalid Live endpoint".into()))?;
    let key = tungstenite::http::HeaderValue::from_str(&config.key)
        .map_err(|_| GeminiError::Unauthorized)?;
    request.headers_mut().insert("x-goog-api-key", key);
    let (mut socket, _) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(request))
        .await
        .map_err(|_| GeminiError::Network("live connection timed out".into()))?
        .map_err(websocket_error)?;
    let setup = setup_message(&config.model, &config.vocabulary, config.smart);
    socket
        .send(tungstenite::Message::Text(setup.to_string().into()))
        .await
        .map_err(websocket_error)?;

    let setup_result = tokio::time::timeout(timeout, async {
        loop {
            match socket.next().await {
                Some(Ok(tungstenite::Message::Close(_))) | None => {
                    return Err(GeminiError::Network(
                        "Live connection closed during setup".into(),
                    ))
                }
                Some(Ok(message)) => {
                    if let Some(value) = decode_server_message(message)? {
                        match TranscriptBuffer::default().ingest(&value) {
                            ServerSignal::SetupComplete => return Ok(()),
                            ServerSignal::GoAway => {
                                return Err(GeminiError::Server("Live session unavailable".into()))
                            }
                            _ => {}
                        }
                    }
                }
                Some(Err(error)) => return Err(websocket_error(error)),
            }
        }
    })
    .await
    .map_err(|_| GeminiError::Network("Live setup timed out".into()))?;
    setup_result?;

    Ok(LiveSession {
        socket,
        config: config.clone(),
        connect_started,
        opened_at: Instant::now(),
    })
}

fn handle_server_message(
    message: Option<Result<tungstenite::Message, tungstenite::Error>>,
    session: &mut Option<LiveSession>,
    queue: &mut VecDeque<Utterance>,
) {
    match message {
        Some(Ok(tungstenite::Message::Close(_))) | None => {
            recover_or_complete(
                session,
                queue,
                GeminiError::Network("Live connection closed".into()),
            );
        }
        Some(Ok(message)) => {
            let value = match decode_server_message(message) {
                Ok(Some(value)) => value,
                Ok(None) => return,
                Err(error) => {
                    recover_or_complete(session, queue, error);
                    return;
                }
            };
            let mut completed_text = None;
            let signal = if let Some(front) = queue.front_mut() {
                if front.end_sent {
                    // Any server message means the session is still alive.
                    front.final_wait_since = Some(Instant::now());
                }
                let signal = front.transcript.ingest(&value);
                let current_text = front.transcript.text();
                if !current_text.is_empty() {
                    if let Some(ref tx) = front.stream_tx {
                        let _ = tx.send(current_text);
                    }
                }
                match signal {
                    ServerSignal::TurnComplete => {
                        if front.end_sent {
                            completed_text = Some(front.transcript.text());
                        }
                    }
                    ServerSignal::GenerationComplete => {
                        if front.end_sent {
                            if !front.transcript.text().is_empty() {
                                completed_text = Some(front.transcript.text());
                            } else {
                                front.completion_seen_at = Some(Instant::now());
                            }
                        }
                    }
                    ServerSignal::Continue => {
                        if front.end_sent
                            && front.completion_seen_at.is_some()
                            && !front.transcript.text().is_empty()
                        {
                            completed_text = Some(front.transcript.text());
                        }
                    }
                    _ => {}
                }
                signal
            } else {
                TranscriptBuffer::default().ingest(&value)
            };
            if let Some(text) = completed_text {
                complete_front(queue, Ok(text));
            } else if signal == ServerSignal::GoAway {
                recover_or_complete(
                    session,
                    queue,
                    GeminiError::Network("Live session expired".into()),
                );
            }
        }
        Some(Err(error)) => recover_or_complete(session, queue, websocket_error(error)),
    }
}

fn recover_or_complete(
    session: &mut Option<LiveSession>,
    queue: &mut VecDeque<Utterance>,
    error: GeminiError,
) {
    retry_or_complete(session, queue, error, false);
}

/// `stalled`: the retry is because Google went silent after the end of
/// speech, rather than because the connection broke.
fn retry_or_complete(
    session: &mut Option<LiveSession>,
    queue: &mut VecDeque<Utterance>,
    error: GeminiError,
    stalled: bool,
) {
    *session = None;
    let Some(front) = queue.front_mut() else {
        return;
    };
    if front.retry_count == 0 && !matches!(error, GeminiError::Unauthorized) {
        front.retry_count += 1;
        front.report.retry = Some(LiveRetry {
            stalled,
            silence: front
                .final_wait_since
                .map(|since| since.elapsed())
                .unwrap_or_default(),
            took: None,
            started: Instant::now(),
        });
        front.sent_samples = 0;
        front.start_sent = false;
        front.end_sent = false;
        front.final_wait_since = None;
        front.completion_seen_at = None;
        front.transcript = TranscriptBuffer::default();
    } else {
        complete_front(queue, Err(error));
    }
}

fn complete_front(queue: &mut VecDeque<Utterance>, result: Result<String, GeminiError>) {
    let Some(front) = queue.front_mut() else {
        return;
    };
    front.stream_tx = None;
    if let Some(retry) = front.report.retry.as_mut() {
        retry.took = Some(retry.started.elapsed());
    }
    let outcome = LiveOutcome {
        result,
        report: front.report.clone(),
    };
    if let Some(sender) = front.result.take() {
        let _ = sender.send(outcome);
        queue.pop_front();
    } else {
        front.end_requested = true;
        front.terminal_result = Some(outcome);
    }
}
