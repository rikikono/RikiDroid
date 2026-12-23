//! Machines, modes and the persistent state file.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Lite,
    Smooth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Gfx {
    Auto,
    OpenGl,
    Cpu,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub id: u32,
    pub name: String,
    pub mode: Mode,
    pub gfx: Gfx,
    pub slim: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub next_id: u32,
    pub machines: Vec<Machine>,
}

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn sdk(&self) -> PathBuf {
        self.root.join("sdk")
    }

    pub fn avds(&self) -> PathBuf {
        self.root.join("avd")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn state_file(&self) -> PathBuf {
        self.root.join("state.json")
    }
}

impl Mode {
    pub fn cores(self) -> u32 {
        match self {
            Mode::Lite => 2,
            Mode::Smooth => 4,
        }
    }

    pub fn ram_mb(self) -> u64 {
        match self {
            Mode::Lite => 2048,
            Mode::Smooth => 3072,
        }
    }

    /// Screen size as (width, height), portrait.
    pub fn size(self) -> (u32, u32) {
        match self {
            Mode::Lite => (720, 1280),
            Mode::Smooth => (1080, 1920),
        }
    }

    /// Default mode for a host with this much RAM and this many logical processors.
    pub fn recommended(ram_mb: u64, threads: u32) -> Mode {
        if ram_mb <= 8192 || threads <= 4 {
            Mode::Lite
        } else {
            Mode::Smooth
        }
    }
}

impl Default for State {
    fn default() -> Self {
        State {
            version: 1,
            next_id: 1,
            machines: Vec::new(),
        }
    }
}

impl State {
    /// A missing file gives an empty state. A corrupt file is moved aside, never overwritten.
    pub fn load(p: &Paths) -> anyhow::Result<State> {
        let file = p.state_file();
        let bytes = match fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return State::recovered(p),
            Err(e) => {
                return Err(e).with_context(|| format!("Không đọc được tệp {}", file.display()));
            }
        };
        if let Ok(state) = serde_json::from_slice(&bytes) {
            return Ok(state);
        }
        let mut bad = p.root.join("state.json.bad");
        let mut n = 0;
        while bad.try_exists()? {
            n += 1;
            bad = p.root.join(format!("state.json.bad.{n}"));
        }
        // Machines may still be on disk: never hand out their ids again.
        // Scan first: if it fails, the corrupt file is still in place for the next try.
        let state = State::recovered(p)?;
        fs::rename(&file, &bad)
            .with_context(|| format!("Không đổi tên được tệp hỏng {}", file.display()))?;
        Ok(state)
    }

    /// An empty state whose ids do not collide with droids still on disk.
    fn recovered(p: &Paths) -> anyhow::Result<State> {
        Ok(State {
            next_id: first_free_id(&p.avds())?,
            ..State::default()
        })
    }

    /// Writes a temporary file, flushes it to disk, then renames it over the old one.
    pub fn save(&self, p: &Paths) -> anyhow::Result<()> {
        let file = p.state_file();
        let tmp = p.root.join("state.json.tmp");
        let write = || -> anyhow::Result<()> {
            fs::create_dir_all(&p.root)?;
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(self)?)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &file)?;
            Ok(())
        };
        write().with_context(|| format!("Không lưu được tệp {}", file.display()))
    }

    /// Adds a machine with the next unused id. Nothing changes if the name is rejected.
    pub fn add(&mut self, name: &str, mode: Mode) -> anyhow::Result<Machine> {
        if !(1..=50).contains(&name.chars().count()) {
            bail!("Tên máy phải dài từ 1 đến 50 ký tự");
        }
        if name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
        {
            bail!(r#"Tên máy không được chứa các ký tự < > : " / \ | ? * hoặc ký tự điều khiển"#);
        }
        if name.ends_with(['.', ' ']) {
            bail!("Tên máy không được kết thúc bằng dấu chấm hoặc dấu cách");
        }
        let lower = name.to_lowercase();
        if self.machines.iter().any(|m| m.name.to_lowercase() == lower) {
            bail!("Đã có máy tên \"{name}\"");
        }
        let machine = Machine {
            id: self.next_id,
            name: name.to_owned(),
            mode,
            gfx: Gfx::Auto,
            slim: mode == Mode::Lite,
        };
        self.next_id += 1;
        self.machines.push(machine.clone());
        Ok(machine)
    }
}

/// One more than the highest N of `riki_N.avd` / `riki_N.ini` in `dir`, 1 if none.
fn first_free_id(dir: &Path) -> anyhow::Result<u32> {
    let failed = || format!("Không đọc được thư mục {}", dir.display());
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(1),
        other => other.with_context(failed)?,
    };
    let mut highest = 0;
    for entry in entries {
        let name = entry.with_context(failed)?.file_name();
        let name = name.to_string_lossy().to_lowercase();
        let id = name
            .strip_prefix("riki_")
            .and_then(|n| n.strip_suffix(".avd").or_else(|| n.strip_suffix(".ini")))
            .and_then(|n| n.parse::<u32>().ok());
        highest = highest.max(id.unwrap_or(0));
    }
    Ok(highest.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// Unique temp root (with a space and diacritics, like real user profiles), removed on drop.
    struct Temp(Paths);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("rikidroid Nguyễn {tag} {} {nanos}", std::process::id());
            let root: PathBuf = std::env::temp_dir().join(name);
            fs::create_dir_all(&root).unwrap();
            Temp(Paths { root })
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.root);
        }
    }

    #[test]
    fn recommends_lite_on_weak_host() {
        assert_eq!(Mode::recommended(8192, 12), Mode::Lite);
        assert_eq!(Mode::recommended(32768, 4), Mode::Lite);
        assert_eq!(Mode::recommended(16384, 8), Mode::Smooth);
    }

    #[test]
    fn mode_values() {
        assert_eq!(
            (Mode::Lite.cores(), Mode::Lite.ram_mb(), Mode::Lite.size()),
            (2, 2048, (720, 1280))
        );
        assert_eq!(
            (
                Mode::Smooth.cores(),
                Mode::Smooth.ram_mb(),
                Mode::Smooth.size()
            ),
            (4, 3072, (1080, 1920))
        );
    }

    #[test]
    fn paths_are_under_root() {
        let p = Paths {
            root: PathBuf::from("r"),
        };
        assert_eq!(p.sdk(), p.root.join("sdk"));
        assert_eq!(p.avds(), p.root.join("avd"));
        assert_eq!(p.logs(), p.root.join("logs"));
        assert_eq!(p.state_file(), p.root.join("state.json"));
    }

    #[test]
    fn missing_state_is_empty_and_save_round_trips() {
        let t = Temp::new("roundtrip");
        let p = Paths {
            root: t.0.root.join("not yet created"),
        };
        let mut s = State::load(&p).unwrap();
        assert_eq!((s.version, s.next_id, s.machines.len()), (1, 1, 0));
        s.add("Máy 1", Mode::Lite).unwrap();
        s.save(&p).unwrap();
        s.add("Máy 2", Mode::Smooth).unwrap();
        s.save(&p).unwrap(); // overwrites the existing file
        assert_eq!(State::load(&p).unwrap(), s);
        assert_eq!(fs::read_dir(&p.root).unwrap().count(), 1); // no temp file left
    }

    #[test]
    fn corrupt_state_is_kept_aside() {
        let t = Temp::new("corrupt");
        let p = &t.0;
        fs::write(p.state_file(), "{hỏng").unwrap();
        assert!(State::load(p).unwrap().machines.is_empty());
        assert!(!p.state_file().exists());
        assert_eq!(
            fs::read_to_string(p.root.join("state.json.bad")).unwrap(),
            "{hỏng"
        );

        fs::write(p.state_file(), [0xff, 0x00]).unwrap();
        assert!(State::load(p).unwrap().machines.is_empty());
        assert_eq!(
            fs::read_to_string(p.root.join("state.json.bad")).unwrap(),
            "{hỏng"
        );
        assert_eq!(
            fs::read(p.root.join("state.json.bad.1")).unwrap(),
            [0xff, 0x00]
        );
    }

    #[test]
    fn corrupt_state_does_not_reuse_ids_on_disk() {
        let t = Temp::new("leftover");
        let p = &t.0;
        fs::write(p.state_file(), b"nonsense").unwrap();
        assert_eq!(State::load(p).unwrap().next_id, 1);

        fs::create_dir_all(p.avds().join("riki_7.avd")).unwrap();
        fs::create_dir_all(p.avds().join("other_40.avd")).unwrap();
        fs::write(p.avds().join("riki_9.ini"), b"").unwrap();
        fs::write(p.avds().join("riki_x.ini"), b"").unwrap();
        fs::write(p.state_file(), b"nonsense").unwrap();
        assert_eq!(State::load(p).unwrap().next_id, 10);
        // The file is now gone; a restart before the first save must not go back to 1.
        assert_eq!(State::load(p).unwrap().next_id, 10);
    }

    #[test]
    fn unreadable_state_is_an_error() {
        let t = Temp::new("unreadable");
        fs::create_dir(t.0.state_file()).unwrap(); // a directory cannot be read as a file
        assert!(State::load(&t.0).is_err());
        assert!(t.0.state_file().is_dir());
    }

    #[test]
    fn ids_never_reused_and_names_unique() {
        let mut s = State::default();
        let a = s.add("A", Mode::Lite).unwrap();
        assert_eq!((a.id, a.gfx, a.slim), (1, Gfx::Auto, true));
        s.machines.retain(|m| m.id != a.id);
        let b = s.add("B", Mode::Smooth).unwrap();
        assert_eq!((b.id, b.slim), (2, false));
        assert!(s.add("b", Mode::Lite).is_err());
        s.add("Đồ", Mode::Lite).unwrap();
        assert!(s.add("đỒ", Mode::Lite).is_err());
        assert_eq!((s.next_id, s.machines.len()), (4, 2)); // failures change nothing
    }

    #[test]
    fn name_rules() {
        let mut s = State::default();
        for bad in [
            "", "a.", "a ", "a<", "a>", "a:", "a\"", "a/", "a\\", "a|", "a?", "a*", "a\n",
            "a\u{7f}",
        ] {
            assert!(s.add(bad, Mode::Lite).is_err(), "{bad:?}");
        }
        assert!(s.add(&"ộ".repeat(51), Mode::Lite).is_err());
        s.add(&"ộ".repeat(50), Mode::Lite).unwrap(); // 50 characters, 150 bytes
    }
}
