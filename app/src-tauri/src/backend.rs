//! OCR backends: the bundled `llama-server`, started and stopped by the app, or an Ollama the
//! user already runs.
//!
//! Both get the same prompt, image and temperature; they differ only in request shape and base
//! URL. Ollama goes through its native chat API, because its OpenAI-style endpoint can't set the
//! context size per request and page images need 8192 tokens.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// The OCR prompt, unchanged from the retired Python CLI, so its accuracy carries over.
pub const PROMPT: &str = include_str!("prompt.txt");

/// Asked after a page is read. As part of [`PROMPT`] it was mostly ignored.
const PRINTED_PROMPT: &str = "Which headings and field labels on this page are printed in a \
    typeset font, as on a form or a journal template? List each one on its own line, without \
    anything handwritten and without printed sentences. If there are none, answer only: NONE";
/// Enough for a page full of labels.
const PRINTED_MAX_TOKENS: u32 = 1000;

pub const OLLAMA_URL: &str = "http://127.0.0.1:11434";
/// Ollama models known to work, best first.
pub const OLLAMA_MODELS: &[&str] = &["qwen3-vl:8b-instruct", "glm-ocr"];

const CONTEXT_SIZE: u32 = 8192;
const OCR_TIMEOUT: Duration = Duration::from_secs(300);
const READY_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("could not start {path}: {source}")]
    Spawn {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("could not use {path}: {source}")]
    File {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("llama-server ran out of memory while loading the model")]
    OutOfMemory,
    #[error("llama-server stopped before it was ready ({0}); see the log file")]
    Exited(ExitStatus),
    #[error("llama-server was not ready after {} s", .0.as_secs())]
    NotReady(Duration),
    #[error("could not reach {0}")]
    Unreachable(String),
    #[error("no answer within {} s", .0.as_secs())]
    Timeout(Duration),
    #[error("the server answered HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("unexpected answer from the server: {0}")]
    BadResponse(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    /// llama-server's OpenAI-style `/v1/chat/completions`.
    LlamaServer,
    /// Ollama's native `/api/chat`.
    Ollama,
}

#[derive(Clone, Debug)]
pub struct Backend {
    http: reqwest::Client,
    api: Api,
    base_url: String,
    model: String,
    timeout: Duration,
}

impl Backend {
    pub fn new(api: Api, base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            http: local_client(),
            api,
            base_url: base_url.into(),
            model: model.into(),
            timeout: OCR_TIMEOUT,
        }
    }

    /// The local Ollama, with a model from [`detect_ollama`].
    pub fn ollama(model: impl Into<String>) -> Self {
        Self::new(Api::Ollama, OLLAMA_URL, model)
    }

    /// Transcribes one page image (PNG bytes). Returns the model's raw text.
    pub async fn ocr_page(&self, png: &[u8]) -> Result<String, BackendError> {
        self.send(self.request(png)).await
    }

    /// Asks which headings and labels on a page are printed, one per line, given the `text` that
    /// `ocr_page` returned for it. As a follow-up, so the server doesn't process the image again.
    /// Empty for GLM-OCR, which can only transcribe.
    pub async fn printed_text(&self, png: &[u8], text: &str) -> Result<String, BackendError> {
        if self.model.to_lowercase().starts_with("glm-ocr") {
            return Ok(String::new());
        }
        let (url, mut body) = self.request(png);
        if let Some(messages) = body["messages"].as_array_mut() {
            messages.push(json!({"role": "assistant", "content": text}));
            messages.push(json!({"role": "user", "content": PRINTED_PROMPT}));
        }
        match self.api {
            Api::LlamaServer => body["max_tokens"] = PRINTED_MAX_TOKENS.into(),
            Api::Ollama => body["options"]["num_predict"] = PRINTED_MAX_TOKENS.into(),
        }
        self.send((url, body)).await
    }

    /// Returns the model's answer.
    async fn send(&self, (url, body): (String, Value)) -> Result<String, BackendError> {
        let response = self
            .http
            .post(&url)
            .json(&body)
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|e| self.request_error(e, &url))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| self.request_error(e, &url))?;
        if !status.is_success() {
            return Err(BackendError::Http {
                status: status.as_u16(),
                body: text,
            });
        }

        let pointer = match self.api {
            Api::LlamaServer => "/choices/0/message/content",
            Api::Ollama => "/message/content",
        };
        serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.pointer(pointer)?.as_str().map(str::to_owned))
            .ok_or(BackendError::BadResponse(text))
    }

    fn request(&self, png: &[u8]) -> (String, Value) {
        let image = BASE64.encode(png);
        match self.api {
            Api::LlamaServer => (
                format!("{}/v1/chat/completions", self.base_url),
                json!({
                    "model": self.model,
                    "temperature": 0,
                    "messages": [{"role": "user", "content": [
                        {"type": "text", "text": PROMPT},
                        {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{image}")}},
                    ]}],
                }),
            ),
            Api::Ollama => (
                format!("{}/api/chat", self.base_url),
                json!({
                    "model": self.model,
                    "stream": false,
                    "think": false,
                    "options": {"temperature": 0, "num_ctx": CONTEXT_SIZE},
                    "messages": [{"role": "user", "content": PROMPT, "images": [image]}],
                }),
            ),
        }
    }

    fn request_error(&self, error: reqwest::Error, url: &str) -> BackendError {
        if error.is_timeout() {
            BackendError::Timeout(self.timeout)
        } else if error.is_connect() {
            BackendError::Unreachable(url.to_owned())
        } else {
            BackendError::BadResponse(error.to_string())
        }
    }
}

/// What [`detect_ollama`] found.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub enum Detection {
    NotRunning,
    NoSuitableModel,
    /// The installed name of the best known model.
    Found(String),
}

/// Asks the Ollama at `base_url` (normally [`OLLAMA_URL`]) which models it has.
pub async fn detect_ollama(base_url: &str) -> Detection {
    let tags = async {
        local_client()
            .get(format!("{base_url}/api/tags"))
            .timeout(Duration::from_secs(3))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await
    };
    let Ok(tags) = tags.await else {
        return Detection::NotRunning;
    };

    let installed: Vec<&str> = tags["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["name"].as_str())
        .collect();
    OLLAMA_MODELS
        .iter()
        .find_map(|&known| {
            installed
                .iter()
                .find(|&&name| name == known || name.strip_suffix(":latest") == Some(known))
        })
        .map_or(Detection::NoSuitableModel, |name| {
            Detection::Found((*name).to_owned())
        })
}

/// Where the managed server's files are.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// The folder holding `llama-server` and its libraries.
    pub llama_dir: PathBuf,
    pub model: PathBuf,
    pub mmproj: PathBuf,
    /// Server output is appended here.
    pub log_file: PathBuf,
    /// Holds the running server's PID, so a server left over from a crash can be stopped.
    pub pid_file: PathBuf,
}

/// A running `llama-server`. Dropping it stops the server.
pub struct ManagedServer {
    child: Child,
    pid_file: PathBuf,
    backend: Backend,
}

impl ManagedServer {
    /// Starts `llama-server` on a free local port and waits until it is ready (up to 120 s).
    pub async fn start(config: &ServerConfig) -> Result<Self, BackendError> {
        Self::start_within(config, READY_TIMEOUT).await
    }

    async fn start_within(
        config: &ServerConfig,
        ready_timeout: Duration,
    ) -> Result<Self, BackendError> {
        stop_orphan(&config.pid_file, &config.llama_dir);

        let file_error = |path: &Path| {
            let path = path.to_owned();
            move |source| BackendError::File { path, source }
        };
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config.log_file)
            .map_err(file_error(&config.log_file))?;
        let log_start = log.metadata().map_err(file_error(&config.log_file))?.len();
        let exe = server_exe(&config.llama_dir);
        let spawn_error = |source| BackendError::Spawn {
            path: exe.clone(),
            source,
        };
        let port = free_port().map_err(spawn_error)?;
        let mut command = Command::new(&exe);
        command
            .arg("-m")
            .arg(&config.model)
            .arg("--mmproj")
            .arg(&config.mmproj)
            .args(["-c", &CONTEXT_SIZE.to_string()])
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(file_error(&config.log_file))?)
            .stderr(log);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn().map_err(spawn_error)?;

        let model = config
            .model
            .file_stem()
            .map(OsStr::to_string_lossy)
            .unwrap_or_default();
        // From here on, dropping `server` stops the process and removes the PID file.
        let mut server = Self {
            child,
            pid_file: config.pid_file.clone(),
            backend: Backend::new(Api::LlamaServer, format!("http://127.0.0.1:{port}"), model),
        };
        fs::write(&server.pid_file, server.child.id().to_string())
            .map_err(file_error(&config.pid_file))?;
        server
            .wait_until_ready(ready_timeout, &config.log_file, log_start)
            .await?;
        Ok(server)
    }

    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A newer server may have taken over the PID file by now.
        let pid = self.child.id().to_string();
        if fs::read_to_string(&self.pid_file).is_ok_and(|s| s.trim() == pid) {
            let _ = fs::remove_file(&self.pid_file);
        }
    }

    async fn wait_until_ready(
        &mut self,
        timeout: Duration,
        log_file: &Path,
        log_start: u64,
    ) -> Result<(), BackendError> {
        let health = format!("{}/health", self.backend.base_url);
        let deadline = Instant::now() + timeout;
        loop {
            let ready = self
                .backend
                .http
                .get(&health)
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success());
            // Checked after the poll, so an exit during the last one is still reported.
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(exit_error(status, log_file, log_start));
            }
            if ready {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(BackendError::NotReady(timeout));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

impl Drop for ManagedServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What [`stop_orphan`] found.
#[derive(Debug)]
pub enum Orphan {
    /// No readable PID file.
    NoPidFile,
    /// The process list could not be read.
    NoProcessList,
    /// Nothing runs under the recorded PID.
    NotRunning,
    /// The PID belongs to another program, with this executable (if it could be read).
    OtherProgram(Option<PathBuf>),
    /// The server was killed; the exit status is `None` if its end could not be confirmed.
    Killed(Option<ExitStatus>),
    KillFailed(sysinfo::KillError),
}

/// Stops a `llama-server` from `llama_dir` left over from a crash, as recorded in `pid_file`.
/// A PID that now belongs to another program is left alone, including Ollama's own
/// `llama-server`.
pub fn stop_orphan(pid_file: &Path, llama_dir: &Path) -> Orphan {
    let Some(pid) = fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    else {
        return Orphan::NoPidFile;
    };
    let pid = Pid::from_u32(pid);
    let Ok(mut system) = System::new() else {
        let _ = fs::remove_file(pid_file);
        return Orphan::NoProcessList;
    };
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    let outcome = match system.process(pid) {
        None => Orphan::NotRunning,
        Some(process) => match process.exe() {
            Some(exe) if same_file(exe, &server_exe(llama_dir)) => match process.kill_and_wait() {
                Ok(status) => Orphan::Killed(status),
                Err(err) => Orphan::KillFailed(err),
            },
            exe => Orphan::OtherProgram(exe.map(Path::to_path_buf)),
        },
    };
    let _ = fs::remove_file(pid_file);
    outcome
}

fn server_exe(llama_dir: &Path) -> PathBuf {
    llama_dir.join(format!("llama-server{}", std::env::consts::EXE_SUFFIX))
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// An HTTP client for local servers, which never goes through a configured proxy.
fn local_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("the HTTP client needs no setup that can fail")
}

fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Lowercase log text of llama.cpp's allocation failures (Metal, CPU and Vulkan).
const OUT_OF_MEMORY: &[&str] = &[
    "out of memory",
    "failed to allocate",
    "unable to allocate",
    "outofdevicememory",
];
/// Allocation failures llama.cpp recovers from, such as falling back to host memory.
const RECOVERED: &[&str] = &["using host copies", "retrying"];

/// Tells an out-of-memory failure apart from other early exits, from what the server logged.
fn exit_error(status: ExitStatus, log_file: &Path, log_start: u64) -> BackendError {
    let mut output = String::new();
    if let Ok(mut file) = File::open(log_file)
        && file.seek(SeekFrom::Start(log_start)).is_ok()
    {
        let mut bytes = Vec::new();
        let _ = file.read_to_end(&mut bytes);
        output = String::from_utf8_lossy(&bytes).to_lowercase();
    }
    let out_of_memory = output.lines().any(|line| {
        OUT_OF_MEMORY.iter().any(|m| line.contains(m))
            && !RECOVERED.iter().any(|m| line.contains(m))
    });
    if out_of_memory {
        BackendError::OutOfMemory
    } else {
        BackendError::Exited(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PNG: &[u8] = b"not really a png";

    fn image_base64() -> String {
        BASE64.encode(PNG)
    }

    async fn serve(path_: &str, response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(path_))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    async fn request_body(server: &MockServer) -> Value {
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        serde_json::from_slice(&requests[0].body).unwrap()
    }

    /// A local URL that nothing listens on. Port 1 is never handed out as a free port, so a
    /// server another test starts can't take it, as it could a free port read and released here.
    fn closed_url() -> String {
        "http://127.0.0.1:1".into()
    }

    #[tokio::test]
    async fn llama_server_request_and_answer() {
        let answer = json!({"choices": [{"message": {"role": "assistant", "content": "Hello"}}]});
        let server = serve(
            "/v1/chat/completions",
            ResponseTemplate::new(200).set_body_json(answer),
        )
        .await;
        let backend = Backend::new(Api::LlamaServer, server.uri(), "GLM-OCR-Q8_0");

        assert_eq!(backend.ocr_page(PNG).await.unwrap(), "Hello");
        let expected = json!({
            "model": "GLM-OCR-Q8_0",
            "temperature": 0,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": PROMPT},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", image_base64())}},
            ]}],
        });
        assert_eq!(request_body(&server).await, expected);
    }

    #[tokio::test]
    async fn printed_text_is_asked_as_a_follow_up() {
        let answer = json!({
            "message": {"content": "Date"},
            "choices": [{"message": {"content": "Date"}}],
        });
        for (api, path) in [
            (Api::Ollama, "/api/chat"),
            (Api::LlamaServer, "/v1/chat/completions"),
        ] {
            let response = ResponseTemplate::new(200).set_body_json(&answer);
            let server = serve(path, response).await;
            let backend = Backend::new(api, server.uri(), "qwen3-vl:8b-instruct");
            assert_eq!(backend.printed_text(PNG, "Date 1").await.unwrap(), "Date");

            let body = request_body(&server).await;
            let limit = match api {
                Api::Ollama => &body["options"]["num_predict"],
                Api::LlamaServer => &body["max_tokens"],
            };
            assert_eq!(*limit, PRINTED_MAX_TOKENS);
            // Starts exactly like the first request, which the server still has in memory.
            assert_eq!(body["messages"][0], backend.request(PNG).1["messages"][0]);
            assert_eq!(
                body["messages"][1],
                json!({"role": "assistant", "content": "Date 1"})
            );
            assert_eq!(body["messages"][2]["content"], PRINTED_PROMPT);
        }
        for model in ["glm-ocr:latest", "GLM-OCR-Q8_0"] {
            let backend = Backend::new(Api::Ollama, closed_url(), model);
            assert_eq!(backend.printed_text(PNG, "Date 1").await.unwrap(), "");
        }
    }

    #[tokio::test]
    async fn ollama_request_carries_context_size() {
        let answer = json!({"message": {"role": "assistant", "content": "Hello"}, "done": true});
        let server = serve(
            "/api/chat",
            ResponseTemplate::new(200).set_body_json(answer),
        )
        .await;
        let backend = Backend::new(Api::Ollama, server.uri(), "glm-ocr");

        assert_eq!(backend.ocr_page(PNG).await.unwrap(), "Hello");
        let expected = json!({
            "model": "glm-ocr",
            "stream": false,
            "think": false,
            "options": {"temperature": 0, "num_ctx": 8192},
            "messages": [{"role": "user", "content": PROMPT, "images": [image_base64()]}],
        });
        assert_eq!(request_body(&server).await, expected);
    }

    #[tokio::test]
    async fn http_500_is_an_error() {
        for (api, path_) in [
            (Api::LlamaServer, "/v1/chat/completions"),
            (Api::Ollama, "/api/chat"),
        ] {
            let server = serve(path_, ResponseTemplate::new(500).set_body_string("boom")).await;
            let err = Backend::new(api, server.uri(), "m")
                .ocr_page(PNG)
                .await
                .unwrap_err();
            assert!(
                matches!(&err, BackendError::Http { status: 500, body } if body == "boom"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn slow_answer_times_out() {
        let answer = json!({"message": {"content": "late"}});
        let server = serve(
            "/api/chat",
            ResponseTemplate::new(200)
                .set_body_json(answer)
                .set_delay(Duration::from_secs(5)),
        )
        .await;
        let mut backend = Backend::new(Api::Ollama, server.uri(), "m");
        backend.timeout = Duration::from_millis(200);

        let err = backend.ocr_page(PNG).await.unwrap_err();
        assert!(matches!(err, BackendError::Timeout(_)), "{err}");
    }

    #[tokio::test]
    async fn closed_port_is_unreachable() {
        let err = Backend::new(Api::Ollama, closed_url(), "m")
            .ocr_page(PNG)
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Unreachable(_)), "{err}");
    }

    #[tokio::test]
    async fn answer_without_text_is_an_error() {
        let server = serve(
            "/v1/chat/completions",
            ResponseTemplate::new(200).set_body_json(json!({"choices": []})),
        )
        .await;
        let err = Backend::new(Api::LlamaServer, server.uri(), "m")
            .ocr_page(PNG)
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::BadResponse(_)), "{err}");
    }

    async fn ollama_with(models: &[&str]) -> MockServer {
        let server = MockServer::start().await;
        let models: Vec<Value> = models.iter().map(|name| json!({"name": name})).collect();
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": models })))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn detects_no_ollama() {
        assert_eq!(detect_ollama(&closed_url()).await, Detection::NotRunning);
    }

    #[tokio::test]
    async fn detects_ollama_without_suitable_model() {
        let server = ollama_with(&["llama3.2:latest", "qwen3-vl:4b"]).await;
        assert_eq!(
            detect_ollama(&server.uri()).await,
            Detection::NoSuitableModel
        );
    }

    #[tokio::test]
    async fn detects_best_suitable_model() {
        let server = ollama_with(&["glm-ocr:latest", "llama3.2:latest"]).await;
        assert_eq!(
            detect_ollama(&server.uri()).await,
            Detection::Found("glm-ocr:latest".into())
        );

        let server = ollama_with(&["glm-ocr:latest", "qwen3-vl:8b-instruct"]).await;
        assert_eq!(
            detect_ollama(&server.uri()).await,
            Detection::Found("qwen3-vl:8b-instruct".into())
        );
    }

    /// Fake `llama-server` shell scripts, to test start-up failures without a model.
    #[cfg(unix)]
    mod managed {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn config(dir: &Path, script: &str) -> ServerConfig {
            let exe = dir.join("llama-server");
            fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
            ServerConfig {
                llama_dir: dir.to_owned(),
                model: dir.join("model.gguf"),
                mmproj: dir.join("mmproj.gguf"),
                log_file: dir.join("app.log"),
                pid_file: dir.join("llama-server.pid"),
            }
        }

        async fn start_error(
            script: &str,
            ready_timeout: Duration,
        ) -> (BackendError, ServerConfig, tempfile::TempDir) {
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path(), script);
            let err = ManagedServer::start_within(&config, ready_timeout)
                .await
                .err()
                .expect("start should fail");
            assert!(!config.pid_file.exists(), "PID file left behind");
            (err, config, dir)
        }

        #[tokio::test]
        async fn out_of_memory_is_recognised() {
            let (err, config, _dir) = start_error(
                "echo 'ggml_metal: failed to allocate buffer' >&2; exit 1",
                READY_TIMEOUT,
            )
            .await;
            assert!(matches!(err, BackendError::OutOfMemory), "{err}");
            let log = fs::read_to_string(&config.log_file).unwrap();
            assert!(log.contains("failed to allocate buffer"), "{log}");
        }

        #[tokio::test]
        async fn early_exit_is_an_error() {
            let (err, _, _dir) =
                start_error("echo 'error: bad model'; exit 3", READY_TIMEOUT).await;
            assert!(
                matches!(err, BackendError::Exited(s) if s.code() == Some(3)),
                "{err}"
            );
        }

        #[tokio::test]
        async fn vulkan_out_of_memory_is_recognised() {
            let (err, _, _dir) = start_error(
                "echo 'vk::Device::allocateMemory: ErrorOutOfDeviceMemory'; exit 1",
                READY_TIMEOUT,
            )
            .await;
            assert!(matches!(err, BackendError::OutOfMemory), "{err}");
        }

        #[tokio::test]
        async fn recovered_allocation_failure_is_not_out_of_memory() {
            let (err, _, _dir) = start_error(
                "echo 'llama_model_load: failed to allocate the layer input device buffer, using host copies'; \
                 echo 'error: failed to open mmproj'; exit 1",
                READY_TIMEOUT,
            )
            .await;
            assert!(matches!(err, BackendError::Exited(_)), "{err}");
        }

        #[tokio::test]
        async fn old_out_of_memory_lines_in_the_log_are_ignored() {
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path(), "exit 1");
            fs::write(&config.log_file, "earlier run: out of memory\n").unwrap();
            let err = ManagedServer::start_within(&config, READY_TIMEOUT)
                .await
                .err()
                .unwrap();
            assert!(matches!(err, BackendError::Exited(_)), "{err}");
        }

        #[tokio::test]
        async fn server_that_never_gets_ready_times_out() {
            let (err, _, _dir) = start_error("exec sleep 30", Duration::from_millis(500)).await;
            assert!(matches!(err, BackendError::NotReady(_)), "{err}");
        }

        #[tokio::test]
        async fn missing_binary_is_a_spawn_error() {
            let dir = tempfile::tempdir().unwrap();
            let mut config = config(dir.path(), "exit 0");
            config.llama_dir = dir.path().join("missing");
            let err = ManagedServer::start(&config).await.err().unwrap();
            assert!(matches!(err, BackendError::Spawn { .. }), "{err}");
        }

        /// Copies `sleep` to `dir/llama-server`, starts it and records its PID in `pid_file`.
        fn sleeper(dir: &Path, pid_file: &Path) -> Child {
            fs::create_dir_all(dir).unwrap();
            let exe = server_exe(dir);
            fs::copy("/bin/sleep", &exe).unwrap();
            // A process another test forks while the copy is open for writing keeps it open
            // until that process starts its own program, and running the copy fails until then.
            let mut tries = 0;
            let child = loop {
                match Command::new(&exe).arg("30").spawn() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    result => break result.unwrap(),
                }
            };
            // Right after the spawn, Linux can still show the test binary as the child's
            // program, which stop_orphan rightly leaves alone (seen on CI). A real orphan has
            // been running for a long time, so wait until the child runs the copy.
            #[cfg(target_os = "linux")]
            {
                let proc_exe = format!("/proc/{}/exe", child.id());
                let deadline = Instant::now() + Duration::from_secs(1);
                while !fs::read_link(&proc_exe).is_ok_and(|e| same_file(&e, &exe))
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            fs::write(pid_file, child.id().to_string()).unwrap();
            child
        }

        #[test]
        fn orphaned_server_is_stopped() {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("llama-server.pid");
            let mut child = sleeper(dir.path(), &pid_file);
            let outcome = stop_orphan(&pid_file, dir.path());
            // stop_orphan may already have reaped it, which leaves nothing to wait for. Only a
            // child that is still running is cleaned up: a reaped PID may belong to another test.
            let killed = !matches!(child.try_wait(), Ok(None));
            if !killed {
                let _ = child.kill();
                let _ = child.wait();
            }
            assert!(
                matches!(outcome, Orphan::Killed(Some(_))) && killed,
                "should have been killed: {outcome:?}"
            );
            assert!(!pid_file.exists());
        }

        #[test]
        fn stopping_an_old_server_keeps_a_newer_pid_file() {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("llama-server.pid");
            let mut old = ManagedServer {
                child: Command::new("sleep").arg("30").spawn().unwrap(),
                pid_file: pid_file.clone(),
                backend: Backend::new(Api::LlamaServer, closed_url(), "m"),
            };
            fs::write(&pid_file, "4242").unwrap();
            old.stop();
            assert_eq!(fs::read_to_string(&pid_file).unwrap(), "4242");
        }

        #[test]
        fn another_llama_server_is_left_alone() {
            // Ollama runs its own `llama-server`; a reused PID may now belong to it.
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("llama-server.pid");
            let mut child = sleeper(&dir.path().join("ollama"), &pid_file);
            let outcome = stop_orphan(&pid_file, dir.path());
            let still_running = child.try_wait().unwrap().is_none();
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(
                matches!(outcome, Orphan::OtherProgram(Some(_))) && still_running,
                "{outcome:?}"
            );
            assert!(!pid_file.exists());
        }
    }

    /// Starts the real `llama-server` with the Light model and transcribes the sample page.
    /// Run by hand: `LLAMA_MODELS_DIR=<folder with the GLM-OCR files> cargo test -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the Light model files; run by hand"]
    async fn real_llama_server_transcribes_sample_page() {
        let resources = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources");
        let models =
            PathBuf::from(std::env::var("LLAMA_MODELS_DIR").expect("set LLAMA_MODELS_DIR"));
        let dir = tempfile::tempdir().unwrap();
        let light = crate::models::Tier::Light.info();
        let config = ServerConfig {
            llama_dir: resources.join("llama"),
            model: light.files[0].path(&models),
            mmproj: light.files[1].path(&models),
            log_file: dir.path().join("app.log"),
            pid_file: dir.path().join("llama-server.pid"),
        };
        let png = crate::pdf::Renderer::new(resources.join("pdfium"))
            .unwrap()
            .render(resources.join("sample.pdf"), 0, light.render_px)
            .unwrap();

        let mut server = ManagedServer::start(&config).await.unwrap();
        assert!(config.pid_file.exists());
        let text = server.backend().ocr_page(&png).await.unwrap();
        server.stop();

        assert!(!config.pid_file.exists());
        assert!(text.contains("quick brown fox"), "{text}");
    }
}
