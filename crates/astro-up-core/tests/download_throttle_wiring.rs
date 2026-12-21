#![allow(clippy::unwrap_used, clippy::expect_used)]
// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! The configured speed limit reaches the download loop, and the loop waits on it.
//! The pacing rule itself is unit-tested through `throttle_delay` in `download/stream.rs`.

use std::time::Instant;

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use astro_up_core::config::NetworkConfig;
use astro_up_core::download::{DownloadManager, DownloadRequest, DownloadResult};

/// A paused tokio clock cannot drive this test: the real loopback connection needs the
/// connect timer to stay put. So the test pays about 0.1 s of real time and asserts only a
/// lower bound, which cannot flake on a slow runner.
#[tokio::test]
async fn a_configured_limit_makes_the_download_loop_wait() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/file.exe"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 2 * 1024]))
        .mount(&server)
        .await;

    let config = NetworkConfig {
        user_agent: "astro-up-test/0.1".into(),
        download_speed_limit: 20 * 1024, // 2 KiB at 20 KiB/s is 100 ms of pacing
        ..NetworkConfig::default()
    };
    let (tx, _rx) = broadcast::channel(64);
    let manager = DownloadManager::new(&config, tx).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let request = DownloadRequest {
        url: format!("{}/file.exe", server.uri()),
        expected_hash: None,
        dest_dir: dir.path().to_path_buf(),
        filename: "file.exe".into(),
        resume: false,
    };

    let start = Instant::now();
    let result = manager
        .download(&request, CancellationToken::new())
        .await
        .unwrap();
    let elapsed = start.elapsed();

    match result {
        DownloadResult::Success {
            bytes_downloaded, ..
        } => assert_eq!(bytes_downloaded, 2 * 1024),
        other @ DownloadResult::Cached { .. } => panic!("expected Success, got {other:?}"),
    }

    assert!(
        elapsed.as_millis() >= 80,
        "a 20 KiB/s limit on 2 KiB must take about 100 ms, took {elapsed:?}"
    );
}
