//! File layout and durable JSON replacement shared by desktop and headless mode.

use anyhow::{Context, Result, bail, ensure};
use chrono::{SecondsFormat, Utc};
use fs2::FileExt;
use serde_json::Value;
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{BufReader, BufWriter, ErrorKind, Read, Write},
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

impl Layout {
    pub fn new(data: PathBuf, tools: PathBuf) -> Result<Self> {
        Ok(Self {
            data: std::path::absolute(data)?,
            tools: std::path::absolute(tools)?,
        })
    }

    pub fn prepare(&self) -> Result<File> {
        for name in ["run/hls", "tmp", "thumbs", "media-cache", "collections", "logs"] {
            fs::create_dir_all(self.data.join(name))
                .with_context(|| format!("Не удалось создать каталог {name}."))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.data.join("run/library.lock"))?;
        FileExt::try_lock_exclusive(&file)
            .context("Этот профиль уже открыт. Закройте второй экземпляр VRCast Bridge.")?;
        Ok(file)
    }

    pub fn cache(&self, config: &Value) -> PathBuf {
        match config["cacheRoot"].as_str().filter(|s| !s.is_empty()) {
            Some(path) if Path::new(path).is_absolute() => PathBuf::from(path).join("VRCastBridge-cache"),
            _ => self.data.join("media-cache"),
        }
    }

    pub fn tool(&self, name: &str) -> Result<PathBuf> {
        self.find_tool(name)
            .with_context(|| format!("Компонент {name} не найден."))
    }

    pub fn find_tool(&self, name: &str) -> Option<PathBuf> {
        let filename = executable(name);
        let mut dirs = vec![self.tools.clone(), self.data.join("tools")];
        if let Ok(exe) = env::current_exe()
            && let Some(base) = exe.parent()
        {
            dirs.push(base.join("tools"));
        }
        if let Some(path) = env::var_os("PATH") {
            dirs.extend(env::split_paths(&path).filter(|dir| dir.is_absolute()));
        }
        dirs.into_iter().map(|dir| dir.join(&filename)).find(|path| executable_file(path))
    }

    pub fn command(&self, name: &str) -> Result<Command> {
        Ok(command(self.tool(name)?))
    }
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

pub(super) fn write_json(path: &Path, value: &Value) -> Result<()> {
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
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    ensure!(file.metadata()?.is_file(), "Ожидался файл настроек или коллекции.");
    // Do not quarantine files just because a drive is temporarily unavailable.
    let mut read = BufReader::new(file);
    let mut bytes = Vec::new();
    read.read_to_end(&mut bytes)?;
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
