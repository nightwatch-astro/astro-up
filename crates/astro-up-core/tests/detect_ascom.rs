#![allow(clippy::unwrap_used, clippy::expect_used)]

// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! Off Windows, ASCOM detection reports `Unavailable` (the scanner records a diagnostic
//! only for that variant), not `NotInstalled`.

#![cfg(not(windows))]

use astro_up_core::detect::DetectionResult;
use astro_up_core::types::{DetectionConfig, DetectionMethod};

fn ascom_config(key: &str) -> DetectionConfig {
    DetectionConfig {
        method: DetectionMethod::AscomProfile,
        registry_key: Some(key.into()),
        registry_value: None,
        file_path: None,
        version_regex: None,
        product_code: None,
        upgrade_code: None,
        inf_provider: None,
        device_class: None,
        inf_name: None,
        fallback: None,
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn ascom_returns_unavailable_on_non_windows() {
    let config = ascom_config("Camera Drivers/ASCOM.Simulator.Camera");
    let result = astro_up_core::detect::ascom::detect(&config).await;

    assert!(matches!(result, DetectionResult::Unavailable { .. }));
}
