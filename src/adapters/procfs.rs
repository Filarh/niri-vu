//! Process lookups through /proc, to map audio streams to the processes that own windows.

use std::collections::HashSet;
use std::fs;

fn read_status_field(pid: u32, field: &str) -> Option<String> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))
        .map(|value| value.trim().to_owned())
}

pub fn parent_pid(pid: u32) -> Option<u32> {
    read_status_field(pid, "PPid")?.parse().ok()
}

/// Whether the process looks like it runs `binary`, by its executable or its (truncated) name.
fn process_matches(pid: u32, binary: &str) -> bool {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok();
    if exe.is_some_and(|exe| exe.file_name().is_some_and(|name| name == binary)) {
        return true;
    }
    let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
        return false;
    };
    // comm is truncated to 15 bytes.
    let comm = comm.trim_end_matches('\n');
    !comm.is_empty() && binary.as_bytes().starts_with(comm.as_bytes())
}

/// Translates the pid a sandboxed process reports about itself (for example inside bubblewrap,
/// which WebKitGTK and Flatpak use) into the pids in our namespace that it may be.
pub fn resolve_namespaced_pid(pid: u32, binary: Option<&str>) -> Vec<u32> {
    let Some(binary) = binary.and_then(|b| b.rsplit('/').next()) else {
        return vec![pid];
    };
    if process_matches(pid, binary) {
        return vec![pid];
    }

    let Ok(entries) = fs::read_dir("/proc") else {
        return vec![pid];
    };
    let candidates: HashSet<u32> = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&candidate: &u32| {
            // NSpid lists the pid in every nested namespace, outermost first.
            read_status_field(candidate, "NSpid").is_some_and(|nspid| {
                let pids: Vec<&str> = nspid.split_whitespace().collect();
                pids.len() > 1 && pids.last().and_then(|p| p.parse().ok()) == Some(pid)
            })
        })
        .filter(|&candidate| process_matches(candidate, binary))
        .collect();

    // Several sandboxes may reuse the same inner pid; the caller decides whether they agree.
    if candidates.is_empty() {
        vec![pid]
    } else {
        candidates.into_iter().collect()
    }
}
