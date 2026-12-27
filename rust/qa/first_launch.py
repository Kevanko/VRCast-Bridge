"""Cold Windows setup and first-window diagnostics on a disposable hosted desktop."""

from base64 import b64encode
import ctypes as c
from ctypes import wintypes as w
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
from contextlib import contextmanager, suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from urllib.request import ProxyHandler, Request, build_opener
from ports import free_port

if not (os.name == "nt" and __debug__ and os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
        and os.environ.get("RUNNER_OS") == "Windows"
        and os.environ.get("VRCAST_OFFLINE") == "1"
        and os.environ.get("VRCAST_NO_TOOL_DOWNLOAD") == "1"):
    raise SystemExit("Only enabled for offline GitHub-hosted Windows guests")

import psutil
from PIL import ImageChops, ImageGrab
from playwright.sync_api import sync_playwright

TEMP = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
STABLE = TEMP / "vrcast-upgrade" / "Program Files" / "VRCast Bridge" / "VRCast Bridge.exe"
STABLE_SHA = "a3da48cb074afe935a1bc16e9a08099b5d89f3fe0f7d4dc9bdfcd5e2afab123c"
NATIVE = Path(__file__).resolve().parents[1] / "target/release/vrcast-bridge.exe"
MAIN, SETUP = "VRCast Bridge", "Установка VRCast Bridge"
NET = build_opener(ProxyHandler({}))
UI = c.WinDLL("user32", use_last_error=True)
UI.SetProcessDpiAwarenessContext.argtypes = (w.HANDLE,)
UI.SetProcessDpiAwarenessContext(w.HANDLE(-4))  # DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
UI.GetForegroundWindow.restype = w.HWND
UI.GetAncestor.argtypes = (w.HWND, w.UINT)
UI.GetAncestor.restype = w.HWND
UI.WindowFromPoint.argtypes = (w.POINT,)
UI.WindowFromPoint.restype = w.HWND
UI.SendMessageW.argtypes = (w.HWND, w.UINT, w.WPARAM, w.LPARAM)
UI.SendMessageW.restype = w.LPARAM
ENUM = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
UI.EnumChildWindows.argtypes = (w.HWND, ENUM, w.LPARAM)
UI.EnumWindows.argtypes = (ENUM, w.LPARAM)
UI.GetWindowTextW.argtypes = (w.HWND, w.LPWSTR, c.c_int)
UI.GetClassNameW.argtypes = (w.HWND, w.LPWSTR, c.c_int)
UI.IsWindowVisible.argtypes = (w.HWND,)


def wait(label, check, seconds=35):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        result = check()
        if result:
            return result
        time.sleep(0.12)
    raise AssertionError(label)


def record(phase, evidence):
    print("FIRST_LAUNCH", phase, json.dumps(evidence, ensure_ascii=True, sort_keys=True))


def request(port, path, *, post=False):
    base = f"http://127.0.0.1:{port}"
    req = Request(base + path, data=b"" if post else None, headers={"Origin": base} if post else {})
    try:
        with NET.open(req, timeout=1) as response:
            return response.read()
    except OSError:
        return b""


def windows(parent=None):
    found = []

    @ENUM
    def collect(hwnd, _):
        if UI.IsWindowVisible(hwnd):
            found.append(hwnd)
        return True

    if parent:
        UI.EnumChildWindows(parent, collect, 0)
    else:
        UI.EnumWindows(collect, 0)
    return found


def text(hwnd, read=UI.GetWindowTextW):
    value = c.create_unicode_buffer(256)
    read(hwnd, value, len(value))
    return value.value


class MonitorInfo(c.Structure):
    _fields_ = [("size", w.DWORD), ("monitor", w.RECT), ("work", w.RECT), ("flags", w.DWORD)]


UI.MonitorFromWindow.restype = w.HMONITOR
UI.GetMonitorInfoW.argtypes = (w.HMONITOR, c.POINTER(MonitorInfo))


def rectangle(rect):
    return [rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top]


def geometry(hwnd):
    outer, client, origin = w.RECT(), w.RECT(), w.POINT()
    assert UI.GetWindowRect(hwnd, c.byref(outer)) and UI.GetClientRect(hwnd, c.byref(client))
    assert UI.ClientToScreen(hwnd, c.byref(origin))
    monitor = MonitorInfo(size=c.sizeof(MonitorInfo))
    assert UI.GetMonitorInfoW(UI.MonitorFromWindow(hwnd, 2), c.byref(monitor))
    return {"outer": rectangle(outer), "work": rectangle(monitor.work),
            "client": [origin.x, origin.y, client.right, client.bottom],
            "dpi": UI.GetDpiForWindow(hwnd), "maximized": bool(UI.IsZoomed(hwnd))}


class Session:
    def __init__(self, path, executable, *, instrumented=False, **settings):
        self.path = path
        self.data = path / "profile"
        self.program = executable.parent if instrumented else path / "program"
        self.port = free_port()
        if instrumented:
            self.endpoint = free_port()
            while self.endpoint == self.port:
                self.endpoint = free_port()
            # Playwright's WebView2 test fixture isolates both the port
            # and the renderer profile. These settings are child-only.
            settings["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] = f"--remote-debugging-port={self.endpoint}"
            settings["WEBVIEW2_USER_DATA_FOLDER"] = str(path / "WebView2-probe")
        self.installed = self.program / (MAIN + ".exe")
        self.processes = {}
        self.observed = []
        self.path.mkdir()
        assert not self.data.exists()
        if instrumented:
            assert executable == self.installed and (self.program/"vrcast.installed").is_file()
        else:
            assert not self.program.exists()
        env = dict(os.environ, VRCAST_DATA_DIR=str(self.data), VRCAST_PROGRAM_DIR=str(self.program),
                   VRCAST_TOOLS_DIR=str(path / "empty-tools"), VRCAST_PORT=str(self.port),
                   VRCAST_RTSP_PORT=str(self.port+1), VRCAST_NO_UPDATE="1", **settings)
        self.launched = subprocess.Popen([str(executable)], cwd=self.program if instrumented else path, env=env,
                                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.processes[self.launched.pid] = psutil.Process(self.launched.pid)

    def track(self):
        # The stable installer exits after starting a separate installed process.
        for process in psutil.process_iter(("exe",)):
            exe = process.info["exe"]
            if exe and Path(exe) == self.installed:
                self.processes[process.pid] = process
        for process in list(self.processes.values()):
            with suppress(psutil.Error):
                for child in process.children(recursive=True):
                    self.processes[child.pid] = child

    def find(self, title):
        self.track()
        target = None
        for handle in windows():
            hwnd, owner = w.HWND(handle), w.DWORD()
            UI.GetWindowThreadProcessId(hwnd, c.byref(owner))
            if owner.value not in self.processes:
                continue
            name = text(hwnd)
            kind = name if name in (SETUP, MAIN, "Обновление VRCast Bridge") else "other"
            if text(hwnd, UI.GetClassNameW) == "#32770":
                kind = "system-dialog"
            sample = dict(kind=kind, **geometry(hwnd))
            if sample not in self.observed:
                self.observed.append(sample)
            if kind == title:
                target = hwnd
        return target

    def close(self):
        record("observed-windows", self.observed)
        self.track()
        for process in reversed(self.processes.values()):
            with suppress(psutil.Error):
                process.kill()
        _, survivors = psutil.wait_procs(list(self.processes.values()), timeout=5)
        assert not survivors, "owned app processes survived cleanup"


@contextmanager
def release_fixture():
    class Fixture(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/release":
                self.do_HEAD()
                return
            self.server.release_checks += 1
            tag = self.server.tag
            body = json.dumps({
                "tag_name": tag, "body": "Isolated startup fixture",
                "assets": [{"name": "VRCast.Bridge.exe", "size": 1,
                            "browser_download_url":
                                f"http://127.0.0.1:{self.server.server_port}/never-download"}],
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_HEAD(self):
            if self.path == "/never-download":
                self.server.asset_requests += 1
            self.send_response(404)
            self.end_headers()

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.tag = "v0.62.6"
        server.release_checks = 0
        server.asset_requests = 0
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()


def install(app):
    hwnd = wait("stable setup window", lambda: app.find(SETUP))
    controls = wait("setup controls", lambda: (items if len(items := windows(hwnd)) >= 8 else None))
    fields = [control for control in controls if ".edit." in text(control, UI.GetClassNameW).lower()]
    assert len(fields) == 1, "stable setup destination field"
    destination = c.create_unicode_buffer(str(app.program))
    assert UI.SendMessageW(fields[0], 0x000C, 0, c.addressof(destination))  # WM_SETTEXT
    buttons = {}
    for control in controls:
        caption = c.create_unicode_buffer(256)
        UI.SendMessageW(control, 0x000D, len(caption), c.addressof(caption))  # WM_GETTEXT
        buttons[caption.value] = control
    UI.SetForegroundWindow(hwnd)
    for label in ("Создать ярлык на рабочем столе", "Добавить в меню «Пуск»"):
        # A click updates WinForms' managed CheckBox.Checked as well as native state.
        assert UI.PostMessageW(w.HWND(buttons[label]), 0x00F5, 0, 0)  # BM_CLICK
    assert not app.data.exists() and not app.program.exists(), "profile changed before installation"
    assert UI.PostMessageW(w.HWND(buttons["Установить"]), 0x00F5, 0, 0)  # BM_CLICK


UIA_SCRIPT = r"""
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$root = [Windows.Automation.AutomationElement]::FromHandle([IntPtr]__HWND__)
$controls = @{
    'Вставьте ссылку или перетащите файл' = 'hero'
    'Ссылка на видео' = 'heroInput'
    'Закрыть подсказку' = 'hintClose'
    'Как включить' = 'hintHelp'
    'Ссылка для друзей обновилась — скопируйте её снова' = 'linkChanged'
    'Новая версия' = 'updateDialog'
    'Позже' = 'updateLater'
    'Paste a link or drop a file' = 'hero'
    'Video link' = 'heroInput'
    'Close the tip' = 'hintClose'
    'How to turn on' = 'hintHelp'
    'The link for friends was updated — copy it again' = 'linkChanged'
    'New version' = 'updateDialog'
    'Later' = 'updateLater'
}
$names = foreach ($name in $controls.Keys) {
    [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::NameProperty, $name
    )
}
$condition = [Windows.Automation.OrCondition]::new([Windows.Automation.Condition[]]$names)
$visible = @{}
foreach ($element in $root.FindAll([Windows.Automation.TreeScope]::Descendants, $condition)) {
    $state = $element.Current
    $bounds = $state.BoundingRectangle
    if ($state.IsOffscreen -or $bounds.IsEmpty -or $bounds.Width -le 0 -or $bounds.Height -le 0) { continue }
    $key = $controls[$state.Name]
    if (-not $key) { continue }
    # The dialog and its title can both expose the same accessible name.
    $last = $visible[$key]
    if (-not $last -or ($bounds.Width * $bounds.Height -gt $last[2] * $last[3])) {
        $visible[$key] = @([int]$bounds.X, [int]$bounds.Y, [int]$bounds.Width, [int]$bounds.Height)
    }
}
ConvertTo-Json -InputObject $visible -Compress
"""


def stable_controls(hwnd):
    # The installed WebView stays on its default configuration. UIA observes
    # only the named controls of the owned window, through Windows itself.
    script = UIA_SCRIPT.replace("__HWND__", str(hwnd.value))
    command = b64encode(script.encode("utf-16-le")).decode("ascii")
    shell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    try:
        result = subprocess.run(
            [str(shell), "-NoProfile", "-NonInteractive", "-EncodedCommand", command],
            capture_output=True, timeout=7, creationflags=subprocess.CREATE_NO_WINDOW,
        )
    except subprocess.TimeoutExpired:
        return -1, {}
    if result.returncode:
        # A query can race the initial handoff from the splash to the page.
        # Never print provider output or the contents of the accessibility tree.
        return result.returncode, {}
    return 0, json.loads(result.stdout)


def within(rect, parent):
    x, y, width, height = rect
    left, top, outer_width, outer_height = parent
    return (left <= x and top <= y and
            x + width <= left + outer_width and y + height <= top + outer_height)


def click_control(hwnd, bounds):
    x, y, width, height = bounds
    point = w.POINT(x + width // 2, y + height // 2)
    assert UI.GetForegroundWindow() == hwnd.value, "stable window lost focus"
    assert UI.GetAncestor(UI.WindowFromPoint(point), 2) == hwnd.value, "stable target is obscured"
    assert UI.SetCursorPos(point.x, point.y)
    UI.mouse_event(2, 0, 0, 0, 0)
    time.sleep(.06)
    UI.mouse_event(4, 0, 0, 0, 0)


def browser_layout(page):
    return page.evaluate("""() => {
        const ids = ['linkChanged','linkChangedClose','hintDeck','untrustedClose',
                     'firstRun','openSettings','updateDialog','settingsDialog'];
        const rect = n => {
            if (!n || !n.getClientRects().length) return null;
            const r = n.getBoundingClientRect();
            return [r.x, r.y, r.width, r.height].map(Math.round);
        };
        const nodes = Object.fromEntries(ids.map(id => [id, rect(document.getElementById(id))]));
        return {...nodes, window: [innerWidth, innerHeight],
                statusbar: rect(document.querySelector('.statusbar')),
                workspace: rect(document.querySelector('.workspace')),
                grid: getComputedStyle(document.querySelector('.app')).gridTemplateRows,
                modal: Array.from(document.querySelectorAll('dialog[open]'), n => ids.includes(n.id) ? n.id : 'other')};
    }""")


def stable_link_states(app):
    # Run the installed 0.62.6 watchdog against two synthetic targets. It is
    # never started, so no network probe or retry timer can run.
    # FindNode may use a compatible runtime from PATH. Observe the actual
    # child the installed launcher chose, including its working directory.
    app.track()
    servers = []
    for process in app.processes.values():
        with suppress(psutil.Error):
            if process.name().lower() == "node.exe" and any(
                    arg.replace("\\", "/") == "src/server.js" for arg in process.cmdline()[1:]):
                servers.append((Path(process.exe()), Path(process.cwd())))
    assert len(servers) == 1, "expected exactly one installed Node server"
    program, payload = servers[0]
    assert payload.resolve() == (app.program / "app" / "0.62.6").resolve()
    assert (payload / "src" / "tunnel-watchdog.js").is_file()
    script = """
        import {createTunnelWatchdog} from './src/tunnel-watchdog.js';
        const w = createTunnelWatchdog({});
        const target = host => ({service:'cloudflare', url:'https://'+host+'.invalid/stream/live.m3u8'});
        w.setTarget(target('first'));
        const initial = w.snapshot();
        w.setTarget(null);
        w.setTarget(target('replacement'));
        console.log(JSON.stringify([initial,w.snapshot()]));
    """
    initial, replacement = json.loads(subprocess.check_output(
        [program, "--input-type=module", "--eval", script], cwd=payload, timeout=8))
    assert initial["changedAt"] == 0 and replacement["changedAt"] > 0
    assert replacement["previousUrl"] == initial["url"] != replacement["url"]
    record("stable-installed-watchdog", {"initial_changed": False, "replacement_changed": True,
                                         "reason": replacement["reason"]})
    return initial, replacement


def replay_link_states(page, app, shape, label, hwnd=None):
    origin = f"http://127.0.0.1:{app.port}"
    page.locator("#firstRun").wait_for(state="visible")
    page.locator("#hintDeck").wait_for(state="visible")
    cold = browser_layout(page)
    record(label+"-cold", cold)
    assert not cold["modal"] and cold["linkChanged"] is None
    assert cold["workspace"][3] > cold["window"][1] / 2
    assert cold["hintDeck"][3] < cold["window"][1] / 4
    assert cold["statusbar"][1] + cold["statusbar"][3] <= cold["window"][1] + 1
    # Keep onboarding open. Deliver two successive real watchdog snapshots
    # to this clean renderer before its first mouse or keyboard event.
    target, replacement = stable_link_states(app)

    def changed_status(route):
        response = route.fetch()
        if not response.ok:
            route.fulfill(response=response)
            return
        state = response.json()
        state["config"]["outputMode"] = "tunnel"
        state["tunnel"].update(ready=True, url=target["url"])
        state["delivery"]["tunnel"] = target
        route.fulfill(status=200, json=state)

    page.route(f"{origin}/api/status*", changed_status)
    page.wait_for_function("url=>document.querySelector('#playbackUrl').textContent===url",arg=target["url"])
    baseline = browser_layout(page)
    assert baseline["linkChanged"] is None and baseline["hintDeck"] is not None
    target = replacement
    page.locator("#linkChanged").wait_for(state="visible")
    banner = browser_layout(page)
    record(label+"-synthetic-link-change", banner)
    assert banner["linkChanged"][3] > banner["window"][1] / 2
    assert banner["workspace"][3] <= 40 and not banner["modal"]
    if hwnd is not None:
        assert app.find(MAIN).value == hwnd.value, "the banner opened a second window"
        assert geometry(hwnd)["client"] == shape["client"]
        assert banner["window"] == [round(v*96/shape["dpi"]) for v in shape["client"][2:]]
        assert banner["linkChangedClose"] and banner["untrustedClose"]
    page.locator("#linkChangedClose").click()
    page.locator("#linkChanged").wait_for(state="hidden")
    assert browser_layout(page)["workspace"] == baseline["workspace"], "stable workspace did not recover"
    restored = browser_layout(page)
    assert restored["hintDeck"] is not None, "banner close also dismissed onboarding"
    if hwnd is not None:
        record(label+"-restored", restored)
    page.locator("#untrustedClose").click()
    page.locator("#hintDeck").wait_for(state="hidden")
    assert page.locator("#firstRun").is_visible()


def stable_browser_probe(app, shape):
    # Separate diagnostic renderer at the installed origin and initial viewport.
    # This browser context has its own blank storage and never drives the WebView.
    _, _, width, height = shape["client"]
    scale = shape["dpi"] / 96
    origin = f"http://127.0.0.1:{app.port}"
    with sync_playwright() as pw:
        browser = pw.chromium.launch(args=["--disable-background-networking"])
        try:
            page = browser.new_page(viewport={"width": round(width / scale), "height": round(height / scale)})
            page.set_default_timeout(8_000)
            page.route("**/*", lambda route: route.continue_()
                       if route.request.url.startswith(origin + "/") else route.abort())
            page.goto(origin, wait_until="domcontentloaded")
            replay_link_states(page, app, shape, "stable-browser")
        finally:
            browser.close()


def installed_renderer(app, shape, hwnd, endpoint):
    # A direct relaunch in a separate disposable profile, never
    # the unaided startup case or any existing browser on the machine.
    # Require the loopback listener to belong to this launcher's WebView.
    last_observation = None
    def owned_listener():
        nonlocal last_observation
        app.track()
        stats = {"children":0,"test_port_flag":0,"test_profile":0,"unreadable_args":0,
                 "unreadable_sockets":0,"listeners":0,
                 "test_data":(app.path/"WebView2-probe").is_dir(),
                 "regular_data":(app.data/"WebView2").is_dir(),"broker":0}
        verified = False
        for child in list(app.processes.values()):
            try:
                if child.name().lower() != "msedgewebview2.exe":
                    continue
            except psutil.Error:
                continue
            stats["children"] += 1
            try:
                # The browser broker and sandboxed renderers have different
                # access rules. Command line diagnostics are optional. Never
                # skip the PID/loopback check on their account.
                for conn in child.net_connections(kind="tcp"):
                    if conn.status != psutil.CONN_LISTEN:
                        continue
                    stats["listeners"] += 1
                    if conn.laddr.port == endpoint:
                        assert conn.laddr.ip == "127.0.0.1"
                        verified = True
            except psutil.Error:
                stats["unreadable_sockets"] += 1
            try:
                args = child.cmdline()
            except psutil.Error:
                stats["unreadable_args"] += 1
            else:
                stats["test_port_flag"] += int(f"--remote-debugging-port={endpoint}" in args)
                stats["test_profile"] += int(any("WebView2-probe" in a for a in args))
                stats["broker"] += int(not any(arg.startswith("--type=") for arg in args))
        if stats != last_observation:
            record("stable-owned-renderer",stats)
            last_observation = stats
        return verified

    wait("isolated installed WebView did not expose a loopback test endpoint", owned_listener)
    origin = f"http://127.0.0.1:{app.port}"
    with sync_playwright() as pw:
        browser = pw.chromium.connect_over_cdp(f"http://127.0.0.1:{endpoint}",no_defaults=True,timeout=10000)
        pages = [page for context in browser.contexts for page in context.pages
                 if page.url.startswith(origin+"/")]
        assert len(pages)==1, "expected one installed WebView at the verified origin"
        page = pages[0]
        page.set_default_timeout(10000)
        state = json.loads(request(app.port,"/api/status?logs=0"))
        # A non-default test port disables startup timers in 0.62.6.
        # Invoke its actual auto-delivery decision without opening any
        # external tunnel. The renderer fixture below supplies only URLs.
        if not (state["tools"].get("cloudflared") or state["tools"].get("plink")):
            response = NET.open(Request(origin+"/api/delivery/auto",data=b'{"auto":true}',
                headers={"Content-Type":"application/json","Origin":origin}),timeout=4)
            with response:
                assert response.status == 200 and response.read()
            state = json.loads(request(app.port,"/api/status?logs=0"))
            assert state["config"]["outputMode"]=="local"
            record("stable-installed-auto", {"tools_present":False, "output":"local"})
        else:
            record("stable-installed-auto", {"tools_present":True,"skipped_external_start":True})
        replay_link_states(page, app, shape, "stable-webview", hwnd)
        assert app.find(MAIN).value == hwnd.value and not page.is_closed()


def stable(path, fixture, instrumented=False):
    if instrumented:
        # Use the exact installed binary with a new data directory. This
        # removes incidental changes to the environment by ShellExecute.
        source = path.parent / "stable" / "program" / (MAIN+".exe")
    else:
        source = path.parent / "0.62.6.exe"
        shutil.copyfile(STABLE, source)
    with source.open("rb") as binary:
        assert hashlib.file_digest(binary, "sha256").hexdigest() == STABLE_SHA
    app = Session(path, source, instrumented=instrumented,
                  VRCAST_UPDATE_API=f"http://127.0.0.1:{fixture.server_port}/release")
    try:
        if not instrumented:
            install(app)
        hwnd = wait("installed main window", lambda: app.find(MAIN), seconds=75)
        shape = geometry(hwnd)
        assert not shape["maximized"], "stable cold main window maximized"
        assert app.installed.is_file() and (app.program / "vrcast.installed").is_file()
        start = time.monotonic()
        def origin_ready():
            return request(app.port, "/api/status?logs=0")
        try:
            wait("stable local origin not ready", origin_ready, seconds=75)
        finally:
            app.track()
            counts = {"launcher": 0, "node": 0, "webview": 0}
            for process in app.processes.values():
                with suppress(psutil.Error):
                    name = process.name().lower()
                    if name == "node.exe":
                        counts["node"] += 1
                    elif name == "msedgewebview2.exe":
                        counts["webview"] += 1
                    elif name == MAIN.lower() + ".exe":
                        counts["launcher"] += 1
            record("stable-origin", dict(counts, waited_ms=round((time.monotonic()-start)*1000),
                                         release_checks=fixture.release_checks))
        wait("stable foreground", lambda: UI.GetForegroundWindow() == hwnd.value)

        probe_status = set()

        def controls_with(*names):
            assert app.find(MAIN).value == hwnd.value, "stable main HWND changed"
            status, controls = stable_controls(hwnd)
            counts = (status, tuple(sorted(controls)))
            if counts not in probe_status:
                probe_status.add(counts)
                record("stable-installed-uia", {"status": status, "visible": counts[1]})
            return controls if all(name in controls for name in names) else None

        def workspace_restored(*hidden):
            controls = controls_with("hero", "heroInput")
            return controls if controls and all(name not in controls for name in hidden) else None

        def verify_cold():
            cold = wait("stable empty workspace and onboarding were not exposed",
                        lambda: controls_with("hero", "heroInput", "hintClose", "hintHelp"))
            record("stable-installed-cold", {"geometry": shape, "controls": cold})
            assert "updateDialog" not in cold and "linkChanged" not in cold
            assert all(within(bounds, shape["client"]) for bounds in cold.values())
            click_control(hwnd, cold["hintClose"])
            wait("stable hint did not dismiss", lambda: workspace_restored("hintClose", "hintHelp"))

        def update_state():
            return json.loads(request(app.port, "/api/status?logs=0") or "{}").get("update", {})

        current = wait("stable startup release check", lambda: (
            state if (state := update_state()).get("checked") else None))
        assert not current.get("available") and not current.get("error")
        assert fixture.release_checks > 0 and fixture.asset_requests == 0
        if instrumented:
            wait("missing installed workspace",lambda: controls_with("hero","heroInput","hintClose"))
            installed_renderer(app, shape, hwnd, app.endpoint)
            assert all(item["kind"] in (SETUP,MAIN) for item in app.observed)
            return

        def verify_update():
            fixture.tag = "v0.62.7"
            offer = json.loads(request(app.port, "/api/update/check", post=True))["update"]
            assert offer["available"] and offer["version"] == "0.62.7" and not offer.get("installing")
            try:
                update = wait("stable update controls were not exposed",
                              lambda: controls_with("updateDialog", "updateLater"))
                record("stable-installed-update-offer", {"controls": update})
                _, _, width, height = update["updateDialog"]
                assert width <= round(481 * shape["dpi"] / 96) and height < shape["client"][3] / 2
                assert within(update["updateDialog"], shape["client"])
                assert within(update["updateLater"], update["updateDialog"])
                click_control(hwnd, update["updateLater"])
                wait("stable update did not dismiss", lambda: workspace_restored("updateDialog", "updateLater"))
            finally:
                record("stable-update-fixture", {"release_checks": fixture.release_checks,
                                                 "asset_requests": fixture.asset_requests})
                assert fixture.release_checks >= 2 and fixture.asset_requests == 0
                assert not update_state().get("installing")

        failures = []
        for check in (verify_cold, lambda: stable_browser_probe(app, shape), verify_update):
            try:
                check()
            except Exception as error:
                failures.append(error)
        if failures:
            raise ExceptionGroup("Stable first-launch checks failed", failures)
        assert all(item["kind"] in (SETUP, MAIN) for item in app.observed), "unexpected stable top-level window"
        record("stable-windows", app.observed)
    finally:
        app.close()


def native(path):
    app = Session(path, NATIVE)
    try:
        hwnd = wait("native main window", lambda: app.find(MAIN))
        wait("native local streaming origin", lambda: (
            app.find(MAIN) and request(app.port, "/stream/ping") == b"vrcast"))
        wait("native foreground", lambda: UI.GetForegroundWindow() == hwnd.value)
        shape = geometry(hwnd)
        record("native-cold", shape)
        assert not shape["maximized"]
        left, top, ow, oh = shape["outer"]
        wx, wy, ww, wh = shape["work"]
        assert left >= wx and top >= wy and left+ow <= wx+ww and top+oh <= wy+wh, shape
        x, y, width, height = shape["client"]
        scale = shape["dpi"] / 96
        pad = 14 if width / scale <= 1140 else 20
        target = w.POINT(x + width - round((pad + 18) * scale),
                         y + round((26 if height / scale <= 760 else 30) * scale))
        center = (x + width // 2, y + height // 2)
        crop = (center[0] - 340, center[1] - 228, center[0] + 340, center[1] + 228)

        def pixels():
            return ImageGrab.grab(crop, all_screens=True).convert("RGB")

        def changed(before):
            counts = ImageChops.difference(before, pixels()).convert("L").histogram()
            return round(100 * sum(counts[18:]) / sum(counts))

        def gear_visible():
            r = round(12 * scale)
            icon = ImageGrab.grab((target.x-r, target.y-r, target.x+r, target.y+r), all_screens=True)
            return sum(icon.convert("L").histogram()[100:]) > 12

        # A listening origin can precede the first non-splash GPUI frame.
        wait("settings icon was never painted", gear_visible)
        assert UI.GetAncestor(UI.WindowFromPoint(target), 2) == hwnd.value, "native settings target is obscured"
        assert UI.SetCursorPos(target.x, target.y)
        time.sleep(0.25)
        cold = pixels()
        UI.mouse_event(2, 0, 0, 0, 0)
        time.sleep(.06)
        UI.mouse_event(4, 0, 0, 0, 0)
        time.sleep(.4)
        opened = changed(cold)
        record("native-open", {"changed_percent": opened})
        assert opened >= 6, "native settings did not open on first launch"
        UI.keybd_event(0x1B, 0, 0, 0)  # Escape
        UI.keybd_event(0x1B, 0, 2, 0)
        wait("native settings did not close", lambda: changed(cold) <= 3, seconds=4)
        assert app.find(MAIN).value == hwnd.value
        assert all(item["kind"] == MAIN for item in app.observed), "unexpected native top-level window"
        record("native-settings", {"opened_changed_percent": opened, "closed_changed_percent": changed(cold)})
        record("native-windows", app.observed)
    finally:
        app.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="vrcast-first-launch-", dir=TEMP) as folder:
        try:
            with release_fixture() as fixture:
                stable(Path(folder) / "stable", fixture)
            with release_fixture() as fixture:
                stable(Path(folder) / "instrumented", fixture, instrumented=True)
        finally:
            native(Path(folder) / "native")
