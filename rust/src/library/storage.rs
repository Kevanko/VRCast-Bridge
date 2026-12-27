//! File layout and durable JSON replacement shared by desktop and headless mode.

use anyhow::{Context, Result, bail, ensure};
use chrono::{SecondsFormat, Utc};
use fs2::FileExt;
use serde_json::Value;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{BufWriter, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use tokio::process::Command;
use uuid::Uuid;

pub(super) fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) fn id() -> String {
    Uuid::new_v4().to_string()
}

fn env_dir(name: &str) -> Option<PathBuf> {
    env::var_os(name).filter(|s| !s.is_empty()).map(PathBuf::from)
}

pub fn default_data_dir() -> PathBuf {
    if let Some(path) = env_dir("VRCAST_DATA_DIR") {
        return path;
    }
    #[cfg(windows)]
    let base = env_dir("LOCALAPPDATA");
    #[cfg(not(windows))]
    let base = env_dir("XDG_DATA_HOME").or_else(|| env_dir("HOME").map(|p| p.join(".local/share")));
    base.unwrap_or_else(|| PathBuf::from(".")).join("VRCastBridge")
}

/// Read a small first-paint hint without triggering recovery, migration or a
/// write. The full profile is opened separately by the background service.
pub(super) fn profile_hint(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || redirected(&meta) || meta.len() > limit { return None; }
    let mut raw = Vec::with_capacity(meta.len() as usize + 1);
    File::open(path).ok()?.take(limit + 1).read_to_end(&mut raw).ok()?;
    (raw.len() as u64 <= limit).then_some(raw)
}

/// Read the previous WinForms launcher's restore bounds. The caller checks
/// visibility against current monitors and prefers existing native geometry.
/// Leave the original file untouched so a rollback reopens the old window.
pub fn legacy_window(data: &Path) -> Option<([f32; 4], bool)> {
    let bytes = profile_hint(&data.join("window.txt"), 128)?;
    let raw = std::str::from_utf8(&bytes).ok()?;
    let mut fields = raw.trim_start_matches('\u{feff}').split(',').map(str::trim);
    let mut rect = [0i32; 4];
    for n in &mut rect { *n = fields.next()?.parse().ok()?; }
    let maximized = match fields.next()? { "0" => false, "1" => true, _ => return None };
    if fields.next().is_some() || !(980..=32768).contains(&rect[2]) || !(640..=16384).contains(&rect[3])
        || rect[0].checked_add(rect[2]).is_none() || rect[1].checked_add(rect[3]).is_none()
    {
        return None;
    }
    Some((rect.map(|n| n as f32), maximized))
}

pub fn default_tools_dir(data: &Path) -> PathBuf {
    if let Some(path) = env_dir("VRCAST_TOOLS_DIR") {
        return path;
    }
    if let Ok(exe) = env::current_exe()
        && let Some(base) = exe.parent()
    {
        if let Some(app) = base.parent()
            && app.file_name().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("app"))
            && base.join(".payload").is_file()
            && let Some(install) = app.parent()
        {
            return install.join("tools");
        }
        let bundled = base.join("tools");
        if bundled.is_dir() {
            return bundled;
        }
    }
    data.join("tools")
}

#[derive(Clone)]
pub(super) struct Layout {
    pub data: PathBuf,
    pub tools: PathBuf,
}

pub(super) struct ProfileLease(File);

impl Drop for ProfileLease {
    fn drop(&mut self) {
        // flock follows the open file description, including an inherited
        // descriptor between fork and exec. Closing only our own descriptor
        // could leave a just-closed profile locked by an unrelated helper.
        // The last Store owner (including in-flight writes) ends the lease.
        let _=FileExt::unlock(&self.0);
    }
}

#[cfg(all(test,unix))]
#[test]
fn inherited_descriptor_does_not_extend_a_finished_profile_lease() -> Result<()> {
    let temp=tempfile::tempdir()?;
    let layout=Layout::new(temp.path().to_owned(),temp.path().join("tools"))?;
    let first=layout.prepare()?;
    let inherited=first.0.try_clone()?;
    assert!(layout.prepare().is_err());
    drop(first);
    let second=layout.prepare()?;
    drop(inherited);
    assert!(layout.prepare().is_err());
    drop(second);
    layout.prepare()?;
    Ok(())
}

impl Layout {
    pub fn new(data: PathBuf, tools: PathBuf) -> Result<Self> {
        Ok(Self {
            data: std::path::absolute(data)?,
            tools: std::path::absolute(tools)?,
        })
    }

    pub fn prepare(&self) -> Result<ProfileLease> {
        fs::create_dir_all(&self.data).context("Не удалось создать папку профиля.")?;
        // Check the parent first. In particular, never create hls inside a
        // redirected run folder, or migrate lists through a directory link.
        for name in ["run", "run/hls", "tmp", "thumbs", "media-cache", "collections", "logs"] {
            let dir = self.data.join(name);
            if let Err(error) = fs::create_dir(&dir) && error.kind() != ErrorKind::AlreadyExists {
                return Err(error).with_context(|| format!("Не удалось создать каталог {name}."));
            }
            ensure!(ordinary_dir(&dir), "Проверьте папку профиля {name}.");
        }
        let lock = self.data.join("run/library.lock");
        check_file(&lock)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)?;
        FileExt::try_lock_exclusive(&file)
            .context("Этот профиль уже открыт. Закройте второй экземпляр VRCast Bridge.")?;
        Ok(ProfileLease(file))
    }

    pub fn cache(&self, config: &Value) -> PathBuf {
        match config["cacheRoot"].as_str().filter(|s| !s.is_empty()) {
            Some(path) if Path::new(path).is_absolute() => PathBuf::from(path).join("VRCastBridge-cache"),
            _ => self.data.join("media-cache"),
        }
    }

    pub fn export_path(&self, destination: &Path, config: &Value) -> Result<PathBuf> {
        let name = destination.file_name().context("Укажите имя файла.")?;
        ensure!(destination.is_absolute()
            && destination.extension().is_some_and(|s| s.eq_ignore_ascii_case("json"))
            && !name.to_string_lossy().contains(':'),
            "Сохраните список в файл JSON.");
        let dir = destination.parent().context("Укажите папку.")?.canonicalize()?;
        let contains = |root: &Path| {
            #[cfg(windows)]
            {
                // Use path components rather than string prefixes ("App"
                // and "App-backup" are different directories).
                Path::new(&dir.to_string_lossy().to_lowercase())
                    .starts_with(root.to_string_lossy().to_lowercase())
            }
            #[cfg(not(windows))]
            { dir.starts_with(root) }
        };
        let protected = "Выберите папку вне базы программы.";
        ensure!(!contains(&self.data.canonicalize()?), "{protected}");
        for root in [&self.tools, &self.cache(config)] {
            if let Ok(path) = root.canonicalize() {
                ensure!(!contains(&path), "{protected}");
            }
        }
        let path = dir.join(name);
        check_file(&path)?;
        Ok(path)
    }

    pub fn tool(&self, name: &str) -> Result<PathBuf> {
        self.find_tool(name)
            .with_context(|| format!("Компонент {name} не найден."))
    }

    pub fn find_tool(&self, name: &str) -> Option<PathBuf> {
        let filename = executable(name);
        let bundled = self.tools.join(&filename);
        if executable_file(&bundled) { return Some(bundled); }
        let local = self.data.join("tools").join(&filename);
        if local != bundled && executable_file(&local) { return Some(local); }
        if let Ok(exe) = env::current_exe()
            && let Some(base) = exe.parent()
        {
            let installed = base.join("tools").join(&filename);
            if installed != bundled && installed != local && executable_file(&installed) {
                return Some(installed);
            }
        }
        // Most installations return above. Only now split PATH, stopping at
        // the first match and avoiding automatic discovery on offline shares.
        let path = env::var_os("PATH")?;
        env::split_paths(&path).filter(|dir| dir.is_absolute() && !network_path(dir))
            .map(|dir| dir.join(&filename)).find(|path| executable_file(path))
    }

    pub fn command(&self, name: &str) -> Result<Command> {
        Ok(command(self.tool(name)?))
    }
}

/// Cache drive kinds only for a single list scan. A later manual retry must
/// observe a remapped drive, while 10k rows on D: need one DOS lookup.
#[derive(Default)]
pub(super) struct DriveKinds {
    #[cfg(windows)]
    letters: [Option<bool>; 26],
}

impl DriveKinds {
    pub fn network(&mut self, path: &Path) -> bool {
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            if let Some(Component::Prefix(prefix)) = path.components().next()
                && let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind()
                && letter.is_ascii_alphabetic()
            {
                let i = (letter.to_ascii_uppercase() - b'A') as usize;
                return *self.letters[i].get_or_insert_with(|| network_path(path));
            }
        }
        network_path(path)
    }
}

pub(super) fn network_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
        match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                // Query the process's DOS name table. stat(), opening the
                // root, or asking for free space can reconnect a mapped
                // share and stall profile loading for each queue entry.
                use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
                let drive = [u16::from(letter), u16::from(b':'), 0];
                let mut target = [0u16; 1024];
                let len = unsafe { QueryDosDeviceW(drive.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
                if len == 0 { return false; }
                let end = target.iter().position(|u| *u == 0).unwrap_or(target.len());
                mapped_share(&String::from_utf16_lossy(&target[..end]))
            }
            _ => false,
        }
    }
    #[cfg(not(windows))]
    {
        let Some(raw) = path.to_str() else { return false };
        raw.starts_with("//") || (raw.starts_with("/run/user/")
            && (raw.contains("/gvfs/") || raw.contains("/kio-fuse-")))
    }
}

#[cfg(any(windows, test))]
pub(super) fn mapped_share(target: &str) -> bool {
    let device = target.strip_prefix('\\').unwrap_or(target);
    [r"Device\Mup", r"Device\LanmanRedirector", r"Device\WebDavRedirector",
        r"Device\RdpDr", r"Device\VBoxMiniRdr", r"Device\P9Rdr", r"??\UNC"]
        .iter().any(|name| device.get(..name.len()).is_some_and(|s| s.eq_ignore_ascii_case(name))
            && matches!(device.as_bytes().get(name.len()).copied(), None | Some(b'\\')))
}

/// Cool down only the unreachable share (or local directory) during one
/// automatic search. A manual retry or the next search starts afresh.
pub(super) fn retry_group(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
        return PathBuf::from(prefix.as_os_str().to_string_lossy().to_lowercase());
    }
    path.parent().unwrap_or(path).to_owned()
}

fn redirected(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    { meta.is_symlink() }
}

pub(super) fn ordinary_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_dir() && !redirected(&meta))
}

/// Lexical comparison for previously saved Windows upload paths. Resolving
/// arbitrary missing files here could block deletion on unrelated drives.
pub(super) fn file_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    { PathBuf::from(path.to_string_lossy().replace('/', "\\").to_lowercase()) }
    #[cfg(not(windows))]
    { path.to_owned() }
}

pub(super) fn check_file(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file() && !redirected(&meta), "Ожидался обычный файл."),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) fn command(path: PathBuf) -> Command {
    let mut cmd = Command::new(path);
    cmd.kill_on_drop(true).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

pub(super) fn executable(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

fn executable_file(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file() && meta.len() > 0
}

pub(super) fn write_json<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let dir = path.parent().context("У файла нет родительской папки.")?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    {
        let mut out = BufWriter::new(tmp.as_file_mut());
        serde_json::to_writer_pretty(&mut out, value)?;
        out.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // A rename also needs a directory sync to survive a power loss on Unix.
    #[cfg(unix)]
    if let Ok(parent) = File::open(dir) {
        let _ = parent.sync_all();
    }
    Ok(())
}

pub(super) fn read_json(path: &Path) -> Result<Option<Value>> {
    read_checked(path, quarantine)
}

pub(super) fn read_checked(path: &Path, invalid: impl FnOnce(&Path) -> Result<()>) -> Result<Option<Value>> {
    check_file(path)?;
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "Ожидался файл настроек или коллекции.");
    // Do not quarantine files just because a drive is temporarily unavailable.
    // Reserve room for the EOF check without doubling the entire JSON
    // allocation. A large legacy document can still grow past this hint.
    let mut bytes = Vec::with_capacity(meta.len().min(64 << 20) as usize + 1);
    file.read_to_end(&mut bytes)?;
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    match serde_json::from_slice(bytes) {
        Ok(data) => Ok(Some(data)),
        Err(err) if err.is_syntax() || err.is_eof() || err.is_data() => {
            invalid(path)?;
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

pub(super) fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(suffix);
    PathBuf::from(os)
}

pub(super) fn quarantine(path: &Path) -> Result<()> {
    let mut target = suffixed(path, ".bad");
    if target.try_exists()? {
        target = suffixed(path, &format!(".{}.bad", id()));
    }
    fs::rename(path, target).context("Не удалось сохранить повреждённый файл для восстановления.")
}

pub(super) fn check_writable(dir: &Path) -> Result<()> {
    let result = (|| -> Result<()> {
        fs::create_dir_all(dir)?;
        ensure!(ordinary_dir(dir), "Неверная папка кеша.");
        let mut probe = NamedTempFile::new_in(dir)?;
        probe.write_all(b"ok")?;
        probe.as_file().sync_all()?;
        probe.close()?;
        Ok(())
    })();
    if result.is_err() {
        bail!("Не удаётся писать в {}. Выберите другой диск.", dir.display());
    }
    Ok(())
}
