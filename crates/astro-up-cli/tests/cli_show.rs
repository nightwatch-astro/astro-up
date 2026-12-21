#![allow(clippy::unwrap_used, clippy::expect_used)]
// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! Integration tests for the CLI using assert_cmd.
//!
//! These tests invoke the binary which requires Windows.

#![cfg(target_os = "windows")]

use assert_cmd::Command;

fn cmd() -> Command {
    Command::cargo_bin("astro-up-cli").unwrap()
}

#[test]
fn global_json_flag_accepted() {
    // Use "show" instead of "scan" to avoid catalog file lock
    // contention when multiple tests run in parallel.
    cmd().args(["--json", "show"]).assert().success();
}
