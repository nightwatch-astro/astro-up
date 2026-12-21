// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! JSON output validation tests.
//!
//! These tests invoke the binary which requires Windows.

#![cfg(target_os = "windows")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use assert_cmd::Command;

fn cmd() -> Command {
    Command::cargo_bin("astro-up-cli").unwrap()
}

#[test]
fn scan_json_is_valid() {
    let output = cmd().args(["--json", "scan"]).output().unwrap();

    assert!(
        output.status.success(),
        "scan --json failed with exit code {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    // Parse the raw bytes: lossy UTF-8 decoding would hide an invalid byte.
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from scan --json: {e}\nOutput: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });

    assert!(parsed.get("results").is_some(), "missing 'results' key");
    assert!(parsed.get("errors").is_some(), "missing 'errors' key");
}
