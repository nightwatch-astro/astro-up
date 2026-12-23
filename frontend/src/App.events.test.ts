// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

// Characterisation of how App.vue maps core events to the operations dock, toasts and error log.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { mount } from "@vue/test-utils";
import PrimeVue from "primevue/config";
import { VueQueryPlugin, QueryClient } from "@tanstack/vue-query";
import router from "./router";
import App from "./App.vue";
import { useOperations } from "./composables/useOperations";
import { useUpdateQueue } from "./composables/useUpdateQueue";
import { useErrorLog } from "./stores/errorLog";
import type { CoreEvent } from "./types/commands";

const toastAdd = vi.fn();
let emitCoreEvent: (event: CoreEvent) => void = () => {};

vi.mock("primevue/usetoast", () => ({ useToast: () => ({ add: toastAdd }) }));

vi.mock("./composables/useCoreEvents", () => ({
  useCoreEvents: (callback: (event: CoreEvent) => void) => {
    emitCoreEvent = callback;
    return { listening: { value: true } };
  },
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}));

// Never resolves, so a queue started with enqueue() stays active.
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn((cmd: string) =>
    cmd === "update_software" ? new Promise(() => {}) : Promise.resolve([]),
  ),
}));

Object.defineProperty(window, "matchMedia", {
  writable: true,
  value: vi.fn().mockImplementation((query: string) => ({
    matches: false,
    media: query,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
  })),
});

function mountApp() {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return mount(App, {
    global: { plugins: [PrimeVue, router, [VueQueryPlugin, { queryClient }]] },
  });
}

const ops = useOperations();
const stepMessages = () => ops.operation.value?.steps.map((s) => s.message) ?? [];

describe("App core-event handling", () => {
  beforeEach(() => {
    toastAdd.mockClear();
    ops.dismissOperation();
    mountApp();
  });

  it("maps progress events to operation progress and steps", () => {
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "download_progress", data: { id: "nina", progress: 0.42, bytes_downloaded: 1, total_bytes: 2, speed: 1, elapsed: { secs: 1, nanos: 0 }, estimated_remaining: null } });
    expect(ops.operation.value?.progress).toBe(42);
    emitCoreEvent({ type: "scan_progress", data: { progress: 7, current_id: "phd2" } });
    expect(ops.operation.value?.progress).toBe(7);
    emitCoreEvent({ type: "backup_progress", data: { id: "nina", files_processed: 1, total_files: 4 } });
    expect(ops.operation.value?.progress).toBe(25);
    expect(stepMessages()).toEqual(["Downloading: 42%", "Scanning: phd2", "Backing up: 1/4"]);
  });

  it("records lifecycle events as steps", () => {
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "download_started", data: { id: "nina", url: "u" } });
    emitCoreEvent({ type: "download_complete", data: { id: "nina" } });
    emitCoreEvent({ type: "install_started", data: { id: "nina" } });
    emitCoreEvent({ type: "backup_complete", data: { id: "nina" } });
    emitCoreEvent({ type: "package_started", data: { package_id: "nina", step_count: 5 } });
    expect(stepMessages()).toEqual([
      "Download started",
      "Download complete",
      "install_started",
      "backup_complete",
      "Package: nina",
    ]);
  });

  it("completes a successful package and reports its download path", () => {
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "package_complete", data: { package_id: "nina", status: "succeeded", download_path: "C:/dl" } });
    expect(ops.operation.value?.status).toBe("complete");
    expect(stepMessages()).toContain("Downloaded to: C:/dl");
  });

  it("fails the operation when a package fails", () => {
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "package_complete", data: { package_id: "nina", status: "failed", error: "boom" } });
    expect(ops.operation.value?.status).toBe("failed");
    expect(stepMessages()).toContain("nina: boom");
  });

  it("only completes the operation on scan_complete when it is a scan", () => {
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "scan_complete", data: { total_found: 1 } });
    expect(ops.operation.value?.status).toBe("running");
    ops.dismissOperation();
    ops.startOperation("scan", "Scanning");
    emitCoreEvent({ type: "scan_complete", data: { total_found: 1 } });
    expect(ops.operation.value?.status).toBe("complete");
  });

  it("ignores background scan_started", () => {
    emitCoreEvent({ type: "scan_started", data: {} });
    expect(ops.operation.value).toBeNull();
  });

  it("closes a still-running operation when orchestration completes", () => {
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "orchestration_complete", data: { succeeded: 1, failed: 2, skipped: 0 } });
    expect(ops.operation.value?.status).toBe("failed");
    expect(stepMessages()).toEqual(["Done: 1 succeeded, 2 failed", "2 package(s) failed"]);

    ops.dismissOperation();
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "orchestration_complete", data: { succeeded: 1, failed: 0, skipped: 0 } });
    expect(ops.operation.value?.status).toBe("complete");
  });

  it("toasts and logs error events and fails the operation", () => {
    const { entries } = useErrorLog();
    const before = entries.value.length;
    ops.startOperation("nina", "Updating NINA");
    emitCoreEvent({ type: "install_failed", data: { id: "nina", error: "disk full" } });
    expect(ops.operation.value?.status).toBe("failed");
    expect(entries.value.length).toBe(before + 1);
    expect(toastAdd).toHaveBeenCalledWith({ severity: "error", summary: "Error: nina", detail: "disk full", life: 5000 });
  });

  it("asks to close a blocking process outside queue mode", () => {
    emitCoreEvent({ type: "process_blocking", data: { package_id: "nina", process_name: "NINA.exe", pid: 42 } });
    expect(toastAdd).toHaveBeenCalledWith({
      severity: "error",
      summary: "Application is running",
      detail: "Please close NINA.exe (PID 42) before installing or updating nina.",
      life: 10000,
    });
  });

  // Queue state is a module singleton that never resets, so these run last.
  it("skips a blocked package and labels the next one in queue mode", () => {
    void useUpdateQueue().enqueue([{ id: "nina", name: "NINA" }]);
    emitCoreEvent({ type: "package_started", data: { package_id: "nina", step_count: 5 } });
    expect(ops.operation.value?.label).toBe("Updating NINA");

    emitCoreEvent({ type: "process_blocking", data: { package_id: "nina", process_name: "NINA.exe", pid: 42 } });
    expect(toastAdd).toHaveBeenCalledWith({
      severity: "warn",
      summary: "Skipped nina",
      detail: "NINA.exe is running (PID 42)",
      life: 5000,
    });
  });
});
