// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

export interface BackupListEntry {
  archive_path: string;
  package_id: string;
  version: string;
  created_at: string;
  file_count: number;
  total_size: number;
}
