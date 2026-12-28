//! First launch and in-place native migration from a signed 0.62.x launcher.
//! Staging, first boot and selection of the permanent launcher are distinct:
//! no known launcher is replaced before both the service and GPUI open.
use super::{activation, bundle::{self, EXE, Identity, Image}, release::{MAX_BYTES, version}, trust};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    env, fs::{self, File}, io::{Read, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::TempPath;

const INSTALLED: &str = "vrcast.installed";

#[derive(Clone, Debug)]
pub struct Setup {
    pub folder: PathBuf,
    pub installed: bool,
}

#[derive(Default)]
pub struct InstallReport {
    pub warnings: Vec<String>,
}

fn safe_folder(path: &Path) -> bool {
    path.is_absolute() && path.parent().is_some()
        && !path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        && path.to_str().is_some_and(|s| !s.contains(['\0', '\n', '\r']))
}

fn existing(folder: &Path) -> bool {
    safe_folder(folder) && bundle::check_dir(folder).is_ok()
        && bundle::open_file(&folder.join(INSTALLED)).is_ok()
        && bundle::open_file(&folder.join(EXE)).is_ok()
}

fn destination(data: &Path, fallback: PathBuf) -> Setup {
    if let Ok(bytes) = bundle::small(&data.join("install.txt"))
        && let Ok(text) = std::str::from_utf8(&bytes) {
        let saved = PathBuf::from(text.trim_start_matches('\u{feff}').trim());
        if existing(&saved) {
            return Setup { folder:saved, installed:true };
        }
    }
    Setup { installed:existing(&fallback), folder:fallback }
}

/// The downloaded installer can have any name, including GitHub's dot or
/// a browser's "(1)" suffix. Only payload launches skip this setup UI.
pub fn setup() -> Result<Option<Setup>> {
    if !activation::enabled() || activation::active().is_some() { return Ok(None); }
    let base = env::var_os("LOCALAPPDATA").context("Не найдена папка локальных данных Windows.")?;
    let folder = PathBuf::from(base).join("Programs").join("VRCast Bridge");
    Ok(Some(destination(&crate::library::default_data_dir(), folder)))
}

fn copy_installer(source: &Path, root: &Path, identity: &Identity,
    progress: impl Fn(u64, u64)) -> Result<TempPath> {
    let mut input = bundle::open_file(source)?;
    let mut output = tempfile::Builder::new().prefix(".native-").suffix(".part.exe").tempfile_in(root)?;
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut received = 0u64;
    let mut hash = Sha256::new();
    progress(0, identity.size);
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 { break; }
        received += n as u64;
        ensure!(received <= identity.size, "Размер установщика изменился.");
        output.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
        progress(received, identity.size);
    }
    output.as_file_mut().sync_all()?;
    ensure!(received == identity.size && format!("{:x}", hash.finalize()) == identity.sha256,
        "Копия установщика не совпадает с исходным файлом.");
    Ok(output.into_temp_path())
}

struct InstallMarker {
    path: PathBuf,
    created: Option<Vec<u8>>,
}

impl Drop for InstallMarker {
    fn drop(&mut self) {
        if let Some(bytes) = &self.created
            && bundle::small(&self.path).is_ok_and(|contents| contents == *bytes) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn install_marker(folder: &Path) -> Result<InstallMarker> {
    let path = folder.join(INSTALLED);
    let created = if path.try_exists()? {
        bundle::open_file(&path)?;
        None
    } else {
        let bytes = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string().into_bytes();
        let mut file = tempfile::NamedTempFile::new_in(folder)?;
        file.write_all(&bytes)?;
        file.as_file_mut().sync_all()?;
        file.persist_noclobber(&path).map_err(|error| error.error)?;
        Some(bytes)
    };
    Ok(InstallMarker { path, created })
}

pub(super) fn lock_installation(folder: &Path) -> Result<File> {
    let path = folder.join(".native-install.lock");
    if !path.try_exists()?
        && let Err(error) = tempfile::NamedTempFile::new_in(folder)?.persist_noclobber(&path)
        && error.error.kind() != std::io::ErrorKind::AlreadyExists {
        return Err(error.error.into());
    }
    let lock = bundle::open_file(&path)?;
    fs2::FileExt::try_lock_exclusive(&lock).context("Установка в эту папку уже выполняется.")?;
    Ok(lock)
}

#[cfg(windows)]
pub(super) fn legacy_backup(root: &Path) -> PathBuf { root.join(format!("{EXE}.old")) }

#[cfg(any(windows, test))]
fn hash_file(path: &Path, limit: u64) -> Result<(File, String)> {
    use std::io::Seek;
    let mut file = bundle::open_file(path)?;
    ensure!(file.metadata()?.len() <= limit, "Резервная копия превышает допустимый размер.");
    let mut hash = Sha256::new();
    let mut input = (&mut file).take(limit + 1);
    let mut size = 0;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 { break; }
        size += n as u64;
        ensure!(size <= limit, "Резервная копия превышает допустимый размер.");
        hash.update(&buffer[..n]);
    }
    file.rewind()?;
    Ok((file, format!("{:x}", hash.finalize())))
}

#[cfg(any(windows, test))]
const LEGACY_PROFILE_LIMIT: u64 = 64 * 1024 * 1024;

#[cfg(any(windows, test))]
pub(super) struct LegacyProfile {
    files: Vec<(PathBuf, PathBuf, String)>,
    new_catalog: Option<tempfile::NamedTempFile>,
}

#[cfg(any(windows, test))]
impl LegacyProfile {
    pub(super) fn capture(data: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for name in ["queue.json", "templates.json"] {
            let original = data.join(name);
            let archive = data.join(format!("{name}.migrated"));
            if original.try_exists()? && !archive.try_exists()? {
                let (_, sha256) = hash_file(&original, LEGACY_PROFILE_LIMIT)?;
                files.push((original, archive, sha256));
            }
        }
        // The pre-0.62 launcher still edits queue.json. If the native child
        // opens its library but publishing current.txt then fails, a stale
        // index would shadow those later edits on the next upgrade. Claim
        // only a directory created by this trial, never an existing library.
        let catalog = data.join("collections");
        let new_catalog = if data.try_exists()? {
            bundle::check_dir(data)?;
            match fs::create_dir(&catalog) {
                Ok(()) => Some(tempfile::Builder::new().prefix(".native-migration-").tempfile_in(&catalog)?),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => return Err(e.into()),
            }
        } else { None };
        Ok(Self { files, new_catalog })
    }

    pub(super) fn restore(self) {
        let mut complete = true;
        for (original, archive, sha256) in self.files {
            if let Err(error) = Self::restore_file(&original, &archive, &sha256) {
                complete = false;
                eprintln!("VRCast update: не удалось вернуть {}: {error:#}", original.display());
            }
        }
        if complete && let Some(marker) = self.new_catalog
            && let Err(error) = Self::preserve_trial(marker) {
            eprintln!("VRCast update: не удалось отложить пробную коллекцию: {error:#}");
        }
    }

    fn preserve_trial(marker: tempfile::NamedTempFile) -> Result<()> {
        let dir = marker.path().parent().context("Нет папки коллекций.")?.to_owned();
        bundle::check_dir(&dir)?;
        ensure!(marker.path().is_file(), "Пробная коллекция перемещена.");
        marker.close()?;
        if fs::read_dir(&dir)?.next().is_none() {
            fs::remove_dir(dir)?;
        } else {
            let backup = dir.with_file_name(format!(".collections-rollback-{}", uuid::Uuid::new_v4().simple()));
            fs::rename(&dir, backup)?;
        }
        Ok(())
    }

    fn restore_file(original: &Path, archive: &Path, expected: &str) -> Result<()> {
        if original.try_exists()? { return Ok(()); }
        let (mut source, sha256) = hash_file(archive, LEGACY_PROFILE_LIMIT)?;
        ensure!(sha256 == expected, "Содержимое перенесённого файла изменилось.");
        let dir = original.parent().context("Нет папки данных.")?;
        bundle::check_dir(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        ensure!(std::io::copy(&mut source, &mut temp)? == source.metadata()?.len(),
            "Копирование перенесённого файла прервано.");
        temp.as_file_mut().sync_all()?;
        if let Err(error) = temp.persist_noclobber(original)
            && error.error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error.error.into());
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(super) struct LegacyBackup {
    pub version: semver::Version,
    sha256: String,
}

#[cfg(windows)]
impl LegacyBackup {
    pub(super) fn prepare(root: &Path, installed: Option<&semver::Version>) -> Result<Self> {
        const V0616: &str = "c3149c88ebd6f512cd74ff2fa9365de11a1518e81620fa5b18224e6a08987a85";
        const V0626: &str = "a3da48cb074afe935a1bc16e9a08099b5d89f3fe0f7d4dc9bdfcd5e2afab123c";
        use super::release::legacy_version;

        bundle::check_dir(root)?;
        let (mut source, sha256) = hash_file(&legacy_backup(root), MAX_BYTES)?;
        let version = match sha256.as_str() {
            V0616 => semver::Version::new(0, 61, 6),
            V0626 => semver::Version::new(0, 62, 6),
            _ => {
                // WinTrust sees a regular .exe even if its provider cannot
                // identify the original .old extension. The source stays locked.
                let mut temp = tempfile::Builder::new().prefix(".native-legacy-").suffix(".exe").tempfile_in(root)?;
                ensure!(std::io::copy(&mut source, &mut temp)? == source.metadata()?.len(),
                    "Копия предыдущего загрузчика изменилась.");
                temp.as_file_mut().sync_all()?;
                let path = temp.into_temp_path();
                let locked = bundle::open_file(&path)?;
                trust::verify(&path, &locked)?;
                let number = signed_launcher_version(&path)?;
                legacy_version(&number.to_string()).context("Резервная копия относится к нативной версии.")?
            }
        };
        ensure!(installed.is_none_or(|value| *value == version),
            "Версия прежнего загрузчика не совпадает с установленной версией.");
        Ok(Self { version, sha256 })
    }

    pub(super) fn open(&self, path: &Path) -> Result<File> {
        let (file, sha256) = hash_file(path, MAX_BYTES)?;
        ensure!(sha256 == self.sha256, "Резервная копия загрузчика изменилась.");
        Ok(file)
    }
}

#[cfg(windows)]
pub(super) fn signed_launcher_version(path: &Path) -> Result<semver::Version> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut handle = 0;
    // SAFETY: name points to a NUL-terminated UTF-16 path and handle is writable.
    let size = unsafe { GetFileVersionInfoSizeW(name.as_ptr(), &mut handle) };
    ensure!((52..=65536).contains(&size), "У прежней программы нет данных о версии.");
    let mut data = vec![0u8; size as usize];
    // SAFETY: data contains exactly size writable bytes.
    ensure!(unsafe { GetFileVersionInfoW(name.as_ptr(), 0, size, data.as_mut_ptr().cast()) } != 0,
        "Не удалось прочитать данные о версии.");
    let query = |key: &str, unit_size: usize| -> Option<&[u8]> {
        let key: Vec<_> = key.encode_utf16().chain([0]).collect();
        let (mut value, mut len) = (ptr::null_mut(), 0);
        // SAFETY: Windows inspects data and writes the two local out-parameters.
        if unsafe { VerQueryValueW(data.as_ptr().cast(), key.as_ptr(), &mut value, &mut len) } == 0 {
            return None;
        }
        let start = (value as usize).checked_sub(data.as_ptr() as usize)?;
        data.get(start..start.checked_add((len as usize).checked_mul(unit_size)?)?)
    };
    let fixed = query("\\", 1).filter(|value| value.len() >= 52).context("Неизвестный формат версии.")?;
    let field = |at| u32::from_le_bytes(fixed[at..at + 4].try_into().unwrap());
    ensure!(field(0) == 0xfeef04bd, "Метка версии повреждена.");
    let translations = query("\\VarFileInfo\\Translation", 1).context("Неизвестный язык метаданных.")?;
    ensure!(translations.chunks_exact(4).any(|translation| {
        let language = u16::from_le_bytes([translation[0], translation[1]]);
        let codepage = u16::from_le_bytes([translation[2], translation[3]]);
        let key = format!("\\StringFileInfo\\{language:04x}{codepage:04x}\\OriginalFilename");
        query(&key, 2).is_some_and(|raw| {
            let bytes = raw.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]]));
            ["VRCast Bridge.dll", EXE].iter().any(|filename| {
                bytes.clone().take_while(|&word| word != 0).eq(filename.encode_utf16())
            })
        })
    }), "Резервный файл не относится к загрузчику VRCast Bridge.");
    Ok(semver::Version::new((field(8) >> 16).into(), (field(8) & 0xffff).into(), (field(12) >> 16).into()))
}

#[cfg(windows)]
pub(super) fn restore_legacy_launcher(root: &Path, exe: &Path, build: &LegacyBackup) -> Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr, thread, time::Duration};
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    let backup = legacy_backup(root);
    build.open(&backup)?;
    let displaced = root.join(format!(".native-failed-{}.old", uuid::Uuid::new_v4().simple()));
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (to, from, save) = (wide(exe), wide(&backup), wide(&displaced));
    for retry in 0..=5 {
        // Use the same Windows replacement operation as the legacy launcher.
        // All three names are on the same volume. The backup argument keeps
        // the running native image under a separate name during replacement.
        // SAFETY: all paths are NUL-terminated and the unused params are null.
        let replaced = unsafe { ReplaceFileW(to.as_ptr(), from.as_ptr(), save.as_ptr(),
            0, ptr::null(), ptr::null()) };
        if replaced != 0 {
            let _ = fs::remove_file(displaced);
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !exe.try_exists()? {
            // ReplaceFileW can move the target before reporting an error.
            // The verified legacy source still has its original path.
            build.open(&backup)?;
            return fs::rename(&backup, exe).context("Не удалось вернуть предыдущий загрузчик.");
        }
        if retry == 5 || !matches!(error.raw_os_error(), Some(5 | 32 | 33)) {
            return Err(error).with_context(|| format!("Предыдущий загрузчик сохранён в {}.", backup.display()));
        }
        thread::sleep(Duration::from_millis(40u64 << retry));
    }
    unreachable!()
}

fn publish(staged: TempPath, destination: &Path, replace: bool) -> Result<Option<PathBuf>> {
    if !replace {
        staged.persist_noclobber(destination).map_err(|e| e.error)?;
        return Ok(None);
    }
    let root = destination.parent().context("Нет папки программы.")?;
    bundle::check_dir(&root.join("app"))?;
    let backup = root.join("app").join(format!(".launcher-{}.old", uuid::Uuid::new_v4().simple()));
    // A hard link preserves the exact previous launcher without a copy.
    // On volumes without hard links, write a new, non-overwriting file.
    if fs::hard_link(destination, &backup).is_err() {
        let old = bundle::open_file(destination)?;
        let len = old.metadata()?.len();
        ensure!((1..=MAX_BYTES).contains(&len), "Недопустимый размер предыдущей версии.");
        let mut out = File::create_new(&backup)?;
        ensure!(std::io::copy(&mut old.take(len + 1), &mut out)? == len,
            "Копирование прежней версии прервано.");
        out.sync_all()?;
    }
    bundle::replace(staged, destination)?;
    Ok(Some(backup))
}

fn restore_launcher(destination: &Path, backup: Option<&Path>, identity: &Identity) -> Result<()> {
    ensure!(Image::open(destination)?.id == *identity, "Файл основной программы изменился.");
    if let Some(backup) = backup {
        fs::rename(backup, destination)
            .with_context(|| format!("Предыдущий загрузчик сохранён в {}.", backup.display()))?;
    } else {
        fs::remove_file(destination)?;
    }
    Ok(())
}

fn publish_trial(folder: &Path, staged: Option<TempPath>, known: bool,
    identity: &Identity) -> Result<Option<anyhow::Error>> {
    let destination = folder.join(EXE);
    let published = staged.is_some();
    let backup = if let Some(path) = staged {
        publish(path, &destination, known)
            .context("Не удалось заменить загрузчик. Закройте другие экземпляры программы и повторите установку.")?
    } else {
        None
    };
    match activation::commit_trial(folder, identity) {
        Ok(warning) => Ok(warning),
        Err(error) => {
            if published {
                restore_launcher(&destination, backup.as_deref(), identity)
                    .with_context(|| format!("Не удалось выбрать новую версию ({error}) и вернуть загрузчик."))?;
            }
            Err(error).context("Не удалось выбрать новую версию. Проверьте доступ к папке установки.")
        }
    }
}

fn remember(data: &Path, root: &Path) -> Result<()> {
    let text = root.to_str().context("Недопустимый путь установки.")?;
    bundle::write(&data.join("install.txt"), text.as_bytes())
}

/// Run on the installer's background worker, before opening the media service.
/// Explicit --install invokes this same code with both shortcut options set.
pub fn install(folder: PathBuf, desktop: bool, menu: bool, progress: impl Fn(u64, u64)) -> Result<()> {
    for warning in install_report(folder, desktop, menu, progress)?.warnings {
        eprintln!("VRCast install: {warning}");
    }
    Ok(())
}

pub fn install_report(folder: PathBuf, desktop: bool, menu: bool,
    progress: impl Fn(u64, u64)) -> Result<InstallReport> {
    ensure!(activation::enabled() && activation::active().is_none(), "Установка отключена в этой сборке.");
    ensure!(safe_folder(&folder), "Укажите полный путь к папке установки.");
    let source = env::current_exe()?;
    let image = Image::open(&source)?;
    ensure!(image.id.version == env!("CARGO_PKG_VERSION"), "Версия программы не совпадает с установщиком.");
    let data = crate::library::default_data_dir();
    fs::create_dir_all(&folder)?;
    fs::create_dir_all(&data)?;
    bundle::check_dir(&folder)?;
    bundle::check_dir(&data)?;
    ensure!(folder.canonicalize()? != data.canonicalize()?, "Выберите папку вне папки данных.");
    let _lock = lock_installation(&folder)?;
    let destination = folder.join(EXE);
    let known = destination.try_exists()?;
    let same_file = known && source.canonicalize()? == destination.canonicalize()?;
    let mut old_launcher = if known && !same_file {
        ensure!(existing(&folder), "В папке уже есть неизвестный файл VRCast Bridge.exe.");
        let old = bundle::open_file(&destination)?;
        trust::verify(&destination, &old).context("Не удалось подтвердить издателя установленной программы.")?;
        Some(old)
    } else { None };
    let current = activation::current(&folder);
    if let Some(number) = &current {
        ensure!(version(number) <= version(&image.id.version), "Уже установлена более новая версия.");
    }
    let identity = image.stage(&folder)?;
    let app = bundle::installed(&folder, &identity.version)?;
    ensure!(app.id == identity, "Файлы программы изменились.");
    // A repair from Downloads may have a different path but the identical
    // signed image. Still repair missing payloads and run the complete trial.
    // Replacing identical launchers would retain another full .old file
    // on every repair and could fail on a launcher opened for reading.
    let unchanged = same_file || old_launcher.as_mut().map(|old|
        identity.matches_launcher(old)).transpose()?.unwrap_or(false);
    let staged = if unchanged {
        progress(identity.size, identity.size);
        None
    } else {
        let path = copy_installer(&source, &folder, &identity, progress)?;
        let copy = Image::open(&path)?;
        ensure!(copy.id == identity, "Проверка скопированного установщика не пройдена.");
        Some(path)
    };
    activation::wait_for_old_launcher()?;
    let mut marker = install_marker(&folder)?;
    #[cfg(windows)]
    let legacy = if current.is_none() && ["queue.json","templates.json"].iter().any(|name| data.join(name).is_file()) {
        Some(LegacyProfile::capture(&data)?)
    } else { None };
    let mut report = InstallReport::default();
    let installed = activation::confirm_trial(&folder, app, || {
        if let Some(path) = &staged {
            ensure!(Image::open(path)?.id == identity, "Файл установки изменился.");
        }
        if staged.is_some() { drop(old_launcher); }
        if let Some(error) = publish_trial(&folder, staged, known, &identity)? {
            report.warnings.push(format!("Не удалось записать версию для отката: {error}"));
        }
        Ok(())
    });
    if let Err(error) = installed {
        #[cfg(windows)]
        if let Some(legacy) = legacy && activation::wait_for_old_launcher().is_ok() { legacy.restore(); }
        return Err(error);
    }
    marker.created = None;
    if let Err(error) = remember(&data, &folder) {
        report.warnings.push(format!("Не удалось запомнить папку установки: {error}"));
    }
    if let Err(error) = shortcuts(&destination, desktop, menu) {
        report.warnings.push(format!("Не удалось создать все выбранные ярлыки: {error}"));
    }
    Ok(report)
}

#[cfg(windows)]
fn shortcuts(exe: &Path, desktop: bool, menu: bool) -> Result<()> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_Desktop, FOLDERID_Programs, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };
    save_links(exe, desktop, menu, |to_desktop| {
        let kind = if to_desktop { FOLDERID_Desktop } else { FOLDERID_Programs };
        // SAFETY: the shell owns the returned path until CoTaskMemFree.
        unsafe {
            let folder = SHGetKnownFolderPath(&kind, KF_FLAG_DEFAULT, None)?;
            let text = folder.to_string();
            if !folder.0.is_null() { CoTaskMemFree(Some(folder.0.cast())); }
            Ok(PathBuf::from(text?))
        }
    })
}

#[cfg(windows)]
fn save_links(exe: &Path, desktop: bool, menu: bool, folder: impl Fn(bool) -> Result<PathBuf>) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::{Interface, PCWSTR},
        Win32::{
            System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize,
                IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED},
            UI::Shell::{IShellLinkW, ShellLink},
        },
    };

    if !desktop && !menu { return Ok(()); }
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let directory = exe.parent().context("Не найдена папка программы.")?;
    let target = wide(exe);
    let working = wide(directory);
    // SAFETY: this installer worker owns its COM apartment. All null-terminated
    // buffers live across the respective calls, and folder memory is freed.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| -> Result<()> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(PCWSTR(target.as_ptr()))?;
            link.SetWorkingDirectory(PCWSTR(working.as_ptr()))?;
            let persist: IPersistFile = link.cast()?;
            for (enabled, to_desktop) in [(desktop, true), (menu, false)] {
                if !enabled { continue; }
                let path = folder(to_desktop)?.join("VRCast Bridge.lnk");
                if path.try_exists()? { bundle::open_file(&path)?; }
                let path = wide(&path);
                persist.Save(PCWSTR(path.as_ptr()), true)?;
            }
            Ok(())
        })();
        CoUninitialize();
        result
    }
}

#[cfg(not(windows))]
fn shortcuts(_: &Path, _: bool, _: bool) -> Result<()> { Ok(()) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::bundle::tests::{pack, synthetic};

    #[test]
    fn late_rollback_reimports_subsequent_legacy_edits_on_each_retry() -> Result<()> {
        use crate::library::Library;
        use serde_json::json;
        let data = tempfile::tempdir()?;
        let root = data.path();
        let open = || Library::open(root.to_owned(), root.join("tools"));
        let queue = root.join("queue.json");
        for generation in 1..=3 {
            let rows = json!([{"id":format!("row-{generation}"),
                "sourceUrl":format!("https://example.invalid/{generation}.mp4"),
                "title":"Video","duration":60,"local":false,"direct":true}]);
            fs::write(&queue, serde_json::to_vec(&rows)?)?;
            let trial = LegacyProfile::capture(root)?;
            let library = open()?;
            assert_eq!(library.queue()[0]["id"], rows[0]["id"]);
            drop(library);
            if generation < 3 {
                trial.restore();
                assert_eq!(serde_json::from_slice::<serde_json::Value>(&fs::read(&queue)?)?, rows);
                let backups = fs::read_dir(root)?.filter_map(Result::ok)
                    .filter(|file| file.file_name().to_string_lossy().starts_with(".collections-rollback-")
                        && file.path().join("index.json").is_file()).count();
                assert_eq!(backups, generation);
            }
        }
        // Never set aside a library that existed before a trial.
        let index = root.join("collections/index.json");
        let before = fs::read(&index)?;
        LegacyProfile::capture(root)?.restore();
        assert_eq!(fs::read(index)?, before);
        assert_eq!(open()?.queue()[0]["id"], "row-3");
        Ok(())
    }

    #[test]
    fn legacy_profile_rollback_restores_only_identical_missing_files() -> Result<()> {
        let data = tempfile::tempdir()?;
        let queue = data.path().join("queue.json");
        let templates = data.path().join("templates.json");
        let queued = data.path().join("queue.json.migrated");
        let saved = data.path().join("templates.json.migrated");
        fs::write(&queue, b"before queue")?;
        fs::write(&templates, b"before templates")?;
        let profile = LegacyProfile::capture(data.path())?;
        fs::rename(&queue, &queued)?;
        fs::rename(&templates, &saved)?;
        fs::write(&templates, b"new originals must survive")?;
        profile.restore();
        assert_eq!(fs::read(&queue)?, b"before queue");
        assert_eq!(fs::read(&queued)?, b"before queue");
        assert_eq!(fs::read(&templates)?, b"new originals must survive");
        assert_eq!(fs::read(&saved)?, b"before templates");

        fs::remove_file(&queue)?;
        fs::write(&queued, b"modified archive")?;
        let digest = format!("{:x}", Sha256::digest(b"before queue"));
        assert!(LegacyProfile::restore_file(&queue, &queued, &digest).is_err());
        assert!(!queue.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn shell_link_choices_only_write_to_the_two_injected_guest_folders() -> Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            core::{Interface, PCWSTR},
            Win32::{
                System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile,
                    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STGM_READ},
                UI::Shell::{IShellLinkW, ShellLink},
            },
        };
        if env::var("GITHUB_ACTIONS").as_deref() != Ok("true")
            || env::var("VRCAST_OFFLINE").as_deref() != Ok("1") { return Ok(()); }
        for (on_desktop, in_menu) in [(false, false), (true, false), (false, true), (true, true)] {
            let dir = tempfile::tempdir()?;
            let app = dir.path().join("Только тест");
            let desktop = dir.path().join("mock-desktop");
            let menu = dir.path().join("mock-start-menu");
            for folder in [&app, &desktop, &menu] { fs::create_dir(folder)?; }
            let target = app.join(EXE);
            fs::write(&target, b"not executable")?;
            save_links(&target, on_desktop, in_menu,
                |to_desktop| Ok(if to_desktop { desktop.clone() } else { menu.clone() }))?;
            for (folder, enabled) in [(&desktop, on_desktop), (&menu, in_menu)] {
                let link = folder.join("VRCast Bridge.lnk");
                assert_eq!(link.exists(), enabled);
                if !enabled { continue; }
                let wide: Vec<u16> = link.as_os_str().encode_wide().chain([0]).collect();
                // SAFETY: the fixture owns the COM apartment and all input
                // and output buffers. Loading a link does not execute it.
                unsafe {
                    CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
                    let result = (|| -> Result<()> {
                        let shell: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                        let file: IPersistFile = shell.cast()?;
                        file.Load(PCWSTR(wide.as_ptr()), STGM_READ)?;
                        let mut directory = [0u16; 1024];
                        let mut args = [0u16; 128];
                        shell.GetWorkingDirectory(&mut directory)?;
                        shell.GetArguments(&mut args)?;
                        let used = directory.iter().position(|v| *v == 0).unwrap();
                        assert_eq!(PathBuf::from(String::from_utf16(&directory[..used])?), app);
                        assert_eq!(args[0], 0);
                        Ok(())
                    })();
                    CoUninitialize();
                    result?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn fresh_install_or_0626_migration_preserves_user_files_and_unpacks_version_helpers() -> Result<()> {
        for migrate in [false, true] {
            let system = tempfile::tempdir()?;
            let data = system.path().join("Данные");
            let default = system.path().join("Programs").join("VRCast Bridge");
            let custom = system.path().join("Старая папка");
            fs::create_dir(&data)?;
            fs::write(data.join("config.json"), b"synthetic config")?;
            fs::write(data.join("queue.json"), b"synthetic queue")?;
            if migrate {
                fs::create_dir_all(custom.join("app/0.62.6"))?;
                fs::create_dir_all(custom.join("tools"))?;
                fs::write(custom.join(EXE), b"legacy synthetic launcher")?;
                fs::write(custom.join(INSTALLED), b"legacy-install-date")?;
                fs::write(custom.join("app/0.62.6/.payload"), b"legacy stamp")?;
                fs::write(custom.join("tools/ffmpeg.exe"), b"existing tool")?;
                fs::write(custom.join("current.txt"), b"0.62.6")?;
                remember(&data, &custom)?;
            }
            let plan = destination(&data, default.clone());
            assert_eq!(plan.installed, migrate);
            assert_eq!(plan.folder, if migrate { custom } else { default });
            let root = &plan.folder;
            fs::create_dir_all(root)?;
            let data_exe = pack("0.64.0", &["tools/VRCast.AudioCapture.exe", "tools/VRCast.WindowCapture.exe", "graphics.dll"]);
            let download = system.path().join("VRCast.Bridge (1).exe");
            fs::write(&download, &data_exe)?;
            let id = synthetic(&data_exe)?.stage(root)?;
            let progress = std::cell::Cell::new(0);
            let copy = copy_installer(&download, root, &id, |value, total| {
                assert!(progress.get() <= value && value <= total);
                progress.set(value);
            })?;
            assert_eq!(progress.get(), id.size);
            let mut marker = install_marker(root)?;
            marker.created = None;
            let app = root.join("app/0.64.0");
            assert!(synthetic(&data_exe)?.verify_payload(&app, "0.64.0").is_ok());
            assert_eq!(fs::read(app.join("tools/VRCast.AudioCapture.exe"))?, b"sample");
            assert_eq!(fs::read(app.join("tools/VRCast.WindowCapture.exe"))?, b"sample");
            assert_eq!(fs::read(app.join("graphics.dll"))?, b"sample");
            if migrate {
                assert_eq!(fs::read(root.join(EXE))?, b"legacy synthetic launcher");
                assert_eq!(fs::read(root.join("current.txt"))?, b"0.62.6");
            }
            let backup = publish(copy, &root.join(EXE), migrate)?;
            remember(&data, root)?;
            assert!(existing(root));
            assert_eq!(fs::read(root.join(EXE))?, data_exe);
            assert!(id.matches_launcher(&mut bundle::open_file(&root.join(EXE))?)?);
            let mut changed=data_exe.clone();
            *changed.last_mut().unwrap()^=1;
            let other=system.path().join("different-image.bin");
            fs::write(&other,&changed)?;
            assert!(!id.matches_launcher(&mut bundle::open_file(&other)?)?);
            fs::write(&other,&changed[..changed.len()-1])?;
            assert!(!id.matches_launcher(&mut bundle::open_file(&other)?)?);
            if migrate {
                assert_eq!(fs::read(backup.unwrap())?, b"legacy synthetic launcher");
                assert_eq!(fs::read(root.join(INSTALLED))?, b"legacy-install-date");
                assert_eq!(fs::read(root.join("tools/ffmpeg.exe"))?, b"existing tool");
                assert_eq!(fs::read(root.join("app/0.62.6/.payload"))?, b"legacy stamp");
            } else {
                assert!(backup.is_none());
            }
            assert_eq!(fs::read(data.join("config.json"))?, b"synthetic config");
            assert_eq!(fs::read(data.join("queue.json"))?, b"synthetic queue");
            assert!(!root.join("runtime").exists());
        }
        Ok(())
    }

    #[test]
    fn offline_installer_cannot_write_or_activate_files() -> Result<()> {
        let system = tempfile::tempdir()?;
        let target = system.path().join("unused");
        assert!(setup()?.is_none());
        assert!(install(target.clone(), false, false, |_, _| unreachable!()).is_err());
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn stale_install_record_or_damaged_download_does_not_replace_a_launcher() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let target = dir.join("clean");
        fs::write(dir.join("install.txt"), "../relative")?;
        assert_eq!(destination(dir, target.clone()).folder, target);
        let data = pack("0.65.0", &["tools/VRCast.AudioCapture.exe", "tools/VRCast.WindowCapture.exe"]);
        let id = synthetic(&data)?.id;
        fs::write(dir.join("setup.exe"), &data[..data.len()-1])?;
        fs::write(dir.join(EXE), b"existing")?;
        assert!(copy_installer(&dir.join("setup.exe"), dir, &id, |_, _| {}).is_err());
        assert_eq!(fs::read(dir.join(EXE))?, b"existing");
        Ok(())
    }

    #[test]
    fn late_launcher_collision_keeps_existing_files_and_removes_trial_marker() -> Result<()> {
        let system = tempfile::tempdir()?;
        let folder = system.path();
        let _lock = lock_installation(folder)?;
        assert!(lock_installation(folder).is_err());
        let id = test_identity()?;
        fs::write(folder.join("current.txt"), b"0.64.0")?;
        fs::write(folder.join("previous.txt"), b"0.63.0")?;
        let staged = test_launcher(folder)?;
        {
            let _marker = install_marker(folder)?;
            // A foreign file appeared after setup decided this was a new install.
            fs::write(folder.join(EXE), b"unrelated application")?;
            assert!(publish_trial(folder, Some(staged), false, &id).is_err());
        }
        assert_eq!(fs::read(folder.join(EXE))?, b"unrelated application");
        assert_eq!(fs::read(folder.join("current.txt"))?, b"0.64.0");
        assert_eq!(fs::read(folder.join("previous.txt"))?, b"0.63.0");
        assert!(!folder.join(INSTALLED).try_exists()?);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn locked_existing_launcher_leaves_active_version_and_rollback_unchanged() -> Result<()> {
        let system = tempfile::tempdir()?;
        let folder = system.path();
        fs::create_dir(folder.join("app"))?;
        fs::write(folder.join(EXE), b"previous launcher")?;
        fs::write(folder.join(INSTALLED), b"previous marker")?;
        fs::write(folder.join("current.txt"), b"0.64.0")?;
        fs::write(folder.join("previous.txt"), b"0.63.0")?;
        let old_launcher = bundle::open_file(&folder.join(EXE))?;
        let marker = install_marker(folder)?;
        assert!(publish_trial(folder, Some(test_launcher(folder)?), true, &test_identity()?).is_err());
        drop(old_launcher);
        drop(marker);
        assert_eq!(fs::read(folder.join(EXE))?, b"previous launcher");
        assert_eq!(fs::read(folder.join(INSTALLED))?, b"previous marker");
        assert_eq!(fs::read(folder.join("current.txt"))?, b"0.64.0");
        assert_eq!(fs::read(folder.join("previous.txt"))?, b"0.63.0");
        Ok(())
    }

    #[test]
    fn unavailable_rollback_pointer_is_reported_after_successful_publication() -> Result<()> {
        let system = tempfile::tempdir()?;
        let folder = system.path();
        fs::write(folder.join("current.txt"), b"0.64.0")?;
        fs::create_dir(folder.join("previous.txt"))?;
        let warning = publish_trial(folder, Some(test_launcher(folder)?), false, &test_identity()?)?;
        assert!(warning.is_some());
        assert_eq!(fs::read(folder.join(EXE))?, b"new launcher");
        assert_eq!(fs::read(folder.join("current.txt"))?, b"0.65.0");
        assert!(folder.join("previous.txt").is_dir());
        Ok(())
    }

    fn test_identity() -> Result<Identity> {
        let data = pack("0.65.0", &["tools/VRCast.AudioCapture.exe", "tools/VRCast.WindowCapture.exe"]);
        Ok(synthetic(&data)?.id)
    }

    fn test_launcher(folder: &Path) -> Result<TempPath> {
        let mut staged = tempfile::NamedTempFile::new_in(folder)?;
        staged.write_all(b"new launcher")?;
        Ok(staged.into_temp_path())
    }
}
