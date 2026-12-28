"""Launch and upgrade the real Linux packages on a disposable hosted desktop."""

import argparse
from contextlib import contextmanager, suppress
from configparser import ConfigParser
import hashlib
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess as sp
import sys
import time
from urllib.error import URLError
from urllib.request import ProxyHandler, Request, build_opener

from ports import free_port


PACKAGE = "vrcast-bridge"
DEB_ENTRY = Path("/opt/VRCast Bridge/vrcast-bridge")
STABLE_VERSION = "0.62.6"
STABLE_DEB_SHA = "283a6073a1450fc64f95e34efca629d70d3890386c308ea6106b13b7cb8f6d4a"
STABLE_IMAGE_SHA = "9ad4873bd97ca2fece468c2bacdd7d5cea67e2da45624fe8be4daa7263222b31"
HTTP = build_opener(ProxyHandler({}))


def output(*args):
    return sp.check_output(args, text=True, timeout=5).strip()


def installation_version():
    return output("dpkg-query", "-W", "-f=${Version}", PACKAGE)


def install(asset, version):
    assert output("dpkg-deb", "-f", asset, "Package") == PACKAGE
    assert output("dpkg-deb", "-f", asset, "Architecture") == "amd64"
    assert output("dpkg-deb", "-f", asset, "Version") == version
    sp.run(["sudo", "-n", "apt-get", "install", "-y", "--no-remove", str(asset)],
           check=True, timeout=300)
    assert installation_version() == version
    assert Path("/usr/bin/vrcast-bridge").resolve(strict=True) == DEB_ENTRY
    desktop_files = [Path(name) for name in output("dpkg-query", "-L", PACKAGE).splitlines()
                     if name.startswith("/usr/share/applications/") and name.endswith(".desktop")]
    assert desktop_files == [Path("/usr/share/applications/vrcast-bridge.desktop")], desktop_files
    desktop = ConfigParser(interpolation=None)
    assert desktop.read(desktop_files, encoding="utf-8")
    launch = shlex.split(desktop["Desktop Entry"]["Exec"])
    return [arg for arg in launch if arg not in ("%f", "%F", "%u", "%U")]


def http(port, path, body=None):
    data = None if body is None else json.dumps(body).encode()
    request = Request(f"http://127.0.0.1:{port}{path}", data=data,
                      headers={"Content-Type": "application/json"} if data is not None else {})
    with HTTP.open(request, timeout=3) as response:
        return response.read()


@contextmanager
def desktop(args, case, label, port=None):
    case.mkdir(exist_ok=True)
    env = dict(os.environ, XDG_DATA_HOME=str(case / "data"), XDG_CONFIG_HOME=str(case / "config"),
               XDG_CACHE_HOME=str(case / "cache"), VRCAST_NO_OPEN="1", VRCAST_NO_UPDATE="1",
               VRCAST_NO_GPU="1", VRCAST_NO_PREFETCH="1", APPIMAGE_EXTRACT_AND_RUN="1")
    for key in ("VRCAST_PORT", "VRCAST_DATA_DIR", "VRCAST_TOOLS_DIR", "VRCAST_PROGRAM_DIR"):
        env.pop(key, None)
    if port is not None:
        env["VRCAST_PORT"] = str(port)
    log = case / f"{label}.log"
    with log.open("wb") as stream:
        process = sp.Popen(args, cwd=case, env=env, stdout=stream, stderr=sp.STDOUT,
                           start_new_session=True)
        try:
            yield process
        except Exception:
            print(f"{log}:\n{log.read_text(errors='replace')[-6000:]}", file=sys.stderr)
            raise
        finally:
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGTERM)
            with suppress(sp.TimeoutExpired):
                process.wait(timeout=5)
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)


def ready(process, port, *, stable=False):
    deadline = time.monotonic() + 60
    last = None
    while time.monotonic() < deadline:
        assert process.poll() is None, f"Desktop exited with status {process.returncode}"
        try:
            if stable:
                status = json.loads(http(port, "/api/status?logs=0"))
                assert status["appVersion"] == STABLE_VERSION, status["appVersion"]
            else:
                assert http(port, "/stream/ping") == b"vrcast"
                assert b"<title>VRCast" in http(port, "/watch")
            windows = output("xdotool", "search", "--onlyvisible", "--name", "^VRCast Bridge$").split()
            if len(windows) == 1:
                return output("xdotool", "getwindowgeometry", "--shell", windows[0])
        except (URLError, TimeoutError, sp.CalledProcessError) as error:
            last = error
        time.sleep(0.25)
    raise RuntimeError(f"Window and service did not become ready on {port}: {last}")


def seed_stable(command, case):
    port = free_port()
    profile = case / "data" / "VRCastBridge"
    profile.mkdir(parents=True)
    saved = {"port": port, "outputMode": "local", "deliveryAuto": False, "lanAccess": False,
             "theme": "terminal", "closeToTray": False}
    config = profile / "config.json"
    config.write_text(json.dumps(saved), encoding="utf-8")
    title = "Retain offline media after Linux upgrade"
    with desktop(command, case, "stable") as process:
        ready(process, port, stable=True)
        http(port, "/api/config", saved)
        response = json.loads(http(port, "/api/queue/import", {"asCollection": True,
            "name": "Linux upgrade", "items": [{"title": title, "local": True,
            "sourceUrl": str(case / "missing.mp4"), "duration": 20}]}))
        assert response["added"] == 1, response
        status = json.loads(http(port, "/api/status?logs=0"))
        assert status["queue"][0]["title"] == title
        http(port, "/api/shutdown", {})
        assert process.wait(timeout=15) == 0
    collection_index = profile / "collections" / "index.json"
    active = json.loads(collection_index.read_bytes())["active"]
    collection = profile / "collections" / f"{active}.json"
    assert json.loads(collection.read_bytes())["items"][0]["title"] == title
    assert all(json.loads(config.read_bytes())[key] == value for key, value in saved.items())
    return port, {file: file.read_bytes() for file in (config, collection_index, collection)}


def candidate(command, case, port, previous=None):
    profile = case / "data" / "VRCastBridge"
    assert profile.exists() == (previous is not None)
    # An upgraded process must take the port from the original XDG profile.
    with desktop(command, case, "candidate", port if previous is None else None) as process:
        geometry = ready(process, port)
        assert (profile / "logs").is_dir()
        if previous is not None:
            assert all(file.read_bytes() == contents for file, contents in previous.items())
        print(f"{case.name}: native viewer and desktop ready on {port}\n{geometry}", flush=True)


def main():
    if not (sys.platform == "linux" and __debug__ and os.geteuid() != 0
            and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
            and os.environ.get("RUNNER_OS") == "Linux"
            and os.environ.get("VRCAST_OFFLINE") == "1"
            and os.environ.get("VRCAST_NO_TOOL_DOWNLOAD") == "1"
            and os.environ.get("DISPLAY")):
        raise SystemExit("Use a disposable offline GitHub-hosted Linux runner with Xvfb.")
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("stable_deb", "candidate_deb", "candidate_appimage"):
        parser.add_argument(name, type=Path)
    parser.add_argument("stable_appimage", type=Path, nargs="?")
    args = parser.parse_args()
    for name, file in vars(args).items():
        if file is not None:
            setattr(args, name, file.resolve(strict=True))
    for file, expected in ((args.stable_deb, STABLE_DEB_SHA), (args.stable_appimage, STABLE_IMAGE_SHA)):
        if file is None:
            continue
        with file.open("rb") as stream:
            digest = hashlib.sha256()
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(block)
        assert digest.hexdigest() == expected, f"Unexpected published asset digest: {file.name}"
    work = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True) / "vrcast-linux-packages"
    work.mkdir()
    version = output("dpkg-deb", "-f", args.candidate_deb, "Version")
    sp.run(["dpkg", "--compare-versions", version, "gt", STABLE_VERSION], check=True)
    release_version = version.replace("~", "-", 1)
    assert args.candidate_deb.name == f"VRCast-Bridge-{release_version}-amd64.deb"
    assert args.candidate_appimage.name == f"VRCast-Bridge-{release_version}-x86_64.AppImage"

    deb_case = work / "deb-upgrade"
    port, previous = seed_stable(install(args.stable_deb, STABLE_VERSION), deb_case)
    command = install(args.candidate_deb, version)
    candidate(command, deb_case, port, previous)
    candidate(command, work / "deb-fresh", free_port())

    candidate([args.candidate_appimage], work / "appimage-fresh", free_port())
    if args.stable_appimage is not None:
        image_case = work / "appimage-upgrade"
        port, previous = seed_stable([args.stable_appimage], image_case)
        candidate([args.candidate_appimage], image_case, port, previous)


if __name__ == "__main__":
    main()
