//! Download and install the Android SDK parts.

use crate::model::Paths;
use anyhow::{Context, Result, anyhow, bail, ensure};
use roxmltree::Node;
use sha1::{Digest, Sha1};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::HSTRING;
use zip::ZipArchive;

pub const REPO_URL: &str = "https://dl.google.com/android/repository/repository2-3.xml";
pub const SYSIMG_URL: &str =
    "https://dl.google.com/android/repository/sys-img/google_apis_playstore/sys-img2-3.xml";

pub const IDS: [&str; 3] = [
    "platform-tools",
    "emulator",
    "system-images;android-34;google_apis_playstore;x86_64",
];

/// Install folder under the SDK root and the file proving it is there, in `IDS` order.
const LAYOUT: [(&str, &str); 3] = [
    ("platform-tools", "adb.exe"),
    ("emulator", "emulator.exe"),
    (
        "system-images/android-34/google_apis_playstore/x86_64",
        "system.img",
    ),
];

const MIN_FREE: u64 = 12 << 30;

pub struct Package {
    pub id: String,
    pub url: String,
    pub size: u64,
    pub sha1: String,
    pub license: String,
}

fn is_google(url: &str) -> bool {
    url.starts_with("https://dl.google.com/")
}

fn check_url(url: &str) -> Result<()> {
    ensure!(
        is_google(url),
        "Địa chỉ tải không thuộc https://dl.google.com: {url}"
    );
    Ok(())
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|c| c.has_tag_name(name))
}

fn text<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name)?.text().map(str::trim)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "Đã hủy tải");
    Ok(())
}

/// `dest` with `suffix` appended to its folder name.
fn sibling(dest: &Path, suffix: &str) -> Result<PathBuf> {
    let mut name = dest
        .file_name()
        .context("Thư mục cài không hợp lệ")?
        .to_owned();
    name.push(suffix);
    Ok(dest.with_file_name(name))
}

fn remove_dir(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("Không xóa được {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// Newest stable release of `id` that runs on Windows x64.
pub fn parse(xml: &str, base_url: &str, id: &str) -> Result<Package> {
    let doc = roxmltree::Document::parse(xml).context("Danh mục gói Android không đọc được")?;
    let (_, node, archive) = doc
        .descendants()
        .filter(|n| {
            n.has_tag_name("remotePackage")
                && n.attribute("path") == Some(id)
                && n.attribute("obsolete") != Some("true")
                && child(*n, "channelRef").and_then(|c| c.attribute("ref")) == Some("channel-0")
        })
        .filter_map(|n| {
            let archive = child(n, "archives")?.children().find(|a| {
                a.has_tag_name("archive")
                    && text(*a, "host-os").is_none_or(|os| os == "windows")
                    && text(*a, "host-arch").is_none_or(|arch| arch == "x64")
            })?;
            let rev = child(n, "revision")?;
            let rev = ["major", "minor", "micro"].map(|k| {
                text(rev, k)
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0)
            });
            Some((rev, n, archive))
        })
        .max_by_key(|c| c.0)
        .ok_or_else(|| anyhow!("Không tìm thấy bản ổn định cho Windows của gói {id}"))?;

    let missing = |what: &str| anyhow!("Danh mục thiếu {what} của gói {id}");
    let complete = child(archive, "complete").ok_or_else(|| missing("tệp tải"))?;
    let size = text(complete, "size")
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .ok_or_else(|| missing("dung lượng"))?;
    let sha1 = child(complete, "checksum")
        .filter(|c| c.attribute("type").is_none_or(|t| t == "sha1"))
        .and_then(|c| c.text())
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| missing("mã kiểm tra SHA-1"))?;
    let license = child(node, "uses-license")
        .and_then(|u| u.attribute("ref"))
        .and_then(|r| {
            doc.descendants()
                .find(|n| n.has_tag_name("license") && n.attribute("id") == Some(r))
        })
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| missing("giấy phép"))?;
    let url = text(complete, "url").ok_or_else(|| missing("địa chỉ tải"))?;
    let url = if url.contains("://") {
        url.to_string()
    } else {
        let dir = base_url.rfind('/').map_or(base_url, |i| &base_url[..=i]);
        format!("{dir}{url}")
    };
    check_url(&url)?;
    Ok(Package {
        id: id.to_string(),
        url,
        size,
        sha1,
        license: license.to_string(),
    })
}

/// Reads Google's current manifests: the packages to install, in `IDS` order.
pub fn fetch() -> Result<Vec<Package>> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(std::time::Duration::from_secs(60)))
            .build(),
    );
    let get = |url: &str| -> Result<String> {
        let mut response = agent
            .get(url)
            .call()
            .context("Không kết nối được máy chủ Google")?;
        let body = response.body_mut().with_config().limit(50 << 20);
        Ok(body.read_to_string()?)
    };
    let (repo, images) = (get(REPO_URL)?, get(SYSIMG_URL)?);
    IDS.iter()
        .map(|id| match id.starts_with("system-images") {
            true => parse(&images, SYSIMG_URL, id),
            false => parse(&repo, REPO_URL, id),
        })
        .collect()
}

/// Downloads into `part`, resuming what is already there, then verifies size and SHA-1.
/// `on` receives the total bytes so far.
pub fn download(
    p: &Package,
    part: &Path,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(u64),
) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(part)
        .with_context(|| format!("Không mở được tệp {}", part.display()))?;
    let mut have = file.metadata()?.len();
    if have > p.size {
        have = 0;
    }
    file.set_len(have)?;
    let mut buf = vec![0u8; 64 * 1024];

    if have < p.size {
        check_cancel(cancel)?;
        let mut config = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            // Idle limit, not a total one: big downloads may take hours.
            .timeout_per_read(Some(Duration::from_secs(60)))
            .accept_encoding("identity");
        if is_google(&p.url) {
            // A redirect is then returned as a 3xx status and refused below.
            config = config.max_redirects(0).https_only(true);
        }
        let mut request = ureq::Agent::new_with_config(config.build()).get(&p.url);
        if have > 0 {
            request = request.header("Range", format!("bytes={have}-"));
        }
        let response = request.call().context("Không kết nối được để tải")?;
        match response.status().as_u16() {
            206 => {
                let range = response
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok());
                if !range.is_some_and(|r| r.starts_with(&format!("bytes {have}-"))) {
                    file.set_len(0)?;
                    bail!("Máy chủ trả sai đoạn dữ liệu, hãy thử tải lại");
                }
            }
            200 => {
                have = 0;
                file.set_len(0)?;
            }
            status => bail!("Máy chủ trả lỗi {status} khi tải"),
        }
        file.seek(SeekFrom::Start(have))?;
        let mut body = response.into_body().into_reader();
        loop {
            check_cancel(cancel)?;
            let n = body.read(&mut buf).context("Mất kết nối khi đang tải")?;
            if n == 0 {
                break;
            }
            if have + n as u64 > p.size {
                drop(file);
                fs::remove_file(part)?;
                bail!("Máy chủ gửi nhiều dữ liệu hơn dự kiến");
            }
            file.write_all(&buf[..n])?;
            have += n as u64;
            on(have);
        }
        ensure!(
            have == p.size,
            "Tải chưa đủ dữ liệu, hãy thử lại để tải tiếp"
        );
    } else {
        on(have);
    }

    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha1::new();
    loop {
        check_cancel(cancel)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !actual.eq_ignore_ascii_case(&p.sha1) {
        drop(file);
        fs::remove_file(part)?;
        bail!("Tệp tải về bị hỏng (sai mã SHA-1), hãy tải lại");
    }
    Ok(())
}

/// Unpacks `zip` into `dest`, replacing it only once everything has been extracted.
pub fn extract(zip: &Path, dest: &Path) -> Result<()> {
    let mut archive = ZipArchive::new(File::open(zip)?).context("Tệp zip bị hỏng")?;

    // Check every entry before writing anything.
    let mut entries = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).context("Tệp zip bị hỏng")?;
        let name = entry.name().context("Tệp zip bị hỏng")?;
        let parts: Vec<String> = name
            .split(['/', '\\'])
            .filter(|c| !c.is_empty() && *c != ".")
            .map(str::to_string)
            .collect();
        ensure!(
            !name.starts_with(['/', '\\'])
                && !name.contains(':')
                && !parts.iter().any(|c| c == "..")
                && !entry.is_symlink(),
            "Tệp zip chứa mục không an toàn: {name}"
        );
        entries.push((parts, entry.is_dir()));
    }
    // Google's zips wrap everything in one folder; drop it.
    let top = entries
        .first()
        .and_then(|(parts, _)| parts.first())
        .cloned();
    let strip = usize::from(top.is_some_and(|top| {
        entries
            .iter()
            .all(|(parts, is_dir)| parts.first() == Some(&top) && (*is_dir || parts.len() > 1))
    }));

    let staging = sibling(dest, ".staging")?;
    let old = sibling(dest, ".old")?;
    remove_dir(&staging)?;
    fs::create_dir_all(&staging)?;
    let result = (|| {
        for (i, (parts, is_dir)) in entries.iter().enumerate() {
            let mut path = staging.clone();
            path.extend(parts.iter().skip(strip));
            if *is_dir {
                fs::create_dir_all(&path)?;
                continue;
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            std::io::copy(&mut archive.by_index(i)?, &mut File::create_new(&path)?)?;
        }
        remove_dir(&old)?;
        let had_old = dest.exists();
        if had_old {
            fs::rename(dest, &old)?;
        }
        if let Err(e) = fs::rename(&staging, dest) {
            if had_old {
                fs::rename(&old, dest)?;
            }
            return Err(e.into());
        }
        anyhow::Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    } else {
        // Best effort: a locked leftover is cleared on the next install.
        let _ = fs::remove_dir_all(&old);
    }
    result.with_context(|| format!("Không giải nén được vào {}", dest.display()))
}

fn present(p: &Paths, (dir, marker): (&str, &str)) -> bool {
    p.sdk().join(dir).join(marker).is_file()
}

pub fn installed(p: &Paths) -> bool {
    LAYOUT.into_iter().all(|l| present(p, l))
}

/// `have` is what an earlier attempt already put on disk; it counts towards the 12 GB.
fn check_space(free: u64, have: u64) -> Result<()> {
    let need = MIN_FREE.saturating_sub(have);
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    ensure!(
        free >= need,
        "Ổ đĩa chỉ còn trống {:.1} GB, cần ít nhất {:.1} GB để cài Android",
        gb(free),
        gb(need)
    );
    Ok(())
}

pub fn install(
    p: &Paths,
    pkgs: &[Package],
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&str, f32),
) -> Result<()> {
    install_with(p, pkgs, check_url, free_space, cancel, on)
}

fn free_space(dir: &Path) -> Result<u64> {
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path and a valid out pointer.
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir.as_os_str()), Some(&mut free), None, None) }
        .context("Không đọc được dung lượng trống của ổ đĩa")?;
    Ok(free)
}

/// `install` with the host rule and the disk query passed in, for tests.
fn install_with(
    p: &Paths,
    pkgs: &[Package],
    check_url: fn(&str) -> Result<()>,
    free_space: impl FnOnce(&Path) -> Result<u64>,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(&str, f32),
) -> Result<()> {
    let sdk = p.sdk();
    let downloads = sdk.join(".downloads");
    // Named by hash, so a newer release never resumes an older file.
    let part_of = |pkg: &Package| downloads.join(format!("{}.zip.part", pkg.sha1));
    let mut todo = Vec::new();
    // Estimate of what is already on disk: present packages and partial downloads.
    let mut have = 0u64;
    for pkg in pkgs {
        let layout = IDS
            .iter()
            .position(|id| *id == pkg.id)
            .map(|i| LAYOUT[i])
            .ok_or_else(|| anyhow!("Gói không được hỗ trợ: {}", pkg.id))?;
        if present(p, layout) {
            have += pkg.size;
        } else {
            check_url(&pkg.url)?;
            have += fs::metadata(part_of(pkg)).map_or(0, |m| m.len().min(pkg.size));
            todo.push((pkg, layout.0));
        }
    }
    if todo.is_empty() {
        return Ok(());
    }

    fs::create_dir_all(&downloads)
        .with_context(|| format!("Không tạo được thư mục {}", downloads.display()))?;
    check_space(free_space(&sdk)?, have)?;

    for (pkg, dir) in todo {
        let part = part_of(pkg);
        download(pkg, &part, cancel, &mut |n| {
            on(&pkg.id, (n as f64 / pkg.size as f64) as f32)
        })?;
        check_cancel(cancel)?;
        extract(&part, &sdk.join(dir))?;
        fs::remove_file(&part)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::thread::JoinHandle;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    const REPO: &str = include_str!("../tests/data/repo.xml");
    const SYSIMG: &str = include_str!("../tests/data/sysimg.xml");

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("rikidroid-sdk-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn data() -> Vec<u8> {
        (0..200_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn hex_sha1(b: &[u8]) -> String {
        Sha1::digest(b).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn package(url: &str, data: &[u8]) -> Package {
        Package {
            id: IDS[0].into(),
            url: url.into(),
            size: data.len() as u64,
            sha1: hex_sha1(data),
            license: "x".into(),
        }
    }

    /// Serves one request and returns the Range header it saw.
    fn serve(data: Vec<u8>, honor_range: bool) -> (String, JoinHandle<Option<usize>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.zip", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut range = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    range = v.trim().trim_end_matches('-').parse::<usize>().ok();
                }
            }
            let (head, body) = match range.filter(|_| honor_range) {
                Some(n) => (
                    format!(
                        "206 Partial Content\r\nContent-Range: bytes {n}-{}/{}",
                        data.len() - 1,
                        data.len()
                    ),
                    &data[n..],
                ),
                None => ("200 OK".into(), &data[..]),
            };
            // The client may hang up early (cancel), so write errors are fine.
            let _ = write!(
                s,
                "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(body);
            range
        });
        (url, handle)
    }

    fn run(p: &Package, part: &Path) -> Result<()> {
        download(p, part, &AtomicBool::new(false), &mut |_| {})
    }

    #[test]
    fn picks_stable_windows_archive() {
        let p = parse(REPO, REPO_URL, IDS[0]).unwrap();
        assert_eq!(
            p.url,
            "https://dl.google.com/android/repository/platform-tools_r37.0.3-win.zip"
        );
        assert_eq!((p.size, p.sha1), (1234, "ab".repeat(20)));
        assert_eq!(p.license, "Sample licence text.\nSecond line.");
        let e = parse(REPO, REPO_URL, IDS[1]).unwrap();
        assert!(e.url.ends_with("/emulator-windows_x64-1.zip"));
        let s = parse(SYSIMG, SYSIMG_URL, IDS[2]).unwrap();
        assert_eq!(
            s.url,
            "https://dl.google.com/android/repository/sys-img/google_apis_playstore/x86_64-34_r14.zip"
        );
        assert!(parse(REPO, REPO_URL, IDS[2]).is_err());
    }

    #[test]
    fn rejects_missing_fields() {
        for (from, to) in [
            ("<size>1234</size>", ""),
            (&*"ab".repeat(20), ""),
            ("ref=\"sample-license\"", "ref=\"nope\""),
        ] {
            let xml = REPO.replace(from, to);
            assert!(parse(&xml, REPO_URL, IDS[0]).is_err(), "{from}");
        }
    }

    #[test]
    fn rejects_url_off_google() {
        for bad in [
            "https://evil.example/a.zip",
            "http://dl.google.com/a.zip",
            "https://dl.google.com.evil.example/a.zip",
        ] {
            let xml = REPO.replace("platform-tools_r37.0.3-win.zip", bad);
            assert!(parse(&xml, REPO_URL, IDS[0]).is_err(), "{bad}");

            let t = Temp::new();
            let p = Paths { root: t.0.clone() };
            let pkg = package(bad, b"x");
            let r = install(&p, &[pkg], &AtomicBool::new(false), &mut |_, _| {});
            assert!(r.unwrap_err().to_string().contains("dl.google.com"));
        }
    }

    #[test]
    fn resumes_partial_download() {
        let (t, data) = (Temp::new(), data());
        let part = t.0.join("a.part");
        fs::write(&part, &data[..100_000]).unwrap();
        let (url, server) = serve(data.clone(), true);
        let mut last = 0;
        download(
            &package(&url, &data),
            &part,
            &AtomicBool::new(false),
            &mut |n| last = n,
        )
        .unwrap();
        assert_eq!(server.join().unwrap(), Some(100_000));
        assert_eq!(fs::read(&part).unwrap(), data);
        assert_eq!(last, data.len() as u64);
    }

    #[test]
    fn restarts_when_server_ignores_range() {
        let (t, data) = (Temp::new(), data());
        let part = t.0.join("a.part");
        fs::write(&part, vec![7u8; 100_000]).unwrap();
        let (url, server) = serve(data.clone(), false);
        run(&package(&url, &data), &part).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(&part).unwrap(), data);
    }

    #[test]
    fn full_part_is_only_hashed() {
        let (t, data) = (Temp::new(), data());
        let part = t.0.join("a.part");
        fs::write(&part, &data).unwrap();
        // Nothing listens here: any request would fail.
        run(&package("http://127.0.0.1:1/a.zip", &data), &part).unwrap();
    }

    #[test]
    fn oversized_part_starts_over() {
        let (t, data) = (Temp::new(), data());
        let part = t.0.join("a.part");
        fs::write(&part, vec![7u8; data.len() + 1]).unwrap();
        let (url, server) = serve(data.clone(), true);
        run(&package(&url, &data), &part).unwrap();
        assert_eq!(server.join().unwrap(), None);
        assert_eq!(fs::read(&part).unwrap(), data);
    }

    #[test]
    fn never_writes_past_size() {
        let (t, data) = (Temp::new(), data());
        let part = t.0.join("a.part");
        let (url, server) = serve(data.clone(), true);
        let mut most = 0;
        let r = download(
            &package(&url, &data[..1000]),
            &part,
            &AtomicBool::new(false),
            &mut |n| most = most.max(n),
        );
        server.join().unwrap();
        assert!(r.is_err() && most <= 1000 && !part.exists());
    }

    #[test]
    fn bad_sha1_deletes_part() {
        let (t, data) = (Temp::new(), data());
        let part = t.0.join("a.part");
        let (url, server) = serve(data.clone(), true);
        let mut p = package(&url, &data);
        p.sha1 = "0".repeat(40);
        assert!(run(&p, &part).is_err());
        server.join().unwrap();
        assert!(!part.exists());
    }

    #[test]
    fn cancel_keeps_part() {
        let (t, data) = (Temp::new(), data());
        let part = t.0.join("a.part");
        let (url, server) = serve(data.clone(), true);
        let cancel = AtomicBool::new(false);
        let r = download(&package(&url, &data), &part, &cancel, &mut |_| {
            cancel.store(true, Ordering::Relaxed)
        });
        server.join().unwrap();
        assert!(r.is_err());
        let kept = fs::read(&part).unwrap();
        assert!(!kept.is_empty() && kept.len() < data.len());
        assert_eq!(kept, data[..kept.len()]);
    }

    fn make_zip(path: &Path, entries: &[(&str, &str)]) {
        let mut z = ZipWriter::new(File::create(path).unwrap());
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, body) in entries {
            z.start_file(*name, opts).unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn rejects_zip_slip() {
        let t = Temp::new();
        let zip = t.0.join("a.zip");
        for bad in [
            "../x.txt",
            "a/..\\..\\x.txt",
            "/x.txt",
            "\\x.txt",
            "C:/x.txt",
        ] {
            make_zip(&zip, &[("a/ok.txt", "ok"), (bad, "bad")]);
            assert!(extract(&zip, &t.0.join("dest")).is_err(), "{bad}");
            assert_eq!(names(&t.0), ["a.zip"], "{bad}");
        }
        let mut z = ZipWriter::new(File::create(&zip).unwrap());
        z.add_symlink("a/link", "../../x", SimpleFileOptions::default())
            .unwrap();
        z.finish().unwrap();
        assert!(extract(&zip, &t.0.join("dest")).is_err());
        assert_eq!(names(&t.0), ["a.zip"]);
    }

    #[test]
    fn extracts_into_vietnamese_path() {
        let t = Temp::new();
        let zip = t.0.join("a.zip");
        let dest = t.0.join("Nguyễn An").join("sdk").join("platform-tools");
        make_zip(
            &zip,
            &[
                ("platform-tools/adb.exe", "1"),
                ("platform-tools/lib/a", "2"),
            ],
        );
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("old.txt"), "old").unwrap();
        fs::create_dir_all(dest.with_file_name("platform-tools.staging").join("junk")).unwrap();
        extract(&zip, &dest).unwrap();
        assert_eq!(names(&dest), ["adb.exe", "lib"]);
        assert_eq!(names(dest.parent().unwrap()), ["platform-tools"]);

        // Without a shared top folder nothing is stripped.
        make_zip(&zip, &[("x/a", "1"), ("b", "2")]);
        extract(&zip, &dest).unwrap();
        assert_eq!(names(&dest), ["b", "x"]);
    }

    #[test]
    fn failed_extract_keeps_old_install() {
        let t = Temp::new();
        let zip = t.0.join("a.zip");
        let dest = t.0.join("dest");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("old.txt"), "old").unwrap();
        // "a" is both a file and a folder, so writing the second entry fails.
        make_zip(&zip, &[("a", "1"), ("a/b", "2")]);
        assert!(extract(&zip, &dest).is_err());
        assert_eq!(names(&t.0), ["a.zip", "dest"]);
        assert_eq!(names(&dest), ["old.txt"]);
    }

    #[test]
    fn install_skips_present_packages() {
        let t = Temp::new();
        let p = Paths { root: t.0.clone() };
        assert!(!installed(&p));
        for (dir, marker) in LAYOUT {
            fs::create_dir_all(p.sdk().join(dir)).unwrap();
            fs::write(p.sdk().join(dir).join(marker), "x").unwrap();
        }
        assert!(installed(&p));
        let pkgs = IDS.map(|id| Package {
            id: id.into(),
            ..package("https://dl.google.com/a.zip", b"x")
        });
        install(&p, &pkgs, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
        assert!(!p.sdk().join(".downloads").exists());
    }

    #[test]
    fn needs_12_gb_free() {
        assert!(check_space((12 << 30) - 1, 0).is_err());
        assert!(check_space(12 << 30, 0).is_ok());
    }

    #[test]
    fn what_is_already_there_counts_towards_12_gb() {
        assert!(check_space(10 << 30, 2 << 30).is_ok());
        assert!(check_space((10 << 30) - 1, 2 << 30).is_err());
        assert!(check_space(0, 13 << 30).is_ok());
    }

    #[test]
    fn install_downloads_extracts_and_cleans_up() {
        let t = Temp::new();
        let p = Paths { root: t.0.clone() };
        let zip = t.0.join("src.zip");
        make_zip(&zip, &[("platform-tools/adb.exe", "adb")]);
        let zip = fs::read(zip).unwrap();
        let (url, server) = serve(zip.clone(), true);
        let pkgs = [package(&url, &zip)];
        let cancel = AtomicBool::new(false);

        // The public entry point still refuses any host but Google's.
        assert!(install(&p, &pkgs, &cancel, &mut |_, _| {}).is_err());

        // Half is already downloaded, so that much less free space is needed.
        let downloads = p.sdk().join(".downloads");
        fs::create_dir_all(&downloads).unwrap();
        let half = zip.len() / 2;
        fs::write(
            downloads.join(format!("{}.zip.part", pkgs[0].sha1)),
            &zip[..half],
        )
        .unwrap();

        let mut calls = 0;
        let mut run = || {
            let free = |_: &Path| Ok(MIN_FREE - half as u64);
            install_with(&p, &pkgs, |_| Ok(()), free, &cancel, &mut |_, _| calls += 1)
        };
        run().unwrap();
        assert_eq!(server.join().unwrap(), Some(half));
        assert_eq!(names(&p.sdk().join("platform-tools")), ["adb.exe"]);
        assert_eq!(names(&downloads), Vec::<String>::new());

        // The server is gone, so any new download would fail.
        let first = calls;
        let free = |_: &Path| Ok(0);
        install_with(&p, &pkgs, |_| Ok(()), free, &cancel, &mut |_, _| calls += 1).unwrap();
        assert_eq!(calls, first);
    }
}
