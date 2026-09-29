//! User-initiated, resumable model downloader.
//!
//! # Design contract
//!
//! * **The URL is never hardcoded.** It is passed in by the caller (the UI lets
//!   the user paste a source they trust, or pick a local file). This keeps the
//!   offline-first promise: no silent network fetch, no bundled URL that can go
//!   stale or become a supply-chain risk.
//! * **Resumable.** The partial file is `<model>.part`; on (re)start we ask for
//!   `Range: bytes=<len>-`. If the server honours it (HTTP 206) we append;
//!   otherwise (HTTP 200) we restart from scratch.
//! * **Pausable.** `pause()` makes the worker stop reading and drop the
//!   connection, keeping the partial file. `resume()` re-issues the Range
//!   request from the bytes already on disk.
//! * **Deletable.** `cancel()` (also what "Delete" triggers) stops everything
//!   and removes both the partial and any final file.
//!
//! The worker is an `async fn`; the caller drives it on a runtime (the desktop
//! crate spawns it on Tauri's async runtime). `ModelDownload` is the shared
//! handle the UI talks to for control + progress.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

/// Where the download is in its lifecycle. Mirrored to the frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadPhase {
    /// Not yet started / handle created.
    Idle,
    /// Contacting the server, negotiating Range.
    Connecting,
    /// Receiving bytes.
    Downloading,
    /// Paused by the user; partial file retained.
    Paused,
    /// Checksum/validate before promoting the partial to the real model.
    Verifying,
    /// Done — model is installed and validated.
    Done,
    /// Failed (HTTP error, write error, validation failure).
    Error,
    /// Cancelled and removed by the user.
    Deleted,
}

impl DownloadPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Connecting => "connecting",
            Self::Downloading => "downloading",
            Self::Paused => "paused",
            Self::Verifying => "verifying",
            Self::Done => "done",
            Self::Error => "error",
            Self::Deleted => "deleted",
        }
    }

    /// True once the worker has reached a terminal state the UI can stop polling.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Error | Self::Deleted)
    }
}

/// Snapshot pushed to the UI on every meaningful change.
#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub phase: DownloadPhase,
    /// Bytes already written to the partial file.
    pub downloaded: u64,
    /// Total expected bytes, if known (HTTP 206 `Content-Range` or a 200
    /// `Content-Length`).
    pub total: Option<u64>,
    /// Human-readable line for the progress dialog.
    pub message: String,
}

/// Shared, thread/async-safe handle to one in-flight (or finished) download.
///
/// Cheap to clone (`Arc`); the UI keeps one, the worker keeps one, and the
/// desktop crate keeps one in `AppState` so control commands can reach it.
pub struct ModelDownload {
    paused: AtomicBool,
    cancelled: AtomicBool,
    notify: Notify,
    downloaded: AtomicU64,
    total: Mutex<Option<u64>>,
    phase: Mutex<DownloadPhase>,
    message: Mutex<String>,
}

impl ModelDownload {
    /// Create a fresh, idle handle.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
            downloaded: AtomicU64::new(0),
            total: Mutex::new(None),
            phase: Mutex::new(DownloadPhase::Idle),
            message: Mutex::new(String::new()),
        })
    }

    /// Pause: the worker stops at the next chunk boundary and keeps the partial.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Resume from a paused state; wakes the worker if it is waiting.
    pub fn resume(&self) {
        if self.paused.swap(false, Ordering::SeqCst) {
            self.notify.notify_one();
        }
    }

    /// Cancel *and* delete: the worker removes the partial + final file.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn set_phase(&self, phase: DownloadPhase, message: impl Into<String>) {
        *self.phase.lock().unwrap() = phase;
        *self.message.lock().unwrap() = message.into();
    }

    /// Current state for the UI or a status query.
    pub fn snapshot(&self) -> DownloadProgress {
        DownloadProgress {
            phase: *self.phase.lock().unwrap(),
            downloaded: self.downloaded.load(Ordering::SeqCst),
            total: *self.total.lock().unwrap(),
            message: self.message.lock().unwrap().clone(),
        }
    }
}

/// Parse the total size out of a `Content-Range` header like
/// `bytes 123-999/1000` or `bytes */1000`. Returns `None` if it can't be read.
fn parse_content_range_total(header: Option<&reqwest::header::HeaderValue>) -> Option<u64> {
    let value = header?.to_str().ok()?;
    let slash = value.find('/')?;
    let total = value[slash + 1..].trim().parse::<u64>().ok()?;
    if total == 0 {
        None
    } else {
        Some(total)
    }
}

/// Run the download worker to completion (or until paused/cancelled/errored).
///
/// # Arguments
/// * `url` — the source the user chose to trust.
/// * `dest` — the final model path (e.g. `…/models/lama/lama.onnx`).
/// * `handle` — shared control/progress handle.
/// * `on_progress` — called on every meaningful change.
///
/// The function returns when the model is installed, validation failed, or the
/// user deleted it. It does **not** spawn its own task — callers run it on the
/// runtime (e.g. `tauri::async_runtime::spawn(run_model_download(...))`).
pub async fn run_model_download(
    url: &str,
    dest: &Path,
    handle: &Arc<ModelDownload>,
    on_progress: &(dyn Fn(DownloadProgress) + Send + Sync),
) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("could not build HTTP client: {e}"))?;

    // `<model>.onnx` -> `<model>.part` (with_extension swaps the extension).
    let part = dest.with_extension("part");
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create model dir: {e}"))?;
    }

    loop {
        if handle.is_cancelled() {
            let _ = std::fs::remove_file(&part);
            let _ = std::fs::remove_file(dest);
            handle.set_phase(DownloadPhase::Deleted, "Download cancelled and removed.");
            on_progress(handle.snapshot());
            return Ok(());
        }
        if handle.is_paused() {
            handle.set_phase(DownloadPhase::Paused, "Paused — partial file kept.");
            on_progress(handle.snapshot());
            // Wait until resume()/cancel() wakes us.
            handle.notify.notified().await;
            continue;
        }

        let start = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);

        handle.set_phase(DownloadPhase::Connecting, "Connecting to source…");
        on_progress(handle.snapshot());

        let mut builder = client.get(url);
        if start > 0 {
            builder = builder.header("Range", format!("bytes={start}-"));
        }
        let resp = builder.send().await.map_err(|e| format!("request failed: {e}"))?;
        let status = resp.status();
        let supports_range = status == reqwest::StatusCode::PARTIAL_CONTENT; // 206

        if !supports_range && status != reqwest::StatusCode::OK {
            return Err(format!("download failed: HTTP {status}"));
        }

        let total: Option<u64> = if supports_range {
            parse_content_range_total(resp.headers().get(reqwest::header::CONTENT_RANGE))
        } else {
            resp.content_length()
        };
        *handle.total.lock().unwrap() = total;

        // 206 -> resume (append); 200 -> fresh start (truncate). If we asked for
        // a range but got 200, the server ignored it, so we must restart.
        let append = supports_range;
        handle
            .downloaded
            .store(if append { start } else { 0 }, Ordering::SeqCst);

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&part)
            .map_err(|e| format!("cannot open partial file: {e}"))?;

        handle.set_phase(DownloadPhase::Downloading, "Downloading model…");
        on_progress(handle.snapshot());

        use futures_util::StreamExt;
        let mut stream = resp.bytes_stream();
        let mut errored: Option<String> = None;
        while let Some(chunk) = stream.next().await {
            if handle.is_cancelled() {
                break;
            }
            if handle.is_paused() {
                break;
            }
            match chunk {
                Ok(bytes) => {
                    if let Err(e) = file.write_all(&bytes) {
                        errored = Some(format!("write error: {e}"));
                        break;
                    }
                    handle
                        .downloaded
                        .fetch_add(bytes.len() as u64, Ordering::SeqCst);
                    on_progress(handle.snapshot());
                }
                Err(e) => {
                    errored = Some(format!("stream error: {e}"));
                    break;
                }
            }
        }
        let _ = file.flush();
        drop(file);

        if let Some(e) = errored {
            return Err(e);
        }
        if handle.is_cancelled() {
            continue; // loop top deletes
        }
        if handle.is_paused() {
            continue; // loop top parks
        }

        // Finished the stream without pause/cancel — is it complete?
        let on_disk = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let complete = total.map(|t| on_disk >= t).unwrap_or(true);
        if !complete {
            // Stalled mid-transfer without an explicit pause — retry the Range
            // from where we are. Brief backoff so a blip doesn't hot-loop.
            tokio::time::sleep(Duration::from_millis(400)).await;
            continue;
        }

        // Promote + validate.
        handle.set_phase(DownloadPhase::Verifying, "Verifying model…");
        on_progress(handle.snapshot());
        std::fs::rename(&part, dest).map_err(|e| format!("cannot finalize model: {e}"))?;
        match crate::model::validate(dest) {
            Ok(_) => {
                handle.set_phase(DownloadPhase::Done, "Model installed and ready.");
                on_progress(handle.snapshot());
                return Ok(());
            }
            Err(e) => {
                let _ = std::fs::remove_file(dest);
                handle.set_phase(DownloadPhase::Error, format!("validation failed: {e}"));
                on_progress(handle.snapshot());
                return Err(e);
            }
        }
    }
}

/// Convenience: derive the conventional partial path for a model (used by the
/// desktop crate for status queries before a download handle exists).
pub fn partial_path_for(dest: &Path) -> PathBuf {
    dest.with_extension("part")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_strings_are_stable_for_the_frontend() {
        // The UI switches on these exact strings — a rename is a breaking change.
        assert_eq!(DownloadPhase::Idle.as_str(), "idle");
        assert_eq!(DownloadPhase::Connecting.as_str(), "connecting");
        assert_eq!(DownloadPhase::Downloading.as_str(), "downloading");
        assert_eq!(DownloadPhase::Paused.as_str(), "paused");
        assert_eq!(DownloadPhase::Verifying.as_str(), "verifying");
        assert_eq!(DownloadPhase::Done.as_str(), "done");
        assert_eq!(DownloadPhase::Error.as_str(), "error");
        assert_eq!(DownloadPhase::Deleted.as_str(), "deleted");
    }

    #[test]
    fn only_done_error_deleted_are_terminal() {
        for p in [
            DownloadPhase::Idle,
            DownloadPhase::Connecting,
            DownloadPhase::Downloading,
            DownloadPhase::Paused,
            DownloadPhase::Verifying,
        ] {
            assert!(!p.is_terminal(), "{:?} must not be terminal", p);
        }
        assert!(DownloadPhase::Done.is_terminal());
        assert!(DownloadPhase::Error.is_terminal());
        assert!(DownloadPhase::Deleted.is_terminal());
    }

    #[test]
    fn partial_path_swaps_extension() {
        let dest = Path::new("/x/models/lama/lama.onnx");
        assert_eq!(
            partial_path_for(dest),
            PathBuf::from("/x/models/lama/lama.part")
        );
    }

    #[test]
    fn handle_starts_idle_and_pause_resume_toggle() {
        let h = ModelDownload::new();
        assert_eq!(h.snapshot().phase, DownloadPhase::Idle);
        h.pause();
        assert!(h.is_paused());
        h.resume();
        assert!(!h.is_paused());
        h.cancel();
        assert!(h.is_cancelled());
    }

    #[test]
    fn content_range_total_is_parsed() {
        use reqwest::header::HeaderValue;
        let hv = HeaderValue::from_static("bytes 100-999/1000");
        assert_eq!(parse_content_range_total(Some(&hv)), Some(1000));
        // Unknown-total form.
        let hv2 = HeaderValue::from_static("bytes */500");
        assert_eq!(parse_content_range_total(Some(&hv2)), Some(500));
        assert_eq!(parse_content_range_total(None), None);
    }
}
