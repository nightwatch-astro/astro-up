// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! Update orchestrator — main pipeline coordinator.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::catalog::PackageId;
use crate::error::CoreError;
use crate::events::Event;
use crate::types::Version;

use super::history::{OperationRecord, OperationStatus, OperationType};
use super::planner::{SkippedPackage, UpdatePlan};

// ---------------------------------------------------------------------------
// Operation ID generation
// ---------------------------------------------------------------------------

/// Monotonic counter to disambiguate operation IDs generated within the same
/// millisecond.
static OP_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Generate a unique operation identifier from the current timestamp and an
/// atomic counter. Format: `<millis_hex>-<counter_hex>` (e.g. `18f3a1b2c4d-0a`).
/// No external crate required.
fn generate_operation_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = OP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{millis:x}-{seq:02x}")
}

// ---------------------------------------------------------------------------
// UpdateRequest
// ---------------------------------------------------------------------------

/// Parameters for an orchestrated update run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateRequest {
    /// Which packages to consider for update (empty = all managed).
    pub packages: Vec<PackageId>,
    /// Allow updates that cross a major version boundary.
    pub allow_major: bool,
    /// Allow downgrades when the catalog version is older than the installed one.
    pub allow_downgrade: bool,
    /// Plan only — do not execute installers.
    pub dry_run: bool,
    /// The user has reviewed and confirmed the plan.
    pub confirmed: bool,
    /// Force reinstall even when the package is already up to date.
    /// Only effective for `plan_specific` — `plan_all` ignores this flag.
    #[serde(default)]
    pub force_reinstall: bool,
    /// Run installers silently (true) or show installer UI (false).
    /// Defaults to true for backward compatibility.
    #[serde(default = "default_quiet")]
    pub quiet: bool,
    /// Install scope: user or machine.
    #[serde(default)]
    pub install_scope: crate::config::InstallScope,
    /// Directory for portable/download-only packages.
    /// When set, DownloadOnly and Portable packages are installed to
    /// `{portable_apps_dir}/{package-id}/` instead of a temp directory.
    #[serde(default)]
    pub portable_apps_dir: Option<std::path::PathBuf>,
}

pub(crate) fn default_quiet() -> bool {
    false
}

// ---------------------------------------------------------------------------
// PackageResult
// ---------------------------------------------------------------------------

/// Outcome of a single package operation within an orchestration run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageResult {
    /// Identifier of the processed package.
    pub package_id: PackageId,
    /// Version before the operation.
    pub from_version: Version,
    /// Version after the operation.
    pub to_version: Version,
    /// How the operation concluded.
    pub status: OperationStatus,
    /// Wall-clock time spent on this package.
    pub duration: Duration,
    /// Error details when `status` is `Failed`.
    pub error: Option<String>,
    /// Path to the backup created before the operation, if any.
    pub backup_path: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// OrchestrationResult
// ---------------------------------------------------------------------------

/// Aggregate outcome of an orchestrated update run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrationResult {
    /// Packages that completed successfully.
    pub succeeded: Vec<PackageResult>,
    /// Packages that failed during execution.
    pub failed: Vec<PackageResult>,
    /// Packages excluded from execution (policy, dependency, etc.).
    pub skipped: Vec<SkippedPackage>,
    /// Total wall-clock duration of the run.
    pub duration: Duration,
}

// ---------------------------------------------------------------------------
// HistoryFilter
// ---------------------------------------------------------------------------

/// Criteria for querying operation history.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HistoryFilter {
    /// Restrict results to a single package.
    pub package_id: Option<PackageId>,
    /// Maximum number of records to return.
    pub limit: Option<usize>,
    /// Restrict results to a specific operation type.
    pub operation_type: Option<OperationType>,
}

// ---------------------------------------------------------------------------
// EventCallback
// ---------------------------------------------------------------------------

/// Callback for streaming engine events to the UI layer.
pub type EventCallback = Box<dyn Fn(Event) + Send + Sync>;

/// Callback for selecting an asset when a release has multiple download options.
/// Receives the package name and list of assets. Returns the index of the chosen
/// asset, or `None` to cancel the install.
pub type AssetSelector =
    Box<dyn Fn(&str, &[crate::catalog::types::ReleaseAsset]) -> Option<usize> + Send + Sync>;

// ---------------------------------------------------------------------------
// PackageRun — per-package context for `execute_single`
// ---------------------------------------------------------------------------

/// Context shared by the steps of one package pipeline: builds results and emits
/// the terminal event for early exits.
struct PackageRun<'a> {
    planned: &'a crate::engine::planner::PlannedUpdate,
    on_event: &'a EventCallback,
    preflight: &'a Preflight,
    start: std::time::Instant,
}

/// Best-effort disk space check. Returns `Err` with a message if the check
/// itself fails (not if space is insufficient — that returns `CoreError`).
fn check_disk_space(_url: &str) -> Result<(), String> {
    use sysinfo::Disks;

    let disks = Disks::new_with_refreshed_list();
    // Find the disk mounted at the system temp dir (download destination)
    let temp = std::env::temp_dir();
    let mut best_match: Option<&sysinfo::Disk> = None;
    let mut best_len = 0;

    for disk in disks.list() {
        let mount = disk.mount_point();
        if temp.starts_with(mount) {
            let len = mount.as_os_str().len();
            if len > best_len {
                best_len = len;
                best_match = Some(disk);
            }
        }
    }

    if let Some(disk) = best_match {
        let available = disk.available_space();
        // Require at least 100 MB free (conservative minimum)
        const MIN_FREE: u64 = 100 * 1024 * 1024;
        if available < MIN_FREE {
            return Err(format!(
                "insufficient disk space: {available} bytes available, need at least {MIN_FREE}"
            ));
        }
    } else {
        return Err("could not determine disk for temp directory".into());
    }

    Ok(())
}

/// The system checks that run before a download: a blocking process and free disk space.
/// Tests substitute deterministic results, because the real checks scan the process table
/// and the disks.
struct Preflight {
    process_running: fn(&str) -> Option<super::process::ProcessInfo>,
    disk_space: fn(&str) -> Result<(), String>,
}

impl Preflight {
    const SYSTEM: Self = Self {
        process_running: super::process::check_process_running,
        disk_space: check_disk_space,
    };
}

impl PackageRun<'_> {
    fn result(
        &self,
        status: OperationStatus,
        error: Option<String>,
        backup_path: Option<PathBuf>,
    ) -> PackageResult {
        PackageResult {
            package_id: self.planned.package_id.clone(),
            from_version: self.planned.current_version.clone(),
            to_version: self.planned.target_version.clone(),
            status,
            duration: self.start.elapsed(),
            error,
            backup_path,
        }
    }

    fn emit_complete(&self, status: &str, error: Option<String>) {
        (self.on_event)(Event::PackageComplete {
            package_id: self.planned.package_id.clone(),
            status: status.into(),
            error,
            download_path: None,
        });
    }

    /// Emit `PackageComplete(failed)` and build the failed result.
    fn fail(&self, error: String, backup_path: Option<PathBuf>) -> Box<PackageResult> {
        self.emit_complete("failed", Some(error.clone()));
        Box::new(self.result(OperationStatus::Failed, Some(error), backup_path))
    }

    /// Emit `PackageComplete(cancelled)` and build the cancelled result.
    fn cancelled(&self, backup_path: Option<PathBuf>) -> Box<PackageResult> {
        self.emit_complete("cancelled", None);
        Box::new(self.result(OperationStatus::Cancelled, None, backup_path))
    }

    /// Cancellation is checked before each step.
    fn check_cancel(&self, cancel: &CancellationToken) -> Result<(), Box<PackageResult>> {
        if cancel.is_cancelled() {
            return Err(self.cancelled(None));
        }
        Ok(())
    }

    /// 2. Check the process is not running (FR-018).
    ///
    /// The process name is derived from the software name (e.g. "NINA" → "NINA.exe"), or from
    /// the detection config's `file_path` file name when present.
    fn check_process_not_running(&self) -> Result<(), Box<PackageResult>> {
        let planned = self.planned;
        let process_name = planned
            .software
            .detection
            .as_ref()
            .and_then(|d| d.file_path.as_ref())
            .and_then(|p| {
                std::path::Path::new(p)
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| format!("{}.exe", planned.software.name));

        let Some(info) = (self.preflight.process_running)(&process_name) else {
            return Ok(());
        };
        (self.on_event)(Event::ProcessBlocking {
            package_id: planned.package_id.clone(),
            process_name: info.name.clone(),
            pid: info.pid,
        });
        Err(Box::new(self.result(
            OperationStatus::Failed,
            Some(format!(
                "process {} (PID {}) is running",
                info.name, info.pid
            )),
            None,
        )))
    }

    /// 4. Resolve the download URL from assets, falling back to `version_entry.url`.
    fn resolve_download_url(
        &self,
        asset_selector: &Option<AssetSelector>,
    ) -> Result<String, Box<PackageResult>> {
        let planned = self.planned;
        let entry = &planned.version_entry;
        let url = match entry.assets.as_slice() {
            [] => entry.url.clone(),
            [only] => only.url.clone(),
            assets => match asset_selector {
                // Multiple assets — ask user to pick
                Some(selector) => match selector(&planned.software.name, assets) {
                    Some(idx) if idx < assets.len() => assets[idx].url.clone(),
                    _ => {
                        return Err(self.fail(
                            format!("asset selection cancelled for {}", planned.software.name),
                            None,
                        ));
                    }
                },
                // No selector — auto-pick first asset
                None => assets[0].url.clone(),
            },
        };

        if url.is_empty() {
            return Err(self.fail(
                format!(
                    "no download URL in catalog for {} {}",
                    planned.package_id, entry.version
                ),
                None,
            ));
        }
        Ok(url)
    }
}

// ---------------------------------------------------------------------------
// Orchestrator trait
// ---------------------------------------------------------------------------

/// Main engine trait — plans, executes, and records update operations.
#[allow(clippy::trait_duplication_in_bounds)]
#[trait_variant::make(OrchestratorDyn: Send)]
pub trait Orchestrator: Send {
    /// Build an update plan for the given request.
    async fn plan(&self, request: UpdateRequest) -> Result<UpdatePlan, CoreError>;

    /// Execute a previously built plan, streaming events via the callback.
    /// `asset_selector` is called when a package has multiple download assets
    /// (e.g., Stellarium qt5 vs qt6). Pass `None` to auto-pick the first asset.
    async fn execute(
        &self,
        plan: UpdatePlan,
        on_event: EventCallback,
        asset_selector: Option<AssetSelector>,
        cancel: CancellationToken,
    ) -> Result<OrchestrationResult, CoreError>;

    /// Query operation history from the operations table.
    async fn history(&self, filter: HistoryFilter) -> Result<Vec<OperationRecord>, CoreError>;
}

// ---------------------------------------------------------------------------
// UpdateOrchestrator — concrete implementation
// ---------------------------------------------------------------------------

/// Concrete orchestrator that coordinates the full update pipeline.
///
/// Uses generics for each subsystem trait so async traits remain
/// dyn-compatible-free. The [`OrchestrationLock`] guard ensures only one
/// orchestrator runs at a time.
///
/// # Type parameters
///
/// - `C` — catalog / package source ([`PackageSource`](crate::detect::scanner::PackageSource))
/// - `L` — ledger store ([`LedgerStore`](crate::detect::scanner::LedgerStore))
/// - `D` — file downloader ([`Downloader`](crate::traits::Downloader))
/// - `I` — installer ([`Installer`](crate::traits::Installer))
/// - `B` — backup manager ([`BackupManager`](crate::traits::BackupManager))
pub struct UpdateOrchestrator<C, L, D, I, B>
where
    C: crate::detect::scanner::PackageSource + Send + Sync,
    L: crate::detect::scanner::LedgerStore + Send + Sync,
    D: crate::traits::Downloader + Send + Sync,
    I: crate::traits::Installer + Send + Sync,
    B: crate::traits::BackupManager + Send + Sync,
{
    // Fields are used by pipeline methods added in T014–T016.
    /// Read-only catalog access (package list, version entries).
    pub(crate) catalog: C,
    /// Installed-version detection (ledger read/write).
    pub(crate) detector: L,
    /// File downloader.
    pub(crate) downloader: D,
    /// Installer / uninstaller.
    pub(crate) installer: I,
    /// Backup & restore manager.
    pub(crate) backup: B,
    /// Shared database connection for history recording.
    pub(crate) db: std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    /// Directory for downloaded installers (from config `paths.download_dir`).
    pub(crate) download_dir: PathBuf,
    /// Global orchestration lock — held for the lifetime of this struct.
    pub(crate) lock: super::lock::OrchestrationLock,
}

impl<C, L, D, I, B> std::fmt::Debug for UpdateOrchestrator<C, L, D, I, B>
where
    C: crate::detect::scanner::PackageSource + Send + Sync,
    L: crate::detect::scanner::LedgerStore + Send + Sync,
    D: crate::traits::Downloader + Send + Sync,
    I: crate::traits::Installer + Send + Sync,
    B: crate::traits::BackupManager + Send + Sync,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateOrchestrator")
            .field("lock", &self.lock)
            .finish_non_exhaustive()
    }
}

impl<C, L, D, I, B> UpdateOrchestrator<C, L, D, I, B>
where
    C: crate::detect::scanner::PackageSource + Send + Sync,
    L: crate::detect::scanner::LedgerStore + Send + Sync,
    D: crate::traits::Downloader + Send + Sync,
    I: crate::traits::Installer + Send + Sync,
    B: crate::traits::BackupManager + Send + Sync,
{
    /// Create a new orchestrator, acquiring the global lock.
    ///
    /// Returns [`CoreError::OrchestrationLocked`] if another instance is
    /// already running.
    pub fn new(
        lock_path: &std::path::Path,
        catalog: C,
        detector: L,
        downloader: D,
        installer: I,
        backup: B,
        db: std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
        download_dir: PathBuf,
    ) -> Result<Self, CoreError> {
        let lock = super::lock::OrchestrationLock::acquire(lock_path)?;

        Ok(Self {
            catalog,
            detector,
            downloader,
            installer,
            backup,
            db,
            download_dir,
            lock,
        })
    }

    /// Execute the pipeline for a single planned package update.
    ///
    /// Steps: emit start → check process → check disk → download → backup →
    /// install → verify → emit complete. Returns a [`PackageResult`] with the
    /// outcome.
    pub(crate) async fn execute_single(
        &self,
        planned: &crate::engine::planner::PlannedUpdate,
        on_event: &EventCallback,
        asset_selector: &Option<AssetSelector>,
        cancel: &CancellationToken,
        quiet: bool,
        install_scope: &crate::config::InstallScope,
        portable_apps_dir: &Option<std::path::PathBuf>,
    ) -> PackageResult {
        self.execute_single_with(
            &Preflight::SYSTEM,
            planned,
            on_event,
            asset_selector,
            cancel,
            quiet,
            install_scope,
            portable_apps_dir,
        )
        .await
    }

    /// [`Self::execute_single`] with the preflight checks supplied by the caller.
    async fn execute_single_with(
        &self,
        preflight: &Preflight,
        planned: &crate::engine::planner::PlannedUpdate,
        on_event: &EventCallback,
        asset_selector: &Option<AssetSelector>,
        cancel: &CancellationToken,
        quiet: bool,
        install_scope: &crate::config::InstallScope,
        portable_apps_dir: &Option<std::path::PathBuf>,
    ) -> PackageResult {
        let run = PackageRun {
            planned,
            on_event,
            preflight,
            start: std::time::Instant::now(),
        };

        // Count pipeline steps: process check, disk check, download, install, verify
        // + optional backup
        let step_count = if planned.has_backup_config { 6 } else { 5 };

        // 1. Emit PackageStarted
        on_event(Event::PackageStarted {
            package_id: planned.package_id.clone(),
            step_count,
        });

        match self
            .run_pipeline(
                &run,
                asset_selector,
                cancel,
                quiet,
                install_scope,
                portable_apps_dir,
            )
            .await
        {
            Ok(result) => result,
            Err(early_exit) => *early_exit,
        }
    }

    /// The pipeline steps after `PackageStarted`. `Err` carries the result of an early exit
    /// (cancelled, blocked or failed); `Ok` carries the completed package.
    async fn run_pipeline(
        &self,
        run: &PackageRun<'_>,
        asset_selector: &Option<AssetSelector>,
        cancel: &CancellationToken,
        quiet: bool,
        install_scope: &crate::config::InstallScope,
        portable_apps_dir: &Option<std::path::PathBuf>,
    ) -> Result<PackageResult, Box<PackageResult>> {
        let planned = run.planned;
        let pkg_id = &planned.package_id;

        run.check_cancel(cancel)?;
        run.check_process_not_running()?;
        run.check_cancel(cancel)?;

        // 3. Check disk space (FR-011) — abort if insufficient
        if let Err(e) = (run.preflight.disk_space)(&planned.version_entry.url) {
            return Err(run.fail(format!("disk space check: {e}"), None));
        }
        run.check_cancel(cancel)?;

        // 4. Resolve download URL and download
        let download_url = run.resolve_download_url(asset_selector)?;
        let download_request = crate::download::DownloadRequest {
            url: download_url,
            expected_hash: planned.version_entry.sha256.clone(),
            dest_dir: self.download_dir.clone(),
            filename: Self::installer_filename(planned),
            resume: true,
        };
        let download_result = match self
            .downloader
            .download(&download_request, cancel.child_token())
            .await
        {
            Ok(result) => result,
            Err(e) => return Err(run.fail(format!("download failed: {e}"), None)),
        };
        let installer_path = match &download_result {
            crate::download::DownloadResult::Success { path, .. }
            | crate::download::DownloadResult::Cached { path } => path.clone(),
        };
        run.check_cancel(cancel)?;

        let backup_path = self.backup_if_configured(planned).await;
        run.check_cancel(cancel)?;

        // 6. Install
        let install_config = planned.software.install.clone().unwrap_or_default();
        let timeout = install_config
            .timeout
            .unwrap_or(std::time::Duration::from_secs(600));

        // For DownloadOnly/Portable packages, set install_dir to portable apps dir
        let install_dir = if matches!(
            install_config.method,
            crate::types::InstallMethod::DownloadOnly | crate::types::InstallMethod::Portable
        ) {
            portable_apps_dir
                .as_ref()
                .map(|dir| dir.join(pkg_id.as_ref()))
        } else {
            None
        };
        let is_download_only = install_config.method == crate::types::InstallMethod::DownloadOnly;

        let install_request = crate::install::types::InstallRequest {
            package_id: pkg_id.to_string(),
            package_name: planned.software.name.clone(),
            version: planned.target_version.clone(),
            installer_path,
            install_dir,
            install_config,
            detection_config: planned.software.detection.clone(),
            timeout,
            quiet,
            install_scope: install_scope.clone(),
            cancel_token: cancel.child_token(),
            event_tx: tokio::sync::broadcast::channel(16).0,
        };

        let install_result = match self.installer.install(&install_request).await {
            Ok(result) => result,
            Err(e) => return Err(run.fail(format!("install failed: {e}"), backup_path)),
        };

        // Map install result to operation status and extract result path
        let (install_status, result_path) = match install_result {
            crate::install::types::InstallResult::SuccessRebootRequired { path } => {
                (super::history::OperationStatus::RebootPending, path)
            }
            crate::install::types::InstallResult::Cancelled => {
                return Err(run.cancelled(backup_path));
            }
            crate::install::types::InstallResult::Success { path } => {
                (super::history::OperationStatus::Success, path)
            }
        };

        // For DownloadOnly packages, surface the download directory in the event
        let download_path = if is_download_only {
            result_path.map(|p| p.to_string_lossy().into_owned())
        } else {
            None
        };

        run.check_cancel(cancel)?;

        // 7. Verify: re-detect installed version and compare with target (FR-009)
        Self::log_post_install_verification(planned).await;

        // 7b. Record to ledger on success so package shows as installed
        if matches!(
            install_status,
            super::history::OperationStatus::Success
                | super::history::OperationStatus::RebootPending
        ) && let Err(e) = self
            .detector
            .upsert_acknowledged(pkg_id.as_ref(), &planned.target_version)
        {
            tracing::warn!(
                package = %pkg_id,
                error = %e,
                "failed to record installation to ledger"
            );
        }

        // 8. Emit PackageComplete
        let status_str = match &install_status {
            super::history::OperationStatus::Success => "succeeded",
            super::history::OperationStatus::Failed => "failed",
            super::history::OperationStatus::Cancelled => "cancelled",
            super::history::OperationStatus::RebootPending => "reboot_pending",
        };
        (run.on_event)(Event::PackageComplete {
            package_id: pkg_id.clone(),
            status: status_str.into(),
            error: None,
            download_path,
        });

        // 9. Record to operation history (best-effort — don't fail pipeline)
        let result = run.result(install_status, None, backup_path);
        self.record_history(&result);
        Ok(result)
    }

    /// 5. Backup (if configured). A failed backup is logged and the install proceeds.
    async fn backup_if_configured(
        &self,
        planned: &crate::engine::planner::PlannedUpdate,
    ) -> Option<PathBuf> {
        if !planned.has_backup_config {
            return None;
        }
        let backup_cfg = planned.software.backup.as_ref()?;
        let pkg_id = &planned.package_id;
        let backup_request = crate::backup::types::BackupRequest {
            package_id: pkg_id.to_string(),
            version: planned.current_version.clone(),
            config_paths: backup_cfg.config_paths.iter().map(PathBuf::from).collect(),
            event_tx: tokio::sync::broadcast::channel(16).0,
        };

        match self.backup.backup(&backup_request).await {
            // Use the first path as the backup location indicator
            Ok(metadata) => metadata.paths.first().cloned(),
            Err(e) => {
                tracing::warn!(
                    package = %pkg_id,
                    "backup failed, proceeding with install: {e}"
                );
                None
            }
        }
    }

    /// Re-detect the installed version and log how it compares with the target. Verification
    /// is diagnostic only: the installer already ran without error, and the detected version
    /// may lag (e.g. registry not yet updated), so the status never changes.
    async fn log_post_install_verification(planned: &crate::engine::planner::PlannedUpdate) {
        let pkg_id = &planned.package_id;
        let Some(detection_config) = planned.software.detection.as_ref() else {
            // No detection config — skip verification
            return;
        };
        let resolver = crate::detect::PathResolver::new();
        let detection = crate::detect::run_chain(detection_config, &resolver, None, None).await;

        match detection {
            crate::detect::DetectionResult::Installed { version, .. } => {
                if version < planned.target_version {
                    tracing::warn!(
                        package = %pkg_id,
                        detected = %version,
                        expected = %planned.target_version,
                        "post-install version mismatch"
                    );
                }
            }
            crate::detect::DetectionResult::InstalledUnknownVersion { .. } => {
                tracing::info!(
                    package = %pkg_id,
                    "post-install detected but version unknown — verification skipped"
                );
            }
            _ => {
                tracing::warn!(
                    package = %pkg_id,
                    "post-install detection did not find package — verification skipped"
                );
            }
        }
    }

    fn record_history(&self, result: &PackageResult) {
        let Ok(conn) = self.db.lock() else {
            return;
        };
        let op_type = if result.from_version.raw == "0.0.0" || result.from_version.raw.is_empty() {
            super::history::OperationType::Install
        } else {
            super::history::OperationType::Update
        };
        let record = super::history::OperationRecord {
            id: 0,
            package_id: result.package_id.as_ref().to_string(),
            operation_type: op_type,
            from_version: Some(result.from_version.raw.clone()),
            to_version: Some(result.to_version.raw.clone()),
            status: result.status.clone(),
            duration_ms: result.duration.as_millis() as u64,
            error_message: result.error.clone(),
            created_at: chrono::Utc::now(),
        };
        if let Err(e) = super::history::record_operation(&conn, &record) {
            tracing::warn!(package = %result.package_id, "failed to record operation history: {e}");
        }
    }

    /// Derive a reasonable filename for the downloaded installer.
    fn installer_filename(planned: &crate::engine::planner::PlannedUpdate) -> String {
        // Extract extension from URL, default to .exe
        let url_path = planned.version_entry.url.rsplit('/').next().unwrap_or("");
        let ext = url_path
            .rsplit('.')
            .next()
            .filter(|e| e.len() <= 5 && !e.contains('?'))
            .unwrap_or("exe");
        format!("{}-{}.{}", planned.package_id, planned.target_version, ext)
    }
}

impl<C, L, D, I, B> Orchestrator for UpdateOrchestrator<C, L, D, I, B>
where
    C: crate::detect::scanner::PackageSource + Send + Sync,
    L: crate::detect::scanner::LedgerStore + Send + Sync,
    D: crate::traits::Downloader + Send + Sync,
    I: crate::traits::Installer + Send + Sync,
    B: crate::traits::BackupManager + Send + Sync,
{
    #[tracing::instrument(skip(self), fields(operation_id = %generate_operation_id()))]
    async fn plan(&self, request: UpdateRequest) -> Result<UpdatePlan, CoreError> {
        use super::planner::{CatalogEntry, UpdatePlanner};
        use super::version_cmp::VersionFormat;

        // Build catalog entries from PackageSource + LedgerStore
        let all_software = self
            .catalog
            .list_all()
            .map_err(|e| CoreError::Database(format!("catalog error: {e}")))?;
        let mut entries = Vec::new();

        for sw in all_software {
            // Look up installed version from ledger
            let installed = match self.detector.list_acknowledged() {
                Ok(ack) => ack
                    .into_iter()
                    .find(|e| AsRef::<str>::as_ref(&e.package_id) == AsRef::<str>::as_ref(&sw.id))
                    .map(|e| e.version),
                Err(e) => {
                    tracing::warn!(
                        package = %sw.id,
                        error = %e,
                        "failed to query acknowledged packages, treating as not installed"
                    );
                    None
                }
            };

            // Look up the latest version entry from the catalog
            let Some(ve) = self
                .catalog
                .latest_version(&sw.id)
                .map_err(|e| CoreError::Database(format!("catalog version lookup: {e}")))?
            else {
                tracing::debug!(package = %sw.id, "no version entries in catalog, skipping");
                continue;
            };

            // Skip packages with empty download URLs (catalog data issue)
            if ve.url.is_empty() {
                tracing::warn!(
                    package = %sw.id,
                    version = %ve.version,
                    "skipping package: catalog entry has no download URL"
                );
                continue;
            }

            let version_format: VersionFormat = sw
                .versioning
                .as_ref()
                .and_then(|v| v.major_version_pattern.as_ref())
                .map(|p: &String| VersionFormat::Custom { pattern: p.clone() })
                .unwrap_or_default();

            // Default policy: Major (allow all). Per-package overrides would
            // come from config system (deferred to config wiring).
            let sw_policy = crate::types::PolicyLevel::Major;

            entries.push(CatalogEntry {
                software: sw,
                installed_version: installed,
                catalog_version: crate::types::Version::parse(&ve.version),
                version_entry: ve,
                version_format,
                policy: sw_policy,
            });
        }

        let planner = UpdatePlanner::new(entries)
            .with_allow_major(request.allow_major)
            .with_allow_downgrade(request.allow_downgrade);

        let mut plan = if request.packages.is_empty() {
            planner.plan_all()?
        } else {
            planner.plan_specific(&request.packages, request.force_reinstall)?
        };
        plan.quiet = request.quiet;
        plan.install_scope = request.install_scope;
        plan.portable_apps_dir = request.portable_apps_dir;
        Ok(plan)
    }

    #[tracing::instrument(skip(self, plan, on_event, asset_selector, cancel), fields(operation_id = %generate_operation_id(), plan_items = plan.items.len()))]
    async fn execute(
        &self,
        plan: UpdatePlan,
        on_event: EventCallback,
        asset_selector: Option<AssetSelector>,
        cancel: CancellationToken,
    ) -> Result<OrchestrationResult, CoreError> {
        use std::collections::HashSet;
        use std::time::Instant;

        let start = Instant::now();
        let mut succeeded = Vec::new();
        let mut failed = Vec::new();
        let mut skipped_deps = plan.skipped.clone();
        let mut failed_ids: HashSet<crate::catalog::PackageId> = HashSet::new();

        on_event(Event::PlanReady {
            total: plan.items.len(),
            skipped: plan.skipped.len(),
        });

        for planned in &plan.items {
            // Check cancellation between packages
            if cancel.is_cancelled() {
                tracing::info!(
                    "orchestration cancelled before package {}",
                    planned.package_id
                );
                break;
            }

            // FR-007/FR-008: skip if any dependency failed
            let dep_failed = planned
                .dependencies
                .iter()
                .find(|dep| failed_ids.contains(dep));
            if let Some(failed_dep) = dep_failed {
                on_event(Event::PackageSkipped {
                    package_id: planned.package_id.clone(),
                    reason: format!("dependency {failed_dep} failed"),
                });
                failed_ids.insert(planned.package_id.clone());
                skipped_deps.push(super::planner::SkippedPackage {
                    package_id: planned.package_id.clone(),
                    reason: super::planner::SkipReason::DependencyFailed {
                        dep_id: failed_dep.clone(),
                    },
                    state: super::planner::PackageState::Installed,
                });
                continue;
            }

            let result = self
                .execute_single(
                    planned,
                    &on_event,
                    &asset_selector,
                    &cancel,
                    plan.quiet,
                    &plan.install_scope,
                    &plan.portable_apps_dir,
                )
                .await;

            match &result.status {
                super::history::OperationStatus::Success
                | super::history::OperationStatus::RebootPending => {
                    succeeded.push(result);
                }
                super::history::OperationStatus::Failed => {
                    // FR-019: log backup path on failure so user can restore
                    if let Some(ref path) = result.backup_path {
                        tracing::error!(
                            package = %result.package_id,
                            backup_path = %path.display(),
                            error = result.error.as_deref().unwrap_or("unknown"),
                            "install failed — backup available for restoration"
                        );
                    }
                    failed_ids.insert(result.package_id.clone());
                    failed.push(result);
                }
                super::history::OperationStatus::Cancelled => {
                    failed.push(result);
                    break;
                }
            }
        }

        on_event(Event::OrchestrationComplete {
            succeeded: succeeded.len(),
            failed: failed.len(),
            skipped: skipped_deps.len(),
        });

        Ok(OrchestrationResult {
            succeeded,
            failed,
            skipped: skipped_deps,
            duration: start.elapsed(),
        })
    }

    #[tracing::instrument(skip(self))]
    async fn history(&self, filter: HistoryFilter) -> Result<Vec<OperationRecord>, CoreError> {
        tracing::debug!(?filter, "querying operation history");
        let conn = self
            .db
            .lock()
            .map_err(|e| CoreError::Database(format!("failed to lock db connection: {e}")))?;
        let records = super::history::query_history(&conn, &filter)?;
        tracing::debug!(count = records.len(), "operation history query complete");
        Ok(records)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unwrap_in_result
)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // Minimal mock implementations for UpdateOrchestrator constructor tests
    // -----------------------------------------------------------------------

    struct MockPackageSource;
    impl crate::detect::scanner::PackageSource for MockPackageSource {
        fn list_all(&self) -> Result<Vec<crate::types::Software>, crate::detect::DetectionError> {
            Ok(vec![])
        }
    }

    struct MockLedgerStore;
    impl crate::detect::scanner::LedgerStore for MockLedgerStore {
        fn list_acknowledged(
            &self,
        ) -> Result<Vec<crate::ledger::LedgerEntry>, crate::detect::DetectionError> {
            Ok(vec![])
        }
        fn upsert_acknowledged(
            &self,
            _package_id: &str,
            _version: &crate::types::Version,
        ) -> Result<(), crate::detect::DetectionError> {
            Ok(())
        }
        fn remove_acknowledged(
            &self,
            _package_id: &str,
        ) -> Result<(), crate::detect::DetectionError> {
            Ok(())
        }
    }

    struct MockDownloader;
    impl crate::traits::Downloader for MockDownloader {
        async fn download(
            &self,
            _request: &crate::download::DownloadRequest,
            _cancel_token: tokio_util::sync::CancellationToken,
        ) -> Result<crate::download::DownloadResult, CoreError> {
            todo!()
        }
    }

    struct MockInstaller;
    impl crate::traits::Installer for MockInstaller {
        async fn install(
            &self,
            _request: &crate::install::types::InstallRequest,
        ) -> Result<crate::install::types::InstallResult, CoreError> {
            todo!()
        }
        async fn uninstall(
            &self,
            _request: &crate::install::types::UninstallRequest,
        ) -> Result<(), CoreError> {
            todo!()
        }
        fn supports(&self, _method: &crate::types::InstallMethod) -> bool {
            true
        }
    }

    struct MockBackupManager;
    impl crate::traits::BackupManager for MockBackupManager {
        async fn backup(
            &self,
            _request: &crate::backup::types::BackupRequest,
        ) -> Result<crate::backup::types::BackupMetadata, CoreError> {
            todo!()
        }
        async fn restore(
            &self,
            _request: &crate::backup::types::RestoreRequest,
        ) -> Result<(), CoreError> {
            todo!()
        }
        async fn restore_preview(
            &self,
            _archive_path: &std::path::Path,
        ) -> Result<crate::backup::types::FileChangeSummary, CoreError> {
            todo!()
        }
        async fn list(
            &self,
            _package_id: &str,
        ) -> Result<Vec<crate::backup::types::BackupListEntry>, CoreError> {
            todo!()
        }
        async fn prune(&self, _package_id: &str, _keep: usize) -> Result<u32, CoreError> {
            todo!()
        }
    }

    /// Helper: build an `UpdateOrchestrator` with mock subsystems.
    fn build_orchestrator(
        lock_path: &std::path::Path,
    ) -> Result<
        UpdateOrchestrator<
            MockPackageSource,
            MockLedgerStore,
            MockDownloader,
            MockInstaller,
            MockBackupManager,
        >,
        CoreError,
    > {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        UpdateOrchestrator::new(
            lock_path,
            MockPackageSource,
            MockLedgerStore,
            MockDownloader,
            MockInstaller,
            MockBackupManager,
            std::sync::Arc::new(std::sync::Mutex::new(db)),
            std::env::temp_dir().join("astro-up").join("downloads"),
        )
    }

    // -----------------------------------------------------------------------
    // Cancellation-aware mock implementations
    // -----------------------------------------------------------------------

    /// A downloader that succeeds immediately, returning a cached path.
    struct SuccessDownloader;
    impl crate::traits::Downloader for SuccessDownloader {
        fn download(
            &self,
            _request: &crate::download::DownloadRequest,
            _cancel_token: tokio_util::sync::CancellationToken,
        ) -> impl Future<Output = Result<crate::download::DownloadResult, CoreError>> {
            std::future::ready({
                Ok(crate::download::DownloadResult::Cached {
                    path: std::path::PathBuf::from("/tmp/fake-installer.exe"),
                })
            })
        }
    }

    /// An installer that succeeds immediately.
    struct SuccessInstaller;
    impl crate::traits::Installer for SuccessInstaller {
        fn install(
            &self,
            _request: &crate::install::types::InstallRequest,
        ) -> impl Future<Output = Result<crate::install::types::InstallResult, CoreError>> {
            std::future::ready({ Ok(crate::install::types::InstallResult::Success { path: None }) })
        }
        fn uninstall(
            &self,
            _request: &crate::install::types::UninstallRequest,
        ) -> impl Future<Output = Result<(), CoreError>> {
            std::future::ready({ Ok(()) })
        }
        fn supports(&self, _method: &crate::types::InstallMethod) -> bool {
            true
        }
    }

    /// An installer that reports cancellation.
    struct CancellingInstaller;
    impl crate::traits::Installer for CancellingInstaller {
        fn install(
            &self,
            _request: &crate::install::types::InstallRequest,
        ) -> impl Future<Output = Result<crate::install::types::InstallResult, CoreError>> {
            std::future::ready({ Ok(crate::install::types::InstallResult::Cancelled) })
        }
        fn uninstall(
            &self,
            _request: &crate::install::types::UninstallRequest,
        ) -> impl Future<Output = Result<(), CoreError>> {
            std::future::ready({ Ok(()) })
        }
        fn supports(&self, _method: &crate::types::InstallMethod) -> bool {
            true
        }
    }

    /// Build an orchestrator with subsystems that succeed.
    fn build_success_orchestrator(
        lock_path: &std::path::Path,
    ) -> Result<
        UpdateOrchestrator<
            MockPackageSource,
            MockLedgerStore,
            SuccessDownloader,
            SuccessInstaller,
            MockBackupManager,
        >,
        CoreError,
    > {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        UpdateOrchestrator::new(
            lock_path,
            MockPackageSource,
            MockLedgerStore,
            SuccessDownloader,
            SuccessInstaller,
            MockBackupManager,
            std::sync::Arc::new(std::sync::Mutex::new(db)),
            std::env::temp_dir().join("astro-up").join("downloads"),
        )
    }

    /// Build an orchestrator whose installer always returns Cancelled.
    fn build_cancelling_installer_orchestrator(
        lock_path: &std::path::Path,
    ) -> Result<
        UpdateOrchestrator<
            MockPackageSource,
            MockLedgerStore,
            SuccessDownloader,
            CancellingInstaller,
            MockBackupManager,
        >,
        CoreError,
    > {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        UpdateOrchestrator::new(
            lock_path,
            MockPackageSource,
            MockLedgerStore,
            SuccessDownloader,
            CancellingInstaller,
            MockBackupManager,
            std::sync::Arc::new(std::sync::Mutex::new(db)),
            std::env::temp_dir().join("astro-up").join("downloads"),
        )
    }

    /// Create a minimal PlannedUpdate for testing.
    fn test_planned_update(id: &str) -> crate::engine::planner::PlannedUpdate {
        use crate::catalog::VersionEntry;
        use crate::types::{Category, SoftwareType};

        crate::engine::planner::PlannedUpdate {
            package_id: PackageId::new(id).unwrap(),
            software: crate::types::Software {
                id: PackageId::new(id).unwrap(),
                slug: id.to_string(),
                name: id.to_string(),
                software_type: SoftwareType::Application,
                category: Category::Capture,
                os: vec!["windows".to_string()],
                description: None,
                homepage: None,
                publisher: None,
                icon_url: None,
                license: None,
                license_url: None,
                aliases: vec![],
                tags: vec![],
                notes: None,
                docs_url: None,
                channel: None,
                min_os_version: None,
                manifest_version: None,
                detection: None,
                install: None,
                checkver: None,
                dependencies: None,
                hardware: None,
                backup: None,
                versioning: None,
            },
            current_version: Version::parse("1.0.0"),
            target_version: Version::parse("2.0.0"),
            version_entry: VersionEntry {
                package_id: PackageId::new(id).unwrap(),
                version: "2.0.0".to_string(),
                url: "https://example.com/installer.exe".to_string(),
                sha256: None,
                discovered_at: chrono::Utc::now(),
                release_notes_url: None,
                pre_release: false,
                assets: Vec::new(),
            },
            version_format: crate::engine::version_cmp::VersionFormat::Semver,
            has_backup_config: false,
            dependencies: vec![],
        }
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[test]
    fn orchestrator_new_acquires_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");

        let orch = build_orchestrator(&lock_path).unwrap();
        assert!(lock_path.exists());
        assert_eq!(orch.lock.path(), lock_path);
    }

    #[test]
    fn orchestrator_second_instance_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");

        let _orch = build_orchestrator(&lock_path).unwrap();
        let result = build_orchestrator(&lock_path);
        assert!(
            result.is_err(),
            "second orchestrator should fail to acquire lock"
        );
    }

    #[test]
    fn orchestrator_debug_impl() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");

        let orch = build_orchestrator(&lock_path).unwrap();
        let debug = format!("{orch:?}");
        assert!(debug.contains("UpdateOrchestrator"));
    }

    #[test]
    fn update_request_serde_round_trip() {
        let req = UpdateRequest {
            packages: vec![PackageId::new("nina-app").unwrap()],
            allow_major: false,
            allow_downgrade: false,
            dry_run: true,
            confirmed: false,
            force_reinstall: false,
            quiet: false,
            install_scope: crate::config::InstallScope::default(),
            portable_apps_dir: None,
        };

        let json = serde_json::to_string(&req).unwrap();
        let deserialized: UpdateRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.packages.len(), 1);
        assert!(deserialized.dry_run);
        assert!(!deserialized.confirmed);
    }

    #[test]
    fn history_filter_default() {
        let filter = HistoryFilter::default();
        assert!(filter.package_id.is_none());
        assert!(filter.limit.is_none());
        assert!(filter.operation_type.is_none());
    }

    #[test]
    fn orchestration_result_serde_round_trip() {
        let result = OrchestrationResult {
            succeeded: vec![],
            failed: vec![],
            skipped: vec![],
            duration: Duration::from_secs(42),
        };

        let json = serde_json::to_string(&result).unwrap();
        let deserialized: OrchestrationResult = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.duration, Duration::from_secs(42));
        assert!(deserialized.succeeded.is_empty());
    }

    // -----------------------------------------------------------------------
    // Cancellation tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn execute_single_cancelled_before_start() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");
        let orch = build_success_orchestrator(&lock_path).unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel(); // Cancel immediately

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let on_event: EventCallback = Box::new(move |e| {
            events_clone.lock().unwrap().push(e);
        });

        let planned = test_planned_update("nina-app");
        let result = orch
            .execute_single(
                &planned,
                &on_event,
                &None,
                &cancel,
                true,
                &crate::config::InstallScope::default(),
                &None,
            )
            .await;

        assert_eq!(
            result.status,
            crate::engine::history::OperationStatus::Cancelled,
            "should be cancelled"
        );
        assert!(result.error.is_none());

        // Should have emitted PackageStarted and PackageComplete(cancelled)
        let captured = events.lock().unwrap();
        assert!(
            captured.iter().any(
                |e| matches!(e, Event::PackageComplete { status, .. } if status == "cancelled")
            ),
            "should emit PackageComplete with cancelled status"
        );
    }

    #[tokio::test]
    async fn execute_single_installer_returns_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");
        let orch = build_cancelling_installer_orchestrator(&lock_path).unwrap();

        let cancel = CancellationToken::new();

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let on_event: EventCallback = Box::new(move |e| {
            events_clone.lock().unwrap().push(e);
        });

        let planned = test_planned_update("nina-app");
        let result = orch
            .execute_single(
                &planned,
                &on_event,
                &None,
                &cancel,
                true,
                &crate::config::InstallScope::default(),
                &None,
            )
            .await;

        assert_eq!(
            result.status,
            crate::engine::history::OperationStatus::Cancelled,
            "installer cancellation should propagate"
        );

        let captured = events.lock().unwrap();
        assert!(
            captured.iter().any(
                |e| matches!(e, Event::PackageComplete { status, .. } if status == "cancelled")
            ),
            "should emit PackageComplete with cancelled status from installer"
        );
    }

    #[tokio::test]
    async fn execute_cancels_between_packages() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");
        let orch = build_success_orchestrator(&lock_path).unwrap();

        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let pkg_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pkg_count_clone = pkg_count.clone();

        let on_event: EventCallback = Box::new(move |e| {
            if matches!(&e, Event::PackageComplete { .. }) {
                let count = pkg_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if count == 0 {
                    // Cancel after first package completes
                    cancel_clone.cancel();
                }
            }
            events_clone.lock().unwrap().push(e);
        });

        let plan = crate::engine::planner::UpdatePlan {
            items: vec![
                test_planned_update("pkg-a"),
                test_planned_update("pkg-b"),
                test_planned_update("pkg-c"),
            ],
            skipped: vec![],
            warnings: vec![],
            quiet: true,
            install_scope: crate::config::InstallScope::default(),
            portable_apps_dir: None,
        };

        let result = orch.execute(plan, on_event, None, cancel).await.unwrap();

        // First package should succeed, second should be cancelled (or not started),
        // third should not be processed
        assert!(
            result.succeeded.len() <= 1,
            "at most 1 package should succeed, got {}",
            result.succeeded.len()
        );
        assert!(
            result.succeeded.len() + result.failed.len() <= 2,
            "at most 2 packages should be processed"
        );

        // Verify OrchestrationComplete was emitted
        let captured = events.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|e| matches!(e, Event::OrchestrationComplete { .. })),
            "should emit OrchestrationComplete"
        );
    }

    #[tokio::test]
    async fn execute_empty_plan_completes_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");
        let orch = build_success_orchestrator(&lock_path).unwrap();

        let cancel = CancellationToken::new();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let on_event: EventCallback = Box::new(move |e| {
            events_clone.lock().unwrap().push(e);
        });

        let plan = crate::engine::planner::UpdatePlan {
            items: vec![],
            skipped: vec![],
            warnings: vec![],
            quiet: true,
            install_scope: crate::config::InstallScope::default(),
            portable_apps_dir: None,
        };

        let result = orch.execute(plan, on_event, None, cancel).await.unwrap();

        assert!(result.succeeded.is_empty());
        assert!(result.failed.is_empty());
        assert!(result.skipped.is_empty());

        let captured = events.lock().unwrap();
        assert!(
            captured.iter().any(|e| matches!(
                e,
                Event::OrchestrationComplete {
                    succeeded: 0,
                    failed: 0,
                    skipped: 0
                }
            )),
            "should emit OrchestrationComplete with all zeros"
        );
    }

    #[tokio::test]
    async fn execute_already_cancelled_processes_no_packages() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("orchestration.lock");
        let orch = build_success_orchestrator(&lock_path).unwrap();

        let cancel = CancellationToken::new();
        cancel.cancel(); // Pre-cancel

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let on_event: EventCallback = Box::new(move |e| {
            events_clone.lock().unwrap().push(e);
        });

        let plan = crate::engine::planner::UpdatePlan {
            items: vec![test_planned_update("pkg-a"), test_planned_update("pkg-b")],
            skipped: vec![],
            warnings: vec![],
            quiet: true,
            install_scope: crate::config::InstallScope::default(),
            portable_apps_dir: None,
        };

        let result = orch.execute(plan, on_event, None, cancel).await.unwrap();

        assert!(
            result.succeeded.is_empty(),
            "no packages should succeed when pre-cancelled"
        );
        assert!(
            result.failed.is_empty(),
            "no packages should be processed when pre-cancelled"
        );
    }

    // -----------------------------------------------------------------------
    // Characterisation tests for the `execute_single` pipeline outcomes
    // -----------------------------------------------------------------------

    /// Downloader that records every requested URL and then succeeds.
    struct RecordingDownloader {
        urls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl crate::traits::Downloader for RecordingDownloader {
        fn download(
            &self,
            request: &crate::download::DownloadRequest,
            _cancel_token: tokio_util::sync::CancellationToken,
        ) -> impl Future<Output = Result<crate::download::DownloadResult, CoreError>> {
            self.urls.lock().unwrap().push(request.url.clone());
            std::future::ready(Ok(crate::download::DownloadResult::Cached {
                path: std::path::PathBuf::from("/tmp/fake-installer.exe"),
            }))
        }
    }

    struct FailingDownloader;
    impl crate::traits::Downloader for FailingDownloader {
        fn download(
            &self,
            request: &crate::download::DownloadRequest,
            _cancel_token: tokio_util::sync::CancellationToken,
        ) -> impl Future<Output = Result<crate::download::DownloadResult, CoreError>> {
            std::future::ready(Err(CoreError::DownloadFailed {
                url: request.url.clone(),
                status: 503,
                reason: "unavailable".into(),
            }))
        }
    }

    struct FailingInstaller;
    impl crate::traits::Installer for FailingInstaller {
        fn install(
            &self,
            _request: &crate::install::types::InstallRequest,
        ) -> impl Future<Output = Result<crate::install::types::InstallResult, CoreError>> {
            std::future::ready(Err(CoreError::ElevationRequired))
        }
        fn uninstall(
            &self,
            _request: &crate::install::types::UninstallRequest,
        ) -> impl Future<Output = Result<(), CoreError>> {
            std::future::ready(Ok(()))
        }
        fn supports(&self, _method: &crate::types::InstallMethod) -> bool {
            true
        }
    }

    /// Run `execute_single` on `planned` and return the result with every emitted event.
    /// Preflight checks that find no blocking process and enough disk space, without touching
    /// the system.
    const PREFLIGHT_PASS: Preflight = Preflight {
        process_running: |_| None,
        disk_space: |_| Ok(()),
    };

    async fn run_single<D, I>(
        downloader: D,
        installer: I,
        planned: &crate::engine::planner::PlannedUpdate,
        asset_selector: Option<AssetSelector>,
    ) -> (PackageResult, Vec<Event>)
    where
        D: crate::traits::Downloader + Send + Sync,
        I: crate::traits::Installer + Send + Sync,
    {
        run_single_with(
            &PREFLIGHT_PASS,
            downloader,
            installer,
            planned,
            asset_selector,
        )
        .await
    }

    async fn run_single_with<D, I>(
        preflight: &Preflight,
        downloader: D,
        installer: I,
        planned: &crate::engine::planner::PlannedUpdate,
        asset_selector: Option<AssetSelector>,
    ) -> (PackageResult, Vec<Event>)
    where
        D: crate::traits::Downloader + Send + Sync,
        I: crate::traits::Installer + Send + Sync,
    {
        let dir = tempfile::tempdir().unwrap();
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let orch = UpdateOrchestrator::new(
            &dir.path().join("orchestration.lock"),
            MockPackageSource,
            MockLedgerStore,
            downloader,
            installer,
            MockBackupManager,
            std::sync::Arc::new(std::sync::Mutex::new(db)),
            dir.path().join("downloads"),
        )
        .unwrap();

        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let on_event: EventCallback = Box::new(move |e| {
            events_clone.lock().unwrap().push(e);
        });

        let result = orch
            .execute_single_with(
                preflight,
                planned,
                &on_event,
                &asset_selector,
                &CancellationToken::new(),
                true,
                &crate::config::InstallScope::default(),
                &None,
            )
            .await;
        let captured = events.lock().unwrap().clone();
        (result, captured)
    }

    fn package_complete(events: &[Event]) -> (String, Option<String>) {
        match events.last() {
            Some(Event::PackageComplete { status, error, .. }) => (status.clone(), error.clone()),
            other => panic!("last event should be PackageComplete, got {other:?}"),
        }
    }

    fn two_assets() -> Vec<crate::catalog::types::ReleaseAsset> {
        ["a", "b"]
            .iter()
            .map(|n| crate::catalog::types::ReleaseAsset {
                name: (*n).to_string(),
                url: format!("https://example.com/{n}.exe"),
                size: 1,
            })
            .collect()
    }

    #[tokio::test]
    async fn execute_single_success_emits_started_then_succeeded() {
        let mut planned = test_planned_update("nina-app");
        planned.has_backup_config = true; // no backup section, so only the step count changes
        let urls = std::sync::Arc::default();
        let (result, events) = run_single(
            RecordingDownloader { urls },
            SuccessInstaller,
            &planned,
            None,
        )
        .await;

        assert_eq!(result.status, OperationStatus::Success);
        assert!(result.error.is_none());
        assert!(result.backup_path.is_none());
        assert!(
            matches!(
                events.first(),
                Some(Event::PackageStarted { step_count: 6, .. })
            ),
            "started event carries the 6-step count when a backup is configured"
        );
        assert_eq!(package_complete(&events), ("succeeded".into(), None));
    }

    #[tokio::test]
    async fn execute_single_download_failure_reports_failed() {
        let planned = test_planned_update("nina-app");
        let (result, events) =
            run_single(FailingDownloader, SuccessInstaller, &planned, None).await;

        assert_eq!(result.status, OperationStatus::Failed);
        let error = result.error.expect("failed result carries the error");
        assert!(error.starts_with("download failed: "), "got {error}");
        assert_eq!(package_complete(&events), ("failed".into(), Some(error)));
    }

    #[tokio::test]
    async fn execute_single_install_failure_reports_failed() {
        let planned = test_planned_update("nina-app");
        let (result, events) = run_single(
            RecordingDownloader {
                urls: std::sync::Arc::default(),
            },
            FailingInstaller,
            &planned,
            None,
        )
        .await;

        assert_eq!(result.status, OperationStatus::Failed);
        let error = result.error.expect("failed result carries the error");
        assert!(error.starts_with("install failed: "), "got {error}");
        assert_eq!(package_complete(&events), ("failed".into(), Some(error)));
    }

    #[tokio::test]
    async fn execute_single_empty_url_fails_before_download() {
        let mut planned = test_planned_update("nina-app");
        planned.version_entry.url = String::new();
        let urls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (result, events) = run_single(
            RecordingDownloader { urls: urls.clone() },
            SuccessInstaller,
            &planned,
            None,
        )
        .await;

        assert_eq!(result.status, OperationStatus::Failed);
        assert_eq!(
            result.error.as_deref(),
            Some("no download URL in catalog for nina-app 2.0.0")
        );
        assert_eq!(package_complete(&events).0, "failed");
        assert!(urls.lock().unwrap().is_empty(), "nothing is downloaded");
    }

    #[test]
    fn resolve_download_url_picks_from_assets() {
        // (assets, selector choice, expected URL)
        let single = vec![two_assets().remove(1)];
        let cases: Vec<(Vec<_>, Option<Option<usize>>, &str)> = vec![
            (vec![], None, "https://example.com/installer.exe"),
            (single, None, "https://example.com/b.exe"),
            (two_assets(), None, "https://example.com/a.exe"),
            (two_assets(), Some(Some(1)), "https://example.com/b.exe"),
        ];
        for (assets, choice, expected) in cases {
            let mut planned = test_planned_update("nina-app");
            planned.version_entry.assets = assets;
            let on_event: EventCallback = Box::new(|_| {});
            let run = PackageRun {
                planned: &planned,
                on_event: &on_event,
                preflight: &PREFLIGHT_PASS,
                start: std::time::Instant::now(),
            };
            let selector: Option<AssetSelector> =
                choice.map(|c| Box::new(move |_: &str, _: &[_]| c) as AssetSelector);
            assert_eq!(run.resolve_download_url(&selector).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn execute_single_downloads_the_selected_asset() {
        let mut planned = test_planned_update("nina-app");
        planned.version_entry.assets = two_assets();
        let urls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let selector: AssetSelector = Box::new(|_, _| Some(1));
        let (result, _) = run_single(
            RecordingDownloader { urls: urls.clone() },
            SuccessInstaller,
            &planned,
            Some(selector),
        )
        .await;

        assert_eq!(result.status, OperationStatus::Success);
        assert_eq!(*urls.lock().unwrap(), vec!["https://example.com/b.exe"]);
    }

    #[tokio::test]
    async fn execute_single_blocked_by_running_process_fails_before_download() {
        let planned = test_planned_update("nina-app");
        let preflight = Preflight {
            process_running: |name| {
                assert_eq!(name, "nina-app.exe");
                Some(crate::engine::process::ProcessInfo {
                    name: "nina-app.exe".into(),
                    pid: 42,
                    exe_path: None,
                })
            },
            disk_space: |_| Ok(()),
        };
        let urls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (result, events) = run_single_with(
            &preflight,
            RecordingDownloader { urls: urls.clone() },
            SuccessInstaller,
            &planned,
            None,
        )
        .await;

        assert_eq!(result.status, OperationStatus::Failed);
        assert_eq!(
            result.error.as_deref(),
            Some("process nina-app.exe (PID 42) is running")
        );
        assert!(matches!(
            events.last(),
            Some(Event::ProcessBlocking { pid: 42, .. })
        ));
        assert!(urls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn execute_single_disk_check_failure_fails_before_download() {
        let planned = test_planned_update("nina-app");
        let preflight = Preflight {
            process_running: |_| None,
            disk_space: |_| Err("full".into()),
        };
        let (result, events) = run_single_with(
            &preflight,
            RecordingDownloader {
                urls: std::sync::Arc::default(),
            },
            SuccessInstaller,
            &planned,
            None,
        )
        .await;

        assert_eq!(result.status, OperationStatus::Failed);
        assert_eq!(result.error.as_deref(), Some("disk space check: full"));
        assert_eq!(package_complete(&events).0, "failed");
    }

    #[tokio::test]
    async fn execute_single_declined_asset_selection_fails() {
        let mut planned = test_planned_update("nina-app");
        planned.version_entry.assets = two_assets();
        let selector: AssetSelector = Box::new(|_, _| None);
        let (result, events) = run_single(
            RecordingDownloader {
                urls: std::sync::Arc::default(),
            },
            SuccessInstaller,
            &planned,
            Some(selector),
        )
        .await;

        assert_eq!(result.status, OperationStatus::Failed);
        assert_eq!(
            result.error.as_deref(),
            Some("asset selection cancelled for nina-app")
        );
        assert_eq!(package_complete(&events).0, "failed");
    }
}
