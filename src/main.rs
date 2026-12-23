use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use rikidroid::model::{Gfx, Machine, Mode, Paths, State};
use rikidroid::{avd, mem, sdk, vm};
use windows::Win32::System::SystemInformation::GetLocalTime;

const USAGE: &str = "Cách dùng: rikidroid [--root <thư mục>] <lệnh>
  --licenses                     xem giấy phép Android của Google
  --install --accept-licenses    tải và cài Android
  --create <tên> [--smooth]      tạo droid (mặc định chế độ Nhẹ)
  --list                         liệt kê droid
  --bench <csv> [--count N] [--wait GIÂY]   đo RAM với N droid Nhẹ (1-16)";

const CSV_HEADER: &str = "Ngày,Chế độ,Số droid,Chờ (giây),MemTotal trong droid (KB),\
Private WS (MB),Private bytes (MB),RAM trống giảm (MB)";

#[derive(Debug)]
enum Cmd {
    Help,
    Licenses,
    Install,
    Create { name: String, smooth: bool },
    List,
    Bench { csv: PathBuf, count: u32, wait: u64 },
}

/// The command and the `--root` folder, if given.
fn parse(args: Vec<String>) -> anyhow::Result<(Cmd, Option<PathBuf>)> {
    let mut args = args.into_iter();
    let (mut root, mut cmd) = (None, None);
    let (mut smooth, mut accept, mut count, mut wait) = (false, false, None, None);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .with_context(|| format!("Thiếu giá trị sau {arg}"))
        };
        let next = match arg.as_str() {
            "--root" => {
                root = Some(PathBuf::from(value()?));
                continue;
            }
            "--smooth" => {
                smooth = true;
                continue;
            }
            "--accept-licenses" => {
                accept = true;
                continue;
            }
            "--count" => {
                let n: u32 = value()?.parse().context("--count phải là số từ 1 đến 16")?;
                ensure!((1..=16).contains(&n), "--count phải là số từ 1 đến 16");
                count = Some(n);
                continue;
            }
            "--wait" => {
                wait = Some(value()?.parse().context("--wait phải là số giây")?);
                continue;
            }
            "--licenses" => Cmd::Licenses,
            "--install" => Cmd::Install,
            "--list" => Cmd::List,
            "--create" => Cmd::Create {
                name: value()?,
                smooth: false,
            },
            "--bench" => Cmd::Bench {
                csv: value()?.into(),
                count: 1,
                wait: 300,
            },
            _ => bail!("Không hiểu tham số {arg}\n{USAGE}"),
        };
        ensure!(cmd.replace(next).is_none(), "Chỉ dùng một lệnh mỗi lần");
    }
    let mut cmd = cmd.unwrap_or(Cmd::Help);
    ensure!(
        !smooth || matches!(cmd, Cmd::Create { .. }),
        "--smooth chỉ đi cùng --create"
    );
    ensure!(
        !accept || matches!(cmd, Cmd::Install),
        "--accept-licenses chỉ đi cùng --install"
    );
    ensure!(
        (count.is_none() && wait.is_none()) || matches!(cmd, Cmd::Bench { .. }),
        "--count và --wait chỉ đi cùng --bench"
    );
    match &mut cmd {
        Cmd::Install => ensure!(
            accept,
            "Đọc giấy phép bằng --licenses, nếu đồng ý thì thêm --accept-licenses"
        ),
        Cmd::Create { smooth: s, .. } => *s = smooth,
        Cmd::Bench {
            count: c, wait: w, ..
        } => (*c, *w) = (count.unwrap_or(*c), wait.unwrap_or(*w)),
        _ => {}
    }
    Ok((cmd, root))
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Lỗi: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let args = std::env::args_os()
        .skip(1)
        .map(|a| a.into_string())
        .collect::<Result<_, _>>()
        .map_err(|a| anyhow!("Tham số không hợp lệ: {a:?}"))?;
    let (cmd, root) = parse(args)?;
    let root = match root {
        // Absolute, because the paths are handed to other programs.
        Some(root) => std::path::absolute(root)?,
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Thiếu LOCALAPPDATA")?)
            .join("RikiDroid"),
    };
    let p = Paths { root };
    match cmd {
        Cmd::Help => println!("RikiDroid {}\n{USAGE}", env!("CARGO_PKG_VERSION")),
        Cmd::Licenses => {
            let licenses: BTreeSet<String> = sdk::fetch()?.into_iter().map(|x| x.license).collect();
            for license in licenses {
                println!("{license}\n");
            }
        }
        Cmd::Install => {
            let mut last = String::new();
            sdk::install(
                &p,
                &sdk::fetch()?,
                &AtomicBool::new(false),
                &mut |id, done| {
                    let line = format!("{id}: {:.0}%", done * 100.0);
                    if line != last {
                        println!("{line}");
                        last = line;
                    }
                },
            )?;
            println!("Đã cài xong Android");
        }
        Cmd::Create { name, smooth } => {
            let mode = if smooth { Mode::Smooth } else { Mode::Lite };
            let m = create(&p, &mut State::load(&p)?, &name, mode)?;
            println!("Đã tạo droid {} \"{}\"", m.id, m.name);
        }
        Cmd::List => {
            for m in State::load(&p)?.machines {
                println!("{}\t{}\t{}", m.id, mode_name(m.mode), m.name);
            }
        }
        Cmd::Bench { csv, count, wait } => bench(&p, &csv, count, wait)?,
    }
    Ok(())
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Lite => "Nhẹ",
        Mode::Smooth => "Mượt",
    }
}

fn create(p: &Paths, state: &mut State, name: &str, mode: Mode) -> anyhow::Result<Machine> {
    let m = state.add(name, mode)?;
    avd::create(p, &m)?;
    state.save(p)?;
    Ok(m)
}

/// The droids a measurement started; stopped on drop, so also after an error.
struct Running<'a> {
    p: &'a Paths,
    vms: Vec<vm::Vm>,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        for v in &self.vms {
            if !vm::stop(self.p, v).unwrap_or(false)
                && let Err(e) = vm::kill(v)
            {
                eprintln!("Không tắt được droid {}: {e:#}", v.id);
            }
        }
    }
}

fn check_bench_droid(m: &Machine) -> anyhow::Result<()> {
    ensure!(
        m.mode == Mode::Lite && m.gfx == Gfx::Auto,
        "Droid \"{}\" phải ở chế độ Nhẹ với đồ họa tự động mới dùng để đo được",
        m.name
    );
    Ok(())
}

/// The emulator makes this file on the first boot.
fn never_booted(p: &Paths, m: &Machine) -> bool {
    !p.avds()
        .join(format!("{}.avd", avd::avd_name(m.id)))
        .join("userdata-qemu.img.qcow2")
        .exists()
}

/// Shuts our adb server and netsimd down on drop, so each run starts equal.
struct Services<'a>(&'a Paths);

impl Drop for Services<'_> {
    fn drop(&mut self) {
        vm::shutdown_services(self.0);
    }
}

/// Starts `m` cold, waits until it is ready and hands it to `running` to stop.
fn boot(p: &Paths, m: &Machine, running: &mut Running) -> anyhow::Result<()> {
    let used: Vec<u16> = running.vms.iter().map(|v| v.port).collect();
    let port = vm::pick_port(&used).context("Hết cổng cho emulator")?;
    println!("Mở {} ở cổng {port}...", m.name);
    running.vms.push(vm::start_cold(p, m, port)?);
    wait_ready(p, &running.vms[running.vms.len() - 1])
}

fn bench(p: &Paths, csv: &Path, count: u32, wait: u64) -> anyhow::Result<()> {
    ensure!(sdk::installed(p), "Chưa cài Android, hãy chạy --install");
    vm::quiet_sdk(p)?;
    let mut state = State::load(p)?;
    let mut machines = Vec::new();
    for n in 1..=count {
        let name = format!("Bench {n}");
        let found = state
            .machines
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(&name));
        let m = match found {
            Some(m) => m.clone(),
            None => create(p, &mut state, &name, Mode::Lite)?,
        };
        check_bench_droid(&m)?;
        machines.push(m);
    }

    // Dropped last, after the droids have stopped.
    let _services = Services(p);
    for m in machines.iter().filter(|m| never_booted(p, m)) {
        println!(
            "{} chưa mở lần nào: mở trước một lần, không tính vào số đo",
            m.name
        );
        let mut warm = Running { p, vms: Vec::new() };
        boot(p, m, &mut warm)?;
        ensure!(
            vm::stop(p, &warm.vms[0])?,
            "Không tắt được {} sau lần mở đầu",
            m.name
        );
    }
    vm::quiet_sdk(p)?;

    let before = mem::available_mb();
    let mut running = Running { p, vms: Vec::new() };
    for m in &machines {
        boot(p, m, &mut running)?;
    }
    println!("Đã sẵn sàng, chờ {wait} giây rồi đo...");
    std::thread::sleep(Duration::from_secs(wait));

    for v in &running.vms {
        ensure!(
            vm::phase(p, v) == vm::Phase::Ready,
            "Droid {} không còn sẵn sàng lúc đo, không ghi kết quả",
            v.id
        );
    }
    let used = vm::memory(p, &running.vms)?;
    let drop_mb = before as i64 - mem::available_mb() as i64;
    let meminfo = vm::droid_adb(
        p,
        &running.vms[0],
        &["shell", "cat", "/proc/meminfo"],
        Duration::from_secs(30),
    )?;
    let mem_total: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .context("Không đọc được MemTotal trong droid")?;

    // SAFETY: takes no input and cannot fail.
    let t = unsafe { GetLocalTime() };
    let row = format!(
        "{}-{:02}-{:02} {:02}:{:02},{},{count},{wait},{mem_total},{},{},{drop_mb}",
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        mode_name(Mode::Lite),
        used.private_ws >> 20,
        used.private_bytes >> 20,
    );
    // Printed first, so that a locked file loses nothing.
    println!("{CSV_HEADER}\n{row}");
    append_csv(csv, &row)
}

fn wait_ready(p: &Paths, v: &vm::Vm) -> anyhow::Result<()> {
    let start = Instant::now();
    loop {
        match vm::phase(p, v) {
            vm::Phase::Ready => return Ok(()),
            vm::Phase::Exited => bail!("Emulator đã tắt, xem nhật ký trong {}", p.logs().display()),
            _ => {}
        }
        ensure!(
            start.elapsed() < Duration::from_secs(300),
            "Droid {} chưa sẵn sàng sau 5 phút",
            v.id
        );
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn append_csv(file: &Path, row: &str) -> anyhow::Result<()> {
    let write = || -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)?;
        if f.metadata()?.len() == 0 {
            writeln!(f, "{CSV_HEADER}")?;
        }
        writeln!(f, "{row}")
    };
    write().with_context(|| format!("Không ghi được tệp {}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> anyhow::Result<(Cmd, Option<PathBuf>)> {
        parse(line.split_whitespace().map(String::from).collect())
    }

    #[test]
    fn install_needs_the_licence_flag() {
        let err = args("--install").err().unwrap().to_string();
        assert!(err.contains("--accept-licenses"), "{err}");
        assert!(matches!(
            args("--install --accept-licenses"),
            Ok((Cmd::Install, None))
        ));
    }

    #[test]
    fn parses_options() {
        let (cmd, root) = args("--root d:\\x --bench out.csv --count 3").unwrap();
        assert_eq!(root, Some(PathBuf::from("d:\\x")));
        assert!(
            matches!(cmd, Cmd::Bench { count: 3, wait: 300, csv } if csv == Path::new("out.csv"))
        );
        assert!(matches!(
            args("--create A --smooth"),
            Ok((Cmd::Create { smooth: true, .. }, _))
        ));
        for bad in [
            "--bench",
            "--bench a --count 0",
            "--bench a --count 17",
            "--bench a --wait x",
            "--list --smooth",
            "--create",
            "--nope",
        ] {
            assert!(args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn csv_has_one_header() {
        let file =
            std::env::temp_dir().join(format!("rikidroid Nguyễn csv {}", std::process::id()));
        let _ = fs::remove_file(&file);
        append_csv(&file, "a").unwrap();
        append_csv(&file, "b").unwrap();
        let text = fs::read_to_string(&file).unwrap();
        fs::remove_file(&file).unwrap();
        assert_eq!(text, format!("{CSV_HEADER}\na\nb\n"));
    }

    fn droid(mode: Mode, gfx: Gfx) -> Machine {
        Machine {
            id: 7,
            name: "Bench 1".into(),
            mode,
            gfx,
            slim: true,
        }
    }

    #[test]
    fn bench_droid_must_be_lite_and_auto() {
        assert!(check_bench_droid(&droid(Mode::Lite, Gfx::Auto)).is_ok());
        for bad in [droid(Mode::Smooth, Gfx::Auto), droid(Mode::Lite, Gfx::Cpu)] {
            let err = check_bench_droid(&bad).unwrap_err().to_string();
            assert!(err.contains("Bench 1"), "{err}");
        }
    }

    #[test]
    fn first_boot_is_a_missing_overlay() {
        let root =
            std::env::temp_dir().join(format!("rikidroid Nguyễn boot {}", std::process::id()));
        let p = Paths { root: root.clone() };
        let m = droid(Mode::Lite, Gfx::Auto);
        let avd = p.avds().join("riki_7.avd");
        fs::create_dir_all(&avd).unwrap();
        assert!(never_booted(&p, &m));
        fs::write(avd.join("userdata-qemu.img.qcow2"), "").unwrap();
        assert!(!never_booted(&p, &m));
        fs::remove_dir_all(root).unwrap();
    }
}
