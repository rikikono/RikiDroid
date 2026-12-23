//! Host and process memory measurement.

use anyhow::{Context, ensure};
use std::collections::HashSet;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_TIMEOUT};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};

pub struct ProcMem {
    pub private_ws: u64,
    pub private_bytes: u64,
} // bytes

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this guard and closed only here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Memory of `pid` and all of its descendants.
pub fn tree(pid: u32) -> anyhow::Result<ProcMem> {
    let (created, root) = read_one(pid)?;
    let kids = descendants(pid, created, &parent_links()?, |child| read_one(child).ok());
    Ok(ProcMem {
        private_ws: root.private_ws + kids.private_ws,
        private_bytes: root.private_bytes + kids.private_bytes,
    })
}

pub fn available_mb() -> u64 {
    memory_status().ullAvailPhys >> 20
}

pub fn total_mb() -> u64 {
    memory_status().ullTotalPhys >> 20
}

/// All zero if the call fails, so callers see no free memory.
fn memory_status() -> MEMORYSTATUSEX {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a valid, correctly sized out structure.
    let _ = unsafe { GlobalMemoryStatusEx(&mut status) };
    status
}

/// One process without children, plus its creation time.
fn read_one(pid: u32) -> anyhow::Result<(u64, ProcMem)> {
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    // SAFETY: plain FFI call, the returned handle goes straight into the guard.
    let process = Handle(
        unsafe { OpenProcess(access, false, pid) }
            .with_context(|| format!("Không mở được tiến trình {pid}"))?,
    );

    // An exited process can still be opened while someone holds a handle to it.
    // SAFETY: the handle is valid and has SYNCHRONIZE access.
    let state = unsafe { WaitForSingleObject(process.0, 0) };
    ensure!(state == WAIT_TIMEOUT, "Tiến trình {pid} đã thoát");

    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: valid handle and four valid out pointers.
    unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) }
        .with_context(|| format!("Không đọc được giờ tạo của tiến trình {pid}"))?;
    let created = u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime);

    let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
    let query = |counters: &mut PROCESS_MEMORY_COUNTERS_EX2, size: usize| {
        // SAFETY: EX is a prefix of EX2, so the buffer holds at least `size` bytes.
        unsafe {
            K32GetProcessMemoryInfo(process.0, (&raw mut *counters).cast(), size as u32).as_bool()
        }
    };
    let private_ws = if query(&mut counters, size_of::<PROCESS_MEMORY_COUNTERS_EX2>()) {
        counters.PrivateWorkingSetSize
    } else {
        // Before Windows 10 22H2: the whole working set is the closest number.
        ensure!(
            query(&mut counters, size_of::<PROCESS_MEMORY_COUNTERS_EX>()),
            "Không đọc được bộ nhớ của tiến trình {pid}"
        );
        0
    };
    let private_ws = private_or_whole(private_ws, counters.WorkingSetSize);
    let mem = ProcMem {
        private_ws: private_ws as u64,
        private_bytes: counters.PrivateUsage as u64,
    };
    Ok((created, mem))
}

/// Some systems accept the EX2 query but leave the private working set at zero.
fn private_or_whole(private: usize, whole: usize) -> usize {
    if private > 0 { private } else { whole }
}

/// (pid, parent pid) of every running process.
fn parent_links() -> anyhow::Result<Vec<(u32, u32)>> {
    // SAFETY: plain FFI call, the returned handle goes straight into the guard.
    let snapshot = Handle(
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .context("Không lấy được danh sách tiến trình")?,
    );
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut links = Vec::new();
    // SAFETY: valid snapshot handle and a correctly sized entry.
    let mut next = unsafe { Process32FirstW(snapshot.0, &mut entry) };
    while next.is_ok() {
        links.push((entry.th32ProcessID, entry.th32ParentProcessID));
        // SAFETY: as above.
        next = unsafe { Process32NextW(snapshot.0, &mut entry) };
    }
    Ok(links)
}

/// Sum of the descendants of `root`. `links` are (pid, parent pid) pairs.
/// A "child" created before its parent means the parent pid was reused.
fn descendants(
    root: u32,
    root_created: u64,
    links: &[(u32, u32)],
    mut read: impl FnMut(u32) -> Option<(u64, ProcMem)>,
) -> ProcMem {
    let mut sum = ProcMem {
        private_ws: 0,
        private_bytes: 0,
    };
    let mut seen = HashSet::from([root]);
    let mut stack = vec![(root, root_created)];
    while let Some((parent, parent_created)) = stack.pop() {
        for &(pid, ppid) in links {
            if ppid != parent || seen.contains(&pid) {
                continue;
            }
            let Some((created, mem)) = read(pid) else {
                continue;
            };
            if created >= parent_created {
                seen.insert(pid);
                stack.push((pid, created));
                sum.private_ws += mem.private_ws;
                sum.private_bytes += mem.private_bytes;
            }
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Kills the spawned process and its children, also when an assertion fails.
    struct Spawned(Child);

    impl Drop for Spawned {
        fn drop(&mut self) {
            if let Ok(None) = self.0.try_wait() {
                let _ = Command::new("taskkill")
                    .args(["/T", "/F", "/PID", &self.0.id().to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn(args: &[&str]) -> Spawned {
        Spawned(
            Command::new("cmd")
                .args(args)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    #[test]
    fn counts_child_processes() {
        let child = spawn(&["/c", "ping -n 5 127.0.0.1"]);
        let pid = child.0.id();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let only_parent = read_one(pid).unwrap().1.private_bytes;
            let all = tree(pid).unwrap();
            assert!(all.private_ws > 0);
            // A margin, so that the parent growing between the readings is not enough.
            if all.private_bytes >= only_parent + (512 << 10) {
                break;
            }
            assert!(Instant::now() < deadline, "child process never counted");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn dead_pid_is_error() {
        assert!(tree(u32::MAX - 3).is_err());
    }

    #[test]
    fn exited_pid_with_open_handle_is_error() {
        let mut child = spawn(&["/c", "exit 0"]);
        child.0.wait().unwrap(); // `Child` still holds the process handle
        assert!(tree(child.0.id()).is_err());
    }

    #[test]
    fn walk_skips_reused_parent_pids_and_cycles() {
        // 1 -> 2 -> 3 -> 1 is a cycle; 4 is older than its "parent" 1;
        // 5 cannot be read.
        let links = [(1, 3), (2, 1), (3, 2), (4, 1), (5, 1)];
        let sum = descendants(1, 10, &links, |pid| {
            let created = match pid {
                4 => 9,
                5 => return None,
                _ => 10,
            };
            let mem = ProcMem {
                private_ws: 1 << pid,
                private_bytes: 1,
            };
            Some((created, mem))
        });
        assert_eq!(sum.private_ws, (1 << 2) + (1 << 3));
        assert_eq!(sum.private_bytes, 2);
    }

    #[test]
    fn zero_private_ws_uses_working_set() {
        assert_eq!(private_or_whole(0, 9), 9);
        assert_eq!(private_or_whole(5, 9), 5);
    }

    #[test]
    fn available_below_total() {
        assert!(available_mb() < total_mb());
    }
}
