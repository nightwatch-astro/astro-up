#![allow(clippy::unwrap_used, clippy::expect_used)]

// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use astro_up_core::config::NetworkConfig;
use astro_up_core::download::{DownloadManager, DownloadRequest};

#[tokio::test]
async fn cancel_leaves_part_file_and_returns_cancelled() {
    let server = MockServer::start().await;

    // The responder cancels the token before it replies, so the cancel always
    // lands ahead of the first chunk. No timers are involved.
    let cancel_token = CancellationToken::new();
    let cancel_in_responder = cancel_token.clone();
    Mock::given(method("GET"))
        .and(path("/big.exe"))
        .respond_with(move |_req: &wiremock::Request| {
            cancel_in_responder.cancel();
            ResponseTemplate::new(200).set_body_bytes(vec![0u8; 1024 * 1024]) // 1MB
        })
        .mount(&server)
        .await;

    let config = NetworkConfig {
        user_agent: "astro-up-test/0.1".into(),
        ..NetworkConfig::default()
    };

    let (tx, _rx) = broadcast::channel(64);
    let manager = DownloadManager::new(&config, tx).unwrap();
    let dir = tempfile::tempdir().unwrap();

    let request = DownloadRequest {
        url: format!("{}/big.exe", server.uri()),
        expected_hash: None,
        dest_dir: dir.path().to_path_buf(),
        filename: "big.exe".into(),
        resume: false,
    };

    let err = manager.download(&request, cancel_token).await.unwrap_err();

    assert!(
        matches!(err, astro_up_core::error::CoreError::Cancelled),
        "expected Cancelled error: {err}"
    );

    // .part file should still exist (left for resume)
    let part_path = dir.path().join("big.exe.part");
    assert!(
        part_path.exists(),
        ".part file should be preserved on cancel"
    );

    // Final file should NOT exist
    assert!(
        !dir.path().join("big.exe").exists(),
        "final file should not exist after cancel"
    );
}
