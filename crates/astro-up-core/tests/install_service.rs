// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! Characterisation of `InstallerService::install` through its public API: hooks, upgrade
//! behavior, zip installs, inner-installer selection for zip-wrapped packages, and the events
//! and results each outcome produces.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use astro_up_core::error::CoreError;
use astro_up_core::events::Event;
use astro_up_core::install::InstallerService;
use astro_up_core::install::types::{InstallRequest, InstallResult};
use astro_up_core::types::{InstallConfig, InstallMethod, UpgradeBehavior, Version};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

fn write_zip(path: &Path, entries: &[&str]) {
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for name in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(b"data").unwrap();
    }
    zip.finish().unwrap();
}

struct Fixture {
    dir: tempfile::TempDir,
    id: String,
    events: broadcast::Receiver<Event>,
    request: InstallRequest,
}

impl Fixture {
    /// A request for `method`, installing `entries` from a zip into `<dir>/dest`.
    fn new(method: InstallMethod, entries: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("installer.zip");
        write_zip(&archive, entries);
        // zip-wrapped installs extract to a temp dir named after the package id.
        let id = format!(
            "svc-{}",
            dir.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .replace('.', "-")
        );
        let (event_tx, events) = broadcast::channel(32);
        let request = InstallRequest {
            package_id: id.clone(),
            package_name: id.clone(),
            version: Version::parse("1.2.3"),
            installer_path: archive,
            install_dir: Some(dir.path().join("dest")),
            install_config: InstallConfig {
                method,
                ..InstallConfig::default()
            },
            detection_config: None,
            timeout: Duration::from_secs(10),
            quiet: true,
            install_scope: astro_up_core::config::InstallScope::default(),
            cancel_token: CancellationToken::new(),
            event_tx,
        };
        Self {
            dir,
            id,
            events,
            request,
        }
    }

    async fn install(&self) -> Result<InstallResult, CoreError> {
        InstallerService::new(Duration::from_secs(10), self.dir.path().join("installs"))
            .install(&self.request)
            .await
    }

    fn dest(&self) -> PathBuf {
        self.dir.path().join("dest")
    }

    /// Drain the events emitted so far as `(kind, detail)` pairs.
    fn events(&mut self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            out.push(match event {
                Event::InstallStarted { id } => ("started", id),
                Event::InstallComplete { id } => ("complete", id),
                Event::InstallRebootRequired { id } => ("reboot", id),
                Event::InstallFailed { id, error } => ("failed", format!("{id}: {error}")),
                other => panic!("unexpected event {other:?}"),
            });
        }
        out
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(
            std::env::temp_dir().join(format!("astro-up-zip-{}", self.id.replace('-', "_"))),
        );
    }
}

#[tokio::test]
async fn zip_install_extracts_and_emits_started_then_complete() {
    let mut f = Fixture::new(InstallMethod::Zip, &["app.txt", "lib/core.dll"]);

    let result = f.install().await.unwrap();

    assert!(matches!(&result, InstallResult::Success { path: Some(p) } if *p == f.dest()));
    assert!(f.dest().join("app.txt").exists());
    assert_eq!(
        f.events(),
        vec![("started", f.id.clone()), ("complete", f.id.clone())]
    );
}

#[tokio::test]
async fn failing_pre_install_hook_aborts_before_the_install() {
    let mut f = Fixture::new(InstallMethod::Zip, &["app.txt"]);
    f.request.install_config.pre_install = vec!["exit 1".into()];

    let error = f.install().await.unwrap_err();

    assert!(
        !f.dest().exists(),
        "nothing is extracted after a failed hook: {error}"
    );
    let events = f.events();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0], ("started", f.id.clone()));
    assert_eq!(events[1].0, "failed");
    assert!(
        events[1].1.contains("pre-install hook failed"),
        "{events:?}"
    );
}

#[tokio::test]
async fn failing_post_install_hook_does_not_fail_the_install() {
    let mut f = Fixture::new(InstallMethod::Zip, &["app.txt"]);
    f.request.install_config.post_install = vec!["exit 1".into()];

    let result = f.install().await.unwrap();

    assert!(matches!(result, InstallResult::Success { .. }));
    assert_eq!(f.events().last().unwrap().0, "complete");
}

#[tokio::test]
async fn deny_upgrade_behavior_rejects_the_install() {
    let mut f = Fixture::new(InstallMethod::Zip, &["app.txt"]);
    f.request.install_config.upgrade_behavior = Some(UpgradeBehavior::Deny);

    let error = f.install().await.unwrap_err();

    assert!(
        matches!(&error, CoreError::UpgradeDenied { package_id } if *package_id == f.id),
        "{error:?}"
    );
    assert!(!f.dest().exists());
    // The denial returns before the result events: only InstallStarted was sent.
    assert_eq!(f.events(), vec![("started", f.id.clone())]);
}

/// Run a zip-wrapped install of an archive holding `entries` and return the error text.
///
/// The extracted "installers" are not executable, so a selected installer fails at spawn. A
/// selection that finds nothing fails with the "no exe or msi" message instead.
async fn zip_wrapped_error(entries: &[&str], inner_path: Option<&str>) -> String {
    let mut f = Fixture::new(InstallMethod::Exe, entries);
    f.request.install_config.zip_wrapped = true;
    f.request.install_config.zip_inner_path = inner_path.map(str::to_owned);

    let error = f.install().await.unwrap_err().to_string();

    let events = f.events();
    assert_eq!(events.first().unwrap().0, "started", "{events:?}");
    assert_eq!(events.last().unwrap().0, "failed", "{events:?}");
    error
}

fn found_no_installer(error: &str) -> bool {
    error.contains("no exe or msi found inside zip")
}

#[tokio::test]
async fn zip_wrapped_without_exe_or_msi_reports_the_package() {
    let error = zip_wrapped_error(&["readme.txt", "lib/core.dll"], None).await;
    assert!(found_no_installer(&error), "{error}");
    assert!(error.contains("svc-"), "{error}");
}

#[tokio::test]
async fn zip_wrapped_selects_exe_or_msi_in_any_case_at_the_root() {
    for name in ["setup.exe", "SETUP.EXE", "setup.msi", "Setup.Msi"] {
        let error = zip_wrapped_error(&["readme.txt", name], None).await;
        assert!(!found_no_installer(&error), "{name}: {error}");
    }
}

#[tokio::test]
async fn zip_wrapped_ignores_installers_below_the_root_without_inner_path() {
    let error = zip_wrapped_error(&["readme.txt", "x64/setup.exe"], None).await;
    assert!(found_no_installer(&error), "{error}");
}

#[tokio::test]
async fn zip_wrapped_inner_path_selects_the_subfolder_installer() {
    let error = zip_wrapped_error(&["readme.txt", "x64/setup.exe"], Some("x64")).await;
    assert!(!found_no_installer(&error), "{error}");
}

#[tokio::test]
async fn zip_wrapped_existing_inner_path_without_installer_does_not_fall_back_to_root() {
    let error = zip_wrapped_error(&["setup.exe", "x64/readme.txt"], Some("x64")).await;
    assert!(found_no_installer(&error), "{error}");
}

#[tokio::test]
async fn zip_wrapped_missing_inner_path_falls_back_to_root() {
    let with_root = zip_wrapped_error(&["setup.exe", "x64/readme.txt"], Some("arm64")).await;
    assert!(!found_no_installer(&with_root), "{with_root}");

    let without = zip_wrapped_error(&["readme.txt", "x64/setup.exe"], Some("arm64")).await;
    assert!(found_no_installer(&without), "{without}");
}
