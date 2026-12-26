//! First launch and in-place native migration from a signed 0.62.x launcher.
//! Staging, first boot and selection of the permanent launcher are distinct:
//! no known launcher is replaced before both the service and GPUI open.
use super::{activation, bundle::{self, EXE, Identity, Image}, release::version, trust};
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

fn install_marker(folder: &Path) -> Result<()> {
    let marker = folder.join(INSTALLED);
    if marker.try_exists()? {
        bundle::open_file(&marker)?;
    } else {
        bundle::write(&marker, chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string().as_bytes())?;
    }
    Ok(())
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
        let mut old = bundle::open_file(destination)?;
        let mut out = File::create_new(&backup)?;
        let len = old.metadata()?.len();
        ensure!(std::io::copy(&mut old, &mut out)? == len, "Копирование прежней версии прервано.");
        out.sync_all()?;
    }
    staged.persist(destination).map_err(|e| e.error)?;
    Ok(Some(backup))
}

fn remember(data: &Path, root: &Path) -> Result<()> {
    let text = root.to_str().context("Недопустимый путь установки.")?;
    bundle::write(&data.join("install.txt"), text.as_bytes())
}

/// Run on the installer's background worker, before opening the media service.
/// Explicit --install invokes this same code with both shortcut options set.
pub fn install(folder: PathBuf, desktop: bool, menu: bool, progress: impl Fn(u64, u64)) -> Result<()> {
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
    let destination = folder.join(EXE);
    let known = destination.try_exists()?;
    let same_file = known && source.canonicalize()? == destination.canonicalize()?;
    if known && !same_file {
        ensure!(existing(&folder), "В папке уже есть неизвестный файл VRCast Bridge.exe.");
        let old = bundle::open_file(&destination)?;
        trust::verify(&destination, &old).context("Не удалось подтвердить издателя установленной программы.")?;
    }
    let current = activation::current(&folder);
    if let Some(number) = &current {
        ensure!(version(number) <= version(&image.id.version), "Уже установлена более новая версия.");
    }
    let previous = current.as_deref().and_then(|v| bundle::installed(&folder, v).ok());
    let identity = image.stage(&folder)?;
    let app = bundle::installed(&folder, &identity.version)?;
    ensure!(app.id == identity, "Файлы программы изменились.");
    let staged = if same_file {
        progress(identity.size, identity.size);
        None
    } else {
        let path = copy_installer(&source, &folder, &identity, progress)?;
        let copy = Image::open(&path)?;
        ensure!(copy.id == identity, "Проверка скопированного установщика не пройдена.");
        Some(path)
    };
    install_marker(&folder)?;
    activation::run(&folder, app, previous)?;
    ensure!(activation::current(&folder).as_deref() == Some(&identity.version),
        "Новое приложение не подтвердило запуск. Предыдущий файл сохранён.");
    if let Some(path) = staged {
        ensure!(Image::open(&path)?.id == identity, "Файл установки изменился.");
        let _backup = publish(path, &destination, known)?;
    }
    remember(&data, &folder)?;
    shortcuts(&destination, desktop, menu)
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
            install_marker(root)?;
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
}
