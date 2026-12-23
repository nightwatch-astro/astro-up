// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::CoreError;
use crate::events::Event;

/// Outcome of the streaming download, before rename.
pub(crate) struct StreamResult {
    pub bytes_downloaded: u64,
    pub hasher: Sha256,
    pub resumed: bool,
    pub etag: Option<String>,
}

/// Stream a URL to a `.part` file, emitting progress events.
///
/// Supports resume via Range headers when a `.part` file exists and
/// `attempt_resume` is true. Validates freshness against Last-Modified
/// and .part file size before resuming.
pub(crate) async fn stream_download(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    event_tx: &tokio::sync::broadcast::Sender<Event>,
    id: &str,
    throttle_bytes_per_sec: u64,
    cancel_token: CancellationToken,
    attempt_resume: bool,
) -> Result<StreamResult, CoreError> {
    let mut hasher = Sha256::new();

    if attempt_resume
        && part_path.exists()
        && let Some((probe, part_size)) = try_resume(client, url, part_path, &mut hasher).await?
    {
        // Resume doesn't capture a new ETag (use existing one)
        return stream_response(
            probe,
            part_path,
            true,
            &mut hasher,
            part_size,
            event_tx,
            id,
            throttle_bytes_per_sec,
            cancel_token,
            true,
            None,
        )
        .await;
    }

    // Fresh download
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| download_send_error(url, &e))?;

    let status = response.status();
    if !status.is_success() {
        return Err(CoreError::DownloadFailed {
            url: url.to_owned(),
            status: status.as_u16(),
            reason: status.canonical_reason().unwrap_or("unknown").to_owned(),
        });
    }

    // Capture ETag for conditional requests (FR-008)
    let etag = response
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    // Disk space check (FR-017): require 2x file size, skip if unknown
    if let Some(content_length) = response.content_length() {
        let required = content_length * 2;
        if let Some(available) = available_disk_space(part_path)
            && available < required
        {
            return Err(CoreError::DiskSpaceInsufficient {
                required,
                available,
            });
        }
    }

    stream_response(
        response,
        part_path,
        false,
        &mut hasher,
        0,
        event_tx,
        id,
        throttle_bytes_per_sec,
        cancel_token,
        false,
        etag,
    )
    .await
}

/// Map a failed request send to a `DownloadFailed` error.
fn download_send_error(url: &str, e: &reqwest::Error) -> CoreError {
    CoreError::DownloadFailed {
        url: url.to_owned(),
        status: e.status().map_or(0, |s| s.as_u16()),
        reason: e.to_string(),
    }
}

/// Probe the server with a Range request for an existing `.part` file.
///
/// Returns the probe response and the `.part` size when the server accepts the
/// resume, after hashing the existing bytes into `hasher`. Otherwise (server
/// returned 200 without Range, freshness check failed, or the `.part` file is
/// corrupt) the stale `.part` file is deleted and `None` is returned. An empty
/// `.part` file returns `None` without a request.
async fn try_resume(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    hasher: &mut Sha256,
) -> Result<Option<(reqwest::Response, u64)>, CoreError> {
    let part_meta = tokio::fs::metadata(part_path).await?;
    let part_size = part_meta.len();
    if part_size == 0 {
        return Ok(None);
    }

    let probe = client
        .get(url)
        .header("Range", format!("bytes={part_size}-"))
        .send()
        .await
        .map_err(|e| download_send_error(url, &e))?;

    if probe.status() == reqwest::StatusCode::PARTIAL_CONTENT
        && !server_is_newer(&probe, &part_meta)
        && part_fits_content_range(&probe, part_size)
    {
        hash_existing_bytes(part_path, hasher).await?;
        return Ok(Some((probe, part_size)));
    }

    if let Err(e) = tokio::fs::remove_file(part_path).await {
        tracing::debug!(path = %part_path.display(), error = %e, "failed to remove stale .part file");
    }
    Ok(None)
}

/// True when the server's Last-Modified is newer than the `.part` file mtime.
fn server_is_newer(probe: &reqwest::Response, part_meta: &std::fs::Metadata) -> bool {
    let Some(last_modified) = probe.headers().get("Last-Modified") else {
        return false;
    };
    let Ok(server_date) = httpdate_parse(last_modified.to_str().unwrap_or("")) else {
        return false;
    };
    let Ok(part_modified) = part_meta.modified() else {
        return false;
    };
    let part_time: chrono::DateTime<chrono::Utc> = part_modified.into();
    server_date > part_time
}

/// Validate the `.part` size against the server's Content-Range total
/// (`bytes START-END/TOTAL`). Unparseable or absent headers allow the resume.
fn part_fits_content_range(probe: &reqwest::Response, part_size: u64) -> bool {
    probe
        .headers()
        .get("Content-Range")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split('/').next_back())
        .and_then(|total| total.parse::<u64>().ok())
        .is_none_or(|total| part_size <= total)
}

/// Feed the existing `.part` bytes into the hasher so a resumed download hashes the whole file.
async fn hash_existing_bytes(part_path: &Path, hasher: &mut Sha256) -> Result<(), CoreError> {
    let mut existing_file = tokio::fs::File::open(part_path).await?;
    let mut buf = vec![0u8; 65536];
    loop {
        let n = existing_file.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        hasher.update(&buf[..n]);
    }
}

/// Parse an HTTP date string (RFC 2822 or RFC 7231).
fn httpdate_parse(s: &str) -> Result<chrono::DateTime<chrono::Utc>, ()> {
    chrono::DateTime::parse_from_rfc2822(s)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .or_else(|_| {
            // Try HTTP-date format: "Sun, 06 Nov 1994 08:49:37 GMT"
            chrono::NaiveDateTime::parse_from_str(s, "%a, %d %b %Y %H:%M:%S GMT")
                .map(|ndt| ndt.and_utc())
        })
        .map_err(|_| ())
}

/// Stream an HTTP response body to a file, updating hash and emitting progress.
async fn stream_response(
    mut response: reqwest::Response,
    part_path: &Path,
    append: bool,
    hasher: &mut Sha256,
    initial_bytes: u64,
    event_tx: &tokio::sync::broadcast::Sender<Event>,
    id: &str,
    throttle_bytes_per_sec: u64,
    cancel_token: CancellationToken,
    resumed: bool,
    etag: Option<String>,
) -> Result<StreamResult, CoreError> {
    let total_bytes = response
        .content_length()
        .map_or(0, |content_length| initial_bytes + content_length);

    let mut file = open_part_file(part_path, append).await?;

    let mut bytes_downloaded = initial_bytes;
    let start = Instant::now();
    let mut last_progress = Instant::now();
    let mut speed_window = SpeedWindow::new(start, bytes_downloaded);

    let url = response.url().to_string();

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| CoreError::DownloadFailed {
            url: url.clone(),
            status: 0,
            reason: e.to_string(),
        })?
    {
        if cancel_token.is_cancelled() {
            file.flush().await?;
            return Err(CoreError::Cancelled);
        }

        file.write_all(&chunk).await?;
        hasher.update(&chunk);
        bytes_downloaded += chunk.len() as u64;

        let now = Instant::now();
        let speed = speed_window.record(now, bytes_downloaded);

        if now.duration_since(last_progress) >= Duration::from_millis(250) {
            // Intentionally silent: high-frequency progress event (hundreds per download)
            let _ = event_tx.send(progress_event(
                id,
                bytes_downloaded,
                total_bytes,
                speed,
                start.elapsed(),
            ));
            last_progress = now;
        }

        let delay = throttle_delay(
            bytes_downloaded - initial_bytes,
            start.elapsed(),
            throttle_bytes_per_sec,
        );
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    file.flush().await?;

    Ok(StreamResult {
        bytes_downloaded,
        hasher: hasher.clone(),
        resumed,
        etag,
    })
}

async fn open_part_file(part_path: &Path, append: bool) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    if append {
        options.append(true);
    } else {
        options.create(true).truncate(true).write(true);
    }
    options.open(part_path).await
}

/// Sliding window of (time, bytes) samples used to compute the recent download speed.
struct SpeedWindow {
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedWindow {
    const SPAN: Duration = Duration::from_secs(5);

    fn new(start: Instant, bytes: u64) -> Self {
        let mut samples = VecDeque::new();
        samples.push_back((start, bytes));
        Self { samples }
    }

    /// Add a sample, drop samples older than the window span, and return bytes/sec over the window.
    fn record(&mut self, now: Instant, bytes_downloaded: u64) -> f64 {
        self.samples.push_back((now, bytes_downloaded));
        while self.samples.len() > 1 && now.duration_since(self.samples[0].0) > Self::SPAN {
            self.samples.pop_front();
        }

        if self.samples.len() < 2 {
            return 0.0;
        }
        let first = &self.samples[0];
        let elapsed_window = now.duration_since(first.0).as_secs_f64();
        if elapsed_window > 0.0 {
            (bytes_downloaded - first.1) as f64 / elapsed_window
        } else {
            0.0
        }
    }
}

fn progress_event(
    id: &str,
    bytes_downloaded: u64,
    total_bytes: u64,
    speed: f64,
    elapsed: Duration,
) -> Event {
    let progress = if total_bytes > 0 {
        bytes_downloaded as f64 / total_bytes as f64
    } else {
        0.0
    };
    let estimated_remaining = if total_bytes > 0 && speed > 0.0 {
        let remaining_bytes = total_bytes.saturating_sub(bytes_downloaded);
        Some(Duration::from_secs_f64(remaining_bytes as f64 / speed))
    } else {
        None
    };
    Event::DownloadProgress {
        id: id.to_owned(),
        progress,
        bytes_downloaded,
        total_bytes,
        speed,
        elapsed,
        estimated_remaining,
    }
}

/// Get available disk space for the partition containing `path`.
fn available_disk_space(path: &Path) -> Option<u64> {
    use sysinfo::Disks;
    let disks = Disks::new_with_refreshed_list();
    let mut best_match: Option<(usize, u64)> = None;
    for disk in disks.list() {
        let mount = disk.mount_point();
        if path.starts_with(mount) {
            let mount_len = mount.as_os_str().len();
            if best_match.is_none_or(|(len, _)| mount_len > len) {
                best_match = Some((mount_len, disk.available_space()));
            }
        }
    }
    best_match.map(|(_, space)| space)
}

/// How long to sleep so that `bytes` transferred in `elapsed` stay at or below
/// `limit_bytes_per_sec`. A limit of 0 means unlimited. Gaps of 1 ms or less are
/// not worth a sleep.
pub(crate) fn throttle_delay(bytes: u64, elapsed: Duration, limit_bytes_per_sec: u64) -> Duration {
    if limit_bytes_per_sec == 0 {
        return Duration::ZERO;
    }
    let expected_secs = bytes as f64 / limit_bytes_per_sec as f64;
    let ahead_by = expected_secs - elapsed.as_secs_f64();
    if ahead_by > 0.001 {
        Duration::from_secs_f64(ahead_by)
    } else {
        Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn unlimited_never_delays() {
        assert_eq!(
            throttle_delay(10_000_000, Duration::ZERO, 0),
            Duration::ZERO
        );
    }

    #[test]
    fn fast_transfer_sleeps_for_the_remainder() {
        // 500 KiB at 100 KiB/s takes 5 s; 1 s has passed.
        let delay = throttle_delay(500 * 1024, Duration::from_secs(1), 100 * 1024);
        assert_eq!(delay, Duration::from_secs(4));
    }

    #[test]
    fn slow_transfer_does_not_sleep() {
        assert_eq!(
            throttle_delay(100 * 1024, Duration::from_secs(2), 100 * 1024),
            Duration::ZERO
        );
    }

    #[test]
    fn on_pace_transfer_does_not_sleep() {
        assert_eq!(
            throttle_delay(100 * 1024, Duration::from_secs(1), 100 * 1024),
            Duration::ZERO
        );
    }

    #[test]
    fn gap_of_one_millisecond_or_less_is_skipped() {
        // 1 byte at 1000 B/s is 1 ms expected, and nothing has elapsed.
        assert_eq!(throttle_delay(1, Duration::ZERO, 1000), Duration::ZERO);
    }

    #[test]
    fn gap_just_above_one_millisecond_sleeps_even_when_it_rounds_to_one() {
        // The gap is 1.0000001 ms. It is above the cutoff before rounding, and a
        // Duration rounds it to exactly 1 ms, so comparing after rounding would skip it.
        assert_eq!(
            throttle_delay(10_000, Duration::ZERO, 9_999_999),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn gap_above_one_millisecond_sleeps() {
        let delay = throttle_delay(2, Duration::ZERO, 1000);
        assert!(
            delay > Duration::from_micros(1900) && delay <= Duration::from_millis(2),
            "{delay:?}"
        );
    }

    /// Serve `chunks` as separate HTTP/1.1 chunked frames. No timers: a paused tokio clock
    /// would otherwise jump on them.
    async fn serve_chunks(chunks: Vec<Vec<u8>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file.bin", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.set_nodelay(true).unwrap();
            let mut request = [0u8; 1024];
            let _ = sock.read(&mut request).await.unwrap();
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            for chunk in chunks {
                sock.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                sock.write_all(&chunk).await.unwrap();
                sock.write_all(b"\r\n").await.unwrap();
                sock.flush().await.unwrap();
                tokio::task::yield_now().await;
            }
            sock.write_all(b"0\r\n\r\n").await.unwrap();
        });
        url
    }

    /// The loop passes cumulative bytes, not the last chunk's bytes, to `throttle_delay`.
    /// Mock time: each sleep advances the paused clock by exactly the computed delay, so
    /// the total is the whole body over the limit. Passing per-chunk bytes would give one
    /// chunk over the limit instead.
    #[tokio::test(start_paused = true)]
    async fn the_loop_paces_on_cumulative_bytes_across_chunks() {
        let url = serve_chunks(vec![vec![1u8; 1024]; 3]).await;
        // No root certificates: this is plain HTTP, and loading the platform's roots costs ~50 ms.
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_certs_only([])
            .build()
            .unwrap();
        let response = client.get(url).send().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = tokio::sync::broadcast::channel(8);
        let mut hasher = Sha256::new();

        let start = Instant::now();
        let result = stream_response(
            response,
            &dir.path().join("file.part"),
            false,
            &mut hasher,
            0,
            &tx,
            "id",
            1024, // 3 KiB at 1 KiB/s is 3 s
            CancellationToken::new(),
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.bytes_downloaded, 3 * 1024);
        let paced = start.elapsed();
        assert!(
            paced >= Duration::from_millis(2990) && paced <= Duration::from_millis(3100),
            "3 KiB at 1 KiB/s must pace to about 3 s of mock time, got {paced:?}"
        );
    }
}
