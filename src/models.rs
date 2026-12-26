//! Whisper and VAD model files that Koe can download by itself.
//!
//! Files are pinned to a repository revision and checked against a SHA-256, so
//! a partial or replaced file is never handed to whisper.cpp. An interrupted
//! download stays next to the target as `<name>.part` and is resumed later.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::config::{Config, RecognitionEngine};

const MODEL_DIR: &str = "~/.local/share/koe/models";

/// Give up on a connection that stays silent this long. The partial file is
/// kept, so the user can resume.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REPORT_INTERVAL: Duration = Duration::from_millis(200);

/// Room left on the disk after a download.
const DISK_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct ModelFile {
    pub file_name: &'static str,
    pub url: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    Missing,
    Partial(u64),
    Installed,
    /// A file is there, but its size differs from the published one. It may be
    /// the user's own build of the model, or a download that was cut off.
    SizeDiffers,
}

impl FileState {
    pub fn is_usable(self) -> bool {
        matches!(self, Self::Installed | Self::SizeDiffers)
    }
}

pub const HIGH_ACCURACY: ModelFile = ModelFile {
    file_name: "ggml-large-v3.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3.bin",
    size: 3_095_033_483,
    sha256: "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
};

pub const LIGHTWEIGHT: ModelFile = ModelFile {
    file_name: "ggml-large-v3-turbo-q5_0.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo-q5_0.bin",
    size: 574_041_195,
    sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
};

/// Removes silence before recognition. Installed along with either model.
pub const VAD: ModelFile = ModelFile {
    file_name: "ggml-silero-v5.1.2.bin",
    url: "https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/ggml-silero-v5.1.2.bin",
    size: 885_098,
    sha256: "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf",
};

impl ModelFile {
    /// The path as written to config.toml.
    pub fn config_path(&self) -> String {
        format!("{MODEL_DIR}/{}", self.file_name)
    }

    /// Whether a path from config.toml points to this file.
    pub fn is_at(&self, configured: &str) -> bool {
        expand(configured) == expand(&self.config_path())
    }

    pub fn state(&self) -> FileState {
        self.state_in(&model_dir())
    }

    fn state_in(&self, dir: &Path) -> FileState {
        if let Ok(meta) = std::fs::metadata(dir.join(self.file_name)) {
            if meta.is_file() {
                return if meta.len() == self.size {
                    FileState::Installed
                } else {
                    FileState::SizeDiffers
                };
            }
        }
        match std::fs::metadata(self.part_path(dir)) {
            Ok(meta) if meta.len() > 0 => FileState::Partial(meta.len().min(self.size)),
            _ => FileState::Missing,
        }
    }

    fn part_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.part", self.file_name))
    }

    /// Delete an interrupted download, unless another window is resuming it.
    pub fn discard_partial(&self) -> Result<(), DownloadError> {
        self.discard_partial_in(&model_dir())
    }

    fn discard_partial_in(&self, dir: &Path) -> Result<(), DownloadError> {
        let path = self.part_path(dir);
        let part = match File::open(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            opened => opened?,
        };
        lock(&part)?;
        Ok(std::fs::remove_file(path)?)
    }

    /// Free disk space a download still needs.
    pub fn bytes_needed(&self) -> u64 {
        let received = match self.state() {
            FileState::Partial(n) => n,
            _ => 0,
        };
        let vad = if VAD.state().is_usable() { 0 } else { VAD.size };
        self.size - received + vad + DISK_MARGIN_BYTES
    }
}

fn expand(path: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(path.trim()).as_ref())
}

pub fn model_dir() -> PathBuf {
    expand(MODEL_DIR)
}

pub fn exists(configured: &str) -> bool {
    !configured.trim().is_empty() && expand(configured).is_file()
}

/// Whether Koe cannot start because the local model is not there yet.
pub fn needs_setup(config: &Config) -> bool {
    config.recognition.engine == RecognitionEngine::WhisperLocal
        && config
            .recognition
            .whisper_local
            .as_ref()
            .is_some_and(|w| !exists(&w.model_path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Receiving(u64),
    Verifying,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DownloadError {
    #[error("ダウンロードを中止しました")]
    Cancelled,
    #[error("ディスクの空き容量がなくなりました")]
    DiskFull,
    #[error("通信できませんでした")]
    Network(String),
    #[error("受け取ったファイルが壊れていたので削除しました")]
    Corrupt,
    #[error("別の画面でダウンロード中です")]
    Busy,
    #[error("ファイルを保存できませんでした")]
    Io(String),
}

impl DownloadError {
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Network(detail) | Self::Io(detail) => Some(detail),
            _ => None,
        }
    }
}

impl From<std::io::Error> for DownloadError {
    fn from(e: std::io::Error) -> Self {
        if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded) {
            Self::DiskFull
        } else {
            Self::Io(e.to_string())
        }
    }
}

impl From<reqwest::Error> for DownloadError {
    fn from(e: reqwest::Error) -> Self {
        // The redirect target is a signed URL; keep it out of messages and logs.
        let e = e.without_url();
        let mut detail = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(cause) = source {
            detail.push_str(": ");
            detail.push_str(&cause.to_string());
            source = cause.source();
        }
        Self::Network(detail)
    }
}

/// Download the VAD model if it is missing, then `model`. Progress counts only
/// `model`; the VAD model is less than 1 MB.
///
/// `cancel` stops the download when it turns true or its sender is dropped.
/// Received data is kept for the next attempt.
pub async fn install(
    model: &ModelFile,
    cancel: watch::Receiver<bool>,
    on_progress: impl FnMut(Progress),
) -> Result<(), DownloadError> {
    let dir = model_dir();
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()?;
    if !VAD.state_in(&dir).is_usable() {
        download(&client, &VAD, &dir, cancel.clone(), |_| {}).await?;
    }
    download(&client, model, &dir, cancel, on_progress).await
}

/// Claim a partial file, so that only one window works on it at a time.
fn lock(part: &File) -> Result<(), DownloadError> {
    match part.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => Err(DownloadError::Busy),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

async fn download(
    client: &reqwest::Client,
    model: &ModelFile,
    dir: &Path,
    cancel: watch::Receiver<bool>,
    on_progress: impl FnMut(Progress),
) -> Result<(), DownloadError> {
    std::fs::create_dir_all(dir)?;
    let part_path = model.part_path(dir);
    let mut part = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&part_path)?;
    lock(&part)?;
    let result = fill(client, model, dir, &mut part, cancel, on_progress).await;
    // Closing the file is not enough: a child process being spawned at this
    // moment holds a copy, and an immediate resume would find it locked.
    let _ = part.unlock();
    if result.is_err() && part.metadata().is_ok_and(|meta| meta.len() == 0) {
        let _ = std::fs::remove_file(&part_path);
    }
    result
}

async fn fill(
    client: &reqwest::Client,
    model: &ModelFile,
    dir: &Path,
    part: &mut File,
    mut cancel: watch::Receiver<bool>,
    mut on_progress: impl FnMut(Progress),
) -> Result<(), DownloadError> {
    let mut received = part.metadata()?.len();
    if received > model.size {
        part.set_len(0)?;
        received = 0;
    }
    on_progress(Progress::Receiving(received));

    if received < model.size {
        received = tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => return Err(DownloadError::Cancelled),
            result = receive(client, model, part, received, &mut on_progress) => result?,
        };
        on_progress(Progress::Receiving(received));
    }

    on_progress(Progress::Verifying);
    if hash(part, &cancel)? != model.sha256 {
        std::fs::remove_file(model.part_path(dir))?;
        return Err(DownloadError::Corrupt);
    }
    part.sync_all()?;
    std::fs::rename(model.part_path(dir), dir.join(model.file_name))?;
    Ok(())
}

/// Append the rest of the file to `part`. Returns the bytes now in `part`.
async fn receive(
    client: &reqwest::Client,
    model: &ModelFile,
    part: &mut File,
    mut received: u64,
    on_progress: &mut impl FnMut(Progress),
) -> Result<u64, DownloadError> {
    let mut request = client.get(model.url);
    if received > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={received}-"));
    }
    let mut response = request.send().await?.error_for_status()?;

    if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        let expected = format!("bytes {received}-");
        let matches = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with(&expected));
        if !matches {
            return Err(DownloadError::Network("unexpected content range".into()));
        }
    } else if received > 0 {
        // The server ignored the range and sends the whole file.
        part.set_len(0)?;
        received = 0;
    }
    part.seek(SeekFrom::Start(received))?;

    let mut reported = Instant::now();
    while let Some(chunk) = response.chunk().await? {
        // Never write more than the published size, whatever the server sends.
        if received + chunk.len() as u64 > model.size {
            part.set_len(0)?;
            return Err(DownloadError::Corrupt);
        }
        part.write_all(&chunk)?;
        received += chunk.len() as u64;
        if reported.elapsed() >= REPORT_INTERVAL {
            on_progress(Progress::Receiving(received));
            reported = Instant::now();
        }
    }
    if received < model.size {
        return Err(DownloadError::Network("connection closed early".into()));
    }
    Ok(received)
}

fn hash(file: &mut File, cancel: &watch::Receiver<bool>) -> Result<String, DownloadError> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        if *cancel.borrow() || cancel.has_changed().is_err() {
            return Err(DownloadError::Cancelled);
        }
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const BODY: &[u8] = b"0123456789abcdefghij";

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("koe-models-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn model(url: String, published: &[u8]) -> ModelFile {
        ModelFile {
            file_name: "test.bin",
            url: Box::leak(url.into_boxed_str()),
            size: BODY.len() as u64,
            sha256: Box::leak(hex(&Sha256::digest(published)).into_boxed_str()),
        }
    }

    type Ranges = Arc<Mutex<Vec<Option<String>>>>;

    /// Serve `responses` to one connection each and record the Range headers.
    fn serve(responses: Vec<Vec<u8>>) -> (String, Ranges) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/test.bin", listener.local_addr().unwrap());
        let ranges = Ranges::default();
        let seen = ranges.clone();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut range = None;
                for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_lowercase().strip_prefix("range: ") {
                        range = Some(value.to_string());
                    }
                }
                seen.lock().unwrap().push(range);
                stream.write_all(&response).unwrap();
            }
        });
        (url, ranges)
    }

    fn response(status: &str, headers: &str, length: usize, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n{headers}\r\n"
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    async fn fetch(model: &ModelFile, dir: &Path) -> Result<(), DownloadError> {
        let (_keep, cancel) = watch::channel(false);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        download(&client, model, dir, cancel, |_| {}).await
    }

    #[tokio::test]
    async fn interrupted_download_resumes_where_it_stopped() {
        let dir = Dir::new();
        let (url, ranges) = serve(vec![
            response("200 OK", "", BODY.len(), &BODY[..8]),
            response(
                "206 Partial Content",
                "Content-Range: bytes 8-19/20\r\n",
                BODY.len() - 8,
                &BODY[8..],
            ),
        ]);
        let model = model(url, BODY);

        assert!(matches!(
            fetch(&model, &dir.0).await,
            Err(DownloadError::Network(_))
        ));
        assert_eq!(model.state_in(&dir.0), FileState::Partial(8));

        fetch(&model, &dir.0).await.unwrap();
        assert_eq!(model.state_in(&dir.0), FileState::Installed);
        assert_eq!(std::fs::read(dir.0.join("test.bin")).unwrap(), BODY);
        assert!(!model.part_path(&dir.0).exists());
        assert_eq!(
            *ranges.lock().unwrap(),
            [None, Some("bytes=8-".to_string())]
        );
    }

    #[tokio::test]
    async fn server_without_ranges_restarts_from_the_beginning() {
        let dir = Dir::new();
        let (url, _) = serve(vec![response("200 OK", "", BODY.len(), BODY)]);
        let model = model(url, BODY);
        std::fs::write(model.part_path(&dir.0), b"XXXX").unwrap();

        fetch(&model, &dir.0).await.unwrap();
        assert_eq!(std::fs::read(dir.0.join("test.bin")).unwrap(), BODY);
    }

    #[tokio::test]
    async fn wrong_content_is_deleted_and_never_installed() {
        let dir = Dir::new();
        let (url, _) = serve(vec![response("200 OK", "", BODY.len(), BODY)]);
        let model = model(url, b"another file");

        assert_eq!(fetch(&model, &dir.0).await, Err(DownloadError::Corrupt));
        assert_eq!(model.state_in(&dir.0), FileState::Missing);
    }

    #[tokio::test]
    async fn oversized_response_is_rejected() {
        let dir = Dir::new();
        let long = [BODY, BODY].concat();
        let (url, _) = serve(vec![response("200 OK", "", long.len(), &long)]);
        let model = model(url, BODY);

        assert_eq!(fetch(&model, &dir.0).await, Err(DownloadError::Corrupt));
        assert_eq!(model.state_in(&dir.0), FileState::Missing);
        assert!(!model.part_path(&dir.0).exists());
    }

    #[tokio::test]
    async fn cancelling_keeps_the_partial_file() {
        let dir = Dir::new();
        let model = model("http://127.0.0.1:9/unused".into(), BODY);
        std::fs::write(model.part_path(&dir.0), &BODY[..5]).unwrap();
        let (cancel, receiver) = watch::channel(false);
        cancel.send(true).unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        assert_eq!(
            download(&client, &model, &dir.0, receiver, |_| {}).await,
            Err(DownloadError::Cancelled)
        );
        assert_eq!(model.state_in(&dir.0), FileState::Partial(5));
    }

    #[tokio::test]
    async fn second_download_of_the_same_file_is_refused() {
        let dir = Dir::new();
        let model = model("http://127.0.0.1:9/unused".into(), BODY);
        let other = File::create(model.part_path(&dir.0)).unwrap();
        other.lock().unwrap();
        assert_eq!(fetch(&model, &dir.0).await, Err(DownloadError::Busy));
        assert_eq!(model.discard_partial_in(&dir.0), Err(DownloadError::Busy));
        other.unlock().unwrap();
        assert_eq!(model.discard_partial_in(&dir.0), Ok(()));
        assert!(!model.part_path(&dir.0).exists());
        assert_eq!(model.discard_partial_in(&dir.0), Ok(()));
    }

    #[test]
    fn a_file_of_another_size_is_usable_but_reported() {
        let dir = Dir::new();
        let model = model(String::new(), BODY);
        std::fs::write(dir.0.join("test.bin"), b"short").unwrap();
        assert_eq!(model.state_in(&dir.0), FileState::SizeDiffers);
        assert!(model.state_in(&dir.0).is_usable());
    }

    #[test]
    fn configured_paths_match_with_and_without_tilde() {
        let expanded = expand(&LIGHTWEIGHT.config_path());
        assert!(LIGHTWEIGHT.is_at("~/.local/share/koe/models/ggml-large-v3-turbo-q5_0.bin"));
        assert!(LIGHTWEIGHT.is_at(expanded.to_str().unwrap()));
        assert!(!LIGHTWEIGHT.is_at(&HIGH_ACCURACY.config_path()));
        assert!(!exists(""));
    }
}
