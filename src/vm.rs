//! Start, watch and stop emulators.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::net::TcpListener;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use windows::Win32::Foundation::{
    FILETIME, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation, WAIT_TIMEOUT,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, GetProcessTimes,
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
};
use windows::core::PWSTR;

use crate::avd::avd_name;
use crate::mem::ProcMem;
use crate::model::{Gfx, Machine, Mode, Paths, State};
use crate::sdk;

pub struct Vm {
    pub id: u32,
    pub port: u16,
    pub pid: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Ready,
    NotResponding,
    Exited,
}

/// Console ports the emulator accepts; each one also takes the next (adb) port.
fn ports() -> impl Iterator<Item = u16> {
    (5554..=5584).step_by(2)
}

pub fn pick_port(used: &[u16]) -> Option<u16> {
    let listening = listeners();
    // Windows lets 127.0.0.1 bind next to a 0.0.0.0 listener, so check the table too.
    pick_from(used, |n| {
        !listening.iter().any(|&(port, _)| port == n) && TcpListener::bind(("127.0.0.1", n)).is_ok()
    })
}

/// The first unused console port whose pair (console, adb) is free.
fn pick_from(used: &[u16], free: impl Fn(u16) -> bool) -> Option<u16> {
    ports().find(|&port| !used.contains(&port) && free(port) && free(port + 1))
}

pub fn launch_args(m: &Machine, port: u16) -> Vec<String> {
    let gpu: &[&str] = match m.gfx {
        Gfx::Auto => &["host"],
        Gfx::OpenGl => &["host", "-feature", "-Vulkan"],
        Gfx::Cpu => &["swiftshader_indirect"],
    };
    let mut args = vec![format!("@{}", avd_name(m.id))];
    args.extend(["-port".into(), port.to_string()]);
    args.extend(["-no-metrics".into(), "-gpu".into()]);
    args.extend(gpu.iter().map(|s| s.to_string()));
    args.extend(["-cores".into(), m.mode.cores().to_string()]);
    args.extend(["-memory".into(), m.mode.ram_mb().to_string()]);
    if m.mode == Mode::Lite {
        args.push("-lowram".into());
    }
    args
}

pub fn start(p: &Paths, m: &Machine, port: u16) -> anyhow::Result<Vm> {
    spawn(p, m, port, &[])
}

/// `start` without loading or saving a snapshot, for measurements.
pub fn start_cold(p: &Paths, m: &Machine, port: u16) -> anyhow::Result<Vm> {
    spawn(p, m, port, &["-no-snapshot"])
}

fn spawn(p: &Paths, m: &Machine, port: u16, extra: &[&str]) -> anyhow::Result<Vm> {
    ensure!(sdk::installed(p), "Chưa cài Android (SDK) cho RikiDroid");
    let avd = p.avds().join(format!("{}.avd", avd_name(m.id)));
    ensure!(
        avd.is_dir(),
        "Không tìm thấy thư mục droid {}",
        avd.display()
    );

    let mut args = launch_args(m, port);
    if let Some(i) = args.iter().position(|a| a == "-cores") {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        args[i + 1] = m.mode.cores().min(threads).to_string();
    }

    // Started here, the server has the adb key ready and is nobody's child.
    adb_server(p, "start-server")?;

    fs::create_dir_all(p.logs()).context("Không tạo được thư mục nhật ký")?;
    let log = p.logs().join(format!("{}.log", avd_name(m.id)));
    let file =
        File::create(&log).with_context(|| format!("Không tạo được tệp {}", log.display()))?;

    let mut cmd = Command::new(p.sdk().join("emulator/emulator.exe"));
    cmd.args(&args)
        .args(extra)
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    set_env(&mut cmd, p);
    keep_own_handles();
    // Breaking away keeps the emulator alive when a job that holds us is closed.
    // Jobs that forbid it make the spawn fail, so then stay inside.
    let flags = CREATE_NO_WINDOW.0 | CREATE_NEW_PROCESS_GROUP.0;
    let child = cmd
        .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB.0)
        .spawn()
        .or_else(|_| cmd.creation_flags(flags).spawn())
        .context("Không chạy được emulator.exe")?;
    remember(p, child.id());
    Ok(Vm {
        id: m.id,
        port,
        pid: child.id(),
    })
}

fn set_env(cmd: &mut Command, p: &Paths) {
    cmd.env("ANDROID_SDK_ROOT", p.sdk())
        .env("ANDROID_HOME", p.sdk())
        .env("ANDROID_AVD_HOME", p.avds())
        .env("ANDROID_ADB_SERVER_PORT", "5047");
}

/// Stops long-lived children (emulator, adb server) from inheriting our own
/// standard handles, which would keep a caller's pipe open after we exit.
fn keep_own_handles() {
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        // SAFETY: only changes a flag; a null or closed handle just fails.
        let _ =
            unsafe { SetHandleInformation(HANDLE(handle), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
    }
}

pub fn attach_running(p: &Paths, s: &State) -> Vec<Vm> {
    let Some(dir) = emulator_dir(p) else {
        return Vec::new();
    };
    let listening = listeners();
    // Only ports held by our own emulator are worth asking about.
    let candidates: Vec<(u16, u32)> = ports()
        .filter_map(|port| listening.iter().find(|l| l.0 == port))
        .filter(|l| Proc::ours(l.1, &dir).is_some())
        .copied()
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    // Start the adb server once, so it does not eat the short timeouts below.
    let _ = adb_server(p, "start-server");
    let links = parent_links();
    std::thread::scope(|scope| {
        let found: Vec<_> = candidates
            .iter()
            .map(|&(port, owner)| {
                let (dir, links) = (&dir, &links);
                scope.spawn(move || {
                    let name =
                        adb(p, port, &["emu", "avd", "name"], Duration::from_secs(5)).ok()?;
                    let name = name.lines().next()?.trim();
                    let id = s.machines.iter().find(|m| avd_name(m.id) == name)?.id;
                    let pid = launcher(owner, dir, links);
                    remember(p, pid);
                    Some(Vm { id, port, pid })
                })
            })
            .collect();
        found
            .into_iter()
            .filter_map(|t| t.join().ok().flatten())
            .collect()
    })
}

/// The listener is usually the qemu child: climb to emulator.exe while it is alive.
fn launcher(mut pid: u32, dir: &Path, links: &[(u32, u32)]) -> u32 {
    while let Some(child) = Proc::ours(pid, dir) {
        let parent = links
            .iter()
            .find(|l| l.0 == pid)
            .and_then(|l| Proc::ours(l.1, dir));
        match parent {
            Some(parent) if parent.is_named("emulator.exe") && parent.created <= child.created => {
                pid = parent.pid
            }
            _ => break,
        }
    }
    pid
}

pub fn phase(p: &Paths, vm: &Vm) -> Phase {
    let alive = emulator_dir(p).is_some_and(|dir| busy(&members(vm.pid, &dir)));
    if !alive {
        return Phase::Exited;
    }
    let ask = |args: &[&str]| droid_adb(p, vm, args, Duration::from_secs(10)).unwrap_or_default();
    let name = ask(&["emu", "avd", "name"]);
    // Do not query a device that is not this droid.
    if name.lines().next().map(str::trim) != Some(avd_name(vm.id).as_str()) {
        return Phase::Starting;
    }
    parse_phase(
        vm.id,
        &name,
        &ask(&["shell", "getprop", "sys.boot_completed"]),
        &ask(&["shell", "am", "get-started-user-state", "0"]),
        &ask(&["shell", "dumpsys", "window"]),
    )
}

/// Outputs of `emu avd name`, `getprop sys.boot_completed`,
/// `am get-started-user-state 0` and `dumpsys window`.
fn parse_phase(id: u32, name: &str, boot: &str, user: &str, window: &str) -> Phase {
    if name.lines().next().map(str::trim) != Some(avd_name(id).as_str()) {
        return Phase::Starting;
    }
    let focus: Vec<&str> = window
        .lines()
        .filter_map(|l| l.trim().strip_prefix("mCurrentFocus="))
        .collect();
    if focus
        .iter()
        .any(|f| f.contains("Application Not Responding"))
    {
        return Phase::NotResponding;
    }
    // Screens that hide the home screen or an app that just crashed.
    let blocked = ["FallbackHome", "NotificationShade", "Application Error"];
    let focused = focus
        .iter()
        .any(|f| *f != "null" && !blocked.iter().any(|b| f.contains(b)));
    if focused && boot.trim() == "1" && user.trim() == "RUNNING_UNLOCKED" {
        Phase::Ready
    } else {
        Phase::Starting
    }
}

pub fn adb(p: &Paths, port: u16, args: &[&str], timeout: Duration) -> anyhow::Result<String> {
    let mut cmd = Command::new(p.sdk().join("platform-tools/adb.exe"));
    cmd.args(["-s", &format!("emulator-{port}")]).args(args);
    set_env(&mut cmd, p);
    keep_own_handles();
    // One message, so that stderr survives a plain `{}`.
    run(&mut cmd, timeout).map_err(|e| anyhow!("Lệnh adb {} thất bại: {e:#}", args.join(" ")))
}

/// `adb start-server` / `kill-server` on our port.
fn adb_server(p: &Paths, command: &str) -> anyhow::Result<()> {
    let mut cmd = Command::new(p.sdk().join("platform-tools/adb.exe"));
    cmd.arg(command);
    set_env(&mut cmd, p);
    keep_own_handles();
    run(&mut cmd, Duration::from_secs(30))
        .map(drop)
        .map_err(|e| anyhow!("Lệnh adb {command} thất bại: {e:#}"))
}

/// Whether the console port is held by one of `procs` and neither it nor the
/// adb port is held by anyone else. `table` is from `listeners`.
fn owns_port(procs: &[Arc<Proc>], port: u16, table: &[(u16, u32)]) -> bool {
    table.iter().any(|l| l.0 == port)
        && table
            .iter()
            .filter(|l| l.0 == port || l.0 == port + 1)
            .all(|l| procs.iter().any(|p| p.pid == l.1))
}

fn check_port(procs: &[Arc<Proc>], port: u16) -> anyhow::Result<()> {
    ensure!(
        owns_port(procs, port, &listeners()),
        "Cổng {port} không thuộc droid này (chương trình khác có thể đang dùng), không gửi lệnh"
    );
    Ok(())
}

/// `adb`, only if the port really belongs to this droid.
pub fn droid_adb(p: &Paths, vm: &Vm, args: &[&str], timeout: Duration) -> anyhow::Result<String> {
    let dir = emulator_dir(p).context("Không tìm thấy thư mục emulator")?;
    check_port(&members(vm.pid, &dir), vm.port)?;
    adb(p, vm.port, args, timeout)
}

/// Runs to the end or kills this one process after `timeout`. Output goes to
/// temporary files, not pipes: nothing can block, even if a daemon it starts
/// keeps the handles open.
fn run(cmd: &mut Command, timeout: Duration) -> anyhow::Result<String> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let base = std::env::temp_dir().join(format!(
        "rikidroid-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let (out, err) = (base.with_extension("out"), base.with_extension("err"));
    let read =
        |path: &Path| String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned();
    let result = (|| {
        let mut child = cmd
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .stdout(File::create(&out)?)
            .stderr(File::create(&err)?)
            .spawn()
            .context("Không chạy được chương trình")?;
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Quá thời gian chờ {timeout:?}: {}", read(&err).trim());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let stdout = read(&out);
        ensure!(
            status.success(),
            "{status}: {} {}",
            read(&err).trim(),
            stdout.trim()
        );
        Ok(stdout)
    })();
    let _ = fs::remove_file(&out);
    let _ = fs::remove_file(&err);
    result
}

pub fn install_apk(p: &Paths, vm: &Vm, apk: &Path) -> anyhow::Result<()> {
    let apk = apk.to_str().context("Đường dẫn APK không hợp lệ")?;
    let out = droid_adb(p, vm, &["install", "-r", apk], Duration::from_secs(300))?;
    ensure!(out.contains("Success"), "Cài APK thất bại: {}", out.trim());
    Ok(())
}

pub fn open_store(p: &Paths, vm: &Vm) -> anyhow::Result<()> {
    let args = [
        "shell",
        "monkey",
        "-p",
        "com.android.vending",
        "-c",
        "android.intent.category.LAUNCHER",
        "1",
    ];
    droid_adb(p, vm, &args, Duration::from_secs(30)).map(drop)
}

/// `false`: still running after 30 seconds, or the port is not this droid's so
/// nothing was sent. `kill` then ends our own processes.
pub fn stop(p: &Paths, vm: &Vm) -> anyhow::Result<bool> {
    stop_with(p, vm, Duration::from_secs(30), || {
        // Even if the command fails the emulator may be on its way out, so still wait.
        let _ = adb(p, vm.port, &["emu", "kill"], Duration::from_secs(10));
    })
}

/// `stop` with the wait and the `emu kill` passed in, for tests.
fn stop_with(p: &Paths, vm: &Vm, wait: Duration, emu_kill: impl FnOnce()) -> anyhow::Result<bool> {
    let dir = emulator_dir(p).context("Không tìm thấy thư mục emulator")?;
    // Holding the handles, so that exits cannot be confused by pid reuse.
    let mut procs = members(vm.pid, &dir);
    if busy(&procs) {
        if check_port(&procs, vm.port).is_err() {
            return Ok(false);
        }
        emu_kill();
        let end = Instant::now() + wait;
        loop {
            grow(&mut procs, &dir);
            if !busy(&procs) {
                break;
            }
            if Instant::now() >= end {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // Only crash reporters can be left.
    terminate(&procs);
    Ok(true)
}

/// Anything alive besides the crash reporter.
fn busy(procs: &[Arc<Proc>]) -> bool {
    procs
        .iter()
        .any(|p| p.alive() && !p.is_named("crashpad_handler.exe"))
}

/// The verified processes of every emulator we started or attached to, by
/// `Vm::pid`. The open handles keep their pids from being reused, so a child of
/// an exited member is still recognised.
static KNOWN: Mutex<BTreeMap<u32, Record>> = Mutex::new(BTreeMap::new());

/// Emulator folder and processes of one droid.
type Record = (PathBuf, Vec<Arc<Proc>>);

fn remember(p: &Paths, pid: u32) {
    let Some(dir) = emulator_dir(p) else {
        return;
    };
    let procs = tree(pid, &dir);
    if !procs.is_empty() {
        KNOWN.lock().unwrap().insert(pid, (dir, procs));
    }
}

/// The droid's processes, some of which may have exited.
fn members(pid: u32, dir: &Path) -> Vec<Arc<Proc>> {
    if let Some((dir, procs)) = KNOWN.lock().unwrap().get_mut(&pid) {
        grow(procs, dir);
        return procs.clone();
    }
    tree(pid, dir)
}

/// Force-closes the emulator's processes. Only for a `Vm` from `start` or `attach_running`.
pub fn kill(vm: &Vm) -> anyhow::Result<()> {
    let known = KNOWN.lock().unwrap().get(&vm.pid).cloned();
    let Some((dir, mut procs)) = known else {
        ensure!(
            !Proc::open(vm.pid).is_some_and(|p| p.alive()),
            "Tiến trình {} không phải emulator của RikiDroid, không đóng",
            vm.pid
        );
        return Ok(());
    };
    grow(&mut procs, &dir);
    ensure!(
        terminate(&procs),
        "Không đóng được emulator (tiến trình {})",
        vm.pid
    );
    Ok(())
}

/// True if all of them are gone afterwards.
fn terminate(procs: &[Arc<Proc>]) -> bool {
    for proc in procs.iter().filter(|p| p.alive()) {
        // SAFETY: the handle is valid and was opened with PROCESS_TERMINATE.
        // A failure shows up in the wait below.
        let _ = unsafe { TerminateProcess(proc.handle(), 1) };
    }
    procs.iter().all(|p| p.wait(Duration::from_secs(5)))
}

/// The running processes of one emulator: `root` and its descendants, all inside `dir`.
fn tree(root: u32, dir: &Path) -> Vec<Arc<Proc>> {
    let mut procs: Vec<Arc<Proc>> = Proc::ours(root, dir).map(Arc::new).into_iter().collect();
    grow(&mut procs, dir);
    procs
}

/// Adds the running descendants of `procs` that are inside `dir`.
fn grow(procs: &mut Vec<Arc<Proc>>, dir: &Path) {
    let links = parent_links();
    let mut i = 0;
    while i < procs.len() {
        let (parent, created) = (procs[i].pid, procs[i].created);
        for &(pid, ppid) in &links {
            if ppid != parent || procs.iter().any(|p| p.pid == pid) {
                continue;
            }
            // A child older than its parent means the parent pid was reused.
            // netsimd is one network daemon shared by all running emulators.
            if let Some(child) = Proc::ours(pid, dir)
                && child.created >= created
                && !child.is_named("netsimd.exe")
            {
                procs.push(Arc::new(child));
            }
        }
        i += 1;
    }
}

/// Every running process whose exe is under the SDK.
fn sdk_processes(p: &Paths) -> Vec<Proc> {
    let Ok(sdk) = fs::canonicalize(p.sdk()) else {
        return Vec::new();
    };
    parent_links()
        .into_iter()
        .filter_map(|(pid, _)| Proc::ours(pid, &sdk))
        .collect()
}

/// Ends our adb server and netsimd, which outlive the droids that used them.
pub fn shutdown_services(p: &Paths) {
    if sdk_processes(p).iter().any(|x| x.is_named("adb.exe")) {
        // What survives this is reported by `quiet_sdk`.
        let _ = adb_server(p, "kill-server");
    }
    let netsimd: Vec<Arc<Proc>> = sdk_processes(p)
        .into_iter()
        .filter(|x| x.is_named("netsimd.exe"))
        .map(Arc::new)
        .collect();
    terminate(&netsimd);
}

/// Fails if anything from the SDK is running. A leftover adb server or netsimd
/// is shut down instead, but only when nothing else is running that may use it.
pub fn quiet_sdk(p: &Paths) -> anyhow::Result<()> {
    let service = |x: &Proc| x.is_named("adb.exe") || x.is_named("netsimd.exe");
    if sdk_processes(p).iter().all(service) {
        shutdown_services(p);
    }
    // The adb server takes a moment to leave after `kill-server`.
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let left = sdk_processes(p);
        if left.is_empty() {
            return Ok(());
        }
        if Instant::now() >= end || !left.iter().all(service) {
            let names: Vec<String> = left
                .iter()
                .filter(|x| !service(x) || left.iter().all(service))
                .map(|x| {
                    let name = x.exe.file_name().unwrap_or_default().to_string_lossy();
                    format!("{name} ({})", x.pid)
                })
                .collect();
            bail!(
                "Còn tiến trình Android đang chạy, hãy tắt trước khi đo: {}",
                names.join(", ")
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Everything a measurement counts, each pid once: all processes under the
/// SDK, the droids with their descendants, and this process.
fn sample(p: &Paths, vms: &[Vm]) -> Vec<Proc> {
    let mut procs: BTreeMap<u32, Proc> = sdk_processes(p).into_iter().map(|x| (x.pid, x)).collect();
    let links = parent_links();
    for vm in vms {
        let mut stack: Vec<Proc> = Proc::open(vm.pid).into_iter().collect();
        let mut seen = vec![vm.pid];
        while let Some(parent) = stack.pop() {
            for &(pid, ppid) in &links {
                if ppid == parent.pid
                    && !seen.contains(&pid)
                    && let Some(child) = Proc::open(pid)
                    && child.created >= parent.created
                {
                    seen.push(pid);
                    stack.push(child);
                }
            }
            if parent.alive() {
                procs.insert(parent.pid, parent);
            }
        }
    }
    if let Some(me) = Proc::open(std::process::id()) {
        procs.insert(me.pid, me);
    }
    procs.into_values().collect()
}

/// Summed memory of `sample`. `mem::tree` cannot be used: overlapping trees
/// would be counted twice.
pub fn memory(p: &Paths, vms: &[Vm]) -> anyhow::Result<ProcMem> {
    let mut sum = ProcMem {
        private_ws: 0,
        private_bytes: 0,
    };
    for proc in sample(p, vms) {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
        let query = |counters: &mut PROCESS_MEMORY_COUNTERS_EX2, size: usize| {
            // SAFETY: EX is a prefix of EX2, so the buffer holds at least `size` bytes.
            unsafe {
                K32GetProcessMemoryInfo(proc.handle(), (&raw mut *counters).cast(), size as u32)
                    .as_bool()
            }
        };
        if !query(&mut counters, size_of::<PROCESS_MEMORY_COUNTERS_EX2>()) {
            // Before Windows 10 22H2.
            ensure!(
                query(&mut counters, size_of::<PROCESS_MEMORY_COUNTERS_EX>()),
                "Không đọc được bộ nhớ của tiến trình {}",
                proc.pid
            );
        }
        // Without the private figure the whole working set is the closest number.
        sum.private_ws += match counters.PrivateWorkingSetSize {
            0 => counters.WorkingSetSize,
            n => n,
        } as u64;
        sum.private_bytes += counters.PrivateUsage as u64;
    }
    Ok(sum)
}

fn emulator_dir(p: &Paths) -> Option<PathBuf> {
    fs::canonicalize(p.sdk().join("emulator")).ok()
}

/// An open process; holding it keeps the pid from being reused.
struct Proc {
    pid: u32,
    handle: OwnedHandle,
    created: u64,
    exe: PathBuf,
}

impl Proc {
    fn open(pid: u32) -> Option<Proc> {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
        // SAFETY: plain FFI call.
        let raw = unsafe { OpenProcess(access, false, pid) }.ok()?;
        // SAFETY: a fresh handle that nothing else closes.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };

        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        // SAFETY: valid handle and four valid out pointers.
        unsafe { GetProcessTimes(raw, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;

        let mut name = vec![0u16; 32768];
        let mut len = name.len() as u32;
        // SAFETY: `len` is the capacity of `name`.
        unsafe {
            QueryFullProcessImageNameW(raw, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut len)
        }
        .ok()?;
        let exe = PathBuf::from(String::from_utf16_lossy(&name[..len as usize]));

        Some(Proc {
            pid,
            handle,
            created: u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime),
            exe: fs::canonicalize(&exe).unwrap_or(exe),
        })
    }

    /// Alive and running from inside `dir` (canonical).
    fn ours(pid: u32, dir: &Path) -> Option<Proc> {
        Proc::open(pid).filter(|p| p.alive() && p.inside(dir))
    }

    fn inside(&self, dir: &Path) -> bool {
        self.exe.starts_with(dir)
    }

    fn is_named(&self, name: &str) -> bool {
        self.exe
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    /// True if the process has exited within `timeout`.
    fn wait(&self, timeout: Duration) -> bool {
        // SAFETY: the handle is valid and has SYNCHRONIZE access.
        unsafe { WaitForSingleObject(self.handle(), timeout.as_millis() as u32) != WAIT_TIMEOUT }
    }

    fn alive(&self) -> bool {
        !self.wait(Duration::ZERO)
    }
}

/// (pid, parent pid) of every running process; empty if Windows refuses.
fn parent_links() -> Vec<(u32, u32)> {
    let mut links = Vec::new();
    // SAFETY: plain FFI call.
    let Ok(raw) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return links;
    };
    // SAFETY: a fresh handle that nothing else closes.
    let _snapshot = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: valid snapshot handle and a correctly sized entry.
    let mut next = unsafe { Process32FirstW(raw, &mut entry) };
    while next.is_ok() {
        links.push((entry.th32ProcessID, entry.th32ParentProcessID));
        // SAFETY: as above.
        next = unsafe { Process32NextW(raw, &mut entry) };
    }
    links
}

/// (port, owning pid) of every IPv4 TCP listener; empty if Windows refuses.
fn listeners() -> Vec<(u16, u32)> {
    const AF_INET: u32 = 2;
    const INSUFFICIENT_BUFFER: u32 = 122;
    let mut size = 0u32;
    let mut buf: Vec<u32> = Vec::new();
    loop {
        let table = (!buf.is_empty()).then(|| buf.as_mut_ptr().cast());
        // SAFETY: `buf` is null or holds at least `size` bytes, suitably aligned.
        let code = unsafe {
            GetExtendedTcpTable(
                table,
                &mut size,
                false,
                AF_INET,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        match code {
            0 if !buf.is_empty() => break,
            0 | INSUFFICIENT_BUFFER => buf = vec![0; size as usize / 4 + 1],
            _ => return Vec::new(),
        }
    }
    let table = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
    // SAFETY: the call filled a table with `dwNumEntries` rows inside `buf`.
    let rows = unsafe {
        std::slice::from_raw_parts(
            (&raw const (*table).table).cast::<MIB_TCPROW_OWNER_PID>(),
            (*table).dwNumEntries as usize,
        )
    };
    rows.iter()
        .map(|r| (u16::from_be(r.dwLocalPort as u16), r.dwOwningPid))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Gfx, Mode};
    use std::fs;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::time::Instant;

    /// Temp root with a space and diacritics, removed on drop.
    struct Temp(Paths);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let name = format!("rikidroid Nguyễn vm {tag} {}", std::process::id());
            let root = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Temp(Paths { root })
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            // A just-exited process can keep its exe locked for a moment.
            for _ in 0..50 {
                if fs::remove_dir_all(&self.0.root).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// Kills only the process this test spawned.
    struct Spawned(Child);

    impl Drop for Spawned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn machine(mode: Mode, gfx: Gfx) -> Machine {
        Machine {
            id: 1,
            name: "Máy của tôi".into(),
            mode,
            gfx,
            slim: false,
        }
    }

    /// A fake SDK whose emulator.exe and adb.exe are copies of this test binary.
    fn fake_sdk(p: &Paths) -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let emulator = p.sdk().join("emulator/emulator.exe");
        for file in [
            emulator.clone(),
            p.sdk().join("platform-tools/adb.exe"),
            p.sdk()
                .join("system-images/android-34/google_apis_playstore/x86_64/system.img"),
        ] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::copy(&exe, file).unwrap();
        }
        emulator
    }

    /// Body of the fake processes: does nothing unless a test spawned it for that.
    #[test]
    #[ignore = "helper process for the other tests"]
    fn sleeper() {
        let children = std::env::var("RIKI_TEST_CHILD").unwrap_or_default();
        let _children: Vec<Spawned> = children
            .split('|')
            .filter(|exe| !exe.is_empty())
            .map(|exe| {
                let child = Command::new(exe)
                    .args(SLEEPER)
                    .env_remove("RIKI_TEST_CHILD")
                    .env_remove("RIKI_TEST_LISTEN")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                Spawned(child)
            })
            .collect();
        let _socket = std::env::var_os("RIKI_TEST_LISTEN").map(|file| {
            let socket = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = socket.local_addr().unwrap().port();
            let tmp = PathBuf::from(&file).with_extension("tmp");
            fs::write(&tmp, port.to_string()).unwrap();
            fs::rename(tmp, file).unwrap();
            socket
        });
        std::thread::sleep(Duration::from_secs(20));
    }

    const SLEEPER: [&str; 3] = ["--exact", "vm::tests::sleeper", "--ignored"];

    /// Ends the processes a test spawned indirectly.
    struct Reap(Vec<Arc<Proc>>);

    impl Drop for Reap {
        fn drop(&mut self) {
            terminate(&self.0);
        }
    }

    /// A running fake emulator with children of these names (under sdk/emulator,
    /// or outside the SDK for "outside.exe"). `port` is its own listener, if asked.
    struct Droid {
        root: Spawned,
        vm: Vm,
        kids: Reap,
    }

    impl Droid {
        fn child(&self, name: &str) -> &Proc {
            self.kids.0.iter().find(|p| p.is_named(name)).unwrap()
        }
    }

    fn fake_droid(p: &Paths, names: &[&str], listen: bool) -> Droid {
        let emulator = fake_sdk(p);
        let paths: Vec<PathBuf> = names
            .iter()
            .map(|&name| {
                let exe = match name {
                    "outside.exe" => p.root.join(name),
                    _ => emulator.with_file_name(name),
                };
                fs::copy(&emulator, &exe).unwrap();
                exe
            })
            .collect();
        let children: Vec<&str> = paths.iter().map(|p| p.to_str().unwrap()).collect();
        let port_file = p.root.join("port");
        let _ = fs::remove_file(&port_file);
        let mut cmd = Command::new(&emulator);
        cmd.args(SLEEPER)
            .env("RIKI_TEST_CHILD", children.join("|"))
            .stdout(Stdio::null());
        if listen {
            cmd.env("RIKI_TEST_LISTEN", &port_file);
        }
        let root = Spawned(cmd.spawn().unwrap());
        let pid = root.0.id();
        let links = || parent_links().into_iter().filter(move |l| l.1 == pid);
        assert!(
            until(|| links().count() == names.len()),
            "children not seen"
        );
        let kids = Reap(
            links()
                .filter_map(|l| Proc::open(l.0))
                .map(Arc::new)
                .collect(),
        );
        let mut port = 0;
        if listen {
            assert!(until(|| port_file.exists()));
            port = fs::read_to_string(&port_file).unwrap().parse().unwrap();
        }
        Droid {
            root,
            vm: Vm { id: 1, port, pid },
            kids,
        }
    }

    fn until(mut done: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn ports_are_even_and_capped() {
        let all: Vec<u16> = (5554..=5584).step_by(2).collect();
        assert_eq!(all.len(), 16);
        assert_eq!(pick_from(&[], |_| true), Some(5554));
        assert_eq!(pick_from(&all[..15], |_| true), Some(5584));
        assert_eq!(pick_from(&all, |_| true), None);
        assert_eq!(pick_from(&[], |n| n != 5555), Some(5556));
    }

    #[test]
    fn skips_port_in_use() {
        // Console port, its adb port, and a wildcard listener must all block the pair.
        for addr in ["127.0.0.1:5554", "127.0.0.1:5555", "0.0.0.0:5554"] {
            let _held = TcpListener::bind(addr);
            assert_eq!(pick_port(&[]), Some(5556), "{addr}");
        }
    }

    #[test]
    fn lite_args() {
        let args = launch_args(&machine(Mode::Lite, Gfx::Auto), 5556);
        let line = args.join(" ");
        assert_eq!(
            line,
            "@riki_1 -port 5556 -no-metrics -gpu host -cores 2 -memory 2048 -lowram"
        );
        assert!(!line.contains("-qemu"));
        assert!(!line.contains("Máy"));
    }

    #[test]
    fn smooth_and_gfx_args() {
        let gl = launch_args(&machine(Mode::Smooth, Gfx::OpenGl), 5554).join(" ");
        assert!(gl.contains("-gpu host -feature -Vulkan -cores 4 -memory 3072"));
        assert!(!gl.contains("-lowram"));
        let cpu = launch_args(&machine(Mode::Smooth, Gfx::Cpu), 5554).join(" ");
        assert!(cpu.contains("-gpu swiftshader_indirect"));
    }

    #[test]
    fn parses_phase() {
        let name = "riki_1\r\nOK\r\n";
        let home = "  mCurrentFocus=Window{1a u0 com.android.launcher3/.Launcher}\r\n";
        let phase = |name, boot, user, window| parse_phase(1, name, boot, user, window);
        let ready = "RUNNING_UNLOCKED\r\n";

        assert_eq!(phase(name, "1\r\n", ready, home), Phase::Ready);
        for (boot, user, window) in [
            ("\r\n", ready, home),
            ("1", "RUNNING_LOCKED", home),
            ("1", ready, "  mCurrentFocus=null"),
            ("1", ready, ""),
            (
                "1",
                ready,
                "mCurrentFocus=Window{2b u0 com.android.settings/com.android.settings.FallbackHome}",
            ),
        ] {
            assert_eq!(phase(name, boot, user, window), Phase::Starting, "{window}");
        }
        for window in [
            "  mCurrentFocus=Window{4d u0 NotificationShade}",
            "  mCurrentFocus=Window{5e u0 Application Error: com.android.vending}",
        ] {
            assert_eq!(phase(name, "1", ready, window), Phase::Starting, "{window}");
        }
        let anr = "  mCurrentFocus=Window{3c u0 Application Not Responding: com.android.systemui}";
        assert_eq!(phase(name, "", "", anr), Phase::NotResponding);
        // Another emulator on this port is never ours.
        assert_eq!(phase("riki_12\nOK", "1", ready, home), Phase::Starting);
        assert_eq!(phase("", "1", ready, anr), Phase::Starting);

        let gone = Vm {
            id: 1,
            port: 5554,
            pid: 0,
        };
        let t = Temp::new("gone");
        assert_eq!(super::phase(&t.0, &gone), Phase::Exited);
    }

    #[test]
    fn run_reports_stderr_drains_and_times_out() {
        let cmd = |line: &str| {
            let mut c = Command::new("cmd");
            c.args(["/c", line]);
            c
        };
        let long = Duration::from_secs(30);
        assert_eq!(run(&mut cmd("echo hi"), long).unwrap().trim(), "hi");
        let err = run(&mut cmd("echo hỏng rồi 1>&2 & exit 3"), long).unwrap_err();
        assert!(err.to_string().contains("h"), "{err}");
        // More than any pipe buffer on both streams.
        let big = "for /l %i in (1,1,3000) do @(echo 0123456789012345678901234567890123456789& echo 0123456789012345678901234567890123456789 1>&2)";
        assert!(run(&mut cmd(big), long).unwrap().len() > 100_000);

        let mut slow = Command::new("ping");
        slow.args(["-n", "20", "127.0.0.1"]);
        let start = Instant::now();
        let err = run(&mut slow, Duration::from_millis(300)).unwrap_err();
        assert!(err.to_string().contains("Quá thời gian"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn adb_error_has_stderr() {
        let t = Temp::new("adb");
        fake_sdk(&t.0);
        // The fake adb rejects "-s" on stderr.
        let err = adb(&t.0, 5554, &["shell", "id"], Duration::from_secs(30)).unwrap_err();
        assert!(err.to_string().contains("Unrecognized option"), "{err}");
    }

    #[test]
    fn start_needs_sdk_and_avd() {
        let t = Temp::new("start-missing");
        let m = machine(Mode::Lite, Gfx::Auto);
        let err = start(&t.0, &m, 5554).err().unwrap().to_string();
        assert!(err.contains("Chưa cài Android"), "{err}");
        fake_sdk(&t.0);
        let err = start(&t.0, &m, 5554).err().unwrap().to_string();
        assert!(err.contains("riki_1.avd"), "{err}");
    }

    #[test]
    fn start_logs_output_and_sees_exit() {
        let t = Temp::new("start");
        fake_sdk(&t.0);
        fs::create_dir_all(t.0.avds().join("riki_1.avd")).unwrap();
        let log = t.0.logs().join("riki_1.log");
        fs::create_dir_all(t.0.logs()).unwrap();
        fs::write(&log, "lần trước").unwrap();

        // The fake emulator rejects the emulator options and exits.
        let vm = start(&t.0, &machine(Mode::Lite, Gfx::Auto), 5554).unwrap();
        assert!(until(|| phase(&t.0, &vm) == Phase::Exited));
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.contains("Unrecognized option"), "{text}");
        assert!(!text.contains("lần trước"));
        assert!(stop(&t.0, &vm).unwrap());
        kill(&vm).unwrap();
    }

    #[test]
    fn kill_takes_only_the_sdk_tree() {
        let t = Temp::new("kill");
        let mut d = fake_droid(&t.0, &["qemu.exe", "netsimd.exe", "outside.exe"], false);

        // Never started or attached by us: refused.
        assert!(kill(&d.vm).is_err());
        assert!(d.root.0.try_wait().unwrap().is_none());

        remember(&t.0, d.vm.pid);
        kill(&d.vm).unwrap();
        assert!(until(|| d.root.0.try_wait().unwrap().is_some()));
        assert!(!d.child("qemu.exe").alive());
        assert!(d.child("netsimd.exe").alive());
        assert!(d.child("outside.exe").alive());
    }

    #[test]
    fn surviving_qemu_is_still_running() {
        let t = Temp::new("orphan");
        let mut d = fake_droid(&t.0, &["qemu.exe"], false);
        remember(&t.0, d.vm.pid);
        d.root.0.kill().unwrap();
        d.root.0.wait().unwrap();

        assert_ne!(phase(&t.0, &d.vm), Phase::Exited);
        let short = Duration::from_millis(300);
        assert!(!stop_with(&t.0, &d.vm, short, || {}).unwrap());
        kill(&d.vm).unwrap();
        assert!(!d.child("qemu.exe").alive());
        assert_eq!(phase(&t.0, &d.vm), Phase::Exited);
        assert!(stop(&t.0, &d.vm).unwrap());
    }

    #[test]
    fn lingering_crashpad_is_cleaned_up() {
        let t = Temp::new("crashpad");
        let mut d = fake_droid(&t.0, &["crashpad_handler.exe"], false);
        remember(&t.0, d.vm.pid);
        d.root.0.kill().unwrap();
        d.root.0.wait().unwrap();

        assert_eq!(phase(&t.0, &d.vm), Phase::Exited);
        let mut sent = false;
        assert!(stop_with(&t.0, &d.vm, Duration::from_secs(5), || sent = true).unwrap());
        assert!(!sent);
        assert!(!d.child("crashpad_handler.exe").alive());
    }

    #[test]
    fn nothing_is_sent_to_a_port_of_someone_else() {
        let t = Temp::new("foreign");
        let mut d = fake_droid(&t.0, &[], false);
        remember(&t.0, d.vm.pid);
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        d.vm.port = other.local_addr().unwrap().port();

        let mut sent = false;
        assert!(!stop_with(&t.0, &d.vm, Duration::from_secs(5), || sent = true).unwrap());
        assert!(!sent);
        for result in [
            install_apk(&t.0, &d.vm, Path::new("a.apk")),
            open_store(&t.0, &d.vm),
        ] {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("không thuộc droid"), "{err}");
        }
        assert_eq!(phase(&t.0, &d.vm), Phase::Starting);
    }

    #[test]
    fn stop_sends_to_our_own_listener() {
        let t = Temp::new("own");
        let mut d = fake_droid(&t.0, &[], true);
        remember(&t.0, d.vm.pid);
        let mut sent = false;
        let stopped = stop_with(&t.0, &d.vm, Duration::from_secs(5), || {
            sent = true;
            d.root.0.kill().unwrap();
        });
        assert!(stopped.unwrap());
        assert!(sent);
    }

    #[test]
    fn owns_port_checks_the_listener() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let me = vec![Arc::new(Proc::open(std::process::id()).unwrap())];
        assert!(owns_port(&me, port, &listeners()));
        assert!(!owns_port(&[], port, &listeners()));
        // The adb port belonging to someone else is as bad as the console port.
        let table = [(5554, std::process::id()), (5555, 4)];
        assert!(!owns_port(&me, 5554, &table));
        assert!(!owns_port(&me, 5556, &table));
    }

    #[test]
    fn adb_server_starts_before_the_emulator() {
        let t = Temp::new("server");
        fake_sdk(&t.0);
        fs::create_dir_all(t.0.avds().join("riki_1.avd")).unwrap();
        fs::write(t.0.sdk().join("platform-tools/adb.exe"), "not a program").unwrap();
        let m = machine(Mode::Lite, Gfx::Auto);
        let err = format!("{:#}", start(&t.0, &m, 5554).err().unwrap());
        assert!(err.contains("start-server"), "{err}");
        assert!(!t.0.logs().join("riki_1.log").exists());
    }

    #[test]
    fn samples_every_process_once() {
        let t = Temp::new("sample");
        let d = fake_droid(&t.0, &["qemu.exe", "outside.exe"], false);
        let twice = [
            d.vm,
            Vm {
                id: 2,
                port: 0,
                pid: d.root.0.id(),
            },
        ];
        let mut pids: Vec<u32> = sample(&t.0, &twice).iter().map(|p| p.pid).collect();
        pids.sort();
        let mut want = vec![std::process::id(), d.root.0.id()];
        want.extend(d.kids.0.iter().map(|p| p.pid));
        want.sort();
        assert_eq!(pids, want);
        let used = memory(&t.0, &twice).unwrap();
        assert!(used.private_ws > 0 && used.private_bytes > 0);
    }

    #[test]
    fn leftover_netsimd_is_shut_down_and_others_refused() {
        let t = Temp::new("quiet");
        let mut d = fake_droid(&t.0, &["netsimd.exe"], false);
        // A running emulator: refused, and its netsimd is left alone.
        let err = quiet_sdk(&t.0).unwrap_err().to_string();
        assert!(err.contains("emulator.exe"), "{err}");
        assert!(d.child("netsimd.exe").alive());
        // Once it is gone, netsimd is a leftover.
        d.root.0.kill().unwrap();
        d.root.0.wait().unwrap();
        quiet_sdk(&t.0).unwrap();
        assert!(!d.child("netsimd.exe").alive());
    }

    #[test]
    fn kill_refuses_processes_outside_the_sdk() {
        let t = Temp::new("outside");
        fake_sdk(&t.0);
        let mut other = Spawned(
            Command::new(std::env::current_exe().unwrap())
                .args(SLEEPER)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let vm = Vm {
            id: 1,
            port: 5554,
            pid: other.0.id(),
        };
        remember(&t.0, vm.pid);
        assert!(kill(&vm).is_err());
        assert_eq!(phase(&t.0, &vm), Phase::Exited);
        assert!(other.0.try_wait().unwrap().is_none());
    }

    #[test]
    fn listener_table_names_the_owner() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        assert!(listeners().contains(&(port, std::process::id())));
    }

    #[test]
    fn attach_finds_nothing_without_an_sdk() {
        let t = Temp::new("attach");
        assert!(attach_running(&t.0, &State::default()).is_empty());
    }
}
