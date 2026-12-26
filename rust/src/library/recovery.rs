//! A read-only start leaves a 0.62.x profile in place. Just before the first
//! mutation, publish a private rollback point containing the original JSON
//! bytes. Files remain compatible with the previous launcher after the write.

use super::{collections::valid_id, storage};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::cell::{Cell, OnceCell};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

const LIMIT: u64 = (1 << 30) - 1;
const FRESH: &str = ".native-profile";
const VERSION: &str = "0.62.x";
const COMPLETE: &[u8] = b"VRCast Bridge JSON recovery v1\n";

#[cfg(windows)]
use super::private_windows as private;

#[cfg(unix)]
mod private {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    pub fn create(path: &Path) -> Result<()> {
        fs::DirBuilder::new().mode(0o700).create(path)?;
        verify(path)
    }

    pub fn verify(path: &Path) -> Result<()> {
        let meta = path.symlink_metadata()?;
        // SAFETY: geteuid has no arguments or preconditions.
        unsafe extern "C" { fn geteuid() -> u32; }
        let uid = unsafe { geteuid() };
        ensure!(meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
            "Проверьте владельца и разрешения папки восстановления.");
        Ok(())
    }
}

fn regular(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_file()
}

fn existing(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(regular(&meta), "Ожидался обычный файл профиля.");
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn paths(data: &Path) -> Result<Vec<PathBuf>> {
    let mut list = Vec::new();
    for name in ["config.json", "queue.json", "templates.json"] {
        if existing(&data.join(name))? { list.push(name.into()); }
    }
    let dir = data.join("collections");
    ensure!(dir.symlink_metadata()?.is_dir(), "Проверьте папку коллекций.");
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".json")) else { continue };
        if stem == "index" || valid_id(stem) {
            ensure!(regular(&entry.path().symlink_metadata()?), "Ожидался обычный файл коллекции.");
            list.push(Path::new("collections").join(name));
        }
    }
    Ok(list)
}

fn new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn snapshot(data: &Path, limit: u64) -> Result<()> {
    let root = data.join("recovery");
    if root.try_exists()? { private::verify(&root)?; } else { private::create(&root)?; }
    let target = root.join(VERSION);
    if target.try_exists()? {
        private::verify(&target)?;
        let done = target.join(".complete");
        ensure!(existing(&done)? && done.metadata()?.len() == COMPLETE.len() as u64
            && fs::read(done)? == COMPLETE, "Не завершено сохранение прежнего профиля.");
        return Ok(());
    }
    let mut size = 0u64;
    let mut files = Vec::new();
    for relative in paths(data)? {
        let len = data.join(&relative).symlink_metadata()?.len();
        size = size.saturating_add(len);
        ensure!(size <= limit, "Размер базы слишком велик для автоматического резервирования.");
        files.push((relative, len));
    }
    ensure!(fs2::available_space(&root)? >= size, "Для резервной копии не хватает места.");
    let mut builder = tempfile::Builder::new();
    builder.prefix(".saving-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let temp = builder.tempdir_in(&root)?;
    let stage = temp.path().join(VERSION);
    private::create(&stage)?;
    let lists = stage.join("collections");
    private::create(&lists)?;
    for (relative, len) in files {
        let path = data.join(&relative);
        ensure!(existing(&path)?, "Файл профиля исчез до резервирования.");
        let mut input = File::open(path)?;
        let mut output = new_file(&stage.join(relative))?;
        let copied = io::copy(&mut Read::by_ref(&mut input).take(len), &mut output)?;
        ensure!(copied == len && input.read(&mut [0])? == 0, "Файл изменился во время резервирования.");
        output.sync_all()?;
    }
    sync_dir(&lists)?;
    let mut done = new_file(&stage.join(".complete"))?;
    done.write_all(COMPLETE)?;
    done.sync_all()?;
    drop(done);
    sync_dir(&stage)?;
    fs::rename(&stage, &target)?;
    temp.close()?;
    sync_dir(&root)?;
    sync_dir(data)
}

/// Used only under Store's exclusive profile lease and writer mutex.
pub(super) struct Recovery {
    data: PathBuf,
    pending: Cell<bool>,
    uploads: OnceCell<HashSet<PathBuf>>,
}

impl Recovery {
    pub fn open(data: &Path) -> Result<Self> {
        let marker = data.join(FRESH);
        let pending = if existing(&marker)? {
            false
        } else if paths(data)?.is_empty() {
            // A profile created by this generation has no legacy database.
            new_file(&marker)?.sync_all()?;
            false
        } else {
            true
        };
        Ok(Self { data: data.to_owned(), pending: Cell::new(pending), uploads: OnceCell::new() })
    }

    pub fn before_change(&self) -> Result<()> {
        if self.pending.get() {
            snapshot(&self.data, LIMIT).context("Не удалось сохранить прежний профиль. Исходные данные не изменены.")?;
            self.pending.set(false);
        }
        Ok(())
    }

    pub fn save<T: serde::Serialize + ?Sized>(&self, path: &Path, doc: &T) -> Result<()> {
        self.before_change()?;
        storage::write_json(path, doc)
    }

    pub fn quarantine(&self, path: &Path) -> Result<()> {
        self.before_change()?;
        storage::quarantine(path)
    }

    pub fn read(&self, path: &Path) -> Result<Option<Value>> {
        storage::read_checked(path, |path| self.quarantine(path))
    }

    /// The 0.62.x writer can stop after finishing foo.json.tmp but before
    /// its rename. Only finish that rename when there is no committed file
    /// and the complete document matches the expected schema and identity.
    /// Truncated, redirected and unrelated files stay exactly as found.
    pub fn pending(&self, path: &Path, limit: u64, valid: impl FnOnce(&Value) -> bool) -> Result<Option<Value>> {
        let part = storage::suffixed(path, ".tmp");
        let Some(raw) = storage::profile_hint(&part, limit) else { return Ok(None); };
        let bytes = raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&raw);
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else { return Ok(None); };
        if !valid(&value) || existing(path)? { return Ok(None); }
        self.before_change()?;
        if !existing(&part)? || existing(path)? { return Ok(None); }
        fs::rename(&part, path)?;
        #[cfg(unix)]
        if let Some(parent) = path.parent().and_then(|dir| File::open(dir).ok()) {
            let _ = parent.sync_all();
        }
        Ok(Some(value))
    }

    /// Old queue files point directly at phone uploads. Keeping their JSON
    /// without the referenced uploads would make a rollback incomplete. Read
    /// the immutable snapshot once, only when an upload is due for deletion.
    /// On any read or permission failure the caller leaves all media in place.
    pub fn protect_uploads(&self, pending: &mut HashSet<PathBuf>) -> Result<()> {
        if pending.is_empty() { return Ok(()); }
        let protected = if let Some(paths) = self.uploads.get() {
            paths
        } else {
            let root = self.data.join("recovery");
            let backup = root.join(VERSION);
            if !backup.try_exists()? { return Ok(()); }
            private::verify(&root)?;
            private::verify(&backup)?;
            private::verify(&backup.join("collections"))?;
            let done = backup.join(".complete");
            ensure!(existing(&done)? && done.metadata()?.len() == COMPLETE.len() as u64
                && fs::read(done)? == COMPLETE, "Не завершено сохранение прежнего профиля.");
            let mut uploads = HashSet::new();
            let folder = storage::file_key(&self.data.join("uploads"));
            let mut visit = |items: &Value| {
                for row in items.as_array().into_iter().flatten() {
                    if row["local"] != true { continue; }
                    let Some(source) = row["sourceUrl"].as_str() else { continue };
                    let key = storage::file_key(Path::new(source));
                    if key.parent() == Some(folder.as_path()) { uploads.insert(key); }
                }
            };
            for name in paths(&backup)? {
                if name == Path::new("config.json") || name == Path::new("collections/index.json") {
                    continue;
                }
                let doc = storage::read_checked(&backup.join(&name), |_| {
                    anyhow::bail!("Не удалось проверить сохранённые ссылки на файлы.")
                })?.context("Отсутствует прежний список.")?;
                if name == Path::new("queue.json") {
                    visit(&doc);
                } else if name == Path::new("templates.json") {
                    for template in doc.as_array().into_iter().flatten() { visit(&template["items"]); }
                } else {
                    visit(&doc["items"]);
                }
            }
            self.uploads.get_or_init(|| uploads)
        };
        pending.retain(|file| !protected.contains(&storage::file_key(file)));
        Ok(())
    }
}

#[test]
fn rollback_budget_checked_before_any_copy() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("collections")).unwrap();
    fs::write(dir.path().join("config.json"), b"original").unwrap();
    assert!(snapshot(dir.path(), 7).is_err());
    assert_eq!(fs::read_dir(dir.path().join("recovery")).unwrap().count(), 0);
    assert_eq!(fs::read(dir.path().join("config.json")).unwrap(), b"original");
}
