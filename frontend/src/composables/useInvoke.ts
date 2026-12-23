// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

import { useQuery, useMutation, useQueryClient } from "@tanstack/vue-query";
import { invoke } from "@tauri-apps/api/core";
import { useToast } from "primevue/usetoast";
import { useErrorLog } from "../stores/errorLog";
import { logger } from "../utils/logger";
import type { OperationId } from "../types/commands";

function useMutationErrorHandler(operation: string) {
  const toast = useToast();
  const { addEntry } = useErrorLog();
  return (err: unknown) => {
    const message = err instanceof Error
      ? err.message
      : typeof err === "object" && err !== null && "message" in err
        ? String((err as Record<string, unknown>).message)
        : String(err);
    logger.error("useInvoke", `${operation} failed: ${message}`);
    addEntry("error", `${operation} failed`, message);
    toast.add({
      severity: "error",
      summary: `${operation} failed`,
      detail: message,
      life: 5000,
    });
  };
}

function logMutation(operation: string, detail?: string) {
  logger.debug("useInvoke", `mutation: ${operation}${detail ? ` (${detail})` : ""}`);
}

// --- Read queries ---

export function useSoftwareList(filter: () => string) {
  return useQuery({
    queryKey: ["software", filter],
    queryFn: () => invoke<unknown[]>("list_software", { filter: filter() }),
  });
}

export function useVersions(id: () => string) {
  return useQuery({
    queryKey: ["versions", id],
    queryFn: () => invoke<unknown[]>("get_versions", { id: id() }),
    enabled: () => id().length > 0,
  });
}

export function useConfig() {
  return useQuery({
    queryKey: ["config"],
    queryFn: () => invoke<Record<string, unknown>>("get_config"),
  });
}

export function useSyncCatalog() {
  const queryClient = useQueryClient();
  const onError = useMutationErrorHandler("Catalog sync");
  return useMutation({
    mutationFn: () => { logMutation("sync_catalog"); return invoke<string>("sync_catalog"); },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["software"] });
      queryClient.invalidateQueries({ queryKey: ["updates"] });
    },
    onError,
  });
}

// --- Mutations ---

export function useSaveConfig() {
  const queryClient = useQueryClient();
  const onError = useMutationErrorHandler("Save config");
  return useMutation({
    mutationFn: (config: Record<string, unknown>) =>
      invoke("save_config", { config }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["config"] });
    },
    onError,
  });
}

export function useInstallSoftware() {
  const queryClient = useQueryClient();
  const onError = useMutationErrorHandler("Install");
  return useMutation({
    mutationFn: (id: string) => { logMutation("install_software", id); return invoke<OperationId>("install_software", { id }); },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["software"] });
      queryClient.invalidateQueries({ queryKey: ["activity"] });
    },
    onError,
  });
}

export function useReinstallSoftware() {
  const queryClient = useQueryClient();
  const onError = useMutationErrorHandler("Reinstall");
  return useMutation({
    mutationFn: (id: string) => { logMutation("reinstall_software", id); return invoke<OperationId>("reinstall_software", { id }); },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["software"] });
      queryClient.invalidateQueries({ queryKey: ["activity"] });
    },
    onError,
  });
}

export function useUpdateSoftware() {
  const queryClient = useQueryClient();
  const onError = useMutationErrorHandler("Update");
  return useMutation({
    mutationFn: (id: string) => { logMutation("update_software", id); return invoke<OperationId>("update_software", { id }); },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["software"] });
      queryClient.invalidateQueries({ queryKey: ["updates"] });
      queryClient.invalidateQueries({ queryKey: ["activity"] });
    },
    onError,
  });
}

export function useScanInstalled() {
  const queryClient = useQueryClient();
  const onError = useMutationErrorHandler("Scan installed");
  return useMutation({
    mutationFn: () => { logMutation("scan_installed"); return invoke<unknown>("scan_installed"); },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["software"] });
      queryClient.invalidateQueries({ queryKey: ["last-scan"] });
    },
    onError,
  });
}

export function useLastScan() {
  return useQuery({
    queryKey: ["last-scan"],
    queryFn: () => invoke<{ last_scan_at: string | null }>("get_last_scan"),
    retry: false,
  });
}

export function useCreateBackup() {
  const onError = useMutationErrorHandler("Create backup");
  return useMutation({
    mutationFn: (paths: string[]) =>
      invoke<OperationId>("create_backup", { paths }),
    onError,
  });
}

export function useCancelOperation() {
  const onError = useMutationErrorHandler("Cancel operation");
  return useMutation({
    mutationFn: (operationId: string) =>
      invoke("cancel_operation", { operationId }),
    onError,
  });
}
