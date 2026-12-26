//! The installed EXE is an immutable native bootstrap. current.txt is the
//! commit record. A failed trial cannot replace the last known working app.
use super::{bundle::{self, EXE, Identity, Image, Verified}, release::version};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs, path::{Path, PathBuf}, process::{Child, Command, Stdio},
    sync::{OnceLock, atomic::{AtomicU8, Ordering}}, thread, time::{Duration, Instant},
};

const NUMBER: &str = env!("CARGO_PKG_VERSION");
const SWITCH: &str = "--vrcast-native-switch";
const SERVICE: u8 = 1;
const WINDOW: u8 = 2;

#[derive(Clone)]
pub(super) struct Install {
    root: PathBuf,
    id: Identity,
}

struct Gate {
    install: Install,
    ready: AtomicU8,
}

static START: OnceLock<Gate> = OnceLock::new();

pub(super) fn enabled() -> bool {
    cfg!(windows) && !cfg!(any(debug_assertions, test, feature = "qa"))
        && env::var("VRCAST_OFFLINE").as_deref() != Ok("1")
        && env::var("VRCAST_NO_UPDATE").as_deref() != Ok("1")
        && version(NUMBER).is_some()
}

pub(super) fn active() -> Option<Install> {
    START.get().filter(|_| enabled()).map(|g| g.install.clone())
}

fn pointer(root: &Path, file: &str) -> Option<String> {
    let bytes = bundle::small(&root.join(file)).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim_start_matches('\u{feff}').trim();
    version(text).map(|v| v.to_string())
}

pub(super) fn current(root: &Path) -> Option<String> { pointer(root, "current.txt") }

fn commit(install: &Install) -> Result<()> {
    let root = &install.root;
    let new = &install.id.version;
    if let Some(old) = current(root) {
        if old == *new { return Ok(()); }
        ensure!(version(&old) < version(new), "Версия приложения уже изменилась.");
        bundle::write(&root.join("previous.txt"), old.as_bytes())?;
    }
    bundle::write(&root.join("current.txt"), new.as_bytes())
}

impl Gate {
    fn signal(&self, bit: u8) -> Result<()> {
        let before = self.ready.fetch_or(bit, Ordering::AcqRel);
        if before & bit == 0 && (before | bit) == (SERVICE | WINDOW) {
            commit(&self.install)?;
        }
        Ok(())
    }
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

fn launch(app: &Verified) -> Result<Child> {
    let mut cmd = Command::new(&app.executable);
    cmd.current_dir(app.executable.parent().context("Нет папки исполняемого файла.")?)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(cmd.spawn()?)
}

pub(super) fn run(root: &Path, app: Verified, fallback: Option<Verified>) -> Result<()> {
    let pending = current(root).as_deref() != Some(&app.id.version);
    let mut child = match launch(&app) {
        Ok(child) => child,
        Err(_) if fallback.is_some() => {
            launch(&fallback.unwrap())?;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if !pending { return Ok(()); }
    let started = Instant::now();
    loop {
        if current(root).as_deref() == Some(&app.id.version) { return Ok(()); }
        if child.try_wait()?.is_some() {
            if current(root).as_deref() != Some(&app.id.version) {
                if let Some(previous) = fallback { launch(&previous)?; }
                else { bail!("Приложение завершилось до подтверждения первого запуска."); }
            }
            return Ok(());
        }
        // Never kill a slow or partially started instance, and never race its
        // profile lock by launching another copy while it is still running.
        if started.elapsed() > Duration::from_secs(90) { return Ok(()); }
        thread::sleep(Duration::from_millis(150));
    }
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

pub(super) fn startup() -> Result<bool> {
    let switch = env::args_os().nth(1).is_some_and(|s| s == SWITCH);
    let silent = env::args_os().skip(1).any(|s| s == "--install");
    if !enabled() {
        ensure!(!switch && !silent, "Установка отключена в этой сборке.");
        return Ok(false);
    }
    let exe = env::current_exe()?;
    let named = exe.file_name().and_then(|s| s.to_str()).is_some_and(|name| name.eq_ignore_ascii_case(EXE));
    if named && let Some(install) = from_payload(&exe)? {
        if switch {
            helper(&install)?;
            return Ok(true);
        }
        START.set(Gate { install, ready:AtomicU8::new(0) }).map_err(|_| anyhow::anyhow!("Повторный запуск."))?;
        return Ok(false);
    }
    ensure!(!switch, "Недопустимый путь запуска обновления.");
    let root = exe.parent().context("Нет папки программы.")?;
    if named && root.join("vrcast.installed").is_file() {
        bootstrap(root, &exe)?;
        return Ok(true);
    }
    if silent {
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

fn helper(install: &Install) -> Result<()> {
    let args: Vec<_> = env::args_os().skip(2).map(|s| s.into_string().unwrap_or_default()).collect();
    let [pid, next, expected, nonce] = args.as_slice() else { bail!("Некорректная команда обновления.") };
    let pid = pid.parse::<u32>()?;
    ensure!(nonce.len() == 32 && nonce.bytes().all(|c| c.is_ascii_hexdigit()) && pid > 0
        && version(next) > version(NUMBER), "Некорректные данные обновления.");
    let root = &install.root;
    let source = bundle::installed(root, NUMBER)?;
    let target = bundle::installed(root, next)?;
    ensure!(target.id.sha256 == *expected && install.id == source.id && current(root).as_deref() == Some(NUMBER),
        "Подготовленные файлы программы изменились.");
    let reply = root.join("app").join(format!(".ready-{nonce}"));
    await_exit(pid, &reply)?;
    ensure!(current(root).as_deref() == Some(NUMBER), "Версия уже обновлена.");
    run(root, target, Some(source))
}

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

    fn gate(dir: &Path) -> Result<Gate> {
        let marker = json!({"family":"VRCGPUI1", "version":"0.65.0",
            "sha256":"aa".repeat(32), "size":123456});
        fs::write(dir.join(bundle::MARKER), serde_json::to_vec(&marker)?)?;
        let id = Identity::from_file(dir)?;
        Ok(Gate { install:Install { root:dir.to_owned(), id }, ready:AtomicU8::new(0) })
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
}
