<script setup lang="ts">
import { computed, onErrorCaptured, onMounted, onUnmounted, ref } from "vue";
import { logger, onLog } from "./utils/logger";
import Toast from "primevue/toast";
import { useToast } from "primevue/usetoast";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useCoreEvents } from "./composables/useCoreEvents";
import { useTheme } from "./composables/useTheme";
import { useKeyboard } from "./composables/useKeyboard";
import { useOperations } from "./composables/useOperations";
import { useErrorLog } from "./stores/errorLog";
import { useConfig } from "./composables/useInvoke";
import AppSidebar from "./components/layout/AppSidebar.vue";
import AppStatusBar from "./components/layout/AppStatusBar.vue";
import OperationsDock from "./components/layout/OperationsDock.vue";
import LogPanel from "./components/layout/LogPanel.vue";
import AssetSelectionDialog from "./components/shared/AssetSelectionDialog.vue";
import { useUpdateQueue } from "./composables/useUpdateQueue";
import type { CoreEvent } from "./types/commands";
import type { AppConfig } from "./types/config";

const toast = useToast();
const { addEntry } = useErrorLog();

// Load config for notification gating
const { data: configData } = useConfig();
const appConfig = computed(() => configData.value as AppConfig | undefined);

/** Convert config display_duration (seconds, 0 = sticky) to PrimeVue life (ms, 0 = sticky). */
function toastLife(fallbackMs = 5000): number {
  const seconds = appConfig.value?.notifications?.display_duration;
  if (seconds === undefined) return fallbackMs;
  return seconds === 0 ? 0 : seconds * 1000;
}

// Global error boundary — rate-limited toasts (max 3 per 5 seconds)
let errorToastCount = 0;
let errorToastResetTimer: ReturnType<typeof setTimeout> | null = null;

onErrorCaptured((err, instance, info) => {
  const message = err instanceof Error ? err.message : String(err);
  const component = instance?.$options?.name ?? "unknown";
  addEntry("error", `Component error in ${component}`, `${message} (${info})`);
  logger.error("vue:error-boundary", `${component}: ${message} (${info})`);

  errorToastCount++;
  if (errorToastCount <= 3 && appConfig.value?.notifications?.show_errors !== false) {
    toast.add({
      severity: "error",
      summary: "Unexpected error",
      detail: message,
      life: toastLife(),
    });
  }
  if (!errorToastResetTimer) {
    errorToastResetTimer = setTimeout(() => {
      errorToastCount = 0;
      errorToastResetTimer = null;
    }, 5000);
  }

  return false; // prevent propagation
});
const { operation, updateProgress, completeOperation, failOperation, addStep, startOperation, isRunning } = useOperations();
const { isActive: queueActive, markCurrentComplete, markCurrentFailed, markCurrentBlocked, currentItem } = useUpdateQueue();
const logVisible = ref(false);
const logPanel = ref<InstanceType<typeof LogPanel> | null>(null);

useKeyboard({
  onToggleLog: () => { logVisible.value = !logVisible.value; },
  onEscape: () => { logVisible.value = false; },
  onFocusSearch: () => {
    const searchInput = document.querySelector<HTMLInputElement>(".app-main input[type='text'], .app-main .p-inputtext");
    searchInput?.focus();
  },
});

const updateVersion = ref<string | null>(null);
let unlistenUpdate: UnlistenFn | null = null;
let unlistenBackendLog: UnlistenFn | null = null;

// Wire frontend logger to LogPanel
const unlistenLogger = onLog((entry) => {
  logPanel.value?.addEntry(entry);
});

// Forward backend tracing logs to the log panel
async function setupBackendLogListener() {
  try {
    unlistenBackendLog = await listen<{
      timestamp: string;
      level: string;
      target: string;
      message: string;
    }>("backend-log", (event) => {
      logPanel.value?.addEntry({
        timestamp: event.payload.timestamp,
        level: event.payload.level as "error" | "warn" | "info" | "debug" | "trace",
      target: event.payload.target,
      message: event.payload.message,
    });
  });
  } catch {
    // Not running inside Tauri
  }
}

type EventOf<T extends CoreEvent["type"]> = Extract<CoreEvent, { type: T }>;

// High-frequency progress events are shown in the operations dock, not the log panel.
const PROGRESS_EVENT_TYPES: ReadonlySet<CoreEvent["type"]> = new Set([
  "download_progress",
  "scan_progress",
  "backup_progress",
]);

function logCoreEvent(event: CoreEvent) {
  if (PROGRESS_EVENT_TYPES.has(event.type)) return;
  logPanel.value?.addEntry({
    timestamp: new Date().toISOString(),
    level: event.type.includes("error") || event.type.includes("failed") ? "error" : "info",
    target: "core",
    message: `[${event.type}] ${JSON.stringify(event.data)}`,
  });
}

function handlePackageStarted(data: EventOf<"package_started">["data"]) {
  // User-initiated operations already call startOperation() in their view components.
  // Only update the label here for queue mode (where the active package changes).
  if (queueActive.value) {
    const item = currentItem.value;
    const label = item ? `Updating ${item.packageName}` : `Updating ${data.package_id}`;
    startOperation(data.package_id, label);
  } else {
    addStep("info", `Package: ${data.package_id}`);
  }
}

function handleProcessBlocking(data: EventOf<"process_blocking">["data"]) {
  if (queueActive.value) {
    markCurrentBlocked(data.process_name, data.pid);
    if (appConfig.value?.notifications?.show_warnings !== false) {
      toast.add({
        severity: "warn",
        summary: `Skipped ${data.package_id}`,
        detail: `${data.process_name} is running (PID ${data.pid})`,
        life: toastLife(),
      });
    }
  } else if (appConfig.value?.notifications?.show_errors !== false) {
    toast.add({
      severity: "error",
      summary: "Application is running",
      detail: `Please close ${data.process_name} (PID ${data.pid}) before installing or updating ${data.package_id}.`,
      life: toastLife(10000),
    });
  }
}

function handlePackageComplete(data: EventOf<"package_complete">["data"]) {
  if (data.status === "failed") {
    const reason = data.error ?? "unknown error";
    if (queueActive.value) markCurrentFailed(reason);
    failOperation(`${data.package_id}: ${reason}`);
    return;
  }
  if (queueActive.value) markCurrentComplete();
  if (data.download_path) {
    addStep("info", `Downloaded to: ${data.download_path}`);
  }
  completeOperation();
}

function handleOrchestrationComplete(data: EventOf<"orchestration_complete">["data"]) {
  if (queueActive.value) return;
  addStep("info", `Done: ${data.succeeded} succeeded, ${data.failed} failed`);
  // Safety: ensure operation is marked complete even if package_complete was missed
  if (!isRunning.value) return;
  if (data.failed > 0) {
    failOperation(`${data.failed} package(s) failed`);
  } else {
    completeOperation();
  }
}

// Error handling -> toasts + error log (FR-028)
function handleFailureEvent(event: EventOf<"error" | "install_failed">) {
  const detail = "error" in event.data ? event.data.error : "Unknown error";
  failOperation(detail);
  addEntry("error", `Operation failed: ${event.data.id}`, detail);
  if (appConfig.value?.notifications?.show_errors !== false) {
    toast.add({
      severity: "error",
      summary: `Error: ${event.data.id}`,
      detail,
      life: toastLife(),
    });
  }
}

// Map events to operations progress
function applyCoreEvent(event: CoreEvent) {
  switch (event.type) {
    case "download_progress": {
      const pct = Math.round(event.data.progress * 100);
      updateProgress(pct, `Downloading: ${pct}%`);
      break;
    }
    case "scan_progress":
      updateProgress(event.data.progress, `Scanning: ${event.data.current_id}`);
      break;
    case "backup_progress": {
      const pct = Math.round((event.data.files_processed / event.data.total_files) * 100);
      updateProgress(pct, `Backing up: ${event.data.files_processed}/${event.data.total_files}`);
      break;
    }
    case "package_started":
      handlePackageStarted(event.data);
      break;
    case "download_started":
      addStep("info", "Download started");
      break;
    case "download_complete":
      addStep("info", "Download complete");
      break;
    case "process_blocking":
      handleProcessBlocking(event.data);
      break;
    case "scan_started":
      // Only log — do NOT create an operation for background auto-scans.
      // User-initiated scans already call startOperation() in InstalledView/DashboardView
      // before triggering the mutation, so they're tracked correctly.
      // Creating an operation here for scheduler-triggered scans would block
      // user actions with "An operation is already in progress" (#1023).
      logger.debug("core-events", "scan_started (background)");
      break;
    case "scan_complete":
      // Only complete if the active operation is a scan — don't kill installs
      if (operation.value?.id === "scan") completeOperation();
      break;
    case "backup_started":
    case "restore_started":
    case "install_started":
    case "backup_complete":
    case "restore_complete":
    case "install_complete":
      addStep("info", `${event.type}`);
      break;
    case "package_complete":
      handlePackageComplete(event.data);
      break;
    case "orchestration_complete":
      handleOrchestrationComplete(event.data);
      break;
    case "error":
    case "install_failed":
      handleFailureEvent(event);
      break;
  }
}

// Wire core events to operations dock, log panel, and error toasts (T036/T037)
useCoreEvents((event: CoreEvent) => {
  logCoreEvent(event);
  applyCoreEvent(event);
});

// Listen for self-update availability
async function setupUpdateListener() {
  try {
    unlistenUpdate = await listen<{ version: string; body: string | null }>(
    "update-available",
    (event) => {
      updateVersion.value = event.payload.version;
      if (
        appConfig.value?.ui?.auto_notify_updates !== false
        && appConfig.value?.notifications?.show_update_available !== false
      ) {
        toast.add({
          severity: "info",
          summary: `Update available: v${event.payload.version}`,
          detail: "Go to Settings → About to view release notes and install.",
          life: 0,
          closable: true,
          group: "update",
        });
      }
    },
  );
  } catch {
    // Not running inside Tauri
  }
}

async function installUpdate() {
  try {
    const { check } = await import("@tauri-apps/plugin-updater");
    const update = await check();
    if (update) {
      toast.add({
        severity: "info",
        summary: "Downloading update...",
        life: toastLife(3000),
      });
      await update.downloadAndInstall();
    }
  } catch (e) {
    const msg = e instanceof Error ? e.message : String(e);
    addEntry("error", "Update failed", msg);
    if (appConfig.value?.notifications?.show_errors !== false) {
      toast.add({
        severity: "error",
        summary: "Update failed",
        detail: msg,
        life: toastLife(),
      });
    }
  }
}

function dismissUpdate() {
  updateVersion.value = null;
}

const { init: initTheme } = useTheme();

onMounted(() => {
  initTheme();
  setupUpdateListener();
  setupBackendLogListener();
});

onUnmounted(() => {
  if (unlistenUpdate) unlistenUpdate();
  if (unlistenBackendLog) unlistenBackendLog();
  unlistenLogger();
});
</script>

<template>
  <Toast position="bottom-right" />
  <AssetSelectionDialog />

  <!-- Update notification banner -->
  <div
    v-if="updateVersion"
    class="update-banner"
  >
    <span>Update available: v{{ updateVersion }}</span>
    <div class="update-actions">
      <button
        class="update-btn update-btn-primary"
        @click="installUpdate"
      >
        Install
      </button>
      <button
        class="update-btn update-btn-secondary"
        @click="dismissUpdate"
      >
        Dismiss
      </button>
    </div>
  </div>

  <!-- App layout: sidebar + main + status bar -->
  <div class="app-layout">
    <AppSidebar />

    <div class="app-content">
      <div class="app-main">
        <router-view />
      </div>
      <OperationsDock />
      <LogPanel
        ref="logPanel"
        :visible="logVisible"
        @close="logVisible = false"
      />
      <AppStatusBar @toggle-log="logVisible = !logVisible" />
    </div>
  </div>
</template>

<style>
.app-layout {
  display: flex;
  width: 100%;
  height: 100%;
}

.app-content {
  flex: 1;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  min-width: 0;
}

.app-main {
  flex: 1;
  overflow-y: auto;
}

.update-banner {
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  z-index: 50;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  background: var(--p-primary-500);
  padding: 8px 16px;
  color: var(--p-surface-0);
  font-size: 14px;
}

.update-actions {
  display: flex;
  gap: 8px;
}

.update-btn {
  padding: 4px 12px;
  border-radius: 6px;
  font-size: 13px;
  font-weight: 500;
  cursor: pointer;
  border: none;
}

.update-btn-primary {
  background: var(--p-surface-0);
  color: var(--p-primary-500);
}

.update-btn-secondary {
  background: transparent;
  border: 1px solid var(--p-surface-0);
  color: var(--p-surface-0);
}
</style>
