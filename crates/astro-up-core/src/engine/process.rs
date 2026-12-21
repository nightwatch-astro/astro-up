// Copyright (C) 2024-2026 Sjors Robroek
// SPDX-License-Identifier: AGPL-3.0-only

//! Running-process detection via sysinfo.

use std::path::{Path, PathBuf};

use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};

/// Information about a running process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Process name (e.g. `NINA.exe`).
    pub name: String,
    /// Operating-system process identifier.
    pub pid: u32,
    /// Full path to the executable, if available.
    pub exe_path: Option<PathBuf>,
}

/// Check whether a process with the given name is currently running.
///
/// Returns the first match using **case-insensitive** comparison.
/// Only refreshes the process list — no CPU/memory/disk overhead.
pub fn check_process_running(process_name: &str) -> Option<ProcessInfo> {
    let sys = refreshed_system();
    find_processes(&sys, process_name).into_iter().next()
}

/// Return *all* running processes whose name matches (case-insensitive).
pub fn check_processes_running(process_name: &str) -> Vec<ProcessInfo> {
    let sys = refreshed_system();
    find_processes(&sys, process_name)
}

/// Build a [`System`] with only the process list refreshed (minimal overhead).
fn refreshed_system() -> System {
    let mut sys = System::new_with_specifics(
        RefreshKind::nothing()
            .with_processes(ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet)),
    );
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    sys
}

/// Scan all processes for case-insensitive name matches.
///
/// Checks both `p.name()` (kernel comm field) and the exe path filename.
/// On Linux the comm field is truncated to 15 characters, so long binary
/// names only match via the exe path fallback.
fn find_processes(sys: &System, name: &str) -> Vec<ProcessInfo> {
    sys.processes()
        .values()
        .filter(|p| process_matches(&p.name().to_string_lossy(), p.exe(), name))
        .map(|p| ProcessInfo {
            name: p.name().to_string_lossy().into_owned(),
            pid: p.pid().as_u32(),
            exe_path: p.exe().map(PathBuf::from),
        })
        .collect()
}

/// Whether a process called `proc_name` with executable `exe` is the one the
/// caller asked for. Both comparisons ignore ASCII case. The exe filename is a
/// fallback for Linux, where the kernel truncates the comm name to 15 characters.
fn process_matches(proc_name: &str, exe: Option<&Path>, wanted: &str) -> bool {
    proc_name.eq_ignore_ascii_case(wanted)
        || exe
            .and_then(Path::file_name)
            .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(wanted))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn process_info_fields() {
        let info = ProcessInfo {
            name: "test.exe".to_string(),
            pid: 42,
            exe_path: Some(PathBuf::from("/usr/bin/test")),
        };
        assert_eq!(info.name, "test.exe");
        assert_eq!(info.pid, 42);
        assert_eq!(info.exe_path, Some(PathBuf::from("/usr/bin/test")));
    }

    #[test]
    fn process_info_without_exe_path() {
        let info = ProcessInfo {
            name: "daemon".to_string(),
            pid: 1,
            exe_path: None,
        };
        assert!(info.exe_path.is_none());
    }

    #[test]
    fn process_matches_by_name_or_exe_filename() {
        let exe = Some(Path::new("/opt/astro/NINA-Long-Binary-Name.exe"));
        // (comm name, exe, wanted, expected)
        let cases: [(&str, Option<&Path>, &str, bool); 7] = [
            ("NINA.exe", None, "NINA.exe", true),
            ("NINA.exe", None, "nina.EXE", true),
            // Linux truncates comm to 15 characters; the exe filename still matches.
            ("NINA-Long-Bina", exe, "nina-long-binary-name.exe", true),
            // The truncated comm alone is not the full name.
            ("NINA-Long-Bina", None, "NINA-Long-Binary-Name.exe", false),
            ("other", exe, "NINA.exe", false),
            ("other", None, "NINA.exe", false),
            ("", None, "", true),
        ];
        for (name, exe, wanted, expected) in cases {
            assert_eq!(
                process_matches(name, exe, wanted),
                expected,
                "name={name:?} exe={exe:?} wanted={wanted:?}"
            );
        }
    }

    #[test]
    fn finds_current_process() {
        // The test runner itself should be discoverable.
        // The binary is named something like `astro_up_core-<hash>` but we
        // cannot predict the exact name.  Instead, look up by our own PID
        // to verify the machinery works end-to-end.
        let own_pid = std::process::id();
        let sys = refreshed_system();
        let proc = sys.process(sysinfo::Pid::from_u32(own_pid));
        assert!(proc.is_some(), "own process should be visible via sysinfo");

        // Match by name on the same snapshot. Case-insensitivity is covered by
        // the `process_matches` table, so one scan is enough here.
        let own_name = proc.unwrap().name().to_string_lossy().to_string();
        let matches = find_processes(&sys, &own_name);
        assert!(
            matches.iter().any(|p| p.pid == own_pid),
            "should find own process by name"
        );
    }
}
