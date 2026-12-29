//! The installed EXE is an immutable native bootstrap. current.txt is the
//! commit record. A failed trial cannot replace the last known working app.
use super::{bundle::{self, EXE, Identity, Image, Verified}, release::{digest, version}};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, ffi::OsString, fs, path::{Path, PathBuf}, process::{Child, Command, Stdio},
    sync::{OnceLock, atomic::{AtomicU8, Ordering}}, thread, time::{Duration, Instant},
};

const NUMBER: &str = env!("CARGO_PKG_VERSION");
const SWITCH: &str = "--vrcast-native-switch";
const TRIAL_ENV: &str = "VRCAST_NATIVE_INSTALL_TRIAL";
const TRIAL_PREFIX: &str = ".native-trial-";
const SERVICE: u8 = 1;
const WINDOW: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Open,
    Silent,
    AfterUpdate,
    Switch { pid: u32, next: String, expected: String, nonce: String },
}

fn action(args: &[OsString], running: &str) -> Result<Action> {
    let names = ["--install", "--after-update", SWITCH];
    if !args.iter().any(|a| a.to_str().is_some_and(|s| {
        let word = s.split('=').next().unwrap_or_default();
        names.iter().any(|name| word.eq_ignore_ascii_case(name))
    })) {
        return Ok(Action::Open);
    }
    if let [verb] = args {
        if verb.eq_ignore_ascii_case("--install") { return Ok(Action::Silent); }
        if verb.eq_ignore_ascii_case("--after-update") { return Ok(Action::AfterUpdate); }
    }
    let [verb, pid, next, expected, nonce] = args else { bail!("Проверьте параметры установки.") };
    ensure!(verb == SWITCH, "Проверьте параметры установки.");
    let pid = pid.to_str().unwrap_or_default();
    ensure!(pid.bytes().all(|c| c.is_ascii_digit()), "Неверный номер процесса обновления.");
    let pid = pid.parse::<u32>()?;
    let text = |s: &OsString| s.to_str().map(str::to_owned).context("Неверное значение параметра обновления.");
    let (next, expected, nonce) = (text(next)?, text(expected)?, text(nonce)?);
    ensure!(nonce.len() == 32 && nonce.bytes().all(|c| c.is_ascii_hexdigit()) && digest(&expected)
        && pid != 0 && pid != std::process::id() && version(running).is_some()
        && version(&next) > version(running), "Некорректные данные обновления.");
    Ok(Action::Switch { pid, next, expected, nonce })
}

#[derive(Clone)]
pub(super) struct Install {
    root: PathBuf,
    id: Identity,
}

struct Gate {
    install: Install,
    ready: AtomicU8,
    trial: Option<PathBuf>,
}

static START: OnceLock<Gate> = OnceLock::new();

pub(super) fn enabled() -> bool {
    cfg!(windows) && !cfg!(any(debug_assertions, test, feature = "qa"))
        && env::var("VRCAST_OFFLINE").as_deref() != Ok("1")
        && version(NUMBER).is_some()
}

pub(super) fn active() -> Option<Install> {
    START.get().filter(|_| enabled()).map(|g| g.install.clone())
}

/// Disabling network updates must not skip the installed launcher, payload
/// checks or local setup of the bundled capture programs.
pub(super) fn update_source() -> Option<Install> {
    active().filter(|_| env::var("VRCAST_NO_UPDATE").as_deref() != Ok("1"))
}

fn pointer_text(path: &Path) -> Result<String> {
    let bytes = bundle::small(path)?;
    Ok(std::str::from_utf8(&bytes)?.trim_start_matches('\u{feff}').trim().to_owned())
}

fn pointer(root: &Path, file: &str) -> Option<String> {
    version(&pointer_text(&root.join(file)).ok()?).map(|v| v.to_string())
}

pub(super) fn current(root: &Path) -> Option<String> { pointer(root, "current.txt") }

fn commit(install: &Install) -> Result<()> {
    let root = &install.root;
    let new = &install.id.version;
    if let Some(old) = current(root) {
        if old == *new { return Ok(()); }
        if version(&old) > version(new) {
            // Only a previously committed native copy may replace a damaged
            // newer image. Never demote a valid newer installation.
            ensure!(pointer(root, "previous.txt").as_deref() == Some(new.as_str())
                && bundle::installed(root, &old).is_err()
                && bundle::installed(root, new).is_ok_and(|v| v.id == install.id),
                "Версия приложения уже изменилась.");
            return bundle::write(&root.join("current.txt"), new.as_bytes());
        }
        bundle::write(&root.join("previous.txt"), old.as_bytes())?;
    }
    bundle::write(&root.join("current.txt"), new.as_bytes())
}

impl Gate {
    fn signal(&self, bit: u8) -> Result<()> {
        let before = self.ready.fetch_or(bit, Ordering::AcqRel);
        if before & bit == 0 && (before | bit) == (SERVICE | WINDOW) {
            if let Some(trial) = &self.trial {
                bundle::write(&trial.join("ready"), b"ready")?;
            } else {
                commit(&self.install)?;
            }
        }
        Ok(())
    }

    fn selected(&self, trial: &Path) -> bool {
        // The same version may already be selected during repair. Only the
        // installer releases this trial's request, after commit or after it
        // has terminated and reaped the failed process.
        self.ready.load(Ordering::Acquire) == (SERVICE | WINDOW)
            && matches!(trial.join("request").try_exists(), Ok(false))
            && current(&self.install.root).as_deref() == Some(self.install.id.version.as_str())
    }

    async fn await_selection(&self) -> Result<()> {
        let Some(trial) = &self.trial else { return Ok(()) };
        self.signal(SERVICE)?;
        let started = Instant::now();
        while !self.selected(trial) {
            ensure!(started.elapsed() < Duration::from_secs(90),
                "Установка не подтверждена. Закройте приложение и повторите установку.");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}

pub(crate) async fn await_trial_selection() -> Result<()> {
    if let Some(gate) = START.get() { gate.await_selection().await?; }
    Ok(())
}

pub(super) fn service_ready() {
    if let Some(gate) = START.get() && let Err(error) = gate.signal(SERVICE) {
        eprintln!("VRCast update: {error}");
    }
}

pub(super) fn window_ready() {
    if let Some(gate) = START.get() && let Err(error) = gate.signal(WINDOW) {
        eprintln!("VRCast update: {error}");
    }
}

fn launch_with_trial(app: &Verified, trial: Option<&std::ffi::OsStr>) -> Result<Child> {
    let mut cmd = Command::new(&app.executable);
    cmd.current_dir(app.executable.parent().context("Нет папки исполняемого файла.")?)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(trial) = trial {
        cmd.env(TRIAL_ENV, trial);
    } else {
        cmd.env_remove(TRIAL_ENV);
    }
    Ok(cmd.spawn()?)
}

fn launch(app: &Verified) -> Result<Child> { launch_with_trial(app, None) }

fn trial_request(id: &Identity) -> String { format!("{}\n{}", id.version, id.sha256) }

fn trial_directory(install: &Install, name: &str) -> Result<PathBuf> {
    let nonce = name.strip_prefix(TRIAL_PREFIX).unwrap_or_default();
    ensure!((6..=64).contains(&nonce.len()) && nonce.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Неверная метка пробного запуска.");
    let dir = install.root.join("app").join(name);
    bundle::check_dir(&dir)?;
    ensure!(bundle::small(&dir.join("request"))?.as_slice() == trial_request(&install.id).as_bytes(),
        "Метка пробного запуска относится к другому выпуску.");
    Ok(dir)
}

/// Keep ownership of the trial process until both the payload and the
/// launcher's selection are committed, for setup and for automatic updates.
pub(super) fn confirm_trial(root: &Path, app: Verified,
    commit_ready: impl FnOnce() -> Result<()>) -> Result<()> {
    let trial = tempfile::Builder::new().prefix(TRIAL_PREFIX).tempdir_in(root.join("app"))?;
    bundle::write(&trial.path().join("request"), trial_request(&app.id).as_bytes())?;
    let name = trial.path().file_name().context("Не найдена метка пробного запуска.")?;
    let mut child = launch_with_trial(&app, Some(name))?;
    drop(app);
    let ready = trial.path().join("ready");
    let started = Instant::now();
    let result = (|| {
        loop {
            if child.try_wait()?.is_some() {
                bail!("Приложение завершилось до подтверждения запуска.");
            }
            if bundle::small(&ready).is_ok_and(|bytes| bytes == b"ready") { return commit_ready(); }
            ensure!(started.elapsed() < Duration::from_secs(90),
                "Приложение не подтвердило запуск. Повторите установку.");
            thread::sleep(Duration::from_millis(150));
        }
    })();
    if result.is_ok() {
        // Unblock the selected service without depending on cleanup of
        // unrelated files in the temporary directory. TempDir retries on drop.
        let _ = fs::remove_file(trial.path().join("request"));
    } else if child.try_wait()?.is_none() {
        // Only the child created above can be stopped. Never look up or
        // terminate a process by name, window title or a persisted PID.
        let terminated = child.kill();
        if child.try_wait()?.is_none() {
            terminated.context("Не удалось закрыть пробный экземпляр.")?;
            child.wait()?;
        }
    }
    result
}

pub(super) fn commit_trial(root: &Path, id: &Identity) -> Result<Option<anyhow::Error>> {
    let old = current(root);
    if old.as_deref() == Some(id.version.as_str()) { return Ok(None); }
    if let Some(number) = &old {
        ensure!(version(number) < version(&id.version), "Версия приложения уже изменилась.");
    }
    // The launcher is already installed. An unavailable previous.txt cannot
    // invalidate this successful selection, and a failed current.txt write
    // must not change the existing rollback pointer.
    bundle::write(&root.join("current.txt"), id.version.as_bytes())?;
    Ok(old.and_then(|number| bundle::write(&root.join("previous.txt"), number.as_bytes()).err()))
}

enum ResultOfBoot { Ready, Exited, Pending }

fn watch(root: &Path, number: &str, mut child: Child) -> Result<ResultOfBoot> {
    let started = Instant::now();
    loop {
        if current(root).as_deref() == Some(number) { return Ok(ResultOfBoot::Ready); }
        if child.try_wait()?.is_some() {
            return Ok(if current(root).as_deref() == Some(number) { ResultOfBoot::Ready }
                else { ResultOfBoot::Exited });
        }
        // Never kill a slow or partially started instance, and never race its
        // profile lock by launching another copy while it is still running.
        if started.elapsed() > Duration::from_secs(90) { return Ok(ResultOfBoot::Pending); }
        thread::sleep(Duration::from_millis(150));
    }
}

fn start_with_fallback<T, C>(app: &T, previous: Option<&T>,
    mut start: impl FnMut(&T) -> Result<C>, wait: impl FnOnce(C) -> Result<ResultOfBoot>) -> Result<()> {
    let first = match start(app) {
        Ok(child) => match wait(child)? {
            ResultOfBoot::Ready | ResultOfBoot::Pending => return Ok(()),
            ResultOfBoot::Exited => anyhow::anyhow!("Приложение завершилось до подтверждения запуска."),
        },
        Err(e) => e,
    };
    let Some(previous) = previous else { return Err(first) };
    start(previous).context("Не удалось открыть предыдущую версию.")?;
    Ok(())
}

pub(super) fn run(root: &Path, app: Verified, fallback: Option<Verified>) -> Result<()> {
    start_with_fallback(&app, fallback.as_ref(), launch, |child| watch(root, &app.id.version, child))
}

fn from_payload(exe: &Path) -> Result<Option<Install>> {
    let dir = exe.parent().context("Нет папки программы.")?;
    let Some(app) = dir.parent().filter(|p| p.file_name().is_some_and(|s| s.eq_ignore_ascii_case("app")))
        else { return Ok(None) };
    if !dir.join(bundle::MARKER).is_file() { return Ok(None); }
    let root = app.parent().context("Нет папки установленного приложения.")?;
    ensure!(dir.file_name().is_some_and(|name| name == NUMBER), "Путь приложения не совпадает с версией.");
    let id = bundle::Identity::from_file(dir)?;
    ensure!(id.version == NUMBER && root.join("vrcast.installed").is_file(), "Папка приложения не установлена.");
    Ok(Some(Install { root:root.to_owned(), id }))
}

fn bootstrap(root: &Path, exe: &Path) -> Result<()> {
    bundle::check_dir(root)?;
    let own = Image::open(exe)?;
    ensure!(own.id.version == NUMBER, "Версия нативного загрузчика не совпадает с его содержимым.");
    let prior = current(root).and_then(|v| bundle::installed(root, &v).ok());
    if let Some(live) = &prior && version(&live.id.version) >= version(NUMBER) {
        launch(live)?;
        return Ok(());
    }
    // A corrupted latest payload may be followed only by a verified native
    // previous version. Never start the old Node or WebView tree.
    if prior.is_none() && current(root).is_some()
        && let Some(previous) = pointer(root, "previous.txt")
        && let Ok(previous) = bundle::installed(root, &previous) {
        launch(&previous)?;
        return Ok(());
    }
    let identity = own.stage(root)?;
    let app = bundle::installed(root, &identity.version)?;
    ensure!(app.id == identity, "Программа изменилась до запуска.");
    run(root, app, prior)
}

#[cfg(any(windows, test))]
fn legacy_marker(root: &Path) -> Result<Option<semver::Version>> {
    let pointer = root.join("current.txt");
    pointer.try_exists()?.then(|| {
        super::release::legacy_version(&pointer_text(&pointer)?)
            .context("Метка предыдущей версии недействительна.")
    }).transpose()
}

#[cfg(windows)]
fn upgrade_legacy(root: &Path, exe: &Path, backup: super::install::LegacyBackup) -> Result<()> {
    use super::install::{LegacyProfile, lock_installation, restore_legacy_launcher};
    bundle::check_dir(root)?;
    let _lock = lock_installation(root)?;
    let mut profile = None;
    let attempt = (|| {
        let image = Image::open(exe)?;
        ensure!(image.id.version == NUMBER, "Версия загрузчика не совпадает с его содержимым.");
        let identity = image.stage(root)?;
        let app = bundle::installed(root, &identity.version)?;
        ensure!(app.id == identity, "Программа изменилась до запуска.");
        if backup.version < semver::Version::new(0, 62, 0) {
            profile = Some(LegacyProfile::capture(&crate::library::default_data_dir())?);
        }
        confirm_trial(root, app, || {
            commit_trial(root, &identity)?;
            Ok(())
        })
    })();
    if let Err(failure) = attempt {
        let closed = wait_for_old_launcher();
        if closed.is_ok() && let Some(profile) = profile { profile.restore(); }
        restore_legacy_launcher(root, exe, &backup)
            .with_context(|| format!("Не удалось установить обновление ({failure:#}) и вернуть предыдущую версию."))?;
        closed?;
        // The restored name is the one referenced by both existing shortcuts.
        // Keep the verified file open until the process has opened the image.
        let restored = backup.open(exe)?;
        super::trust::verify(exe, &restored)?;
        Command::new(exe).current_dir(root).env_remove(TRIAL_ENV).spawn()
            .context("Прежний загрузчик восстановлен. Откройте приложение через его ярлык.")?;
        eprintln!("VRCast update: восстановлена предыдущая версия после сбоя: {failure:#}");
    }
    Ok(())
}

pub(super) fn startup() -> Result<bool> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let action = action(&args, NUMBER)?;
    if !enabled() {
        ensure!(action == Action::Open, "Установка отключена в этой сборке.");
        return Ok(false);
    }
    let exe = env::current_exe()?;
    let named = exe.file_name().and_then(|s| s.to_str()).is_some_and(|name| name.eq_ignore_ascii_case(EXE));
    if named && let Some(install) = from_payload(&exe)? {
        if let Action::Switch { pid, next, expected, nonce } = action {
            helper(&install, pid, &next, &expected, &nonce)?;
            return Ok(true);
        }
        ensure!(action == Action::Open, "Откройте установщик из основной папки программы.");
        let trial = env::var(TRIAL_ENV).ok().map(|name| trial_directory(&install, &name)).transpose()?;
        START.set(Gate { install, ready:AtomicU8::new(0), trial })
            .map_err(|_| anyhow::anyhow!("Повторный запуск."))?;
        return Ok(false);
    }
    ensure!(!matches!(action, Action::Switch { .. }), "Недопустимый путь запуска обновления.");
    let root = exe.parent().context("Нет папки программы.")?;
    if named && root.join("vrcast.installed").is_file() {
        if action == Action::AfterUpdate { wait_for_old_launcher()?; }
        #[cfg(windows)]
        if action != Action::Silent && current(root).is_none()
            && super::install::legacy_backup(root).symlink_metadata().is_ok() {
            let backup = legacy_marker(root).and_then(|version| {
                bundle::open_file(&root.join("vrcast.installed"))?;
                super::install::LegacyBackup::prepare(root, version.as_ref())
            });
            match backup {
                Ok(backup) => {
                    if action != Action::AfterUpdate { wait_for_old_launcher()?; }
                    upgrade_legacy(root, &exe, backup)?;
                    return Ok(true);
                }
                Err(error) => eprintln!("VRCast update: прежний загрузчик не подходит для отката: {error:#}"),
            }
        }
        bootstrap(root, &exe)?;
        return Ok(true);
    }
    ensure!(action != Action::AfterUpdate, "Обновление запущено вне установленной программы.");
    if action == Action::Silent {
        let target = super::setup()?.context("Папка установки не выбрана.")?;
        super::install(target.folder, true, true, |_, _| {})?;
        return Ok(true);
    }
    Ok(false)
}

impl Install {
    pub fn prepare(&self, source: &Path, item: &super::release::Candidate) -> Result<()> {
        ensure!(version(&self.id.version) < version(&item.version), "Нужна более новая версия приложения.");
        let app = Image::open(source)?;
        app.check(&item.version, &item.sha256, item.length)?;
        let id = app.stage(&self.root)?;
        self.start_helper(&id)
    }

    fn start_helper(&self, id: &Identity) -> Result<()> {
        let live = bundle::installed(&self.root, &self.id.version)?;
        ensure!(self.id == live.id && current(&self.root).as_deref() == Some(&self.id.version),
            "Версия изменилась перед установкой.");
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let reply = self.root.join("app").join(format!(".ready-{nonce}"));
        let mut helper = Command::new(&live.executable)
            .arg(SWITCH).arg(std::process::id().to_string())
            .arg(&id.version).arg(&id.sha256).arg(nonce)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            if helper.try_wait()?.is_some() { break; }
            if bundle::small(&reply).is_ok_and(|bytes| bytes == b"ready") {
                fs::remove_file(&reply)?;
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("Новая версия не прошла проверку перед запуском. Текущая версия остаётся активной.")
    }
}

fn helper(install: &Install, pid: u32, next: &str, expected: &str, nonce: &str) -> Result<()> {
    let root = &install.root;
    let source = bundle::installed(root, NUMBER)?;
    let target = bundle::installed(root, next)?;
    ensure!(target.id.sha256 == expected && install.id == source.id && current(root).as_deref() == Some(NUMBER),
        "Подготовленные файлы программы изменились.");
    let reply = root.join("app").join(format!(".ready-{nonce}"));
    await_exit(pid, &reply)?;
    ensure!(current(root).as_deref() == Some(NUMBER), "Версия уже обновлена.");
    run(root, target, Some(source))
}

#[cfg(windows)]
pub(super) fn wait_for_old_launcher() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::{OpenMutexW, MUTEX_MODIFY_STATE, ReleaseMutex, WaitForSingleObject},
    };
    let name: Vec<_> = r"Local\VRCastBridge.Desktop".encode_utf16().chain([0]).collect();
    // SAFETY: take the same named mutex as 0.62.x only long enough to make
    // sure its service and desktop exited. No other process is terminated.
    unsafe {
        let handle = OpenMutexW(0x0010_0000 | MUTEX_MODIFY_STATE, 0, name.as_ptr());
        if handle.is_null() {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) { return Ok(()); }
            return Err(err.into());
        }
        let held = matches!(WaitForSingleObject(handle, 20_000), WAIT_OBJECT_0 | WAIT_ABANDONED);
        if held { ReleaseMutex(handle); }
        CloseHandle(handle);
        ensure!(held, "Дождитесь закрытия предыдущей версии программы.");
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn wait_for_old_launcher() -> Result<()> { Ok(()) }

#[cfg(windows)]
fn await_exit(pid: u32, reply: &Path) -> Result<()> {
    use std::io::Write;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject},
    };
    // SAFETY: obtain only SYNCHRONIZE access. The handle is closed exactly
    // once, including on an error before the parent acknowledges our reply.
    let handle = unsafe { OpenProcess(0x0010_0000, 0, pid) };
    ensure!(!handle.is_null(), "Программа уже закрыта.");
    let result = (|| {
        let mut file = fs::File::create_new(reply)?;
        file.write_all(b"ready")?;
        drop(file);
        // SAFETY: handle is live and refers to the original process object.
        let result = unsafe { WaitForSingleObject(handle, 120_000) };
        ensure!(result == WAIT_OBJECT_0 && !reply.try_exists()?, "Программа не подтвердила перезапуск.");
        Ok(())
    })();
    unsafe { CloseHandle(handle); }
    result
}

#[cfg(not(windows))]
fn await_exit(_pid: u32, _reply: &Path) -> Result<()> {
    bail!("Установите обновление средствами системы.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_install_update_and_helper_arguments_without_mixing_modes() {
        let parse = |values: &[&str]| action(&values.iter().map(OsString::from).collect::<Vec<_>>(), "0.64.0");
        assert_eq!(parse(&[]).unwrap(), Action::Open);
        assert_eq!(parse(&["--after-update"]).unwrap(), Action::AfterUpdate);
        assert_eq!(parse(&["--AFTER-UPDATE"]).unwrap(), Action::AfterUpdate);
        assert_eq!(parse(&["--install"]).unwrap(), Action::Silent);
        assert_eq!(parse(&["--probe"]).unwrap(), Action::Open);
        let digest = "01".repeat(32);
        let token = "ab".repeat(16);
        let valid = [SWITCH, "4294967294", "0.65.0", &digest, &token];
        assert!(matches!(parse(&valid), Ok(Action::Switch { .. })));
        for (index, bad) in [(0,"--install"), (1,"0"), (1,"+43"), (1,"x"), (2,"0.62.6"),
            (2,"0.64.0"), (2,"../99.9.9"), (3,"not a digest"), (4,"../../new-entry")] {
            let mut args = valid;
            args[index] = bad;
            assert!(parse(&args).is_err());
        }
        assert!(parse(&["--after-update", "--install"]).is_err());
        assert!(parse(&["--after-update=bad"]).is_err());
        assert!(parse(&["--install", "folder"]).is_err());
        assert!(parse(&["--install", "--install"]).is_err());
    }

    #[test]
    fn failed_first_process_or_immediate_exit_restores_exactly_one_previous_version() {
        for fail_start in [true, false] {
            let mut attempts = vec![];
            start_with_fallback(&"new", Some(&"previous"), |&name| {
                attempts.push(name);
                ensure!(!(fail_start && name == "new"), "synthetic launch failure");
                Ok(())
            }, |_| Ok(ResultOfBoot::Exited)).unwrap();
            assert_eq!(attempts, ["new", "previous"]);
        }
        assert!(start_with_fallback(&1, None, |_| Ok(()), |_| Ok(ResultOfBoot::Exited)).is_err());
        assert!(start_with_fallback(&1, Some(&0), |_| Ok(()), |_| bail!("monitor error")).is_err());
        for result in [ResultOfBoot::Pending, ResultOfBoot::Ready] {
            let mut attempts = vec![];
            start_with_fallback(&1, Some(&0), |&n| { attempts.push(n); Ok(()) }, |_| Ok(result)).unwrap();
            assert_eq!(attempts, [1]);
        }
    }

    fn gate(dir: &Path) -> Result<Gate> {
        let marker = json!({"family":"VRCGPUI1", "version":"0.65.0",
            "sha256":"aa".repeat(32), "size":123456});
        fs::write(dir.join(bundle::MARKER), serde_json::to_vec(&marker)?)?;
        let id = Identity::from_file(dir)?;
        Ok(Gate { install:Install { root:dir.to_owned(), id }, ready:AtomicU8::new(0), trial:None })
    }

    #[test]
    fn both_ready_signals_are_needed_and_order_does_not_matter() -> Result<()> {
        for first in [SERVICE, WINDOW] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let state = gate(root)?;
            fs::write(root.join("current.txt"), "0.64.5")?;
            state.signal(first)?;
            state.signal(first)?;
            assert_eq!(current(root).as_deref(), Some("0.64.5"));
            assert!(!root.join("previous.txt").exists());
            state.signal(if first == SERVICE { WINDOW } else { SERVICE })?;
            state.signal(SERVICE)?;
            state.signal(WINDOW)?;
            assert_eq!(current(root).as_deref(), Some("0.65.0"));
            assert_eq!(pointer(root, "previous.txt").as_deref(), Some("0.64.5"));
        }
        Ok(())
    }

    #[test]
    fn failed_or_downgraded_trial_keeps_previous_native_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("current.txt"), "0.64.5")?;
        gate(root)?.signal(SERVICE)?;
        assert_eq!(current(root).as_deref(), Some("0.64.5"));
        fs::create_dir(root.join("previous.txt"))?;
        let state = gate(root)?;
        state.signal(WINDOW)?;
        assert!(state.signal(SERVICE).is_err());
        assert_eq!(current(root).as_deref(), Some("0.64.5"));
        fs::write(root.join("current.txt"), "0.66.0")?;
        let state = gate(root)?;
        state.signal(SERVICE)?;
        assert!(state.signal(WINDOW).is_err());
        assert_eq!(current(root).as_deref(), Some("0.66.0"));
        Ok(())
    }

    #[test]
    fn migrate_legacy_pointer_without_dispatching_javascript() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir_all(root.join("app/0.62.6/src"))?;
        fs::write(root.join("app/0.62.6/src/server.js"), "untouched")?;
        for old in ["0.62.6", "../0.63.0", "0.63.1/../other", "0.65.1-rc.3", ""] {
            fs::write(root.join("current.txt"), old)?;
            assert!(current(root).is_none());
        }
        fs::write(root.join("current.txt"), "0.62.6")?;
        let state = gate(root)?;
        state.signal(WINDOW)?;
        assert_eq!(fs::read(root.join("current.txt"))?, b"0.62.6");
        state.signal(SERVICE)?;
        assert_eq!(current(root).as_deref(), Some("0.65.0"));
        assert!(!root.join("previous.txt").exists());
        assert_eq!(fs::read(root.join("app/0.62.6/src/server.js"))?, b"untouched");
        Ok(())
    }

    #[test]
    fn legacy_update_accepts_missing_pointer_and_rejects_nonlegacy_markers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let current = root.join("current.txt");
        assert_eq!(legacy_marker(root)?, None);
        fs::write(&current, "0.60.1")?;
        assert_eq!(legacy_marker(root)?, Some(semver::Version::new(0, 60, 1)));
        fs::write(&current, "\u{feff}0.62.6\r\n")?;
        assert_eq!(legacy_marker(root)?, Some(semver::Version::new(0, 62, 6)));
        fs::write(&current, "0.63.0")?;
        assert!(legacy_marker(root).is_err());
        fs::write(&current, "../0.62.6")?;
        assert!(legacy_marker(root).is_err());
        Ok(())
    }

    #[test]
    fn manual_trial_reports_readiness_without_changing_either_version_pointer() -> Result<()> {
        let system = tempfile::tempdir()?;
        let root = system.path();
        let mut state = gate(root)?;
        let app = root.join("app");
        fs::create_dir(&app)?;
        let trial = tempfile::Builder::new().prefix(TRIAL_PREFIX).tempdir_in(app)?;
        let name = trial.path().file_name().unwrap().to_str().unwrap();
        assert!(trial_directory(&state.install, "../outside").is_err());
        assert!(trial_directory(&state.install, name).is_err());
        fs::write(trial.path().join("request"), trial_request(&state.install.id))?;
        state.trial = Some(trial_directory(&state.install, name)?);
        fs::write(root.join("current.txt"), b"0.64.0")?;
        fs::write(root.join("previous.txt"), b"0.63.0")?;
        state.signal(WINDOW)?;
        assert!(!trial.path().join("ready").try_exists()?);
        state.signal(SERVICE)?;
        assert_eq!(fs::read(trial.path().join("ready"))?, b"ready");
        assert!(!state.selected(trial.path()));
        assert_eq!(fs::read(root.join("current.txt"))?, b"0.64.0");
        assert_eq!(fs::read(root.join("previous.txt"))?, b"0.63.0");
        assert!(commit_trial(root, &state.install.id)?.is_none());
        assert!(!state.selected(trial.path()));
        fs::remove_file(trial.path().join("request"))?;
        assert!(state.selected(trial.path()));
        assert_eq!(current(root).as_deref(), Some("0.65.0"));
        assert_eq!(fs::read(root.join("previous.txt"))?, b"0.64.0");
        Ok(())
    }

    #[tokio::test]
    async fn repair_cannot_start_workers_just_because_the_version_matches() -> Result<()> {
        let system = tempfile::tempdir()?;
        let root = system.path();
        let mut state = gate(root)?;
        state.await_selection().await?;
        assert_eq!(state.ready.load(Ordering::Acquire), 0);
        let trial = tempfile::Builder::new().prefix(TRIAL_PREFIX).tempdir_in(root)?;
        state.trial = Some(trial.path().to_owned());
        let request = trial.path().join("request");
        fs::write(&request, trial_request(&state.install.id))?;
        fs::write(root.join("current.txt"), &state.install.id.version)?;
        state.signal(WINDOW)?;
        let mut waiting = Box::pin(state.await_selection());
        assert!(tokio::time::timeout(Duration::from_millis(120), &mut waiting).await.is_err());
        assert_eq!(fs::read(trial.path().join("ready"))?, b"ready");
        fs::remove_file(request)?;
        tokio::time::timeout(Duration::from_secs(2), waiting).await??;
        fs::write(root.join("current.txt"), b"0.61.6")?;
        assert!(!state.selected(trial.path()));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "qa/upgrade.py on an isolated GitHub Windows VM"]
    fn upgrade_prepared_windows_layout() -> Result<()> {
        use sha2::{Digest, Sha256};
        for (name, value) in [("GITHUB_ACTIONS","true"), ("RUNNER_ENVIRONMENT","github-hosted"),
            ("VRCAST_OFFLINE","1"), ("VRCAST_NO_TOOL_DOWNLOAD","1")] {
            assert_eq!(env::var(name).as_deref(), Ok(value));
        }
        let scratch = PathBuf::from(env::var_os("RUNNER_TEMP").context("missing VM root")?);
        let work = scratch.join("vrcast-upgrade");
        let root = work.join("Program Files").join("VRCast Bridge");
        for dir in [&work, root.parent().unwrap(), &root] { bundle::check_dir(dir)?; }
        assert_eq!(bundle::small(&root.join("vrcast.installed"))?, b"isolated VM");
        let original = root.join(EXE);
        let old_pe = bundle::open_file(&original)?;
        super::super::trust::verify(&original, &old_pe)?;
        assert_eq!(format!("{:x}", Sha256::digest(fs::read(&original)?)),
            "a3da48cb074afe935a1bc16e9a08099b5d89f3fe0f7d4dc9bdfcd5e2afab123c");
        assert_eq!(super::super::install::signed_launcher_version(&original)?, semver::Version::new(0, 62, 6));
        let rollback = tempfile::tempdir_in(&work)?;
        let recovered = rollback.path().join(EXE);
        let backup = super::super::install::legacy_backup(rollback.path());
        fs::copy(&original, &backup)?;
        let build = super::super::install::LegacyBackup::prepare(rollback.path(), None)?;
        fs::write(&recovered, b"failed candidate")?;
        super::super::install::restore_legacy_launcher(rollback.path(), &recovered, &build)?;
        super::super::trust::verify(&recovered, &build.open(&recovered)?)?;
        assert!(!backup.exists());
        let old_dir = root.join("app/0.62.6");
        assert!(old_dir.join("src/server.js").is_file() && old_dir.join(bundle::MARKER).is_file());
        let old = fs::read(root.join("current.txt"))?;
        assert_eq!(std::str::from_utf8(&old)?.trim_start_matches('\u{feff}').trim(), "0.62.6");
        let file = work.join("fixture.exe");
        let sha = env::var("VRCAST_FIXTURE_SHA256")?;
        let signer = env::var("VRCAST_FIXTURE_ISSUER")?;
        let open = |path:&Path| bundle::tests::rejected_fixture(path, &sha, &signer);
        let id = open(&file)?.stage(&root)?;
        let dir = root.join("app").join(&id.version);
        let staged = dir.join(EXE);
        let image = open(&staged)?.verify_payload(&dir, &id.version)?;
        assert_eq!(image.id, id);
        assert!(bundle::installed(&root, &id.version).is_err(), "test signer trusted by native boot");
        for name in ["VRCast.AudioCapture.exe", "VRCast.WindowCapture.exe", "plink.exe"] {
            assert_eq!(Sha256::digest(fs::read(dir.join("tools").join(name))?),
                Sha256::digest(fs::read(scratch.join("package/tools").join(name))?));
        }
        // Simulate an interrupted launch, then restart staging. No program
        // from the fixture is launched, no shortcut or machine state changes.
        let new_gate = || Gate { install:Install { root:root.clone(), id:id.clone() },
            ready:AtomicU8::new(0), trial:None };
        new_gate().signal(SERVICE)?;
        assert_eq!(fs::read(root.join("current.txt"))?, old);
        assert_eq!(open(&file)?.stage(&root)?, id);
        let state = new_gate();
        state.signal(WINDOW)?;
        assert_eq!(fs::read(root.join("current.txt"))?, old);
        state.signal(SERVICE)?;
        assert_eq!(current(&root).as_deref(), Some("0.63.0"));
        assert!(!root.join("previous.txt").exists());
        assert!(bundle::installed(&root, &id.version).is_err());
        println!("UPGRADE real_publisher=accepted fixture_publisher=rejected helpers=3 interrupted=preserved synthetic_commit=ok");
        Ok(())
    }
}
