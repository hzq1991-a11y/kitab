// SPDX-License-Identifier: AGPL-3.0-or-later

//! Settings › Advanced › Back up and Restore (GitHub #40): Kitab's data in
//! one file, to bring back after reinstalling or on another computer.
//!
//! A backup is a ZIP: `manifest.json`, a consistent copy of the library
//! database (`VACUUM INTO`, taken while Kitab runs), `settings.json`,
//! `keymap.json` and the trusted signing certificates. The page covers
//! (a cache) and crash leftovers stay out.
//!
//! Restoring can't swap the database under the running app, so it happens in
//! two steps. [`stage`] checks the backup and unpacks it into
//! `restore-pending/` in the data folder: the database is opened there
//! (brought up to this version's schema) and, when the backup came from
//! another home folder (a new user name, a new computer), every path under
//! the old one is moved under the new one. Then, on the next start, before
//! anything is read, [`apply_pending`] moves the files in and keeps the ones
//! they replace in `before-restore/`.
//!
//! The backup is a file the user picked: it is read with bounds (AGENTS.md
//! rule 8), and only the names above are taken from it.

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// The backup format this version writes and reads.
const FORMAT: u64 = 1;
/// The largest entry read back (ZIP without ZIP64 stops at 4 GiB).
const MAX_ENTRY: u64 = 3 << 30;
const MANIFEST: &str = "manifest.json";
const LIBRARY: &str = "library.sqlite3";
/// Files of the data folder a backup carries, besides the library.
const FILES: [&str; 2] = ["settings.json", "keymap.json"];
/// A folder of the data folder a backup carries, one level of files.
const CERTS: &str = "trusted-certs";
const STAGE: &str = "restore-pending";
/// In `restore-pending/` once it's complete; without it, it's ignored.
const READY: &str = "ready";
const BEFORE: &str = "before-restore";

/// What a backup says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub app_version: String,
    pub schema: u32,
    /// Unix milliseconds.
    pub created_ms: i64,
    /// `std::env::consts::OS` of the computer it was made on.
    pub os: String,
    /// The home folder it was made in.
    pub home: String,
}

impl Manifest {
    fn now() -> Self {
        Manifest {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            schema: kitab_store::SCHEMA_VERSION,
            created_ms: now_ms(),
            os: std::env::consts::OS.to_string(),
            home: home()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }

    fn to_json(&self) -> String {
        serde_json::json!({
            "kitab_backup": FORMAT,
            "app_version": self.app_version,
            "schema": self.schema,
            "created_ms": self.created_ms,
            "os": self.os,
            "home": self.home,
        })
        .to_string()
    }

    fn from_json(bytes: &[u8]) -> Option<(u64, Self)> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let format = v.get("kitab_backup")?.as_u64()?;
        let text = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string()
        };
        Some((
            format,
            Manifest {
                app_version: text("app_version"),
                schema: v
                    .get("schema")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|s| u32::try_from(s).ok())
                    .unwrap_or(0),
                created_ms: v
                    .get("created_ms")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                os: text("os"),
                home: text("home"),
            },
        ))
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The user's home folder.
fn home() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

// ── writing ──────────────────────────────────────────────────────────────

/// Write a backup to `out`: the library copy at `db_copy` (made with
/// `Store::backup_into`) and what [`FILES`] and [`CERTS`] name in
/// `data_dir`. Written beside `out` first and renamed at the end, so a
/// failed backup leaves no half file. Returns how many files it holds.
pub fn write(out: &Path, data_dir: &Path, db_copy: &Path) -> io::Result<usize> {
    let partial = out.with_extension("partial");
    let result = (|| {
        let mut zip = ZipWriter::new(File::create(&partial)?);
        zip.add(MANIFEST, &mut Manifest::now().to_json().as_bytes())?;
        zip.add(LIBRARY, &mut File::open(db_copy)?)?;
        for name in FILES {
            if let Ok(mut f) = File::open(data_dir.join(name)) {
                zip.add(name, &mut f)?;
            }
        }
        if let Ok(entries) = std::fs::read_dir(data_dir.join(CERTS)) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if e.file_type().is_ok_and(|t| t.is_file()) && safe_name(&name) {
                    zip.add(&format!("{CERTS}/{name}"), &mut File::open(e.path())?)?;
                }
            }
        }
        zip.finish()
    })();
    match result {
        Ok(n) => {
            std::fs::rename(&partial, out)?;
            Ok(n)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            Err(e)
        }
    }
}

/// A plain file name: no folders, nothing hidden or odd.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':', '\0'])
}

/// Counts what goes through it.
struct Counting<W> {
    inner: W,
    n: u64,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.n += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// One entry in the central directory.
struct Central {
    name: String,
    crc: u32,
    packed: u32,
    size: u32,
    offset: u32,
}

/// A small streaming ZIP writer: deflated entries, each followed by a data
/// descriptor (sizes and CRC aren't known before), no ZIP64.
struct ZipWriter {
    out: BufWriter<File>,
    at: u64,
    entries: Vec<Central>,
}

/// Version 2.0, bit 3 (data descriptor) and bit 11 (UTF-8 names), deflate,
/// 1980-01-01 00:00.
const VERSION: u16 = 20;
const FLAGS: u16 = 0x0808;
const DEFLATE: u16 = 8;
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = 0x0021;

fn too_big() -> io::Error {
    io::Error::other("the library is too big for a backup file (over 4 GB)")
}

impl ZipWriter {
    fn new(file: File) -> Self {
        ZipWriter {
            out: BufWriter::new(file),
            at: 0,
            entries: Vec::new(),
        }
    }

    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.at += bytes.len() as u64;
        Ok(())
    }

    fn add(&mut self, name: &str, src: &mut dyn Read) -> io::Result<()> {
        let offset = u32::try_from(self.at).map_err(|_| too_big())?;
        let mut head = Vec::with_capacity(30 + name.len());
        head.extend(0x0403_4b50u32.to_le_bytes());
        head.extend(VERSION.to_le_bytes());
        head.extend(FLAGS.to_le_bytes());
        head.extend(DEFLATE.to_le_bytes());
        head.extend(DOS_TIME.to_le_bytes());
        head.extend(DOS_DATE.to_le_bytes());
        head.extend([0u8; 12]); // CRC and sizes: in the data descriptor.
        head.extend((name.len() as u16).to_le_bytes());
        head.extend(0u16.to_le_bytes());
        head.extend(name.as_bytes());
        self.put(&head)?;

        let mut crc = flate2::Crc::new();
        let mut size = 0u64;
        let mut enc = flate2::write::DeflateEncoder::new(
            Counting {
                inner: &mut self.out,
                n: 0,
            },
            flate2::Compression::default(),
        );
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            crc.update(&buf[..n]);
            enc.write_all(&buf[..n])?;
            size += n as u64;
        }
        let packed = enc.finish()?.n;
        self.at += packed;
        let (packed, size) = (
            u32::try_from(packed).map_err(|_| too_big())?,
            u32::try_from(size).map_err(|_| too_big())?,
        );
        let crc = crc.sum();
        let mut desc = Vec::with_capacity(16);
        desc.extend(0x0807_4b50u32.to_le_bytes());
        desc.extend(crc.to_le_bytes());
        desc.extend(packed.to_le_bytes());
        desc.extend(size.to_le_bytes());
        self.put(&desc)?;
        self.entries.push(Central {
            name: name.to_string(),
            crc,
            packed,
            size,
            offset,
        });
        Ok(())
    }

    fn finish(mut self) -> io::Result<usize> {
        let start = u32::try_from(self.at).map_err(|_| too_big())?;
        let entries = std::mem::take(&mut self.entries);
        for e in &entries {
            let mut c = Vec::with_capacity(46 + e.name.len());
            c.extend(0x0201_4b50u32.to_le_bytes());
            c.extend(VERSION.to_le_bytes()); // made by
            c.extend(VERSION.to_le_bytes()); // needed
            c.extend(FLAGS.to_le_bytes());
            c.extend(DEFLATE.to_le_bytes());
            c.extend(DOS_TIME.to_le_bytes());
            c.extend(DOS_DATE.to_le_bytes());
            c.extend(e.crc.to_le_bytes());
            c.extend(e.packed.to_le_bytes());
            c.extend(e.size.to_le_bytes());
            c.extend((e.name.len() as u16).to_le_bytes());
            c.extend([0u8; 12]); // extra, comment, disk, attributes (2 + 2 + 2 + 2 + 4)
            c.extend(e.offset.to_le_bytes());
            c.extend(e.name.as_bytes());
            self.put(&c)?;
        }
        let size = u32::try_from(self.at).map_err(|_| too_big())? - start;
        let n = entries.len() as u16;
        let mut end = Vec::with_capacity(22);
        end.extend(0x0605_4b50u32.to_le_bytes());
        end.extend([0u8; 4]); // this disk, disk with the directory
        end.extend(n.to_le_bytes());
        end.extend(n.to_le_bytes());
        end.extend(size.to_le_bytes());
        end.extend(start.to_le_bytes());
        end.extend(0u16.to_le_bytes());
        self.put(&end)?;
        let mut file = self.out.into_inner().map_err(|e| e.into_error())?;
        file.flush()?;
        file.sync_all()?;
        Ok(entries.len())
    }
}

// ── restoring ────────────────────────────────────────────────────────────

/// A backup checked and unpacked, waiting for the next start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub manifest: Manifest,
    /// How many documents its library holds.
    pub documents: usize,
    /// Paths under the backup's home folder were moved under this one.
    pub moved_home: bool,
}

/// Check the backup at `from` and unpack it into the data folder's
/// `restore-pending/`, ready for [`apply_pending`] at the next start.
/// The error is in words for the user.
pub fn stage(from: &Path, data_dir: &Path) -> Result<Staged, String> {
    const NOT_A_BACKUP: &str = "That file isn't a Kitab backup.";
    let entries = kitab_mupdf::zip_entries(from, MAX_ENTRY).ok_or(NOT_A_BACKUP)?;
    let manifest = entries
        .iter()
        .find(|(n, _)| n == MANIFEST)
        .and_then(|(_, b)| Manifest::from_json(b))
        .ok_or(NOT_A_BACKUP)?;
    let (format, manifest) = manifest;
    if format > FORMAT || manifest.schema > kitab_store::SCHEMA_VERSION {
        return Err(format!(
            "This backup was made by a newer Kitab ({}). Update Kitab, then restore it.",
            manifest.app_version
        ));
    }
    if !entries.iter().any(|(n, _)| n == LIBRARY) {
        return Err("This backup has no library in it.".into());
    }

    let stage = data_dir.join(STAGE);
    let failed = |e: io::Error| format!("Kitab couldn't unpack the backup: {e}");
    if stage.exists() {
        std::fs::remove_dir_all(&stage).map_err(failed)?;
    }
    std::fs::create_dir_all(stage.join(CERTS)).map_err(failed)?;
    for (name, bytes) in &entries {
        let target = if name == LIBRARY || FILES.contains(&name.as_str()) {
            Some(stage.join(name))
        } else {
            name.strip_prefix(&format!("{CERTS}/"))
                .filter(|n| safe_name(n))
                .map(|n| stage.join(CERTS).join(n))
        };
        if let Some(target) = target {
            std::fs::write(target, bytes).map_err(failed)?;
        }
    }
    drop(entries);

    // The settings must read, or the next start would lose every setting.
    if let Ok(text) = std::fs::read_to_string(stage.join("settings.json"))
        && kitab_ui::Settings::from_json(&text).is_err()
    {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("The settings in this backup can't be read.".into());
    }

    // Open the library (that also brings it up to this version) and move
    // what was under the old home folder under this one.
    let checked = (|| {
        let mut store =
            kitab_store::Store::open(&stage.join(LIBRARY)).map_err(|e| e.to_string())?;
        let mut moved_home = false;
        if let Some(now) = home()
            && !manifest.home.is_empty()
            && manifest.os == std::env::consts::OS
            && Path::new(&manifest.home) != now
        {
            store
                .move_folder(Path::new(&manifest.home), &now)
                .map_err(|e| e.to_string())?;
            moved_home = true;
        }
        let documents = store.document_count().map_err(|e| e.to_string())?;
        Ok::<_, String>((documents, moved_home))
    })();
    let (documents, moved_home) = match checked {
        Ok(v) => v,
        Err(e) => {
            log::warn!("restore: the backup's library won't open: {e}");
            let _ = std::fs::remove_dir_all(&stage);
            return Err("The library in this backup is damaged.".into());
        }
    };
    std::fs::write(stage.join(READY), manifest.to_json()).map_err(failed)?;
    Ok(Staged {
        manifest,
        documents,
        moved_home,
    })
}

/// Drop a staged restore (Cancel).
pub fn cancel(data_dir: &Path) {
    let _ = std::fs::remove_dir_all(data_dir.join(STAGE));
}

/// Call at start-up before settings.json or the library is opened: if a
/// restore is staged, move its files in. What they replace goes to
/// `before-restore/` (only the latest is kept). Returns whether it did.
pub fn apply_pending(data_dir: &Path) -> bool {
    let stage = data_dir.join(STAGE);
    if !stage.join(READY).is_file() {
        // A half-staged restore (Kitab closed while unpacking): drop it.
        if stage.exists() {
            let _ = std::fs::remove_dir_all(&stage);
        }
        return false;
    }
    let before = data_dir.join(BEFORE);
    if before.exists() {
        let _ = std::fs::remove_dir_all(&before);
    }
    if let Err(e) = std::fs::create_dir_all(&before) {
        log::warn!("restore: can't keep the current data aside, not restoring: {e}");
        return false;
    }
    let replaced = [
        "settings.json",
        "keymap.json",
        "library.sqlite3",
        "library.sqlite3-wal",
        "library.sqlite3-shm",
        CERTS,
    ];
    for name in replaced {
        let path = data_dir.join(name);
        if path.exists()
            && let Err(e) = std::fs::rename(&path, before.join(name))
        {
            // Put back what was already moved: better the old data than half.
            log::warn!("restore: can't move {name} aside, not restoring: {e}");
            for back in replaced {
                let _ = std::fs::rename(before.join(back), data_dir.join(back));
            }
            return false;
        }
    }
    if let Ok(entries) = std::fs::read_dir(&stage) {
        for e in entries.flatten() {
            let name = e.file_name();
            if name == READY {
                continue;
            }
            if let Err(err) = std::fs::rename(e.path(), data_dir.join(&name)) {
                log::warn!("restore: can't move {} in: {err}", name.to_string_lossy());
            }
        }
    }
    let _ = std::fs::remove_dir_all(&stage);
    log::info!(
        "restored a backup; the replaced data is in {}",
        before.display()
    );
    true
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    /// A fresh folder of this test's own; removed when dropped.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("kitab-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_backup_round_trips_and_is_applied_at_start() {
        let dir = TempDir::new("backup");
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join(CERTS)).unwrap();
        std::fs::write(data.join("settings.json"), r#"{"theme":"paper"}"#).unwrap();
        std::fs::write(data.join(CERTS).join("ca.pem"), "cert").unwrap();
        let db = data.join(LIBRARY);
        {
            let mut store = kitab_store::Store::open(&db).unwrap();
            let c = store.create_collection("Leases").unwrap();
            store.follow_folder(c, Path::new("/books")).unwrap();
        }
        let copy = dir.path().join("copy.sqlite3");
        kitab_store::Store::open(&db)
            .unwrap()
            .backup_into(&copy)
            .unwrap();
        let out = dir.path().join("kitab.kitab-backup");
        assert_eq!(write(&out, &data, &copy).unwrap(), 4);

        // Another computer: an empty data folder with its own settings.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("settings.json"), "{}").unwrap();
        let staged = stage(&out, &other).unwrap();
        assert_eq!(staged.manifest.schema, kitab_store::SCHEMA_VERSION);
        // Nothing changes until the next start.
        assert_eq!(
            std::fs::read_to_string(other.join("settings.json")).unwrap(),
            "{}"
        );

        assert!(apply_pending(&other));
        assert!(!other.join(STAGE).exists());
        assert_eq!(
            std::fs::read_to_string(other.join("settings.json")).unwrap(),
            r#"{"theme":"paper"}"#
        );
        assert_eq!(
            std::fs::read_to_string(other.join(CERTS).join("ca.pem")).unwrap(),
            "cert"
        );
        assert_eq!(
            std::fs::read_to_string(other.join(BEFORE).join("settings.json")).unwrap(),
            "{}"
        );
        let store = kitab_store::Store::open(&other.join(LIBRARY)).unwrap();
        let c = store.collections().unwrap();
        assert_eq!(c[0].name, "Leases");
        assert!(c[0].synced);
        assert!(!apply_pending(&other), "applied once");
    }

    #[test]
    fn other_files_are_refused() {
        let dir = TempDir::new("backup-junk");
        let junk = dir.path().join("junk.zip");
        std::fs::write(&junk, b"not a zip").unwrap();
        assert!(stage(&junk, dir.path()).is_err());
        assert!(!dir.path().join(STAGE).exists());
    }

    #[test]
    fn names_from_the_file_stay_in_their_folder() {
        assert!(safe_name("ca.pem"));
        for bad in ["", "../x", "a/b", "a\\b", "C:x", ".hidden"] {
            assert!(!safe_name(bad), "{bad}");
        }
    }
}
