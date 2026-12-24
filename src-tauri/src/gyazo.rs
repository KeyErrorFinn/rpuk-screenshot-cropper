//! Uploads to Gyazo: two at a time, with retries, and stopping as soon as the token is rejected.

use crate::contracts::ImageReference;
use crate::node_compat::{extname, join};
use futures_util::stream::{self, StreamExt};
use reqwest::multipart::{Form, Part};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const ENDPOINT: &str = "https://upload.gyazo.com/api/upload";
const REJECTED: &str =
    "Gyazo rejected the access token. Create a new token and save it in Settings.";
const CANCELLED: &str = "This operation was aborted";

#[derive(Clone, Debug, PartialEq)]
pub struct UploadError {
    pub message: String,
    pub code: Option<&'static str>,
    status: Option<u16>,
    cancelled: bool,
}

impl UploadError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            status: None,
            cancelled: false,
        }
    }

    fn cancelled() -> Self {
        Self {
            cancelled: true,
            ..Self::other(CANCELLED)
        }
    }

    fn response(status: u16, details: &str) -> Self {
        let rejected = status == 401 || status == 403;
        let message = serde_json::from_str::<Value>(details)
            .ok()
            .and_then(|value| Some(value.get("message")?.as_str()?.to_string()))
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| details.to_string());
        let message = match message {
            _ if rejected => REJECTED.to_string(),
            message if message.is_empty() => format!("Gyazo returned HTTP {status}"),
            message => message,
        };
        Self {
            message,
            code: Some(if rejected {
                "GYAZO_AUTH_FAILED"
            } else {
                "GYAZO_UPLOAD_FAILED"
            }),
            status: Some(status),
            cancelled: false,
        }
    }

    fn can_retry(&self) -> bool {
        !self.cancelled
            && self
                .status
                .is_none_or(|status| matches!(status, 408 | 429 | 500..))
    }
}

pub struct Uploader {
    client: reqwest::Client,
    endpoint: String,
    timeout: Duration,
    retry_delay: Duration,
}

/// Follows an upload: `finished` may add to the result, and an error from it counts as a failed upload.
pub trait UploadObserver: Send + Sync {
    fn finished(&self, result: &mut Map<String, Value>) -> Result<(), String>;
    fn progress(&self, value: f64);
}

fn mime_type(filename: &str) -> &'static str {
    match extname(filename).to_lowercase().as_str() {
        ".jpg" | ".jpeg" => "image/jpeg",
        ".png" => "image/png",
        ".webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

impl Uploader {
    pub fn new(endpoint: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            endpoint,
            timeout: Duration::from_secs(30),
            retry_delay: Duration::from_millis(500),
        }
    }

    async fn attempt(&self, path: &str, filename: &str, token: &str) -> Result<Value, UploadError> {
        let image = tokio::fs::read(path)
            .await
            .map_err(|error| UploadError::other(error.to_string()))?;
        let part = Part::bytes(image).file_name(filename.to_string());
        let part = part
            .mime_str(mime_type(filename))
            .map_err(|_| UploadError::other("Invalid image type"))?;
        let form = Form::new()
            .part("imagedata", part)
            .text("app", "RPUK Screenshot Cropper");
        let request = self
            .client
            .post(&self.endpoint)
            .bearer_auth(token)
            .multipart(form);
        // The address and the token are left out of these messages.
        let failed = |_: reqwest::Error| UploadError::other("fetch failed");
        let exchange = async {
            let response = request.send().await.map_err(failed)?;
            let status = response.status();
            let body = response.text().await.map_err(failed)?;
            if !status.is_success() {
                return Err(UploadError::response(status.as_u16(), &body));
            }
            serde_json::from_str(&body)
                .map_err(|_| UploadError::other("Gyazo sent an unreadable answer"))
        };
        tokio::time::timeout(self.timeout, exchange)
            .await
            .unwrap_or_else(|_| {
                Err(UploadError::other(
                    "The operation was aborted due to timeout",
                ))
            })
    }

    async fn upload(
        &self,
        path: &str,
        filename: &str,
        token: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, UploadError> {
        let mut attempt = 0;
        loop {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(UploadError::cancelled()),
                result = self.attempt(path, filename, token) => result,
            };
            match result {
                Err(error) if error.can_retry() && attempt < 2 => {
                    tokio::select! {
                        () = cancel.cancelled() => return Err(UploadError::cancelled()),
                        () = tokio::time::sleep(self.retry_delay * 2_u32.pow(attempt)) => {}
                    }
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    pub async fn upload_selected(
        &self,
        output_path: &str,
        token: &str,
        images: &[ImageReference],
        cancel: &CancellationToken,
        observer: &dyn UploadObserver,
    ) -> Value {
        if token.is_empty() || images.is_empty() {
            return json!({ "uploaded": [], "failed": [] });
        }
        let completed = AtomicUsize::new(0);
        let rejected: Mutex<Option<UploadError>> = Mutex::new(None);
        let one = |image: &ImageReference| {
            let (folder, filename) = (image.folder.clone(), image.name.clone());
            let (completed, rejected) = (&completed, &rejected);
            async move {
                let failure = |error: &UploadError, skipped: bool| {
                    let mut result = Map::from_iter([
                        ("ok".to_string(), json!(false)),
                        ("folder".to_string(), json!(folder)),
                        ("filename".to_string(), json!(filename)),
                        ("error".to_string(), json!(error.message)),
                    ]);
                    if let Some(code) = error.code {
                        result.insert("code".into(), code.into());
                    }
                    if skipped {
                        result.insert("notAttempted".into(), true.into());
                    }
                    let _ = observer.finished(&mut result);
                    result
                };
                let stopped = rejected.lock().unwrap().clone();
                let result = if let Some(error) = stopped {
                    failure(&error, true)
                } else {
                    let path = join(&join(&join(output_path, "cropped"), &folder), &filename);
                    let uploaded = self.upload(&path, &filename, token, cancel).await;
                    let recorded = uploaded.and_then(|answer| {
                        let mut result = Map::from_iter([
                            ("ok".to_string(), json!(true)),
                            ("folder".to_string(), json!(folder)),
                            ("filename".to_string(), json!(filename)),
                        ]);
                        for (key, value) in answer.as_object().cloned().unwrap_or_default() {
                            result.entry(key).or_insert(value);
                        }
                        observer.finished(&mut result).map_err(UploadError::other)?;
                        Ok(result)
                    });
                    recorded.unwrap_or_else(|error| {
                        if error.code == Some("GYAZO_AUTH_FAILED") {
                            *rejected.lock().unwrap() = Some(error.clone());
                        }
                        failure(&error, false)
                    })
                };
                let completed = completed.fetch_add(1, Ordering::SeqCst) + 1;
                observer.progress(completed as f64 / images.len() as f64);
                result
            }
        };
        let results: Vec<Map<String, Value>> =
            stream::iter(images).map(one).buffered(2).collect().await;
        let not_attempted = results
            .iter()
            .filter(|result| result.contains_key("notAttempted"))
            .count();
        let (uploaded, failed): (Vec<_>, Vec<_>) =
            results.into_iter().partition(|result| result["ok"] == true);
        let rejected = rejected.into_inner().unwrap().map(|error| error.message);
        json!({ "uploaded": uploaded, "failed": failed, "authError": rejected, "notAttempted": not_attempted })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A local stand-in for Gyazo. `answer` gets the number of the request and its text.
    struct Server {
        endpoint: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    fn server(answer: impl Fn(usize, &str) -> (u16, String) + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/api/upload", listener.local_addr().unwrap());
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = requests.clone();
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, answer) = (log.clone(), answer.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut received = Vec::new();
                    let mut buffer = [0; 4096];
                    loop {
                        let count = stream.read(&mut buffer).unwrap_or(0);
                        received.extend_from_slice(&buffer[..count]);
                        let text = String::from_utf8_lossy(&received);
                        let length = text.lines().find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|value| value.parse::<usize>().ok())
                        });
                        let head = text.find("\r\n\r\n");
                        if count == 0
                            || matches!((head, length), (Some(head), Some(length)) if received.len() >= head + 4 + length)
                        {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&received).into_owned();
                    let number = {
                        let mut log = log.lock().unwrap();
                        log.push(text.clone());
                        log.len()
                    };
                    let (status, body) = answer(number, &text);
                    let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                });
            }
        });
        Server { endpoint, requests }
    }

    #[derive(Default)]
    struct Observer {
        progress: Mutex<Vec<f64>>,
        finished: Mutex<Vec<Map<String, Value>>>,
        fail: bool,
    }

    impl UploadObserver for Observer {
        fn finished(&self, result: &mut Map<String, Value>) -> Result<(), String> {
            self.finished.lock().unwrap().push(result.clone());
            if self.fail && result["ok"] == true {
                Err("not saved".into())
            } else {
                Ok(())
            }
        }
        fn progress(&self, value: f64) {
            self.progress.lock().unwrap().push(value);
        }
    }

    struct Setup {
        _directory: tempfile::TempDir,
        output: String,
        images: Vec<ImageReference>,
        uploader: Uploader,
        observer: Observer,
    }

    fn setup(server: &Server, names: &[&str]) -> Setup {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("cropped/13-09-26");
        std::fs::create_dir_all(&folder).unwrap();
        for name in names {
            std::fs::write(folder.join(name), "image bytes").unwrap();
        }
        let mut uploader = Uploader::new(server.endpoint.clone());
        uploader.retry_delay = Duration::from_millis(1);
        Setup {
            output: directory.path().to_string_lossy().into_owned(),
            _directory: directory,
            images: names
                .iter()
                .map(|name| ImageReference {
                    folder: "13-09-26".into(),
                    name: name.to_string(),
                })
                .collect(),
            uploader,
            observer: Observer::default(),
        }
    }

    impl Setup {
        fn run(&self, token: &str, cancel: &CancellationToken) -> Value {
            tauri::async_runtime::block_on(self.uploader.upload_selected(
                &self.output,
                token,
                &self.images,
                cancel,
                &self.observer,
            ))
        }
    }

    fn answer(id: &str) -> (u16, String) {
        (200, json!({ "image_id": id, "permalink_url": format!("https://gyazo.com/{id}"), "url": format!("https://i.gyazo.com/{id}.png") }).to_string())
    }

    #[test]
    fn sends_the_image_the_app_name_and_the_token_as_multipart_form_data() {
        let server = server(|_, _| answer("abc"));
        let setup = setup(&server, &["image.png"]);
        let result = setup.run("secret-token", &CancellationToken::new());
        let requests = server.requests.lock().unwrap();
        let request = &requests[0];
        assert!(request.starts_with("POST /api/upload HTTP/1.1"));
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer secret-token"));
        assert!(request.contains("name=\"imagedata\"; filename=\"image.png\""));
        assert!(request.contains("Content-Type: image/png"));
        assert!(request.contains("name=\"app\"\r\n\r\nRPUK Screenshot Cropper"));
        assert!(!request.contains("access_token"));
        assert_eq!(
            result["uploaded"][0],
            json!({ "ok": true, "folder": "13-09-26", "filename": "image.png", "image_id": "abc", "permalink_url": "https://gyazo.com/abc", "url": "https://i.gyazo.com/abc.png" })
        );
        assert_eq!(result["authError"], Value::Null);
    }

    #[test]
    fn reports_individual_failures_and_progress() {
        let server = server(|_, request| {
            if request.contains("bad.png") {
                (400, r#"{"message":"Too large"}"#.into())
            } else {
                answer("good")
            }
        });
        let setup = setup(&server, &["good.png", "bad.png"]);
        let result = setup.run("token", &CancellationToken::new());
        assert_eq!(result["uploaded"][0]["filename"], "good.png");
        assert_eq!(result["failed"][0]["filename"], "bad.png");
        assert_eq!(result["failed"][0]["error"], "Too large");
        assert_eq!(result["failed"][0]["code"], "GYAZO_UPLOAD_FAILED");
        assert_eq!(*setup.observer.progress.lock().unwrap(), [0.5, 1.0]);
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[test]
    fn uploads_nothing_without_a_token() {
        let server = server(|_, _| answer("x"));
        let result = setup(&server, &["a.png"]).run("", &CancellationToken::new());
        assert_eq!(result, json!({ "uploaded": [], "failed": [] }));
        assert!(server.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn retries_temporary_failures_three_times() {
        let recovering = server(|number, _| {
            if number < 3 {
                (503, "Unavailable".into())
            } else {
                answer("done")
            }
        });
        let result = setup(&recovering, &["a.png"]).run("token", &CancellationToken::new());
        assert_eq!(result["uploaded"][0]["image_id"], "done");
        let failing = server(|_, _| (503, String::new()));
        let result = setup(&failing, &["a.png"]).run("token", &CancellationToken::new());
        assert_eq!(result["failed"][0]["error"], "Gyazo returned HTTP 503");
        assert_eq!(failing.requests.lock().unwrap().len(), 3);
    }

    #[test]
    fn stops_after_the_token_is_rejected() {
        let server = server(|_, _| (401, r#"{"message":"You are not authorized."}"#.into()));
        let setup = setup(&server, &["one.png", "two.png", "three.png", "four.png"]);
        let result = setup.run("bad-token", &CancellationToken::new());
        assert!(server.requests.lock().unwrap().len() <= 2);
        assert_eq!(result["authError"], REJECTED);
        assert!(result["notAttempted"].as_u64().unwrap() >= 2);
        assert_eq!(result["failed"].as_array().unwrap().len(), 4);
        assert_eq!(result["failed"][3]["notAttempted"], true);
        assert!(!result.to_string().contains("bad-token"));
    }

    #[test]
    fn cancelling_stops_a_running_upload_without_a_retry() {
        let server = server(|_, _| {
            std::thread::sleep(Duration::from_secs(3));
            answer("late")
        });
        let setup = setup(&server, &["one.png", "two.png", "three.png"]);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let result = setup.run("token", &cancel);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(result["failed"].as_array().unwrap().len(), 3);
        assert_eq!(result["failed"][0]["error"], CANCELLED);
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_slow_answer_times_out_and_is_retried() {
        let server = server(|number, _| {
            if number < 2 {
                std::thread::sleep(Duration::from_secs(2));
            }
            answer("second")
        });
        let mut setup = setup(&server, &["one.png"]);
        setup.uploader.timeout = Duration::from_millis(300);
        let result = setup.run("token", &CancellationToken::new());
        assert_eq!(result["uploaded"][0]["image_id"], "second");
    }

    #[test]
    fn an_upload_that_cannot_be_recorded_counts_as_failed() {
        let server = server(|_, _| answer("abc"));
        let mut setup = setup(&server, &["one.png"]);
        setup.observer.fail = true;
        let result = setup.run("token", &CancellationToken::new());
        assert_eq!(result["failed"][0]["error"], "not saved");
        assert_eq!(setup.observer.finished.lock().unwrap().len(), 2);
    }
}
