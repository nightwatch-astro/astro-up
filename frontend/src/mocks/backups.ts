// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

import type { BackupListEntry } from "../types/backup";

export const mockBackups: BackupListEntry[] = [
  { archive_path: "backups/nina-3.1.2-20260402.zip", package_id: "nina", version: "3.1.2", created_at: "2026-04-02T12:30:00Z", file_count: 12, total_size: 2516582 },
  { archive_path: "backups/phd2-2.6.13-20260401.zip", package_id: "phd2", version: "2.6.13", created_at: "2026-04-01T10:00:00Z", file_count: 3, total_size: 49152 },
  { archive_path: "backups/nina-3.1.1-20260320.zip", package_id: "nina", version: "3.1.1", created_at: "2026-03-20T09:15:00Z", file_count: 11, total_size: 2202009 },
  { archive_path: "backups/ascom-6.6-20260315.zip", package_id: "ascom", version: "6.6", created_at: "2026-03-15T14:20:00Z", file_count: 1, total_size: 348160 },
  { archive_path: "backups/nina-3.1.0-20260228.zip", package_id: "nina", version: "3.1.0", created_at: "2026-02-28T08:00:00Z", file_count: 10, total_size: 1992294 },
];
