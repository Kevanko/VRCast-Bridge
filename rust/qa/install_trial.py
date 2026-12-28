"""Rehearse the normal Windows double-click path without publisher credentials.

Only on a disposable hosted guest. A separate numeric test package uses the
exact native sources, a single-use test identity and its own target directory.
Never cached or uploaded. No trust store changes, private key file or release.
"""
import ctypes as c
from ctypes import wintypes as w
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess as sp
import tempfile
import time
import tomllib

from upgrade import NATIVE, PARTS, PUBLISHER, RUST, TEMP, TOOLS, digest
from first_launch import (MAIN, SETUP, Session, UI, click_control, free_port,
                          geometry, psutil, request, wait, check_native_settings)

assert os.environ.get("VRCAST_SETUP_GUEST") == "github-hosted"
assert os.environ.get("VRCAST_NO_PREFETCH") == os.environ.get("VRCAST_NO_OPEN") == "1"
NUMBER = "0.63.0"
LAUNCHER = MAIN + ".exe"
ITEM = "pre-install-queue-item"
LABEL = "Избранное № 1"


def package(work):
    # Explicit build inputs only. The checkout's crate, release output,
    # publisher pin and all caches remain separate from this test.
    source = work / "source"
    crate = source / "rust"
    inputs = ["rust/build.rs", "public/index.html", "public/standby.png",
              "public/watch.html", "public/vendor/hls.min.js", "server/install.sh",
              "src/diagnostics.js", "launcher/assets/vrcast-icon.ico",
              "launcher/assets/vrcast-icon.png"]
    inputs += ["public/m/" + f for f in ("index.html", "logo.svg", "m.css", "themes.css",
                                          "m.js", "i18n.js", "en.js", "quality.js")]
    # Keep viewer fragments synchronized with the shipping embed list.
    # Only literal watch_*.js sources in this crate may enter the fixture.
    build = (RUST / "build.rs").read_text("utf-8")
    fragments = set(re.findall(r'include_str!\(\s*"(src/watch_[a-z0-9_]+\.js)"\s*\)', build))
    assert {"src/watch_start.js", "src/watch_health.js"} <= fragments, "missing viewer embed"
    inputs += ["rust/" + name for name in sorted(fragments)]
    inputs += [p.relative_to(RUST.parent) for p in (RUST / "src").rglob("*.rs")]
    for rel in inputs:
        path = RUST.parent / rel
        assert path.is_file() and path.resolve() == path
        (source / rel).parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(path, source / rel)
    old = tomllib.loads((RUST / "Cargo.toml").read_text("utf-8"))["package"]["version"]
    assert old == NUMBER or old.startswith(NUMBER + "-dev.")
    for name in ("Cargo.toml", "Cargo.lock"):
        raw = (RUST / name).read_text("utf-8")
        marker = f'name = "vrcast-bridge"\nversion = "{old}"'
        assert raw.count(marker) == 1
        (crate / name).write_text(raw.replace(marker, marker.replace(old, NUMBER)), "utf-8")
    pin = source / PUBLISHER.relative_to(RUST.parent)
    assert not pin.exists()
    target = work / "target"
    setup = work / "VRCast.Bridge (1).exe"
    env = dict(os.environ, CARGO_NET_OFFLINE="true", CARGO_TARGET_DIR=str(target),
               VRCAST_FONTS=str(RUST / "target/fonts"), VRCAST_BUNDLE=str(TOOLS.parent),
               FIXTURE_PIN=str(pin), FIXTURE_SETUP=str(setup))
    sp.run(["pwsh", "-NoProfile", "-NonInteractive", "-Command", r"""
        using namespace System.Security.Cryptography
        using namespace System.Security.Cryptography.X509Certificates
        $ErrorActionPreference = 'Stop'
        $rsa = [RSACng]::new(2048)
        $leaf = $null
        try {
            if (!$rsa.Key.IsEphemeral) { throw 'Ephemeral identity required' }
            $req = [CertificateRequest]::new('CN=Disposable setup trial', $rsa,
                [HashAlgorithmName]::SHA256, [RSASignaturePadding]::Pkcs1)
            $eku = [OidCollection]::new()
            [void]$eku.Add([Oid]::new('1.3.6.1.5.5.7.3.3'))
            $req.CertificateExtensions.Add([X509EnhancedKeyUsageExtension]::new($eku,$true))
            $req.CertificateExtensions.Add([X509KeyUsageExtension]::new(
                [X509KeyUsageFlags]::DigitalSignature,$true))
            $now = [DateTimeOffset]::UtcNow
            $leaf = $req.CreateSelfSigned($now.AddMinutes(-5), $now.AddHours(2))
            [IO.File]::WriteAllBytes($env:FIXTURE_PIN,$leaf.RawData)
            cargo build --offline --locked --release --bin vrcast-bridge --quiet
            if ($LASTEXITCODE) { exit $LASTEXITCODE }
            $built = Join-Path $env:CARGO_TARGET_DIR 'release\vrcast-bridge.exe'
            Copy-Item -LiteralPath $built -Destination $env:FIXTURE_SETUP
            $null = Set-AuthenticodeSignature -FilePath $env:FIXTURE_SETUP -Certificate $leaf -IncludeChain Signer -HashAlgorithm SHA256
            $sig = Get-AuthenticodeSignature -LiteralPath $env:FIXTURE_SETUP
            if (!$sig.SignerCertificate -or $sig.Status -eq 'HashMismatch' -or
                $sig.SignerCertificate.GetCertHashString([HashAlgorithmName]::SHA256) -ne
                $leaf.GetCertHashString([HashAlgorithmName]::SHA256)) {
                throw 'Missing trial signature'
            }
        } finally {
            if ($null -ne $leaf) { $leaf.Dispose() }
            $rsa.Dispose()
        }
    """], cwd=crate, env=env, check=True, timeout=1800)
    assert digest(pin) != digest(PUBLISHER)
    print("INSTALL_TRIAL isolated_build=true issuer=ephemeral release_signed=false")
    return setup


class Trial(Session):
    def __init__(self, base, executable, port):
        self.data = base / "Данные"
        self.program = base / "Programs" / MAIN
        self.installed = self.program / "app" / NUMBER / LAUNCHER
        self.port = port
        self.observed = []
        # Activation is deliberately disabled in offline developer builds.
        # Only the test child has numeric version, loopback-only preferences,
        # no updater, no tool downloads, no automatic route and no prefetch.
        env = dict(os.environ, LOCALAPPDATA=str(base), VRCAST_OFFLINE="0",
                   VRCAST_NO_UPDATE="1", VRCAST_DATA_DIR=str(self.data),
                   VRCAST_PORT=str(port), VRCAST_RTSP_PORT=str(port+1),
                   VRCAST_TOOLS_DIR=str(base / "empty-tools"))
        self.launched = sp.Popen([str(executable)], cwd=base, env=env,
                                 stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        self.processes = {self.launched.pid: psutil.Process(self.launched.pid)}

    def submit(self):
        title = "Обновление VRCast Bridge" if (self.program / LAUNCHER).exists() else SETUP
        hwnd = wait("setup window", lambda: self.find(title))
        wait("foreground setup", lambda: UI.GetForegroundWindow() == hwnd.value)
        box = geometry(hwnd)
        x, y, width, height = box["client"]
        scale = box["dpi"] / 96
        assert abs(width/scale-520) <= 1 and abs(height/scale-270) <= 1, box
        time.sleep(.45)
        for dx, dy in [(32, 130), (32, 156), (440, 233)]:
            click_control(hwnd, (x + round(dx * scale), y + round(dy * scale), 1, 1))
            time.sleep(.15)

    def main_window(self):
        hwnd = wait("trial main window", lambda: self.find(MAIN), 45)
        owner = w.DWORD()
        UI.GetWindowThreadProcessId(hwnd, c.byref(owner))
        assert Path(self.processes[owner.value].exe()) == self.installed
        return hwnd

    def exit_payload(self, hwnd):
        assert UI.PostMessageW(hwnd, 0x0010, 0, 0)  # WM_CLOSE, exit rather than tray
        wait("main window did not close", lambda: not self.find(MAIN), 15)
        pending = [p for p in self.processes.values() if p.pid != self.launched.pid]
        _, alive = psutil.wait_procs(pending, timeout=8)
        assert not alive, "child processes survived application close"


def read_collections(data):
    rows = []
    for path in (data / "collections").glob("*.json"):
        raw = path.read_text("utf-8-sig")
        if ITEM in raw:
            assert LABEL in raw
            rows.append(path.name)
    assert len(rows) == 1, "migrated queue entry missing or duplicated"
    return rows


def exercise(work, setup):
    base = work / "Тест установки № 1"
    data = base / "Данные"
    data.mkdir(parents=True)
    root = base / "Programs" / MAIN
    launch = root / LAUNCHER
    current = root / "current.txt"
    profile = data / "queue.json"
    profile.write_text(json.dumps([dict(id=ITEM, sourceUrl="https://example.invalid/fixture.mp4",
                                      title=LABEL, duration=60, local=False, direct=True)]), "utf-8")
    initial = digest(profile)
    port = free_port()
    (data / "config.json").write_text(json.dumps(dict(port=port, outputMode="local",
        deliveryAuto=False, lanAccess=False, closeToTray=False, uiLang="ru")), "utf-8")

    # First attempt: the window may open but the service cannot bind.
    # Deliberately close it, then prove no broken root was published.
    with socket.socket() as blocked:
        blocked.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        blocked.bind(("127.0.0.1", port))
        blocked.listen()
        app = Trial(base, setup, port)
        try:
            app.submit()
            hwnd = app.main_window()
            time.sleep(1.5)
            assert not current.exists() and not launch.exists()
            app.exit_payload(hwnd)
            wait("rollback of provisional marker", lambda: not (root / "vrcast.installed").exists())
            assert not current.exists() and not launch.exists() and not (data / "install.txt").exists()
            assert digest(profile) == initial and not (data / "collections/index.json").exists()
            print("INSTALL_TRIAL blocked_port=true publication=false legacy_queue=unchanged")
        finally:
            app.close()
    # Late failure: a sharing conflict prevents replacing current.txt after
    # GPUI and the service have both started. Neither a live orphan nor a
    # migrated index may outlast the installer's rollback.
    with current.open("xb") as marker:
        marker.write(b"0.61.6")
    try:
        with current.open("rb"):
            app = Trial(base, setup, port)
            try:
                app.submit()
                wait("real catalog migration", lambda: (data/"queue.json.migrated").is_file(), 45)
                wait("rollback after publication failure", lambda: not (root/"vrcast.installed").exists())
                live = request(port,"/stream/ping")==b"vrcast"
                indexed = (data/"collections/index.json").exists()
                print("INSTALL_TRIAL locked_selection=true still_live",live,
                      "legacy_present",profile.exists(),"stale_index",indexed,flush=True)
                assert not live and not indexed and digest(profile)==initial
                assert current.read_bytes()==b"0.61.6" and not launch.exists()
                assert not (data/"install.txt").exists()
                assert len(list(data.glob(".collections-rollback-*/index.json")))==1
            finally:
                app.close()
    finally:
        assert current.read_bytes()==b"0.61.6"
        current.unlink()
    entries = None
    launcher_id = None
    for phase, exe in (("retry", setup), ("reopen", launch), ("reinstall", setup)):
        app = Trial(base, exe, port)
        try:
            if exe == setup:
                app.submit()
            hwnd = app.main_window()
            wait("installed service", lambda: request(port, "/stream/ping") == b"vrcast")
            assert app.launched.wait(timeout=25) == 0
            assert current.read_text("utf-8") == NUMBER
            assert Path((data / "install.txt").read_text("utf-8-sig").strip()) == root
            assert digest(setup) == digest(launch) == digest(app.installed)
            if launcher_id is None:
                launcher_id = launch.stat().st_ino
            assert launch.stat().st_ino == launcher_id, "repair replaced an identical launcher"
            assert not list((root / "app").glob(".launcher-*.old")), "duplicate repair backup"
            tools = app.installed.parent / "tools"
            for name in PARTS:
                assert digest(tools / name) == digest(TOOLS / name)
            assert not list((root / "app").glob(".native-trial-*"))
            assert not list(root.glob(".native-*.part.exe"))
            assert (root / "vrcast.installed").is_file()
            assert digest(data / "queue.json.migrated") == initial
            entries = entries or read_collections(data)
            assert read_collections(data) == entries
            if phase == "retry":
                UI.SetForegroundWindow(hwnd)
                check_native_settings(hwnd)
            app.exit_payload(hwnd)
            print(f"INSTALL_TRIAL {phase} current={NUMBER} helpers={len(PARTS)} same_queue=true same_launcher=true clean_exit=true")
        finally:
            app.close()


if __name__ == "__main__":
    originals = {p: digest(p) for p in [PUBLISHER, NATIVE, RUST / "Cargo.toml", RUST / "Cargo.lock"]}
    with tempfile.TemporaryDirectory(dir=TEMP, prefix="install-") as directory:
        work = Path(directory).resolve()
        assert work.parent == TEMP and not work.is_relative_to(RUST.parent)
        exercise(work, package(work))
    assert all(digest(p) == sha for p, sha in originals.items())
    print("INSTALL_TRIAL issuer_discarded=true originals_unchanged=true")
