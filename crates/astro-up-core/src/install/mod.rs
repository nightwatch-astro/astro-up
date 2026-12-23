// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

pub mod elevation;
pub mod exit_codes;
pub mod hooks;
pub mod ledger;
pub mod process;
pub mod shortcut;
pub mod switches;
pub mod types;
pub mod uninstall;
pub(crate) mod wide;
pub mod zip;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tracing::{debug, info, instrument, warn};

use crate::error::CoreError;
use crate::events::Event;
use crate::traits::Installer;
use crate::types::{Elevation, InstallConfig, InstallMethod, UpgradeBehavior};

use self::exit_codes::interpret_exit_code;
use self::switches::build_args;
use self::types::{ExitCodeOutcome, InstallRequest, InstallResult, UninstallRequest};

/// Default installer timeout: 10 minutes.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_INSTALL_SUBDIR: &str = "packages";

/// Facade for installer execution. Handles the full lifecycle:
/// pre-hooks -> elevation -> spawn -> exit code interpretation -> post-hooks -> ledger.
pub struct InstallerService {
    default_timeout: Duration,
    default_install_dir: PathBuf,
}

impl InstallerService {
    pub fn new(default_timeout: Duration, default_install_dir: PathBuf) -> Self {
        Self {
            default_timeout,
            default_install_dir,
        }
    }

    /// Creates a service with default timeout (600s) and the given data directory.
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self::new(DEFAULT_TIMEOUT, data_dir)
    }

    /// Returns the default timeout for installers without a manifest override.
    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    fn install_dir_for(&self, package_id: &str) -> PathBuf {
        self.default_install_dir
            .join(DEFAULT_INSTALL_SUBDIR)
            .join(package_id)
    }

    #[instrument(skip_all, fields(package = %request.package_id))]
    pub async fn install(&self, request: &InstallRequest) -> Result<InstallResult, CoreError> {
        let start = Instant::now();
        let config = &request.install_config;

        if let Err(e) = request.event_tx.send(Event::InstallStarted {
            id: request.package_id.clone(),
        }) {
            debug!("failed to send InstallStarted event: {e}");
        }

        // DownloadOnly: copy/extract to portable apps dir
        if config.method == InstallMethod::DownloadOnly {
            let result = self.handle_download_only(request).await;
            self.record_metrics(&request.package_id, start);
            return result;
        }

        self.run_pre_install_hooks(request).await?;

        // Proactive elevation: if the manifest declares elevation required and we
        // are not already running as admin, we note this so the installer spawn
        // path will use elevated execution. We do NOT re-exec the whole app.
        let needs_elevation =
            matches!(config.elevation, Some(Elevation::Required)) && !elevation::is_elevated();

        #[cfg(not(windows))]
        if needs_elevation {
            return Err(CoreError::ElevationRequired);
        }

        if needs_elevation {
            info!("installer requires elevation — will launch with elevated privileges");
        }

        Self::apply_upgrade_behavior(request).await?;

        // Execute based on method (with zip_wrapped pre-extraction)
        let result = if config.zip_wrapped {
            // Extract zip first, then run inner installer
            info!(package = %request.package_id, "zip_wrapped: extracting before install");
            self.handle_zip_wrapped_install(request, config, needs_elevation)
                .await
        } else {
            match config.method {
                InstallMethod::Zip => self.handle_zip_install(request).await,
                InstallMethod::Portable => self.handle_portable_install(request).await,
                _ => self.handle_exe_install(request, needs_elevation).await,
            }
        };

        if result.is_ok() {
            self.run_post_install_steps(request, &result).await;
        }

        emit_completion_event(request, &result);

        self.record_metrics(&request.package_id, start);
        result
    }

    /// Pre-install hooks (abort on failure).
    async fn run_pre_install_hooks(&self, request: &InstallRequest) -> Result<(), CoreError> {
        for hook_cmd in &request.install_config.pre_install {
            info!(hook = %hook_cmd, "running pre-install hook");
            if let Err(e) = hooks::run_hook(hook_cmd).await {
                if let Err(send_err) = request.event_tx.send(Event::InstallFailed {
                    id: request.package_id.clone(),
                    error: format!("pre-install hook failed: {e}"),
                }) {
                    debug!("failed to send InstallFailed event: {send_err}");
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// `upgrade_behavior`: uninstall the previous version, or deny the upgrade.
    async fn apply_upgrade_behavior(request: &InstallRequest) -> Result<(), CoreError> {
        let config = &request.install_config;
        if matches!(
            config.upgrade_behavior,
            Some(UpgradeBehavior::UninstallPrevious)
        ) {
            info!("upgrade_behavior=uninstall_previous, uninstalling current version");
            let uninstall_cmd = uninstall::find_uninstall_command(&request.package_id);
            if let Some(cmd) = uninstall_cmd {
                uninstall::run_uninstall(&cmd, request.quiet).await?;
            }
        }

        if matches!(config.upgrade_behavior, Some(UpgradeBehavior::Deny)) {
            return Err(CoreError::UpgradeDenied {
                package_id: request.package_id.clone(),
            });
        }
        Ok(())
    }

    /// Post-install hooks (warn on failure, don't abort), then record the install in the ledger.
    async fn run_post_install_steps(
        &self,
        request: &InstallRequest,
        result: &Result<InstallResult, CoreError>,
    ) {
        for hook_cmd in &request.install_config.post_install {
            info!(hook = %hook_cmd, "running post-install hook");
            if let Err(e) = hooks::run_hook(hook_cmd).await {
                warn!(hook = %hook_cmd, error = %e, "post-install hook failed");
            }
        }

        // Resolve install_path: installer result -> detection chain -> None
        let result_path = match result {
            Ok(InstallResult::Success { path } | InstallResult::SuccessRebootRequired { path }) => {
                path.clone()
            }
            _ => None,
        };
        let install_path = if result_path.is_some() {
            result_path
        } else {
            self.resolve_install_path_via_detection(&request.detection_config)
                .await
        };
        let entry = ledger::record_install(
            &request.package_id,
            &request.version,
            install_path.as_deref(),
        );
        info!(package = %entry.package_id, "recorded install in ledger");
    }

    async fn handle_exe_install(
        &self,
        request: &InstallRequest,
        needs_elevation: bool,
    ) -> Result<InstallResult, CoreError> {
        let config = &request.install_config;
        let (exe, args) = build_args(
            config,
            &request.installer_path,
            request.install_dir.as_deref(),
            request.quiet,
            &request.install_scope,
        );

        let exit_code = if needs_elevation && matches!(config.method, InstallMethod::Burn) {
            // Burn bootstrappers spawn child processes (MSIs) — need job object
            // tracking even when elevated, plus SW_SHOWNORMAL for window messaging.
            elevation::spawn_elevated_with_job(&exe, &args, request.timeout).await?
        } else if needs_elevation {
            // Simple elevation for non-Burn installers
            elevation::spawn_elevated(&exe, &args, request.timeout).await?
        } else if matches!(config.method, InstallMethod::Burn) {
            process::spawn_with_job_object(
                &exe,
                &args,
                request.timeout,
                request.cancel_token.clone(),
            )
            .await?
        } else {
            process::spawn_simple(&exe, &args, request.timeout, request.cancel_token.clone())
                .await?
        };

        let outcome = interpret_exit_code(exit_code, config);

        match outcome {
            ExitCodeOutcome::Success => Ok(InstallResult::Success { path: None }),
            ExitCodeOutcome::SuccessRebootRequired => {
                Ok(InstallResult::SuccessRebootRequired { path: None })
            }
            ExitCodeOutcome::ElevationRequired => {
                // Reactive elevation: the installer returned exit code 740 at
                // runtime even though the manifest didn't declare elevation.
                // Retry with elevated spawn instead of re-executing the app.
                #[cfg(windows)]
                {
                    info!("reactive elevation (exit code 740), retrying installer with elevation");
                    let retry_code = if matches!(config.method, InstallMethod::Burn) {
                        elevation::spawn_elevated_with_job(&exe, &args, request.timeout).await?
                    } else {
                        elevation::spawn_elevated(&exe, &args, request.timeout).await?
                    };
                    let retry_outcome = interpret_exit_code(retry_code, config);
                    match retry_outcome {
                        ExitCodeOutcome::Success => Ok(InstallResult::Success { path: None }),
                        ExitCodeOutcome::SuccessRebootRequired => {
                            Ok(InstallResult::SuccessRebootRequired { path: None })
                        }
                        ExitCodeOutcome::ElevationRequired => Err(CoreError::ElevationRequired),
                        ExitCodeOutcome::Failed { code, semantic } => {
                            if let Some(known) = semantic {
                                Err(CoreError::InstallerFailed {
                                    exit_code: code,
                                    response: known,
                                })
                            } else {
                                Err(CoreError::Io(std::io::Error::other(format!(
                                    "installer failed with exit code {code}"
                                ))))
                            }
                        }
                    }
                }
                #[cfg(not(windows))]
                Err(CoreError::ElevationRequired)
            }
            ExitCodeOutcome::Failed { code, semantic } => {
                if let Some(known) = semantic {
                    Err(CoreError::InstallerFailed {
                        exit_code: code,
                        response: known,
                    })
                } else {
                    Err(CoreError::Io(std::io::Error::other(format!(
                        "installer failed with exit code {code}"
                    ))))
                }
            }
        }
    }

    fn resolve_install_dir(&self, request: &InstallRequest) -> PathBuf {
        request
            .install_dir
            .clone()
            .unwrap_or_else(|| self.install_dir_for(&request.package_id))
    }

    async fn handle_zip_install(
        &self,
        request: &InstallRequest,
    ) -> Result<InstallResult, CoreError> {
        let dest = self.resolve_install_dir(request);
        let path = zip::extract_zip(&request.installer_path, &dest).await?;
        Ok(InstallResult::Success { path: Some(path) })
    }

    /// Handle zip-wrapped packages: extract zip to temp dir, find the inner
    /// installer (exe/msi), then run it using the method's install logic.
    async fn handle_zip_wrapped_install(
        &self,
        request: &InstallRequest,
        config: &InstallConfig,
        needs_elevation: bool,
    ) -> Result<InstallResult, CoreError> {
        let temp_dir = std::env::temp_dir().join(format!(
            "astro-up-zip-{}",
            request
                .package_id
                .replace(|c: char| !c.is_alphanumeric(), "_")
        ));
        tokio::fs::create_dir_all(&temp_dir).await?;

        // Extract the zip
        let extract_path = zip::extract_zip(&request.installer_path, &temp_dir).await?;
        info!(path = %extract_path.display(), "zip extracted");

        // Find the inner installer (first .exe or .msi)
        // When zip_inner_path is set, search only that subfolder (e.g., "x64")
        let search_dir = config
            .zip_inner_path
            .as_ref()
            .map(|inner_path| extract_path.join(inner_path))
            .filter(|inner| inner.exists())
            .unwrap_or_else(|| extract_path.clone());
        let installer_path = find_inner_installer(&search_dir).await.ok_or_else(|| {
            CoreError::Io(std::io::Error::other(format!(
                "no exe or msi found inside zip for {}",
                request.package_id
            )))
        })?;

        info!(inner = %installer_path.display(), method = %config.method, "running inner installer");

        // Dispatch to the appropriate handler based on the method
        if config.method == InstallMethod::DownloadOnly {
            // Plain zip with no installer — just keep the extracted files
            let dest = self.resolve_install_dir(request);
            if extract_path != dest {
                // rename may fail across filesystems; fall back to copy
                if tokio::fs::rename(&extract_path, &dest).await.is_err() {
                    std::fs::rename(&extract_path, &dest)?;
                }
            }
            return Ok(InstallResult::Success { path: Some(dest) });
        }

        // Run the inner installer
        let (exe, args) = build_args(
            config,
            &installer_path,
            request.install_dir.as_deref(),
            request.quiet,
            &request.install_scope,
        );
        let exit_code = if needs_elevation && matches!(config.method, InstallMethod::Burn) {
            elevation::spawn_elevated_with_job(&exe, &args, request.timeout).await?
        } else if needs_elevation {
            elevation::spawn_elevated(&exe, &args, request.timeout).await?
        } else {
            process::spawn_simple(&exe, &args, request.timeout, request.cancel_token.clone())
                .await?
        };
        outcome_to_result(interpret_exit_code(exit_code, config))
    }

    async fn handle_portable_install(
        &self,
        request: &InstallRequest,
    ) -> Result<InstallResult, CoreError> {
        let dest = self.resolve_install_dir(request);
        tokio::fs::create_dir_all(&dest).await?;
        let filename = request.installer_path.file_name().unwrap_or_default();
        tokio::fs::copy(&request.installer_path, dest.join(filename)).await?;
        Ok(InstallResult::Success { path: Some(dest) })
    }

    /// Handles DownloadOnly packages: copies or extracts the download to the
    /// portable apps directory (`install_dir` on the request).
    ///
    /// If the download is a zip archive (detected via magic bytes), it is extracted.
    /// Otherwise, the file is copied as-is into the target directory.
    #[instrument(skip_all, fields(package = %request.package_id))]
    async fn handle_download_only(
        &self,
        request: &InstallRequest,
    ) -> Result<InstallResult, CoreError> {
        let dest = self.resolve_install_dir(request);

        // Clean existing contents for in-place updates (FR-009)
        if dest.exists()
            && let Err(e) = tokio::fs::remove_dir_all(&dest).await
        {
            warn!(path = %dest.display(), error = %e, "failed to clean existing portable dir");
        }

        tokio::fs::create_dir_all(&dest).await?;

        // Detect zip by magic bytes (PK\x03\x04)
        let is_zip = if let Ok(mut f) = tokio::fs::File::open(&request.installer_path).await {
            use tokio::io::AsyncReadExt;
            let mut magic = [0u8; 4];
            f.read_exact(&mut magic).await.is_ok() && magic == [0x50, 0x4B, 0x03, 0x04]
        } else {
            false
        };

        if is_zip {
            info!(path = %request.installer_path.display(), dest = %dest.display(), "extracting zip to portable dir");
            zip::extract_zip(&request.installer_path, &dest).await?;
        } else {
            let filename = request.installer_path.file_name().unwrap_or_default();
            let target = dest.join(filename);
            info!(src = %request.installer_path.display(), dest = %target.display(), "copying file to portable dir");
            tokio::fs::copy(&request.installer_path, &target).await?;
        }

        // Create a .lnk shortcut in the packages root directory so the user
        // can easily find and launch the portable app.
        if let Some(shortcut_dir) = dest.parent() {
            shortcut::create_portable_shortcut(&dest, shortcut_dir, &request.package_name);
        }

        Ok(InstallResult::Success { path: Some(dest) })
    }

    #[instrument(skip_all, fields(package = %request.package_id))]
    pub async fn uninstall(&self, request: &UninstallRequest) -> Result<(), CoreError> {
        match request.method {
            InstallMethod::Zip | InstallMethod::Portable => {
                let dir = request
                    .install_dir
                    .as_ref()
                    .ok_or_else(|| CoreError::NotFound {
                        input: format!(
                            "no install directory known for {} - uninstall not supported",
                            request.package_id
                        ),
                    })?;
                uninstall::remove_directory(dir, request.confirm).await
            }
            _ => {
                let cmd =
                    request
                        .uninstall_command
                        .as_deref()
                        .ok_or_else(|| CoreError::NotFound {
                            input: format!("no uninstall command found for {}", request.package_id),
                        })?;
                uninstall::run_uninstall(cmd, request.quiet).await
            }
        }
    }

    /// Attempt to resolve the install path by running the detection chain.
    ///
    /// Returns the `install_path` from `DetectionResult::Installed` if detection
    /// succeeds, or `None` if no config is provided or detection does not find
    /// an installed path.
    async fn resolve_install_path_via_detection(
        &self,
        detection_config: &Option<crate::types::DetectionConfig>,
    ) -> Option<PathBuf> {
        let Some(config) = detection_config else {
            return None;
        };
        let resolver = crate::detect::PathResolver::new();
        let result = crate::detect::run_chain(config, &resolver, None, None).await;
        match result {
            crate::detect::DetectionResult::Installed { install_path, .. }
            | crate::detect::DetectionResult::InstalledUnknownVersion { install_path, .. } => {
                install_path.map(PathBuf::from)
            }
            _ => None,
        }
    }

    fn record_metrics(&self, package_id: &str, start: Instant) {
        let duration = start.elapsed();
        info!(
            package = %package_id,
            metric = crate::metrics::INSTALL_DURATION_SECONDS,
            duration_secs = duration.as_secs_f64(),
            "install completed"
        );
    }
}

impl Installer for InstallerService {
    async fn install(&self, request: &InstallRequest) -> Result<InstallResult, CoreError> {
        self.install(request).await
    }

    async fn uninstall(&self, request: &UninstallRequest) -> Result<(), CoreError> {
        self.uninstall(request).await
    }

    fn supports(&self, method: &InstallMethod) -> bool {
        matches!(
            method,
            InstallMethod::Exe
                | InstallMethod::Msi
                | InstallMethod::InnoSetup
                | InstallMethod::Nsis
                | InstallMethod::Wix
                | InstallMethod::Burn
                | InstallMethod::Zip
                | InstallMethod::Portable
                | InstallMethod::DownloadOnly
        )
    }
}

/// Map an installer exit-code outcome to the install result.
fn outcome_to_result(outcome: ExitCodeOutcome) -> Result<InstallResult, CoreError> {
    match outcome {
        ExitCodeOutcome::Success => Ok(InstallResult::Success { path: None }),
        ExitCodeOutcome::SuccessRebootRequired => {
            Ok(InstallResult::SuccessRebootRequired { path: None })
        }
        ExitCodeOutcome::ElevationRequired => Err(CoreError::ElevationRequired),
        ExitCodeOutcome::Failed {
            code,
            semantic: Some(known),
        } => Err(CoreError::InstallerFailed {
            exit_code: code,
            response: known,
        }),
        ExitCodeOutcome::Failed {
            code,
            semantic: None,
        } => Err(CoreError::Io(std::io::Error::other(format!(
            "installer failed with exit code {code}"
        )))),
    }
}

/// First `.exe` or `.msi` directly inside `dir`.
async fn find_inner_installer(dir: &Path) -> Option<PathBuf> {
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && (ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("msi"))
        {
            return Some(path);
        }
    }
    None
}

/// Emit the terminal install event for `result`.
fn emit_completion_event(request: &InstallRequest, result: &Result<InstallResult, CoreError>) {
    match result {
        Ok(InstallResult::Success { .. } | InstallResult::Cancelled) => {
            if let Err(e) = request.event_tx.send(Event::InstallComplete {
                id: request.package_id.clone(),
            }) {
                debug!("failed to send InstallComplete event: {e}");
            }
        }
        Ok(InstallResult::SuccessRebootRequired { .. }) => {
            if let Err(e) = request.event_tx.send(Event::InstallRebootRequired {
                id: request.package_id.clone(),
            }) {
                debug!("failed to send InstallRebootRequired event: {e}");
            }
        }
        Err(e) => {
            if let Err(send_err) = request.event_tx.send(Event::InstallFailed {
                id: request.package_id.clone(),
                error: e.to_string(),
            }) {
                debug!("failed to send InstallFailed event: {send_err}");
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::types::KnownExitCode;

    #[test]
    fn outcome_to_result_maps_every_outcome() {
        assert!(matches!(
            outcome_to_result(ExitCodeOutcome::Success),
            Ok(InstallResult::Success { path: None })
        ));
        assert!(matches!(
            outcome_to_result(ExitCodeOutcome::SuccessRebootRequired),
            Ok(InstallResult::SuccessRebootRequired { path: None })
        ));
        assert!(matches!(
            outcome_to_result(ExitCodeOutcome::ElevationRequired),
            Err(CoreError::ElevationRequired)
        ));
        assert!(matches!(
            outcome_to_result(ExitCodeOutcome::Failed {
                code: 5,
                semantic: Some(KnownExitCode::PackageInUse),
            }),
            Err(CoreError::InstallerFailed { exit_code: 5, .. })
        ));
        let unknown = outcome_to_result(ExitCodeOutcome::Failed {
            code: 7,
            semantic: None,
        })
        .unwrap_err();
        assert_eq!(unknown.to_string(), "installer failed with exit code 7");
    }
}
