//! Local Phonon-2 GPU transcription ("Phonon (this PC)"). Two halves:
//!
//! - `PhononClient`: one multipart POST to the local server's
//!   `/v1/audio/transcriptions` (the same OpenAI/Whisper shape Groq uses, but
//!   no `/openai` prefix, model always `phonon-2`, no `prompt`). Exactly ONE
//!   attempt: after a GPU fault the server answers 500 forever, so retrying
//!   the same audio against it is pointless.
//! - `PhononServer`: the app owns the server's lifetime. It spawns the
//!   runtime's private python hidden, inside a kill-on-close Job Object (so
//!   it dies with the app, even on a crash), with output redirected to a log
//!   file (a full pipe would freeze it), and polls `/health` while the model
//!   loads.
//!
//! The runtime folder layout (see phonon-runtime\HANDOFF.md):
//!   <dir>\python\python.exe, <dir>\server\entrypoint.py, <dir>\model\

use std::fs::{self, File};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

/// The only model name the server accepts; anything else is a 404.
pub const MODEL: &str = "phonon-2";
/// Python's imports plus the model load measured ~56 s end to end here, and
/// longer on a cold disk cache; give it room before declaring failure.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(150);
pub const HEALTH_POLL: Duration = Duration::from_millis(500);

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Taken by other programs on the owner's PC (HANDOFF §port).
const BAD_PORTS: [u16; 2] = [8765, 8000];
/// Health probes are local; a slow answer means a hung server anyway.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum PhononError {
    /// Connection refused/reset or timed out: the server is gone or hung.
    Unreachable(String),
    /// HTTP 500 (or any 5xx except 503): the GPU context is likely broken.
    /// Also HTTP 401/404: the app always sends this launch's key and
    /// phonon-2, so our own server never answers those. Another program
    /// holding the port does, and only a relaunch on a new port gets past it.
    Crashed(String),
    /// HTTP 503: queue full. The server is healthy, just busy.
    Busy(String),
    /// Any other 4xx (bad form, too large): this request was wrong, the
    /// server is fine.
    Rejected(String),
}

/// Restart decision for a failed request (HANDOFF §6.4). Unreachable and
/// Crashed mean the server must be killed and spawned again; Busy and
/// Rejected leave it running.
pub fn needs_restart(err: &PhononError) -> bool {
    matches!(err, PhononError::Unreachable(_) | PhononError::Crashed(_))
}

pub struct PhononClient {
    http: reqwest::blocking::Client,
    base: String,
    key: String,
}

impl PhononClient {
    /// `base_url` like "http://127.0.0.1:47310". Built with `.no_proxy()`.
    pub fn new(base_url: String, key: String, timeout: Duration) -> PhononClient {
        let http = reqwest::blocking::Client::builder()
            .timeout(timeout)
            // An ambient HTTP_PROXY would swallow loopback requests too (see
            // groq.rs); the server is always on this machine.
            .no_proxy()
            .build()
            .expect("http client");
        PhononClient {
            http,
            base: base_url,
            key,
        }
    }

    /// POST `{base}/v1/audio/transcriptions` with fields `file` (audio.wav,
    /// audio/wav), `model`=phonon-2, `response_format`=json, bearer `key`.
    /// Never sends `prompt`. Returns the trimmed `text`. One attempt only.
    pub fn transcribe(&self, wav: Vec<u8>) -> Result<String, PhononError> {
        let part = reqwest::blocking::multipart::Part::bytes(wav)
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| PhononError::Rejected(e.to_string()))?;
        let form = reqwest::blocking::multipart::Form::new()
            .part("file", part)
            .text("model", MODEL)
            .text("response_format", "json");

        let resp = self
            .http
            .post(format!("{}/v1/audio/transcriptions", self.base))
            .bearer_auth(&self.key)
            .multipart(form)
            .send()
            .map_err(|e| PhononError::Unreachable(e.to_string()))?;

        let status = resp.status().as_u16();
        if status == 200 {
            let v: serde_json::Value = resp
                .json()
                .map_err(|e| PhononError::Unreachable(e.to_string()))?;
            return Ok(v["text"].as_str().unwrap_or_default().trim().to_string());
        }
        let detail = error_detail(status, resp, &self.key);
        Err(match status {
            503 => PhononError::Busy(detail),
            // Not our healthy server (see Crashed): restart onto a new port
            // rather than failing every later dictation the same way.
            401 | 404 => PhononError::Crashed(detail),
            400..=499 => PhononError::Rejected(detail),
            // 5xx, and anything else unexpected: the server is not behaving,
            // so treat it as broken and let the caller restart it.
            _ => PhononError::Crashed(detail),
        })
    }

    /// GET `{base}/health` returns 200 with `"status": "ok"`.
    pub fn health(&self) -> bool {
        let Ok(resp) = self
            .http
            .get(format!("{}/health", self.base))
            .bearer_auth(&self.key)
            .send()
        else {
            return false;
        };
        if resp.status().as_u16() != 200 {
            return false;
        }
        resp.json::<serde_json::Value>()
            .map(|v| v["status"].as_str() == Some("ok"))
            .unwrap_or(false)
    }
}

/// "HTTP 404: <start of body>". Our server's error bodies are short JSON
/// like `{"detail": "..."}` and never echo the key or the transcript; a
/// stranger on the port might echo the request, so the key is masked.
fn error_detail(status: u16, resp: reqwest::blocking::Response, key: &str) -> String {
    let body = resp.text().unwrap_or_default();
    let body = if key.is_empty() {
        body
    } else {
        body.replace(key, "<key>")
    };
    let body: String = body.trim().chars().take(200).collect();
    if body.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {body}")
    }
}

/// What the settings window and the pipeline see.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    /// Not running (Phonon not selected, or stopped).
    Stopped,
    /// The runtime folder is missing or incomplete.
    Missing,
    /// Spawned; waiting for /health (model loading, ~30-50 s).
    Loading,
    Ready,
    /// Exited, crashed, or never became healthy within STARTUP_TIMEOUT.
    Failed,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ServerStatus {
    pub state: ServerState,
    /// Short human detail for logs/settings (e.g. "exited with code 1",
    /// "python\\python.exe not found"). Never contains the key.
    pub detail: String,
    /// Failed before ever becoming Ready (crashed while loading, broken
    /// runtime, load timeout), as opposed to a Ready server that died later.
    pub failed_during_load: bool,
    /// Launches in a row that died while loading. Reset by becoming Ready,
    /// by stop(), and by start() with a different folder.
    pub load_failures: u32,
}

/// Where a Ready server listens. `launch` names that server process, so a
/// failed request can restart exactly it and not a newer one (restart_if).
/// No Debug on purpose: the key must never end up in a log line.
pub struct Endpoint {
    pub base: String,
    pub key: String,
    pub launch: u64,
}

/// True when `dir` has python\python.exe, server\entrypoint.py and model\.
pub fn runtime_present(dir: &Path) -> bool {
    missing_parts(dir).is_empty()
}

/// The runtime pieces absent from `dir`, in folder-layout order.
fn missing_parts(dir: &Path) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !dir.join("python").join("python.exe").is_file() {
        missing.push("python\\python.exe");
    }
    if !dir.join("server").join("entrypoint.py").is_file() {
        missing.push("server\\entrypoint.py");
    }
    if !dir.join("model").is_dir() {
        missing.push("model\\");
    }
    missing
}

/// Owns a kill-on-close Job Object. Dropping it closes the last handle, and
/// Windows then terminates every process in the job. The handle lives only
/// in this process, so a crashed or force-killed app takes the server down
/// too instead of leaving python.exe holding GPU memory.
struct Job(HANDLE);

// The handle is a plain kernel object reference, usable from any thread.
unsafe impl Send for Job {}

impl Job {
    fn new() -> Result<Job, String> {
        // SAFETY: plain Win32 calls; the handle is owned by `Job` from here
        // on, so every return path closes it.
        unsafe {
            let handle = CreateJobObjectW(None, windows::core::PCWSTR::null())
                .map_err(|e| format!("CreateJobObject: {e}"))?;
            let job = Job(handle);
            let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
                ..Default::default()
            };
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .map_err(|e| format!("SetInformationJobObject: {e}"))?;
            Ok(job)
        }
    }

    fn assign(&self, child: &Child) -> Result<(), String> {
        // SAFETY: the child's handle stays valid while `child` is borrowed.
        unsafe { AssignProcessToJobObject(self.0, HANDLE(child.as_raw_handle())) }
            .map_err(|e| format!("AssignProcessToJobObject: {e}"))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Random per-launch API key: 128 bits from the OS RNG, as hex.
fn random_key() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    // SAFETY: fills the local buffer; no handle is needed with the
    // system-preferred RNG flag.
    let status = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.0 < 0 {
        return Err(format!("BCryptGenRandom failed (0x{:08x})", status.0));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// A loopback port nothing is listening on right now. The server only binds
/// it after the model loads, 30-60 s later, so another program can take it
/// in between. Either python then fails to bind and exits (Failed), or, as
/// Windows lets both share the port, the stranger answers some requests with
/// 401/404; both end in a relaunch on a fresh port.
fn free_port() -> Result<u16, String> {
    for _ in 0..10 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("couldn't find a free port: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("couldn't find a free port: {e}"))?
            .port();
        if !BAD_PORTS.contains(&port) {
            return Ok(port);
        }
    }
    Err("couldn't find a free port".into())
}

fn server_log_path() -> PathBuf {
    let dir = std::env::var_os("APPDATA")
        .map(|base| PathBuf::from(base).join("WhisperOSS"))
        .filter(|dir| fs::create_dir_all(dir).is_ok())
        .unwrap_or_else(std::env::temp_dir);
    dir.join("phonon-server.log")
}

fn exit_detail(status: ExitStatus, log: &Path) -> String {
    let code = match status.code() {
        Some(c) => c.to_string(),
        None => "unknown".into(),
    };
    format!("server exited with code {code} — see {}", log.display())
}

/// Cheap to clone; all clones share one server.
#[derive(Clone)]
pub struct PhononServer {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    /// Declared before `child` so the job (and with it the process tree) is
    /// torn down first when `Inner` itself is dropped.
    job: Option<Job>,
    child: Option<Child>,
    /// Runtime dir of the last start(), kept across stop() for restart_if().
    dir: Option<PathBuf>,
    port: u16,
    key: String,
    state: ServerState,
    detail: String,
    /// Bumped on every start/stop; a poll thread whose launch number no
    /// longer matches is stale and must not touch state.
    launch: u64,
    /// See ServerStatus::load_failures.
    load_failures: u32,
    log_path: PathBuf,
}

/// Kill a server taken out by `Inner::retire` and wait for it to exit.
/// Call it with the lock released: a process with a faulted GPU context can
/// take seconds to go. True when there was one.
fn reap(child: Option<Child>) -> bool {
    match child {
        Some(mut child) => {
            let _ = child.kill();
            let _ = child.wait();
            true
        }
        None => false,
    }
}

impl Inner {
    /// Take the running server out, if any, for `reap` once the lock is
    /// released. Dropping the job here already makes Windows terminate the
    /// whole tree; only waiting for the exit is left.
    fn retire(&mut self) -> Option<Child> {
        self.job = None;
        self.child.take()
    }

    /// Kill and wait in place. Only for Drop, when nobody else can be
    /// waiting on the lock any more.
    fn kill(&mut self) -> bool {
        reap(self.retire())
    }

    /// Notice a server that exited on its own (crash, Task Manager) while
    /// we believed it was Loading/Ready.
    fn refresh(&mut self) {
        if !matches!(self.state, ServerState::Loading | ServerState::Ready) {
            return;
        }
        let exited = match self.child.as_mut().map(|c| c.try_wait()) {
            Some(Ok(Some(status))) => Some(exit_detail(status, &self.log_path)),
            Some(Ok(None)) => None,
            Some(Err(e)) => Some(format!("lost track of server: {e}")),
            None => Some("server not running".into()),
        };
        if let Some(detail) = exited {
            // Already gone (or going with its job), so nothing to wait for;
            // TerminateProcess itself doesn't block. `launch` stays: it still
            // names the process that died, so a late error from a request to
            // it may still restart it (restart_if).
            if let Some(mut child) = self.retire() {
                let _ = child.kill();
            }
            let during_load = self.state == ServerState::Loading;
            self.fail(detail, during_load);
        }
    }

    /// `during_load`: the launch never became Ready.
    fn fail(&mut self, detail: String, during_load: bool) {
        crate::applog::log(&format!(
            "phonon-server-failed during_load={during_load} {detail}"
        ));
        self.state = ServerState::Failed;
        self.detail = detail;
        if during_load {
            self.load_failures += 1;
        } else {
            self.load_failures = 0;
        }
    }

    /// Spawn a fresh server from `self.dir`. Caller has already killed any
    /// old one. Returns the launch number to hand to the poll thread.
    fn launch(&mut self) -> Option<u64> {
        self.launch += 1;
        let Some(dir) = self.dir.clone() else {
            self.state = ServerState::Stopped;
            self.detail.clear();
            return None;
        };
        let missing = missing_parts(&dir);
        if !missing.is_empty() {
            let detail = format!("{} not found in {}", missing.join(", "), dir.display());
            crate::applog::log(&format!("phonon-runtime-missing {detail}"));
            self.state = ServerState::Missing;
            self.detail = detail;
            return None;
        }
        match self.spawn(&dir) {
            Ok(()) => {
                self.state = ServerState::Loading;
                self.detail = "loading model".into();
                Some(self.launch)
            }
            // spawn() only stores a child once it succeeds, so there is
            // nothing to kill here.
            Err(detail) => {
                self.fail(detail, true);
                None
            }
        }
    }

    fn spawn(&mut self, dir: &Path) -> Result<(), String> {
        let port = free_port()?;
        let key = random_key()?;
        self.log_path = server_log_path();
        // Truncated per launch so the file only ever shows this run.
        let (stdout, stderr) =
            match File::create(&self.log_path).and_then(|f| f.try_clone().map(|g| (f, g))) {
                Ok((out, err)) => (Stdio::from(out), Stdio::from(err)),
                Err(e) => {
                    // Never fall back to pipes: nobody drains them, and a full
                    // pipe freezes the server mid-request.
                    crate::applog::log(&format!("phonon-server-log-unavailable {e}"));
                    (Stdio::null(), Stdio::null())
                }
            };

        let child = Command::new(dir.join("python").join("python.exe"))
            .arg("-X")
            .arg("utf8")
            .arg(dir.join("server").join("entrypoint.py"))
            .args(["serve", "--host", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .args(["--model", MODEL, "--model-dir"])
            .arg(dir.join("model"))
            .arg("--api-key")
            .arg(&key)
            .current_dir(dir)
            .env_remove("PHONON2_CUDA_PATH")
            .env_remove("PHONON_API_KEY")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("couldn't start python: {e}"))?;

        // Without the job the server still stops with the app normally; it
        // would only be orphaned if the app crashes. Keep going but record it.
        let job = match Job::new().and_then(|job| job.assign(&child).map(|()| job)) {
            Ok(job) => Some(job),
            Err(e) => {
                crate::applog::log(&format!("phonon-job-failed {e}"));
                None
            }
        };
        crate::applog::log(&format!(
            "phonon-server-spawned port={port} pid={}",
            child.id()
        ));
        self.job = job;
        self.child = Some(child);
        self.port = port;
        self.key = key;
        Ok(())
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if self.kill() {
            crate::applog::log("phonon-server-stopped");
        }
    }
}

impl Default for PhononServer {
    fn default() -> Self {
        PhononServer::new()
    }
}

impl PhononServer {
    pub fn new() -> PhononServer {
        PhononServer {
            inner: Arc::new(Mutex::new(Inner {
                job: None,
                child: None,
                dir: None,
                port: 0,
                key: String::new(),
                state: ServerState::Stopped,
                detail: String::new(),
                launch: 0,
                load_failures: 0,
                log_path: server_log_path(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Idempotent and non-blocking. If already Loading/Ready from the same
    /// `runtime_dir`, does nothing. Otherwise stops any old server, checks
    /// the folder (Missing if incomplete), picks a free loopback port,
    /// generates a random per-launch key, spawns
    /// `<dir>\python\python.exe -X utf8 <dir>\server\entrypoint.py serve
    ///   --host 127.0.0.1 --port <p> --model phonon-2 --model-dir <dir>\model
    ///   --api-key <key>`
    /// with CREATE_NO_WINDOW, stdout+stderr to %APPDATA%\WhisperOSS\phonon-server.log,
    /// assigns it to a new kill-on-close Job Object, sets Loading, and starts
    /// a thread polling /health every HEALTH_POLL until Ready, the process
    /// exits (Failed), or STARTUP_TIMEOUT passes (Failed, and kill it).
    ///
    /// The old server is only taken out under the lock; waiting for it to
    /// exit happens after, so status checks never stall behind it. The new
    /// one may start while the old is still exiting: it gets its own port,
    /// and the old one's job is already closed.
    pub fn start(&self, runtime_dir: &Path) {
        let (old, orphan) = {
            let mut g = self.lock();
            g.refresh();
            if matches!(g.state, ServerState::Loading | ServerState::Ready)
                && g.dir.as_deref() == Some(runtime_dir)
            {
                return;
            }
            if g.dir.as_deref() != Some(runtime_dir) {
                // Earlier load failures were about the old folder.
                g.load_failures = 0;
            }
            let old = g.retire();
            g.dir = Some(runtime_dir.to_path_buf());
            let orphan = self.launch_locked(&mut g);
            (old, orphan)
        };
        if reap(old) {
            crate::applog::log("phonon-server-stopped");
        }
        reap(orphan);
    }

    /// Launch from `g.dir`. Returns a just-spawned child to reap after the
    /// lock is released if its health thread couldn't be started.
    fn launch_locked(&self, g: &mut Inner) -> Option<Child> {
        let launch = g.launch()?;
        let base = format!("http://127.0.0.1:{}", g.port);
        let key = g.key.clone();
        let inner = Arc::clone(&self.inner);
        let spawned = thread::Builder::new()
            .name("phonon-health".into())
            .spawn(move || poll_until_ready(inner, launch, base, key));
        match spawned {
            Ok(_) => None,
            Err(e) => {
                let orphan = g.retire();
                g.fail(format!("couldn't start health thread: {e}"), true);
                orphan
            }
        }
    }

    /// Kill the server (closing its Job Object kills the whole tree), wait
    /// for it, set Stopped. Safe to call when nothing is running. The state
    /// is Stopped as soon as the lock is released; only the wait comes after.
    pub fn stop(&self) {
        let old = {
            let mut g = self.lock();
            g.launch += 1;
            g.load_failures = 0;
            let old = g.retire();
            g.state = ServerState::Stopped;
            g.detail.clear();
            old
        };
        if reap(old) {
            crate::applog::log("phonon-server-stopped");
        }
    }

    /// Kill and relaunch with the last runtime dir, but only while `launch`
    /// (from the Endpoint a failed request used) is still the current one. A
    /// late error from a request to an old server must not kill the fresh one
    /// that replaced it and is still loading. A deliberately stopped server
    /// stays stopped: a dictation that fails after the user switched
    /// provider must not bring it back.
    pub fn restart_if(&self, launch: u64) {
        let (old, orphan) = {
            let mut g = self.lock();
            if g.state == ServerState::Stopped {
                return;
            }
            if g.launch != launch {
                crate::applog::log(&format!(
                    "phonon-restart-skipped-stale launch={launch} current={}",
                    g.launch
                ));
                return;
            }
            let old = g.retire();
            let orphan = self.launch_locked(&mut g);
            (old, orphan)
        };
        if reap(old) {
            crate::applog::log("phonon-server-stopped");
        }
        reap(orphan);
    }

    /// Current state. Also notices a server that died on its own since the
    /// last look (child exited while Loading/Ready → Failed).
    pub fn status(&self) -> ServerStatus {
        let mut g = self.lock();
        g.refresh();
        ServerStatus {
            state: g.state.clone(),
            detail: g.detail.clone(),
            failed_during_load: g.state == ServerState::Failed && g.load_failures > 0,
            load_failures: g.load_failures,
        }
    }

    /// Where to send audio when Ready, else None.
    pub fn endpoint(&self) -> Option<Endpoint> {
        let mut g = self.lock();
        g.refresh();
        (g.state == ServerState::Ready).then(|| Endpoint {
            base: format!("http://127.0.0.1:{}", g.port),
            key: g.key.clone(),
            launch: g.launch,
        })
    }
}

/// Background half of start(). Never holds the lock while sleeping or
/// probing, and gives up as soon as a newer start/stop bumps `launch`.
fn poll_until_ready(inner: Arc<Mutex<Inner>>, launch: u64, base: String, key: String) {
    let client = PhononClient::new(base, key, HEALTH_TIMEOUT);
    let started = Instant::now();
    loop {
        thread::sleep(HEALTH_POLL);
        let timed_out = {
            let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.launch != launch || g.state != ServerState::Loading {
                return;
            }
            g.refresh();
            if g.state != ServerState::Loading {
                return;
            }
            if started.elapsed() > STARTUP_TIMEOUT {
                let child = g.retire();
                g.launch += 1;
                let detail = format!(
                    "didn't finish loading in {} s — see {}",
                    STARTUP_TIMEOUT.as_secs(),
                    g.log_path.display()
                );
                g.fail(detail, true);
                Some(child)
            } else {
                None
            }
        };
        if let Some(child) = timed_out {
            reap(child);
            return;
        }
        if client.health() {
            let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.launch == launch && g.state == ServerState::Loading {
                g.state = ServerState::Ready;
                g.detail = "ready".into();
                g.load_failures = 0;
                crate::applog::log(&format!(
                    "phonon-server-ready after_ms={}",
                    started.elapsed().as_millis()
                ));
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{self, Receiver};

    const OK_TEXT: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"text\": \" hello world \"}";

    /// Read one whole HTTP request (headers plus content-length body), so
    /// the client never sees a reset from us closing early.
    fn read_request(sock: &mut TcpStream) -> Vec<u8> {
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut data = Vec::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = match sock.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data).to_lowercase();
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text[..end]
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if data.len() >= end + 4 + len {
                    break;
                }
            }
        }
        data
    }

    /// One-shot HTTP server: accepts a single connection, reads the request,
    /// writes `response` verbatim. Close-delimited bodies (no content-length).
    fn serve_once(response: &'static str) -> String {
        serve_once_capturing(response).0
    }

    fn serve_once_capturing(response: &'static str) -> (String, Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let request = read_request(&mut sock);
            let _ = sender.send(request);
            let _ = sock.write_all(response.as_bytes());
        });
        (format!("http://{addr}"), receiver)
    }

    fn refused_base() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{addr}")
    }

    fn client(base: String) -> PhononClient {
        PhononClient::new(base, "test-key".into(), Duration::from_secs(2))
    }

    #[test]
    fn parses_transcription_text() {
        let base = serve_once(OK_TEXT);
        assert_eq!(
            client(base).transcribe(vec![0u8; 16]).unwrap(),
            "hello world"
        );
    }

    #[test]
    fn request_shape_matches_server() {
        let (base, request) = serve_once_capturing(OK_TEXT);
        client(base).transcribe(vec![0u8; 16]).unwrap();
        let request = request.recv_timeout(Duration::from_secs(2)).unwrap();
        let request = String::from_utf8_lossy(&request);
        assert!(request.starts_with("POST /v1/audio/transcriptions "));
        assert!(request.contains("name=\"model\"\r\n\r\nphonon-2\r\n"));
        assert!(request.contains("name=\"response_format\"\r\n\r\njson\r\n"));
        assert!(request.contains("filename=\"audio.wav\""));
        assert!(request
            .to_lowercase()
            .contains("\r\nauthorization: bearer test-key\r\n"));
        assert!(!request.contains("name=\"prompt\""));
        assert!(!request.contains("name=\"language\""));
        assert!(!request.contains("name=\"temperature\""));
    }

    #[test]
    fn server_error_is_crashed_and_not_retried() {
        // serve_once accepts exactly one connection; a retry would end in a
        // refused connection (Unreachable), so Crashed also proves no retry.
        let base = serve_once("HTTP/1.1 500 Internal Server Error\r\nconnection: close\r\n\r\n");
        let err = client(base).transcribe(vec![0u8; 16]).unwrap_err();
        assert!(matches!(&err, PhononError::Crashed(d) if d.contains("HTTP 500")));
        assert!(needs_restart(&err));
    }

    #[test]
    fn busy_and_rejected_do_not_restart() {
        let base = serve_once(
            "HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\nconnection: close\r\n\r\n{\"detail\":\"queue full\"}",
        );
        let err = client(base).transcribe(vec![0u8; 16]).unwrap_err();
        assert!(matches!(&err, PhononError::Busy(d) if d.contains("HTTP 503")));
        assert!(!needs_restart(&err));

        let base = serve_once("HTTP/1.1 400 Bad Request\r\nconnection: close\r\n\r\n{}");
        let err = client(base).transcribe(vec![0u8; 16]).unwrap_err();
        assert!(matches!(&err, PhononError::Rejected(d) if d.contains("HTTP 400")));
        assert!(!needs_restart(&err));

        let base = serve_once("HTTP/1.1 413 Payload Too Large\r\nconnection: close\r\n\r\n{}");
        let err = client(base).transcribe(vec![0u8; 16]).unwrap_err();
        assert!(matches!(&err, PhononError::Rejected(d) if d.contains("HTTP 413")));
        assert!(!needs_restart(&err));
    }

    #[test]
    fn stranger_on_the_port_needs_restart() {
        // Our server always gets the right key and model, so 401/404 means
        // another program answered on the port.
        let base = serve_once(
            "HTTP/1.1 401 Unauthorized\r\nconnection: close\r\n\r\n{\"error\":\"unauthorised\"}",
        );
        let err = client(base).transcribe(vec![0u8; 16]).unwrap_err();
        assert!(matches!(&err, PhononError::Crashed(d) if d.contains("HTTP 401")));
        assert!(needs_restart(&err));

        let base = serve_once("HTTP/1.1 404 Not Found\r\nconnection: close\r\n\r\n{}");
        let err = client(base).transcribe(vec![0u8; 16]).unwrap_err();
        assert!(matches!(&err, PhononError::Crashed(d) if d.contains("HTTP 404")));
        assert!(needs_restart(&err));
    }

    #[test]
    fn error_detail_masks_an_echoed_key() {
        let base = serve_once(
            "HTTP/1.1 401 Unauthorized\r\nconnection: close\r\n\r\nbad token: Bearer test-key",
        );
        let err = client(base).transcribe(vec![0u8; 16]).unwrap_err();
        let PhononError::Crashed(detail) = err else {
            panic!("401 was not treated as restart-worthy");
        };
        assert!(!detail.contains("test-key"), "{detail}");
        assert!(detail.contains("<key>"));
    }

    #[test]
    fn refused_connection_is_unreachable() {
        let err = client(refused_base())
            .transcribe(vec![0u8; 16])
            .unwrap_err();
        assert!(matches!(err, PhononError::Unreachable(_)));
        assert!(needs_restart(&err));
    }

    #[test]
    fn health_checks_status_ok() {
        let base = serve_once(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"status\":\"ok\",\"gpu\":\"x\"}",
        );
        assert!(client(base).health());
        let base = serve_once(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"status\":\"draining\"}",
        );
        assert!(!client(base).health());
        let base = serve_once("HTTP/1.1 500 Oops\r\nconnection: close\r\n\r\n");
        assert!(!client(base).health());
        assert!(!client(refused_base()).health());
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("whispeross-phonon-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn runtime_present_checks_layout() {
        let dir = temp_dir("layout");
        assert!(!runtime_present(&dir));
        fs::create_dir_all(dir.join("python")).unwrap();
        fs::create_dir_all(dir.join("server")).unwrap();
        fs::create_dir_all(dir.join("model")).unwrap();
        fs::write(dir.join("python").join("python.exe"), b"").unwrap();
        assert!(!runtime_present(&dir));
        fs::write(dir.join("server").join("entrypoint.py"), b"").unwrap();
        assert!(runtime_present(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn start_on_missing_dir_is_missing_and_stop_is_stopped() {
        let dir = temp_dir("missing");
        let server = PhononServer::new();
        server.start(&dir);
        let status = server.status();
        assert_eq!(status.state, ServerState::Missing);
        assert!(status.detail.contains("python\\python.exe"));
        assert!(server.endpoint().is_none());
        assert_eq!(server.lock().dir.as_deref(), Some(dir.as_path()));
        server.stop();
        assert_eq!(server.status().state, ServerState::Stopped);
        fs::remove_dir_all(&dir).unwrap();

        let idle = PhononServer::new();
        idle.stop();
        assert_eq!(idle.status().state, ServerState::Stopped);
        assert!(idle.lock().dir.is_none());
    }

    #[test]
    fn restart_leaves_a_deliberately_stopped_server_stopped() {
        // A dictation that fails after the user switched provider calls
        // restart_if(); it must not relaunch a server stop() just shut down,
        // even with the current launch number.
        let server = PhononServer::new();
        server.lock().dir = Some(PathBuf::from(r"C:\definitely\not\here"));
        server.stop();
        let launch = server.lock().launch;
        server.restart_if(launch);
        assert_eq!(server.status().state, ServerState::Stopped);
    }

    /// A long-running stand-in for the server.
    fn sleeper() -> Child {
        Command::new("cmd")
            .raw_arg("/c ping -n 30 127.0.0.1 >nul")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap()
    }

    /// sleeper() in its own job, like the real server.
    fn jailed_sleeper() -> (Child, Job) {
        let child = sleeper();
        let job = Job::new().unwrap();
        job.assign(&child).unwrap();
        (child, job)
    }

    /// Put `child` into `server` as if a launch had got it to `state`.
    fn adopt(server: &PhononServer, child: Child, job: Option<Job>, state: ServerState) -> u64 {
        let mut g = server.lock();
        g.launch += 1;
        g.child = Some(child);
        g.job = job;
        g.state = state;
        g.dir = Some(PathBuf::from(r"C:\definitely\not\here"));
        g.launch
    }

    /// Our own handle on a process, so a test can check it really exited
    /// after the server gave its Child away.
    struct Watch(HANDLE);

    impl Watch {
        fn new(child: &Child) -> Watch {
            use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
            // SAFETY: plain Win32 call; the handle is closed by Drop.
            Watch(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, child.id()) }.unwrap())
        }

        fn exited_within(&self, timeout: Duration) -> bool {
            use windows::Win32::Foundation::WAIT_OBJECT_0;
            use windows::Win32::System::Threading::WaitForSingleObject;
            // SAFETY: the handle is ours and open.
            unsafe { WaitForSingleObject(self.0, timeout.as_millis() as u32) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // SAFETY: we own the handle and close it exactly once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    #[test]
    fn restart_if_ignores_a_stale_launch() {
        // A late error from a request to an old server must not kill the
        // fresh one that replaced it.
        let server = PhononServer::new();
        let (child, job) = jailed_sleeper();
        let watch = Watch::new(&child);
        let current = adopt(&server, child, Some(job), ServerState::Loading);
        server.restart_if(current - 1);
        {
            let g = server.lock();
            assert_eq!(g.state, ServerState::Loading);
            assert_eq!(g.launch, current);
            assert!(g.child.is_some());
        }
        assert!(!watch.exited_within(Duration::ZERO), "stale restart killed the server");

        // The current number does restart: the old process is killed and a
        // relaunch attempted (Missing here, as the folder doesn't exist).
        server.restart_if(current);
        assert!(watch.exited_within(Duration::from_secs(5)));
        let g = server.lock();
        assert_eq!(g.state, ServerState::Missing);
        assert_eq!(g.launch, current + 1);
        assert!(g.child.is_none() && g.job.is_none());
    }

    #[test]
    fn stop_kills_a_running_server_outside_the_lock() {
        let server = PhononServer::new();
        let (child, job) = jailed_sleeper();
        let watch = Watch::new(&child);
        adopt(&server, child, Some(job), ServerState::Ready);
        server.stop();
        // stop() still waits for the exit before returning.
        assert!(watch.exited_within(Duration::ZERO));
        let status = server.status();
        assert_eq!(status.state, ServerState::Stopped);
        assert!(!status.failed_during_load);
        assert!(server.lock().child.is_none());
    }

    #[test]
    fn start_replaces_a_running_server() {
        // Without a job, only the kill after the lock is released stops it.
        let server = PhononServer::new();
        let child = sleeper();
        let watch = Watch::new(&child);
        adopt(&server, child, None, ServerState::Ready);
        let other = temp_dir("replace");
        server.start(&other);
        assert!(watch.exited_within(Duration::from_secs(5)));
        assert_eq!(server.status().state, ServerState::Missing);
        fs::remove_dir_all(&other).unwrap();
    }

    /// A child that exits with code 3 at once.
    fn quitter() -> Child {
        Command::new("cmd")
            .raw_arg("/c exit 3")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap()
    }

    fn wait_for_failed(server: &PhononServer) -> ServerStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = server.status();
            if status.state == ServerState::Failed {
                return status;
            }
            assert!(Instant::now() < deadline, "exit not noticed: {status:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn death_while_loading_is_reported_as_failed_during_load() {
        let server = PhononServer::new();
        adopt(&server, quitter(), None, ServerState::Loading);
        let status = wait_for_failed(&server);
        assert!(status.failed_during_load);
        assert_eq!(status.load_failures, 1);
        assert!(status.detail.contains("code 3"), "{}", status.detail);

        // A second launch dying the same way counts up.
        adopt(&server, quitter(), None, ServerState::Loading);
        let status = wait_for_failed(&server);
        assert!(status.failed_during_load);
        assert_eq!(status.load_failures, 2);

        // stop() (the user changing provider) clears the count.
        server.stop();
        assert_eq!(server.status().load_failures, 0);
    }

    #[test]
    fn death_after_ready_is_not_a_load_failure() {
        let server = PhononServer::new();
        server.lock().load_failures = 1;
        let launch = adopt(&server, quitter(), None, ServerState::Ready);
        let status = wait_for_failed(&server);
        assert!(!status.failed_during_load);
        assert_eq!(status.load_failures, 0);
        // Noticing the exit doesn't bump the launch number, so a request
        // that failed against this server can still restart it.
        assert_eq!(server.lock().launch, launch);
        assert!(server.endpoint().is_none());
    }

    #[test]
    fn start_with_a_new_folder_clears_load_failures() {
        let server = PhononServer::new();
        adopt(&server, quitter(), None, ServerState::Loading);
        assert_eq!(wait_for_failed(&server).load_failures, 1);
        // Same folder: the count stays.
        server.start(Path::new(r"C:\definitely\not\here"));
        assert_eq!(server.status().load_failures, 1);
        let other = temp_dir("newfolder");
        server.start(&other);
        assert_eq!(server.status().load_failures, 0);
        fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn random_keys_are_long_and_distinct() {
        let a = random_key().unwrap();
        let b = random_key().unwrap();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn closing_job_kills_child() {
        let mut child = Command::new("cmd")
            .raw_arg("/c ping -n 30 127.0.0.1 >nul")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let job = Job::new().unwrap();
        job.assign(&child).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        drop(job);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut exited = false;
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if !exited {
            let _ = child.kill();
        }
        assert!(exited, "child survived closing its job");
    }

    #[test]
    #[ignore = "needs the real phonon-runtime and a GPU; ~30-50 s"]
    fn real_runtime_lifecycle() {
        let root = Path::new(r"C:\projects (code)\15. WhisperOSS redefined\phonon-runtime");
        let server = PhononServer::new();
        server.start(root);
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let status = server.status();
            match status.state {
                ServerState::Ready => break,
                ServerState::Loading => {}
                _ => panic!("server did not load: {status:?}"),
            }
            assert!(Instant::now() < deadline, "not Ready within 120 s");
            thread::sleep(HEALTH_POLL);
        }
        let endpoint = server.endpoint().unwrap();
        let wav = fs::read(root.join("test").join("clip_05s.wav")).unwrap();
        let text = PhononClient::new(endpoint.base, endpoint.key, Duration::from_secs(60))
            .transcribe(wav)
            .unwrap();
        assert!(!text.is_empty());
        server.stop();
        assert_eq!(server.status().state, ServerState::Stopped);
    }
}
