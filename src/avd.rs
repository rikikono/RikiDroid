//! Create, clone and delete virtual devices.

use std::fs;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT,
    SetFileAttributesW,
};
use windows::core::HSTRING;

use crate::model::{Gfx, Machine, Mode, Paths};

/// Proof that RikiDroid made an .avd folder; holds the machine id.
const MARKER: &str = ".rikidroid";

pub fn avd_name(id: u32) -> String {
    format!("riki_{id}")
}

/// Contents of config.ini for this machine on a host with `threads` logical processors.
pub fn config(m: &Machine, threads: u32) -> Vec<(String, String)> {
    let (width, height) = m.mode.size();
    let density = match m.mode {
        Mode::Lite => 320,
        Mode::Smooth => 420,
    };
    let gpu = match m.gfx {
        Gfx::Auto | Gfx::OpenGl => "host",
        Gfx::Cpu => "swiftshader_indirect",
    };
    [
        ("AvdId", avd_name(m.id)),
        ("avd.ini.encoding", "UTF-8".into()),
        ("avd.ini.displayname", m.name.clone()),
        ("abi.type", "x86_64".into()),
        ("hw.cpu.arch", "x86_64".into()),
        (
            "hw.cpu.ncore",
            m.mode.cores().min(threads.max(1)).to_string(),
        ),
        ("hw.ramSize", m.mode.ram_mb().to_string()),
        ("hw.lcd.width", width.to_string()),
        ("hw.lcd.height", height.to_string()),
        ("hw.lcd.density", density.to_string()),
        ("hw.gpu.enabled", "yes".into()),
        ("hw.gpu.mode", gpu.into()),
        ("hw.keyboard", "yes".into()),
        ("hw.initialOrientation", "portrait".into()),
        ("showDeviceFrame", "no".into()),
        ("disk.dataPartition.size", "8G".into()),
        (
            "image.sysdir.1",
            "system-images/android-34/google_apis_playstore/x86_64/".into(),
        ),
        ("tag.id", "google_apis_playstore".into()),
        ("PlayStore.enabled", "true".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.replace(char::is_control, "")))
    .collect()
}

pub fn create(p: &Paths, m: &Machine) -> anyhow::Result<()> {
    build(p, m, |_| Ok(()))
}

pub fn clone_to(p: &Paths, src: &Machine, dst: &Machine) -> anyhow::Result<()> {
    clone_with(p, src, dst, |from, to| fs::copy(from, to).map(drop))
}

/// `clone_to` with the file copy step passed in, so tests can make it fail.
fn clone_with(
    p: &Paths,
    src: &Machine,
    dst: &Machine,
    mut copy: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> anyhow::Result<()> {
    let from = owned(p, src.id)?;
    ensure_unlocked(&from)?;
    build(p, dst, |to| {
        copy_tree(p, &from, to, to, &mut copy)?;
        // The source may have been started while it was being copied.
        ensure_unlocked(&from)
    })
}

/// Makes a new .avd folder and its .ini. Refuses to touch existing ones and
/// removes what it made if anything fails.
fn build(
    p: &Paths,
    m: &Machine,
    fill: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let name = avd_name(m.id);
    let dir = p.avds().join(format!("{name}.avd"));
    let ini = p.avds().join(format!("{name}.ini"));
    for path in [&dir, &ini] {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("Không kiểm tra được {}", path.display()));
            }
            Ok(_) => bail!("Đã tồn tại {}, không ghi đè", path.display()),
        }
    }
    fs::create_dir_all(p.avds())
        .with_context(|| format!("Không tạo được thư mục {}", p.avds().display()))?;
    fs::create_dir(&dir).with_context(|| format!("Không tạo được thư mục {}", dir.display()))?;

    let write = || -> anyhow::Result<()> {
        // Marker first: a folder left by a crash can still be deleted by the app.
        fs::write(dir.join(MARKER), m.id.to_string())?;
        fill(&dir)?;
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get() as u32);
        let text: String = config(m, threads)
            .iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect();
        fs::write(dir.join("config.ini"), text)?;

        let text = format!(
            "avd.ini.encoding=UTF-8\npath={}\npath.rel=avd/{name}.avd\ntarget=android-34\n",
            std::path::absolute(&dir)?.display()
        );
        let mut file = fs::File::create_new(&ini)?;
        if let Err(e) = file.write_all(text.as_bytes()) {
            drop(file);
            let _ = fs::remove_file(&ini);
            return Err(e.into());
        }
        Ok(())
    };
    write().map_err(|e| {
        let e = e.context(format!("Không tạo được máy \"{}\"", m.name));
        match remove_tree(&dir) {
            Ok(()) => e,
            Err(left) => e.context(format!("Còn sót thư mục {} ({left})", dir.display())),
        }
    })
}

/// Canonical path of the .avd folder of machine `id`, only if it is provably ours.
fn owned(p: &Paths, id: u32) -> anyhow::Result<PathBuf> {
    let dir = p.avds().join(format!("{}.avd", avd_name(id)));
    let meta = fs::symlink_metadata(&dir)
        .with_context(|| format!("Không tìm thấy thư mục máy {}", dir.display()))?;
    if !meta.is_dir() || is_link(&meta) {
        bail!("{} không phải thư mục thật", dir.display());
    }
    let real = fs::canonicalize(&dir)?;
    if real.parent() != Some(fs::canonicalize(p.avds())?.as_path()) {
        bail!("{} nằm ngoài thư mục máy ảo", dir.display());
    }
    if fs::read(real.join(MARKER)).ok() != Some(id.to_string().into_bytes()) {
        bail!(
            "{} thiếu tệp {MARKER} đúng mã máy, RikiDroid không đụng vào",
            dir.display()
        );
    }
    Ok(real)
}

fn is_link(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

/// Fails if any `*.lock` file or folder exists. Stale locks are left for the user.
fn ensure_unlocked(dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry
            .file_name()
            .to_string_lossy()
            .to_lowercase()
            .ends_with(".lock")
        {
            bail!(
                "Máy nguồn đang được dùng (có {}). Hãy tắt máy rồi thử lại",
                path.display()
            );
        }
        let meta = entry.metadata()?;
        if meta.is_dir() && !is_link(&meta) {
            ensure_unlocked(&path)?;
        }
    }
    Ok(())
}

/// Copies the source folder `from` into `to`; `root` is the top destination folder.
fn copy_tree(
    p: &Paths,
    from: &Path,
    to: &Path,
    root: &Path,
    copy: &mut impl FnMut(&Path, &Path) -> io::Result<()>,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let lower = name.to_string_lossy().to_lowercase();
        // Snapshots and caches are disposable; the .ini files are rewritten
        // (hardware-qemu.ini by the emulator itself).
        if [MARKER, "snapshots", "config.ini", "hardware-qemu.ini"].contains(&lower.as_str())
            || lower.starts_with("cache.img")
            || lower.starts_with("tmp")
            || lower.ends_with(".tmp")
            || lower.ends_with(".temp")
        {
            continue;
        }
        let (source, target) = (entry.path(), to.join(&name));
        let meta = entry.metadata()?;
        if is_link(&meta) {
            bail!(
                "Máy nguồn chứa liên kết, không nhân bản được: {}",
                source.display()
            );
        }
        if meta.is_dir() {
            fs::create_dir(&target)?;
            copy_tree(p, &source, &target, root, copy)?;
        } else {
            copy(&source, &target)
                .with_context(|| format!("Không chép được {}", source.display()))?;
            check_backing(p, &source, &target, root)?;
        }
    }
    Ok(())
}

/// A copied qcow2 disk must not be backed by a file of another machine.
/// Backing files inside the new folder or outside all machines (SDK) are fine.
/// An absolute name of a file next to the `source` disk is made relative in the copy.
fn check_backing(p: &Paths, source: &Path, disk: &Path, root: &Path) -> anyhow::Result<()> {
    let mut file = fs::File::open(disk)?;
    let mut header = Vec::new();
    Read::by_ref(&mut file).take(20).read_to_end(&mut header)?;
    if !header.starts_with(b"QFI\xfb") {
        return Ok(());
    }
    let broken = || format!("Đĩa qcow2 bị hỏng: {}", disk.display());
    if header.len() < 20 {
        bail!(broken());
    }
    let offset = u64::from_be_bytes(header[8..16].try_into()?);
    let size = u32::from_be_bytes(header[16..20].try_into()?);
    if offset == 0 || size == 0 {
        return Ok(());
    }
    // The qcow2 format limits the name to 1023 bytes.
    if size > 1023 {
        bail!(broken());
    }
    let mut name = vec![0; size as usize];
    file.seek(SeekFrom::Start(offset)).with_context(broken)?;
    file.read_exact(&mut name).with_context(broken)?;
    let name = String::from_utf8(name).with_context(broken)?;

    let refused = || {
        format!(
            "Đĩa {} vẫn trỏ tới đĩa của máy khác ({name}), không nhân bản được",
            disk.file_name().unwrap_or_default().to_string_lossy()
        )
    };

    // `json:{…}` and `protocol:` names are not paths: refuse any that mentions a machine.
    let plain = name.strip_prefix(r"\\?\").unwrap_or(&name);
    if plain.char_indices().any(|(i, c)| c == ':' && i != 1) {
        if name.to_lowercase().contains(".avd") {
            bail!(refused());
        }
        return Ok(());
    }

    let named = Path::new(&name);
    if named.is_absolute()
        && let (Some(file_name), Some(parent), Some(own)) =
            (named.file_name(), named.parent(), source.parent())
        && comparable(parent)? == comparable(own)?
    {
        return set_backing(disk, offset, size, &file_name.to_string_lossy())
            .with_context(|| format!("Không sửa được đĩa {}", disk.display()));
    }

    // `join` keeps an absolute name as it is.
    let backing = comparable(&disk.parent().unwrap_or(root).join(&name))?;
    let inside =
        |dir: &Path| -> io::Result<bool> { Ok(Path::new(&backing).starts_with(comparable(dir)?)) };
    if inside(&p.avds())? && !inside(root)? {
        bail!(refused());
    }
    Ok(())
}

/// Writes a shorter backing file name over the old one in a qcow2 header.
fn set_backing(disk: &Path, offset: u64, old_size: u32, name: &str) -> io::Result<()> {
    if fs::metadata(disk)?.permissions().readonly() {
        // SAFETY: a plain call with a valid, NUL-terminated path.
        unsafe { SetFileAttributesW(&HSTRING::from(disk), FILE_ATTRIBUTE_NORMAL) }?;
    }
    let mut file = fs::OpenOptions::new().write(true).open(disk)?;
    let mut bytes = name.as_bytes().to_vec();
    bytes.resize(old_size as usize, 0);
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(&bytes)?;
    file.seek(SeekFrom::Start(16))?;
    file.write_all(&(name.len() as u32).to_be_bytes())
}

/// Absolute, lower-case, links resolved when the file exists: comparable on Windows.
fn comparable(path: &Path) -> io::Result<String> {
    let real = match fs::canonicalize(path) {
        Ok(real) => real,
        Err(_) => std::path::absolute(path)?,
    };
    let text = real.to_string_lossy().to_lowercase().replace('/', "\\");
    Ok(text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned())
}

/// Deletes a machine's folder and .ini. Safe to call again after a failure.
pub fn delete(p: &Paths, m: &Machine, typed_name: &str) -> anyhow::Result<()> {
    if typed_name != m.name {
        bail!("Tên gõ vào không khớp, chưa xoá máy \"{}\"", m.name);
    }
    let name = avd_name(m.id);
    let dir = p.avds().join(format!("{name}.avd"));
    let ini = p.avds().join(format!("{name}.ini"));
    let failed = || format!("Chưa xoá hết máy \"{}\". Hãy tắt máy rồi xoá lại", m.name);

    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(failed),
        // Empty real folder: an earlier delete stopped right after the marker.
        Ok(meta) if meta.is_dir() && !is_link(&meta) && fs::read_dir(&dir)?.next().is_none() => {
            remove_tree(&dir).with_context(failed)?;
        }
        Ok(_) => {
            let real = owned(p, m.id)?;
            // The marker goes last, so an interrupted delete can be retried.
            for entry in fs::read_dir(&real)? {
                let entry = entry?;
                if !entry.file_name().eq_ignore_ascii_case(MARKER) {
                    remove_tree(&entry.path()).with_context(failed)?;
                }
            }
            remove_tree(&real.join(MARKER)).with_context(failed)?;
            remove_tree(&real).with_context(failed)?;
        }
    }
    match fs::remove_file(&ini) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).with_context(failed),
        _ => Ok(()),
    }
}

/// Removes a file or folder tree. Junctions and symlinks are removed themselves,
/// never followed. Read-only attributes are cleared on the way.
fn remove_tree(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_attributes() & FILE_ATTRIBUTE_READONLY.0 != 0 {
        // Acts on a link itself, not on its target.
        unsafe { SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_NORMAL) }?;
    }
    // Directory bit, also set on junctions and directory symlinks.
    let is_dir = meta.file_attributes() & 0x10 != 0;
    if !is_dir {
        return fs::remove_file(path);
    }
    if !is_link(&meta) {
        for entry in fs::read_dir(path)? {
            remove_tree(&entry?.path())?;
        }
    }
    fs::remove_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Gfx, Mode};
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;

    /// Unique temp folder, removed on drop (without following junctions).
    struct Tmp(Paths);

    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
            let root = std::env::temp_dir().join(format!(
                "rikidroid-avd-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&root).unwrap();
            Tmp(Paths { root })
        }
        fn dir(&self, id: u32) -> PathBuf {
            self.0.avds().join(format!("riki_{id}.avd"))
        }
        fn ini(&self, id: u32) -> PathBuf {
            self.0.avds().join(format!("riki_{id}.ini"))
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = remove_tree(&self.0.root);
        }
    }

    fn machine(id: u32, name: &str, mode: Mode) -> Machine {
        Machine {
            id,
            name: name.to_owned(),
            mode,
            gfx: Gfx::Auto,
            slim: false,
        }
    }

    fn get(cfg: &[(String, String)], key: &str) -> String {
        cfg.iter().find(|(k, _)| k == key).unwrap().1.clone()
    }

    fn put(path: PathBuf, data: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn junction(link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([link, target])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn qcow2(backing: &str) -> Vec<u8> {
        let mut h = vec![0u8; 72];
        h[..4].copy_from_slice(b"QFI\xfb");
        h[4..8].copy_from_slice(&3u32.to_be_bytes());
        h[8..16].copy_from_slice(&72u64.to_be_bytes());
        h[16..20].copy_from_slice(&(backing.len() as u32).to_be_bytes());
        h.extend_from_slice(backing.as_bytes());
        h
    }

    /// Every file and folder under `dir` with file contents, for "nothing changed" checks.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                out.push((path.clone(), Vec::new()));
                out.extend(snapshot(&path));
            } else {
                out.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn lite_config_values() {
        let cfg = config(&machine(1, "Máy 1\u{7}", Mode::Lite), 16);
        for (key, value) in [
            ("AvdId", "riki_1"),
            ("avd.ini.displayname", "Máy 1"),
            ("hw.ramSize", "2048"),
            ("hw.cpu.ncore", "2"),
            ("hw.lcd.width", "720"),
            ("hw.lcd.height", "1280"),
            ("hw.lcd.density", "320"),
            ("hw.gpu.mode", "host"),
        ] {
            assert_eq!(get(&cfg, key), value, "{key}");
        }
        let mut m = machine(2, "b", Mode::Smooth);
        m.gfx = Gfx::Cpu;
        let cfg = config(&m, 16);
        assert_eq!(get(&cfg, "hw.lcd.density"), "420");
        assert_eq!(get(&cfg, "hw.gpu.mode"), "swiftshader_indirect");
    }

    #[test]
    fn cores_capped_by_host() {
        let m = machine(1, "a", Mode::Smooth);
        assert_eq!(get(&config(&m, 2), "hw.cpu.ncore"), "2");
        assert_eq!(get(&config(&m, 16), "hw.cpu.ncore"), "4");
    }

    #[test]
    fn create_writes_layout_and_refuses_existing() {
        let t = Tmp::new("create");
        let m = machine(1, "Máy 1", Mode::Lite);
        create(&t.0, &m).unwrap();
        assert_eq!(
            fs::read_to_string(t.dir(1).join(".rikidroid")).unwrap(),
            "1"
        );
        let ini = fs::read_to_string(t.ini(1)).unwrap();
        assert!(ini.contains("path.rel=avd/riki_1.avd\n"), "{ini}");
        assert!(ini.contains("target=android-34\n"), "{ini}");
        assert!(
            fs::read_to_string(t.dir(1).join("config.ini"))
                .unwrap()
                .contains("avd.ini.displayname=Máy 1\n")
        );

        let before = snapshot(&t.0.root);
        assert!(create(&t.0, &m).is_err());
        assert_eq!(snapshot(&t.0.root), before);

        // Only the .ini left over: still refused, and no folder is made.
        put(t.ini(2), b"old");
        assert!(create(&t.0, &machine(2, "b", Mode::Lite)).is_err());
        assert!(!t.dir(2).exists());
        assert_eq!(fs::read(t.ini(2)).unwrap(), b"old");
    }

    #[test]
    fn delete_needs_exact_name() {
        let t = Tmp::new("name");
        let m = machine(1, "Máy A", Mode::Lite);
        create(&t.0, &m).unwrap();
        for typed in ["máy a", "Máy A ", " Máy A", "Máy", ""] {
            assert!(delete(&t.0, &m, typed).is_err(), "{typed:?}");
        }
        assert!(t.dir(1).join("config.ini").exists() && t.ini(1).exists());
        delete(&t.0, &m, "Máy A").unwrap();
        assert!(!t.dir(1).exists() && !t.ini(1).exists());
    }

    #[test]
    fn delete_refuses_without_marker() {
        let t = Tmp::new("marker");
        let m = machine(1, "a", Mode::Lite);
        create(&t.0, &m).unwrap();
        let marker = t.dir(1).join(".rikidroid");
        for content in [Some("2"), Some("1\n"), None] {
            match content {
                Some(c) => fs::write(&marker, c).unwrap(),
                None => fs::remove_file(&marker).unwrap(),
            }
            assert!(delete(&t.0, &m, "a").is_err(), "{content:?}");
            assert!(t.dir(1).join("config.ini").exists() && t.ini(1).exists());
        }
    }

    #[test]
    fn delete_does_not_follow_junction() {
        let t = Tmp::new("junction");
        let m = machine(1, "a", Mode::Lite);
        create(&t.0, &m).unwrap();
        let outside = t.0.root.join("outside");
        put(outside.join("keep.txt"), b"keep");
        junction(&t.dir(1).join("link"), &outside);
        put(t.dir(1).join("sub/ro.img"), b"x");
        junction(&t.dir(1).join("sub").join("link"), &outside);
        for f in [t.dir(1).join("sub/ro.img"), t.dir(1).join("sub")] {
            assert!(
                Command::new("attrib")
                    .arg("+r")
                    .arg(f)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        delete(&t.0, &m, "a").unwrap();
        assert!(!t.dir(1).exists());
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");

        // The .avd folder itself is a junction: refused, target untouched.
        put(outside.join(".rikidroid"), b"2");
        junction(&t.dir(2), &outside);
        assert!(delete(&t.0, &machine(2, "b", Mode::Lite), "b").is_err());
        assert!(t.dir(2).exists());
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
    }

    #[test]
    fn interrupted_delete_can_be_retried() {
        let t = Tmp::new("retry");
        let m = machine(1, "a", Mode::Lite);
        create(&t.0, &m).unwrap();
        put(t.dir(1).join("busy.img"), b"x");
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(t.dir(1).join("busy.img"))
            .unwrap();
        assert!(delete(&t.0, &m, "a").is_err());
        assert!(t.dir(1).join(".rikidroid").exists() && t.ini(1).exists());
        drop(held);
        delete(&t.0, &m, "a").unwrap();
        assert!(!t.dir(1).exists() && !t.ini(1).exists());

        // Stopped after the marker went, or after the folder went.
        fs::create_dir(t.dir(1)).unwrap();
        put(t.ini(1), b"x");
        delete(&t.0, &m, "a").unwrap();
        put(t.ini(1), b"x");
        delete(&t.0, &m, "a").unwrap();
        assert!(!t.dir(1).exists() && !t.ini(1).exists());
    }

    #[test]
    fn clone_drops_snapshots_and_rewrites_paths() {
        let t = Tmp::new("clone");
        let src = machine(1, "nguồn", Mode::Lite);
        create(&t.0, &src).unwrap();
        let sdk = t.0.sdk().join("system.img");
        put(sdk.clone(), b"sdk");
        for (name, data) in [
            ("userdata-qemu.img", b"data".to_vec()),
            ("userdata-qemu.img.qcow2", qcow2("userdata-qemu.img")),
            ("system.img.qcow2", qcow2(sdk.to_str().unwrap())),
            ("data/misc/a.txt", b"a".to_vec()),
            ("snapshots/default_boot/ram.bin", b"s".to_vec()),
            ("cache.img", b"c".to_vec()),
            ("cache.img.qcow2", b"c".to_vec()),
            ("hardware-qemu.ini", b"riki_1".to_vec()),
            ("tmpAdbCmds/x", b"t".to_vec()),
            ("a.tmp", b"t".to_vec()),
        ] {
            put(t.dir(1).join(name), &data);
        }
        let before = snapshot(&t.dir(1));

        clone_to(&t.0, &src, &machine(2, "bản sao", Mode::Smooth)).unwrap();

        assert_eq!(snapshot(&t.dir(1)), before);
        for gone in [
            "snapshots",
            "cache.img",
            "cache.img.qcow2",
            "hardware-qemu.ini",
            "tmpAdbCmds",
            "a.tmp",
        ] {
            assert!(!t.dir(2).join(gone).exists(), "{gone}");
        }
        assert_eq!(
            fs::read(t.dir(2).join("userdata-qemu.img")).unwrap(),
            b"data"
        );
        assert_eq!(fs::read(t.dir(2).join("data/misc/a.txt")).unwrap(), b"a");
        assert_eq!(
            fs::read_to_string(t.dir(2).join(".rikidroid")).unwrap(),
            "2"
        );
        for f in [t.ini(2), t.dir(2).join("config.ini")] {
            assert!(!fs::read_to_string(f).unwrap().contains("riki_1"));
        }
    }

    #[test]
    fn clone_refuses_backing_into_source() {
        let t = Tmp::new("backing");
        let src = machine(1, "a", Mode::Lite);
        create(&t.0, &src).unwrap();
        put(t.dir(1).join("u.img"), b"x");
        put(t.dir(1).join("sub/u.img"), b"x");
        let other = t.dir(1).join("sub/u.img").to_str().unwrap().to_owned();
        let sibling = t.dir(1).join("u.img").to_str().unwrap().to_owned();
        for backing in [
            other.clone(),
            other.to_uppercase().replace('\\', "/"),
            "../riki_1.avd/u.img".to_owned(),
            format!(
                r#"json:{{"file":{{"filename":"{}"}}}}"#,
                sibling.replace('\\', "/")
            ),
            format!("file:{sibling}"),
        ] {
            put(t.dir(1).join("u.img.qcow2"), &qcow2(&backing));
            let err = clone_to(&t.0, &src, &machine(2, "b", Mode::Lite)).unwrap_err();
            assert!(format!("{err:#}").contains("u.img.qcow2"), "{err:#}");
            assert!(!t.dir(2).exists() && !t.ini(2).exists(), "{backing}");
        }
    }

    #[test]
    fn clone_refuses_locked_source() {
        let t = Tmp::new("lock");
        let src = machine(1, "a", Mode::Lite);
        let dst = machine(2, "b", Mode::Lite);
        create(&t.0, &src).unwrap();
        for lock in ["hardware-qemu.ini.lock/pid", "multiinstance.lock"] {
            put(t.dir(1).join(lock), b"1");
            assert!(clone_to(&t.0, &src, &dst).is_err(), "{lock}");
            assert!(t.dir(1).join(lock).exists());
            assert!(!t.dir(2).exists() && !t.ini(2).exists());
            remove_tree(&t.dir(1).join(lock.split('/').next().unwrap())).unwrap();
        }
        clone_to(&t.0, &src, &dst).unwrap();
    }

    #[test]
    fn clone_rewrites_absolute_sibling_backing() {
        let t = Tmp::new("sibling");
        let src = machine(1, "a", Mode::Lite);
        create(&t.0, &src).unwrap();
        put(t.dir(1).join("data/u.img"), b"x");
        let absolute = t.dir(1).join("data/u.img").to_str().unwrap().to_owned();
        let mixed = absolute
            .to_uppercase()
            .replace("U.IMG", "u.img")
            .replace('\\', "/");
        put(t.dir(1).join("data/u.img.qcow2"), &qcow2(&absolute));
        put(t.dir(1).join("data/v.img.qcow2"), &qcow2(&mixed));
        put(t.dir(1).join("data/w.img.qcow2"), &qcow2("u.img"));
        // Read-only disks stay read-only after the copy and must still be rewritten.
        let locked = t.dir(1).join("data/v.img.qcow2");
        let mut perms = fs::metadata(&locked).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&locked, perms).unwrap();
        let before = snapshot(&t.dir(1));

        clone_to(&t.0, &src, &machine(2, "b", Mode::Lite)).unwrap();

        assert_eq!(snapshot(&t.dir(1)), before);
        for (name, old) in [("u", &absolute), ("v", &mixed), ("w", &"u.img".to_owned())] {
            let mut want = qcow2("u.img");
            want.resize(72 + old.len(), 0);
            let got = fs::read(t.dir(2).join(format!("data/{name}.img.qcow2"))).unwrap();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn failed_clone_removes_partial() {
        let t = Tmp::new("partial");
        let src = machine(1, "a", Mode::Lite);
        create(&t.0, &src).unwrap();
        put(t.dir(1).join("a.img"), b"a");
        put(t.dir(1).join("b.img"), b"b");
        let before = snapshot(&t.0.root);
        let mut copied = 0;
        let result = clone_with(&t.0, &src, &machine(2, "b", Mode::Lite), |from, to| {
            if copied == 1 {
                return Err(io::Error::other("disk full"));
            }
            copied += 1;
            fs::copy(from, to).map(drop)
        });
        assert!(result.is_err());
        assert_eq!(copied, 1);
        assert_eq!(snapshot(&t.0.root), before);

        // A destination that already exists is refused and kept.
        put(t.dir(2).join("mine.txt"), b"m");
        assert!(clone_to(&t.0, &src, &machine(2, "b", Mode::Lite)).is_err());
        assert_eq!(fs::read(t.dir(2).join("mine.txt")).unwrap(), b"m");
    }
}
