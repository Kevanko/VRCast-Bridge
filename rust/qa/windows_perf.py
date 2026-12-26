"""Compare the released Windows binary with a production GPUI build in a VM.

Only local sample video, temporary profiles, loopback and the two owned process
trees are used. No screenshots, executables, or application logs are uploaded.
"""
from collections import Counter
import ctypes as c
from ctypes import wintypes as wt
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import statistics
import struct
import subprocess as sp
import time
from threading import Thread, Event
from urllib.request import build_opener, ProxyHandler
from urllib.parse import urljoin
import zipfile

import pefile
from PIL import ImageGrab
import psutil

if not (os.name == "nt" and os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
        and os.environ.get("VRCAST_OFFLINE") == "1"):
    raise SystemExit("Windows hosted runner required")

ROOT = Path(os.environ["RUNNER_TEMP"]) / "benchmark"
ROOT.mkdir()
BRANCH = Path("target/release/vrcast-bridge.exe").resolve()
STABLE = ROOT / "VRCast.Bridge.exe"
NETWORK = build_opener(ProxyHandler({}))
UI = c.windll.user32
UI.SetProcessDPIAware()
UI.FindWindowW.restype = wt.HWND
UI.GetForegroundWindow.restype = wt.HWND
UI.WindowFromPoint.restype = wt.HWND
UI.GetAncestor.restype = wt.HWND
KERNEL = c.WinDLL("kernel32", use_last_error=True)
KERNEL.OpenProcess.argtypes = (wt.DWORD, wt.BOOL, wt.DWORD)
KERNEL.OpenProcess.restype = wt.HANDLE
KERNEL.CloseHandle.argtypes = (wt.HANDLE,)
KERNEL.QueryProcessCycleTime.argtypes = (wt.HANDLE, c.POINTER(c.c_ulonglong))
KERNEL.GetProcessTimes.argtypes = (wt.HANDLE, *(c.POINTER(c.c_ulonglong),)*4)
MIB = 1024 * 1024
ENCODERS = {}


def fetch(url, name, sha256):
    path = ROOT / name
    sp.run(["curl.exe", "--fail", "--silent", "--show-error", "--location", "--retry", "4",
            "--proto", "=https", "--output", str(path), url], check=True, timeout=160)
    with path.open("rb") as stream:
        assert hashlib.file_digest(stream, "sha256").hexdigest() == sha256
    return path


def inspect_build():
    with pefile.PE(str(BRANCH), fast_load=True) as pe:
        pe.parse_data_directories(directories=[pefile.DIRECTORY_ENTRY["IMAGE_DIRECTORY_ENTRY_IMPORT"]])
        assert pe.OPTIONAL_HEADER.Subsystem == 2  # Windows GUI, no console
        imports = [entry.dll.lower() for entry in pe.DIRECTORY_ENTRY_IMPORT]
        assert all(not any(term in name for term in (b"webview", b"node.", b"mscoree", b"cef."))
                   for name in imports), "Unexpected runtime dependency"
        bundle, = [s for s in pe.sections if s.Name.rstrip(b"\0") == b".vrcast"]
        body = bundle.get_data()
        assert body[:8] == b"VRCGPUI1"
        pos = 8

        def take(n):
            nonlocal pos
            buf = body[pos:pos+n]
            pos += n
            assert len(buf) == n
            return buf

        def word():
            return struct.unpack("<H", take(2))[0]

        version = take(word()).decode()
        names = set()
        for _ in range(word()):
            name = take(word()).decode()
            assert name in {"tools/VRCast.AudioCapture.exe", "tools/VRCast.WindowCapture.exe", "tools/plink.exe"}
            assert name not in names
            names.add(name)
            content = take(struct.unpack("<Q", take(8))[0])
            assert content == (ROOT.parent / "package" / name).read_bytes()
        assert len(names) >= 2
        print("PE", version, "imports", len(imports), "matched helpers", sorted(names),
              "size_bytes", BRANCH.stat().st_size)


def prerequisites():
    inspect_build()
    fetch("https://github.com/Kevanko/VRCast-Bridge/releases/download/v0.62.6/VRCast.Bridge.exe",
          STABLE.name, "a3da48cb074afe935a1bc16e9a08099b5d89f3fe0f7d4dc9bdfcd5e2afab123c")
    archives = [
        (fetch("https://github.com/bluenviron/mediamtx/releases/download/v1.20.1/mediamtx_v1.20.1_windows_amd64.zip",
               "mtx.zip", "dc970f8e1f3ad58edafcf536bcd1ffe0adcb4390e7ace9377694a9ea2c1ebe53"), ["mediamtx.exe"]),
        (fetch("https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-12-26-12-40/"
               "ffmpeg-N-130956-g65a7c554fe-win64-gpl.zip", "av.zip",
               "08ce3754a89c717da68ac1e74020b7655f2f0b612378745e800f9fd4f60c29f7"), ["ffmpeg.exe", "ffprobe.exe"]),
    ]
    for archive, tools in archives:
        with zipfile.ZipFile(archive) as data:
            for name in tools:
                src, = [path for path in data.namelist() if Path(path).name == name]
                with data.open(src) as source, (ROOT / name).open("wb") as target:
                    shutil.copyfileobj(source, target)
    sp.run([str(ROOT / "ffmpeg.exe"), "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=480x270:rate=30",
            "-f", "lavfi", "-i", "sine=frequency=445:sample_rate=48000", "-t", "75", "-codec:v", "libx264",
            "-threads", "2", "-preset", "ultrafast", "-g", "15", "-codec:a", "aac", str(ROOT / "sample.mp4")],
           check=True, timeout=60)
    print("Release 0.62.6 SHA256 matched", STABLE.stat().st_size, "bytes", "logical cores", psutil.cpu_count())


def profile(name):
    data = ROOT / name / "data"
    program = ROOT / name / "program"
    tools = program / "tools"
    tools.mkdir(parents=True)
    data.mkdir()
    for tool in ("ffmpeg.exe", "ffprobe.exe", "mediamtx.exe"):
        os.link(ROOT / tool, tools / tool)
    # Both programs receive bytes written by the previous release.
    sp.run(["node", "--input-type=module", "-e", """
        import {createCollections} from '../src/collections.js';
        const lib = createCollections(process.argv[1] + '/collections',
          {legacyDir: process.argv[1], defaultLoop: 'once'});
        lib.init(() => []);
        lib.create('CI', [{id: 'clip1', title: 'Test source', duration: 75,
            local: true, sourceUrl: process.argv[2], hasVideo: true, hasAudio: true}],
            {activate: true, loopMode: 'one'});
    """, str(data), str(ROOT / "sample.mp4")], check=True, timeout=20)
    with socket.socket() as sock, socket.socket() as rtsp:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
        assert 1024 < port < 65400
        rtsp.bind(("127.0.0.1", port+1))
    (data / "config.json").write_text(json.dumps({
        "port": port, "outputMode": "local", "deliveryAuto": False, "lanAccess": False,
        "encoderMode": "cpu", "quality": "720p", "mediaQuality": "720p", "videoBitrate": 2500,
        "fps": 30, "mediaFps": 30, "theme": "midnight", "uiLang": "ru", "closeToTray": False,
    }), encoding="utf-8")
    return dict(os.environ, VRCAST_PROGRAM_DIR=str(program), VRCAST_TOOLS_DIR=str(tools),
                VRCAST_DATA_DIR=str(data), VRCAST_PORT=str(port), VRCAST_RTSP_PORT=str(port+1),
                VRCAST_UPDATE_API=f"http://127.0.0.1:{port}/stream/ping", VRCAST_NO_UPDATE="1")


def locate(pid):
    hwnd = wt.HWND(UI.FindWindowW(None, "VRCast Bridge"))
    if not hwnd or not UI.IsWindowVisible(hwnd):
        return None
    owner = wt.DWORD()
    UI.GetWindowThreadProcessId(hwnd, c.byref(owner))
    assert pid == owner.value
    return hwnd


def bounds(hwnd):
    box, at = wt.RECT(), wt.POINT()
    assert UI.GetClientRect(hwnd, c.byref(box))
    assert UI.ClientToScreen(hwnd, c.byref(at))
    return at.x, at.y, box.right, box.bottom


def adjust(hwnd):
    UI.ShowWindow(hwnd, 9)
    outer = wt.RECT()
    assert UI.GetWindowRect(hwnd, c.byref(outer))
    x, y, w, h = bounds(hwnd)
    assert UI.SetWindowPos(hwnd, 0, outer.left-x+12, outer.top-y+50, outer.right-outer.left+980-w,
                           outer.bottom-outer.top+640-h, 0x40)
    UI.SetForegroundWindow(hwnd)
    time.sleep(.25)


def button(hwnd):
    x, y, w, h = bounds(hwnd)
    if w < 940 or h < 570 or x < 0 or y < 0:
        return 0
    im = ImageGrab.grab((x+w-255, y+10, x+w-90, y+42)).convert("RGB")
    pixels = list(im.getdata())
    return round(100 * sum(b > 145 and b > r + 28 and g > 65 for r, g, b in pixels) / len(pixels))


def click_button(hwnd, pid):
    assert locate(pid).value == hwnd.value
    x, y, w, h = bounds(hwnd)
    target = wt.POINT(x+w-158, y+26)
    assert UI.GetAncestor(wt.HWND(UI.WindowFromPoint(target)), 2) == hwnd.value
    assert UI.SetCursorPos(target.x, target.y)
    UI.mouse_event(2, 0, 0, 0, 0)
    time.sleep(.06)
    UI.mouse_event(4, 0, 0, 0, 0)
    time.sleep(.1)
    UI.SetCursorPos(x+w-5, y+h-5)


def tree(root):
    return [root, *root.children(recursive=True)]


def cycles(pid):
    # Independent of the VM's timing granularity. Compare only on the same VM.
    handle = KERNEL.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
    if not handle:
        return None
    try:
        value = c.c_ulonglong()
        if KERNEL.QueryProcessCycleTime(handle, c.byref(value)):
            return value.value
    finally:
        KERNEL.CloseHandle(handle)


def measure(proc, mode, seconds, title):
    def stats():
        cpu = private = rss = uss = 0
        names = Counter()
        for p in tree(proc):
            try:
                cpu_times = p.cpu_times()
                memory = p.memory_full_info()
                private += memory.private
                rss += memory.rss
                uss += memory.uss
                cpu += cpu_times.user + cpu_times.system
                names[p.name().lower()] += 1
            except (psutil.NoSuchProcess, psutil.AccessDenied):
                continue
        return cpu, private/MIB, rss/MIB, uss/MIB, names
    # Compare CPU from the same surviving process set and expose churn.
    samples = []
    cores = {}
    ticks = {}
    roles = {}
    cycle_costs = Counter()
    costs = Counter()
    totals = 0
    start = time.perf_counter()
    while True:
        for p in tree(proc):
            try:
                key = (p.pid, p.create_time())
                t = p.cpu_times()
                now = t.user+t.system
                tick = cycles(p.pid)
                if key not in roles:
                    name = p.name().lower()
                    if name == "ffmpeg.exe":
                        args = p.cmdline()
                        name += "/encode" if "libx264" in args else "/copy" if "copy" in args else "/aux"
                    roles[key] = name
                name = roles[key]
                if tick is not None:
                    cycle_costs[name] += max(0, tick-ticks.get(key, tick))
                    ticks[key] = tick
                if key in cores:
                    used = max(0, now-cores[key])
                    totals += used
                    costs[name] += used
                cores[key] = now
            except (psutil.NoSuchProcess, psutil.AccessDenied):
                pass
        if not samples or time.perf_counter()-start >= len(samples)*seconds/4:
            samples.append(stats())
        if time.perf_counter()-start >= seconds:
            break
        time.sleep(.5)
    elapsed = time.perf_counter()-start
    sample = samples[-1]
    result = dict(phase=mode, label=title, seconds=round(elapsed, 2),
                  tree_private_mib=round(statistics.median(v[1] for v in samples), 2),
                  tree_rss_mib=round(statistics.median(v[2] for v in samples), 2),
                  tree_uss_mib=round(statistics.median(v[3] for v in samples), 2),
                  single_core_pct=round(100*totals/elapsed, 2),
                  mcycles_s=round(sum(cycle_costs.values())/(elapsed*1e6), 2),
                  mcycles_s_by_name={n: round(v/(elapsed*1e6), 2) for n,v in cycle_costs.items()},
                  sampled_cycle_pids=len(ticks),
                  by_name={name: round(100*used/elapsed, 2) for name, used in costs.items() if used>.001},
                  processes=dict(sample[-1]), unique_pids=len(cores))
    print("PERF", json.dumps(result, sort_keys=True))
    assert sample[-1]["mediamtx.exe"] >= 1
    if title.startswith("gpui"):
        assert not any(n in sample[-1] for n in ("node.exe", "msedgewebview2.exe"))
        if mode == "idle":
            assert not sample[-1]["ffmpeg.exe"] and not sample[-1]["ffprobe.exe"]
    else:
        assert sample[-1]["msedgewebview2.exe"] and sample[-1]["node.exe"]
    return result


def stream_profile(url, title, root):
    with NETWORK.open(url+"live.m3u8", timeout=5) as response:
        manifest = response.read(65000).decode()
    chunks = [urljoin(url, row.strip()) for row in manifest.splitlines() if row.strip() and not row.startswith("#")]
    assert chunks and all(href.startswith(url) for href in chunks)
    segments = []
    for href in chunks[-2:]:
        with NETWORK.open(href, timeout=4) as response:
            segments.append(response.read(5*MIB))
    payload = b"".join(segments)
    fields = "stream=codec_name,width,height,avg_frame_rate,r_frame_rate:packet=pts_time,size,flags"
    probe = sp.run([str(ROOT / "ffprobe.exe"), "-loglevel", "error", "-f", "mpegts", "-select_streams", "v:0",
                    "-show_entries", fields, "-of", "json", "-i", "pipe:0"], input=payload, capture_output=True,
                   timeout=15, check=True)
    details = json.loads(probe.stdout)
    track = details["streams"][0]
    frames = details["packets"]
    pts = sorted(float(pkt["pts_time"]) for pkt in frames)
    fps = (len(pts)-1)/(pts[-1]-pts[0])
    duration = len(pts)/fps
    rate = sum(int(pkt["size"]) for pkt in frames)*8/1000/duration
    settings = []
    for p in tree(root):
        try:
            if p.name().lower() == "ffmpeg.exe":
                args = p.cmdline()
                # Only expose numeric/enum encoder switches, no paths or destinations.
                allowed = {"-preset", "-threads", "-c:v", "-b:v", "-r", "-g", "-maxrate", "-bufsize", "-tune",
                           "-thread_queue_size", "-filter_threads", "-filter_complex_threads", "-readrate"}
                props = {k: v for k,v in zip(args,args[1:]) if k in allowed
                         and v.replace("_","").replace(".","").isalnum() and len(v)<=20}
                props.update(priority=p.nice().name, threads=p.num_threads(),
                             pinned=os.path.samefile(ROOT / "ffmpeg.exe", p.exe()), read_realtime="-re" in args,
                             pacing=[tag for tag in ("realtime", "arealtime", "fps=", "aresample", "scale=")
                                     if any(tag in arg for arg in args)])
                settings.append(props)
                if props["pinned"] and props.get("-c:v") == "libx264" and title.endswith("-warm"):
                    ENCODERS.setdefault(title.split("-")[0], args[1:])
        except (psutil.NoSuchProcess, psutil.AccessDenied):
            pass
    print("PROFILE", title, track, "fps", round(fps,2), "video_kbps", round(rate,1),
          "keyframes", sum("K" in pkt["flags"] for pkt in frames), "encoder", settings)
    assert track["codec_name"]=="h264" and track["height"]>0 and fps>0
    assert settings and all(s["pinned"] for s in settings)
    return pts[-1],time.perf_counter()


def session(executable, title, env):
    url = f'http://127.0.0.1:{env["VRCAST_PORT"]}/stream/'
    start = time.perf_counter()
    app = sp.Popen([str(executable), "--run"], env=env, cwd=env["VRCAST_PROGRAM_DIR"],
                   stdout=sp.DEVNULL, stderr=sp.DEVNULL)
    proc = psutil.Process(app.pid)
    hwnd = visible = ping = go = None
    samples = {}
    stop_polling = Event()

    def wait_for_server():
        nonlocal ping
        # Do not let the system resize and first render block server timing.
        while not stop_polling.is_set():
            try:
                with NETWORK.open(url+"ping", timeout=.15) as result:
                    if result.read(64).strip() == b"vrcast":
                        ping = round((time.perf_counter()-start)*1000)
                        return
            except OSError:
                pass
            stop_polling.wait(.04)

    probe = Thread(target=wait_for_server, daemon=True)
    probe.start()
    try:
        until = start+50
        while time.perf_counter() < until:
            assert app.poll() is None, (title, app.returncode)
            if hwnd is None:
                hwnd = locate(proc.pid)
                if hwnd:
                    visible = round((time.perf_counter()-start)*1000)
                    adjust(hwnd)
            if ping and hwnd and button(hwnd) >= 30:
                go = round((time.perf_counter()-start)*1000)
                break
            time.sleep(.12)
        print("START", title, "visible_ms", visible, "ping_ms", ping, "active_button_ms", go,
              "client", bounds(hwnd) if hwnd else None, "color_pct", button(hwnd) if hwnd else None,
              "processes", dict(Counter(p.name() for p in tree(proc) if p.is_running())))
        assert ping and hwnd
        # Avoid including extraction, version checks and cold font registration in steady idle.
        time.sleep(11)
        samples["idle"] = measure(proc, "idle", 12, title)
        assert button(hwnd) >= 30, "Broadcast button was not active"
        click_button(hwnd, proc.pid)
        time.sleep(6)
        assert button(hwnd) < 30, "Broadcast did not start"
        p0,t0 = stream_profile(url, title, proc)
        samples["live"] = measure(proc, "live", 18, title)
        assert samples["live"]["processes"].get("ffmpeg.exe")
        p1,t1 = stream_profile(url, title, proc)
        UI.ShowWindow(hwnd, 6)
        time.sleep(2)
        assert UI.IsIconic(hwnd)
        samples["minimized"] = measure(proc, "minimized", 12, title)
        p2,t2 = stream_profile(url, title, proc)
        print("PACE",title,"wall_s",round(t2-t0,2),"video_s",round(p2-p0,2),
              "visible",round((p1-p0)/(t1-t0),3),"minimized",round((p2-p1)/(t2-t1),3))
        assert max(abs((p1-p0)-(t1-t0)),abs((p2-p1)-(t2-t1)))<2.5
        adjust(hwnd)
        assert button(hwnd) < 30, "Broadcast interrupted when minimized"
        click_button(hwnd, proc.pid)
        time.sleep(6)
        assert button(hwnd) >= 30, "Broadcast did not stop"
        samples["returned"] = measure(proc, "returned", 8, title)
        return samples
    finally:
        stop_polling.set()
        probe.join(1)
        owned = proc.children(recursive=True) if proc.is_running() else []
        if hwnd and app.poll() is None:
            current = locate(proc.pid)
            if current and current.value == hwnd.value:
                UI.PostMessageW(hwnd, 0x10, 0, 0)
        try:
            app.wait(timeout=10)
        except sp.TimeoutExpired:
            app.kill()
            app.wait(timeout=8)
        _, alive = psutil.wait_procs(owned, timeout=4)
        for child in alive:
            try:
                child.kill()
            except psutil.NoSuchProcess:
                pass
        print("EXIT", title, app.returncode, "owned_remaining", len(alive))
        assert not alive and app.returncode == 0


def isolated_encoder_trials():
    # Replay the two encoders with the same synthetic input and the original
    # output settings. Remove private control endpoints and the surrounding
    # UI, queues and relays. A fixed number of frames makes the work comparable
    # even when Windows accounts for short wakeups at different timer ticks.
    assert ENCODERS.keys() == {"published", "gpui"}
    for args in ENCODERS.values():
        assert args.count("-i") == 1 and args[-3:] == ["-f", "mpegts", "pipe:1"]
        assert os.path.samefile(args[args.index("-i")+1], ROOT / "sample.mp4")

    def replay(source, threads, below_normal, paced):
        opts = list(ENCODERS[source])
        for key in ("-vf", "-af"):
            index = opts.index(key)+1
            value = opts[index].split(",zmq=")[0].split(",azmq=")[0]
            if not paced:
                value = value.replace(",realtime=limit=8", "").replace(",arealtime=limit=8", "")
            opts[index] = value
        if "-filter_threads" in opts:
            opts[opts.index("-filter_threads")+1] = str(threads)
        else:
            opts[:0] = ["-filter_threads", str(threads)]
        count = 300 if paced else 600
        opts[-3:-3] = ["-frames:v", str(count)]
        priority = sp.BELOW_NORMAL_PRIORITY_CLASS if below_normal else sp.NORMAL_PRIORITY_CLASS
        start = time.perf_counter()
        with sp.Popen([str(ROOT / "ffmpeg.exe"), "-nostats", "-progress", "pipe:2", *opts],
                      stdout=sp.DEVNULL, stderr=sp.PIPE, creationflags=priority) as child:
            handle = KERNEL.OpenProcess(0x1000, False, child.pid)
            assert handle
            try:
                try:
                    _, progress = child.communicate(timeout=40)
                except sp.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)
                    raise RuntimeError("Encoder trial timed out") from None
                elapsed = time.perf_counter()-start
                assert child.returncode == 0, child.returncode
                frames = [int(line[6:]) for line in progress.splitlines() if line.startswith(b"frame=")]
                assert frames[-1] == count, frames[-1:]
                ticks = c.c_ulonglong()
                times = [c.c_ulonglong() for _ in range(4)]
                assert KERNEL.QueryProcessCycleTime(handle, c.byref(ticks))
                assert KERNEL.GetProcessTimes(handle, *(c.byref(t) for t in times))
                cpu = (times[2].value+times[3].value)/10_000_000
            finally:
                KERNEL.CloseHandle(handle)
        print("ENCODE", source, "paced", paced, "filter_threads", threads, "below_normal", below_normal,
              "frames", count, "seconds", round(elapsed, 2), "cpu_ms_frame", round(cpu*1000/count, 3),
              "mcycles_frame", round(ticks.value/(1e6*count), 3))

    variants = [("published", 0, False), ("gpui", 1, True), ("gpui", 1, False), ("gpui", 0, False)]
    for paced, order in [(False, variants), (False, reversed(variants)), (True, variants)]:
        for variant in order:
            replay(*variant, paced)


def main():
    prerequisites()
    profiles = {key: profile(key) for key in ["published", "gpui"]}
    builds = {"published": STABLE, "gpui": BRANCH}
    errors = []
    for order, tag in [(("published", "gpui"), "cold"), (("gpui", "published"), "warm")]:
        results = {}
        for key in order:
            try:
                results[key] = session(builds[key], key+"-"+tag, profiles[key])
            except Exception as error:
                import traceback
                traceback.print_exc()
                errors.append(f"{key} {tag}: {type(error).__name__}")
        if len(results) != 2:
            break
        for phase in ["idle", "live", "minimized", "returned"]:
            print("CHANGE", tag, phase, {field: round(results["gpui"][phase][field]-results["published"][phase][field], 2)
                  for field in ("tree_uss_mib", "tree_private_mib", "single_core_pct", "mcycles_s")})
    assert not errors, errors
    isolated_encoder_trials()


if __name__ == "__main__":
    main()
