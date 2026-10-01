//! Per-dictation step timings for the Settings "Recent dictations" panel.
//!
//! A record carries the pasted text so the panel can show it, but records
//! live in memory only (lost on quit). The ONLY thing that reaches disk is
//! `log_line`, which is numbers and fixed words — never transcript text.

use std::collections::VecDeque;
use std::time::Instant;

pub const HISTORY_CAP: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pasted,
    Error,
    NothingHeard,
    EmptyResult,
    PasteFailed,
}

impl Outcome {
    fn log_name(self) -> &'static str {
        match self {
            Outcome::Pasted => "pasted",
            Outcome::Error => "error",
            Outcome::NothingHeard => "nothing_heard",
            Outcome::EmptyResult => "empty_result",
            Outcome::PasteFailed => "paste_failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryReason {
    /// Google sent nothing for a while after the end of speech.
    Stalled,
    /// The connection closed or errored mid-dictation.
    ConnectionLost,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RetryDetail {
    pub reason: RetryReason,
    /// Silence from Google before the retry was started.
    pub silence_ms: u64,
    /// The retry's own time, from starting it to its answer (or failure).
    pub retry_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct GeminiDetail {
    /// Time spent opening the connection after key release. None = it was
    /// already open when the key was released.
    pub connect_ms: Option<u64>,
    pub retry: Option<RetryDetail>,
}

/// Step durations. `None` = the step never ran (or never finished because
/// an earlier step failed).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Steps {
    pub postroll_ms: u64,
    pub transcribe_ms: Option<u64>,
    pub format_ms: Option<u64>,
    pub paste_ms: Option<u64>,
    /// Key release → paste confirmed (or → failure).
    pub total_ms: u64,
}

/// Marks step boundaries against the key-release instant. Each step runs
/// from the previous mark to its own, so the steps always add up to Total.
pub struct Timeline {
    released: Instant,
    last_ms: u64,
    steps: Steps,
}

impl Timeline {
    pub fn new(released: Instant) -> Self {
        Self {
            released,
            last_ms: 0,
            steps: Steps::default(),
        }
    }

    fn offset_ms(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.released).as_millis() as u64
    }

    /// Milliseconds since the previous mark; advances the mark.
    fn step(&mut self, at: Instant) -> u64 {
        let now = self.offset_ms(at).max(self.last_ms);
        let step = now - self.last_ms;
        self.last_ms = now;
        step
    }

    pub fn postroll_done(&mut self, at: Instant) {
        self.steps.postroll_ms = self.step(at);
    }

    pub fn transcription_done(&mut self, at: Instant) {
        self.steps.transcribe_ms = Some(self.step(at));
    }

    /// Only call when a formatting pass actually ran.
    pub fn formatting_done(&mut self, at: Instant) {
        self.steps.format_ms = Some(self.step(at));
    }

    pub fn paste_done(&mut self, at: Instant) {
        self.steps.paste_ms = Some(self.step(at));
    }

    /// Total runs from key release to `end` (paste confirmed, or failure).
    pub fn finish(&self, end: Instant) -> Steps {
        Steps {
            total_ms: self.offset_ms(end).max(self.last_ms),
            ..self.steps
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct DictationTiming {
    /// Assigned by `History::push`; lets the panel keep a row selected.
    pub id: u64,
    pub at_unix_ms: u64,
    /// "gemini" | "groq"
    pub provider: &'static str,
    /// "raw" | "casual" | "ai"
    pub mode: &'static str,
    pub outcome: Outcome,
    /// The message the pill showed, for failures.
    pub error: Option<String>,
    /// Final pasted text. In memory only — never logged.
    pub text: String,
    pub words: usize,
    pub speak_ms: u64,
    pub steps: Steps,
    pub gemini: Option<GeminiDetail>,
}

/// The one line written to log.txt per dictation. Numbers and fixed words
/// only: no transcript text and no error detail.
pub fn log_line(entry: &DictationTiming) -> String {
    let steps = &entry.steps;
    let mut line = format!(
        "dictation-timing outcome={} total_ms={} speak_ms={} postroll_ms={} transcribe_ms={} format_ms={} paste_ms={}",
        entry.outcome.log_name(),
        steps.total_ms,
        entry.speak_ms,
        steps.postroll_ms,
        steps.transcribe_ms.unwrap_or(0),
        steps.format_ms.unwrap_or(0),
        steps.paste_ms.unwrap_or(0),
    );
    match &entry.gemini {
        None => line.push_str(" conn=none retry=0"),
        Some(gemini) => {
            match gemini.connect_ms {
                None => line.push_str(" conn=reused"),
                Some(ms) => line.push_str(&format!(" conn=opened conn_ms={ms}")),
            }
            match &gemini.retry {
                None => line.push_str(" retry=0"),
                Some(retry) => {
                    let reason = match retry.reason {
                        RetryReason::Stalled => "stalled",
                        RetryReason::ConnectionLost => "connection_lost",
                    };
                    line.push_str(&format!(
                        " retry=1 retry_reason={reason} retry_silence_ms={}",
                        retry.silence_ms
                    ));
                    if let Some(ms) = retry.retry_ms {
                        line.push_str(&format!(" retry_ms={ms}"));
                    }
                }
            }
        }
    }
    line
}

/// The last `HISTORY_CAP` dictations, oldest dropped first.
#[derive(Default)]
pub struct History {
    entries: VecDeque<DictationTiming>,
    next_id: u64,
}

impl History {
    pub fn push(&mut self, mut entry: DictationTiming) {
        self.next_id += 1;
        entry.id = self.next_id;
        self.entries.push_front(entry);
        self.entries.truncate(HISTORY_CAP);
    }

    /// Newest first.
    pub fn snapshot(&self) -> Vec<DictationTiming> {
        self.entries.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn entry(text: &str) -> DictationTiming {
        DictationTiming {
            id: 0,
            at_unix_ms: 1_790_000_000_000,
            provider: "gemini",
            mode: "raw",
            outcome: Outcome::Pasted,
            error: None,
            text: text.into(),
            words: text.split_whitespace().count(),
            speak_ms: 4_200,
            steps: Steps {
                postroll_ms: 250,
                transcribe_ms: Some(381),
                format_ms: None,
                paste_ms: Some(81),
                total_ms: 712,
            },
            gemini: Some(GeminiDetail::default()),
        }
    }

    #[test]
    fn history_keeps_newest_first_and_drops_oldest_past_cap() {
        let mut history = History::default();
        for i in 0..(HISTORY_CAP + 5) {
            history.push(entry(&format!("take {i}")));
        }
        let snapshot = history.snapshot();
        assert_eq!(snapshot.len(), HISTORY_CAP);
        assert_eq!(snapshot[0].text, format!("take {}", HISTORY_CAP + 4));
        assert_eq!(snapshot[HISTORY_CAP - 1].text, "take 5");
        // ids are unique and increase with recency
        assert!(snapshot.windows(2).all(|pair| pair[0].id > pair[1].id));
    }

    #[test]
    fn history_cap_is_twenty() {
        assert_eq!(HISTORY_CAP, 20);
    }

    #[test]
    fn total_is_sum_of_steps_on_a_full_dictation() {
        let release = Instant::now();
        let mut timeline = Timeline::new(release);
        timeline.postroll_done(release + Duration::from_micros(250_400));
        timeline.transcription_done(release + Duration::from_micros(631_700));
        timeline.formatting_done(release + Duration::from_micros(632_100));
        let pasted = release + Duration::from_micros(713_600);
        timeline.paste_done(pasted);
        let steps = timeline.finish(pasted);

        let sum = steps.postroll_ms
            + steps.transcribe_ms.unwrap()
            + steps.format_ms.unwrap()
            + steps.paste_ms.unwrap();
        assert_eq!(steps.total_ms, sum);
        assert_eq!(steps.total_ms, 713);
        assert_eq!(steps.postroll_ms, 250);
    }

    #[test]
    fn skipped_formatting_shows_none_and_total_still_adds_up() {
        let release = Instant::now();
        let mut timeline = Timeline::new(release);
        timeline.postroll_done(release + Duration::from_millis(250));
        timeline.transcription_done(release + Duration::from_millis(600));
        let pasted = release + Duration::from_millis(690);
        timeline.paste_done(pasted);
        let steps = timeline.finish(pasted);

        assert_eq!(steps.format_ms, None);
        assert_eq!(steps.paste_ms, Some(90));
        assert_eq!(
            steps.total_ms,
            steps.postroll_ms + steps.transcribe_ms.unwrap() + steps.paste_ms.unwrap()
        );
    }

    #[test]
    fn failed_transcription_records_time_up_to_the_failure() {
        let release = Instant::now();
        let mut timeline = Timeline::new(release);
        timeline.postroll_done(release + Duration::from_millis(250));
        let failed = release + Duration::from_millis(3_400);
        timeline.transcription_done(failed);
        let steps = timeline.finish(failed);

        assert_eq!(steps.transcribe_ms, Some(3_150));
        assert_eq!(steps.format_ms, None);
        assert_eq!(steps.paste_ms, None);
        assert_eq!(steps.total_ms, 3_400);
    }

    #[test]
    fn log_line_matches_spec_and_never_contains_transcript_text() {
        let secret = "my bank password is hunter2";
        let line = log_line(&entry(secret));
        assert_eq!(
            line,
            "dictation-timing outcome=pasted total_ms=712 speak_ms=4200 \
             postroll_ms=250 transcribe_ms=381 format_ms=0 paste_ms=81 conn=reused retry=0"
        );
        for word in secret.split_whitespace() {
            assert!(!line.contains(word), "log line leaked transcript word {word:?}");
        }
    }

    #[test]
    fn log_line_never_contains_error_text_and_reports_gemini_details_as_numbers() {
        let mut failed = entry("private words");
        failed.outcome = Outcome::Error;
        failed.error = Some("Couldn't reach Google".into());
        failed.steps.paste_ms = None;
        failed.gemini = Some(GeminiDetail {
            connect_ms: Some(420),
            retry: Some(RetryDetail {
                reason: RetryReason::Stalled,
                silence_ms: 3_000,
                retry_ms: Some(610),
            }),
        });
        let line = log_line(&failed);
        assert!(line.starts_with("dictation-timing outcome=error "));
        assert!(line.contains(" paste_ms=0 "));
        assert!(line.contains(" conn=opened conn_ms=420 "));
        assert!(line.ends_with(" retry=1 retry_reason=stalled retry_silence_ms=3000 retry_ms=610"));
        assert!(!line.contains("private"));
        assert!(!line.contains("reach"));
    }

    #[test]
    fn groq_log_line_says_no_live_connection() {
        let mut groq = entry("hello there");
        groq.provider = "groq";
        groq.gemini = None;
        let line = log_line(&groq);
        assert!(line.ends_with(" paste_ms=81 conn=none retry=0"));
        assert!(!line.contains("hello"));
    }
}
