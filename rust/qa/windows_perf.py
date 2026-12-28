"""Compare the released Windows binary with a production GPUI build in a VM.

Only local sample video, temporary profiles, loopback and the two owned process
trees are used. No screenshots, executables, or application logs are uploaded.
VRCAST_PERF_REPEAT=1 adds a warm ABBA comparison and one loopback HLS viewer.
"""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack, nullcontext
import ctypes as c
from ctypes import wintypes as wt
from fractions import Fraction
import hashlib
import json
import os
from pathlib import Path
import shutil
from ports import free_port
import statistics
import struct
import subprocess as sp
import time
import traceback
from threading import Thread, Event
from urllib.request import build_opener, ProxyHandler
from urllib.parse import urljoin
import zipfile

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
CPU_TICKS_PER_SECOND = 10_000_000  # GetProcessTimes returns 100 ns units.
FRAME_BYTES = 32 * 18 * 3
PERF_FIELDS = ("tree_uss_mib", "tree_private_mib", "single_core_pct", "mcycles_s")
ENCODERS = {}
ACTIVITY = os.environ.get("VRCAST_THREAD_SAMPLE") == "1"
SAMPLER = ROOT / "thread_sample.exe"


def fetch(url, name, sha256):
    path = ROOT / name
    sp.run(["curl.exe", "--fail", "--silent", "--show-error", "--location", "--retry", "4",
            "--proto", "=https", "--output", str(path), url], check=True, timeout=160)
    with path.open("rb") as stream:
        assert hashlib.file_digest(stream, "sha256").hexdigest() == sha256
    return path


def inspect_build():
    import pefile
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
    prepare_media()
    print("Release 0.62.6 SHA256 matched", STABLE.stat().st_size, "bytes", "logical cores", psutil.cpu_count())


def prepare_media():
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
    port = free_port()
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


def cpu_accounting(handle):
    ticks = c.c_ulonglong()
    times = [c.c_ulonglong() for _ in range(4)]
    if not KERNEL.GetProcessTimes(handle, *(c.byref(t) for t in times)):
        return None
    if not KERNEL.QueryProcessCycleTime(handle, c.byref(ticks)):
        return None
    return times[2].value + times[3].value, ticks.value


def measure(proc, mode, seconds, title):
    def stats():
        private = rss = uss = 0
        names = Counter()
        for p in tree(proc):
            try:
                memory = p.memory_full_info()
                private += memory.private
                rss += memory.rss
                uss += memory.uss
                names[p.name().lower()] += 1
            except (psutil.NoSuchProcess, psutil.AccessDenied):
                continue
        return private/MIB, rss/MIB, uss/MIB, names

    # Read both counters from the same handles. Keep handles open to get the
    # final counters of children that exit during the measurement.
    samples = []
    processes = {}
    previous = {}
    first = None
    inaccessible = set()
    cycle_costs = Counter()
    costs = Counter()
    charged_updates = Counter()
    default_tick_updates = Counter()
    start = time.perf_counter()
    deadline = start + seconds
    with ExitStack() as handles:
        while True:
            current = set()
            for p in tree(proc):
                try:
                    key = (p.pid, p.create_time())
                    current.add(key)
                    if key in processes:
                        continue
                    name = p.name().lower()
                    if name == "ffmpeg.exe":
                        args = p.cmdline()
                        name += "/encode" if "libx264" in args else "/copy" if "copy" in args else "/aux"
                    handle = KERNEL.OpenProcess(0x1000, False, p.pid)  # QUERY_LIMITED_INFORMATION
                    if handle:
                        handles.callback(KERNEL.CloseHandle, handle)
                        processes[key] = name, handle
                    else:
                        inaccessible.add(p.pid)
                except (psutil.NoSuchProcess, psutil.AccessDenied):
                    inaccessible.add(p.pid)
            if first is None:
                first = current
            for key, (name, handle) in processes.items():
                counters = cpu_accounting(handle)
                if counters is None:
                    inaccessible.add(key[0])
                    continue
                old_cpu, old_cycles = previous.get(key, counters)
                cpu_ticks, process_cycles = counters
                assert cpu_ticks >= old_cpu and process_cycles >= old_cycles, name
                used = cpu_ticks - old_cpu
                costs[name] += used
                cycle_costs[name] += process_cycles - old_cycles
                previous[key] = counters
                if used:
                    charged_updates[name] += 1
                    default_tick_updates[name] += used % 156_250 == 0  # 15.625 ms
            now = time.perf_counter()
            if not samples or now-start >= len(samples)*seconds/4:
                samples.append(stats())
            if now >= deadline:
                break
            time.sleep(max(0, min(.5, deadline - time.perf_counter())))
    elapsed = now-start
    sample = samples[-1]
    result = dict(phase=mode, label=title, seconds=round(elapsed, 2),
                  tree_private_mib=round(statistics.median(v[0] for v in samples), 2),
                  tree_rss_mib=round(statistics.median(v[1] for v in samples), 2),
                  tree_uss_mib=round(statistics.median(v[2] for v in samples), 2),
                  single_core_pct=round(100*sum(costs.values())/(elapsed*CPU_TICKS_PER_SECOND), 2),
                  cpu_seconds=round(sum(costs.values())/CPU_TICKS_PER_SECOND, 4),
                  mcycles_s=round(sum(cycle_costs.values())/(elapsed*1e6), 2),
                  mcycles_s_by_name={n: round(v/(elapsed*1e6), 2) for n,v in cycle_costs.items()},
                  sampled_cycle_pids=len(previous), unreadable_pids=len(inaccessible),
                  by_name={name: round(100*used/(elapsed*CPU_TICKS_PER_SECOND), 2) for name, used in costs.items()},
                  charged_15_625ms_multiple_samples={name: [default_tick_updates[name], count]
                                                      for name, count in charged_updates.items()},
                  processes=dict(sample[-1]), unique_pids=len(processes),
                  started_pids=len(processes.keys()-first), exited_pids=len(processes.keys()-current))
    print("PERF", json.dumps(result, sort_keys=True))
    assert sample[-1]["mediamtx.exe"] >= 1
    if title.startswith("gpui"):
        assert not any(n in sample[-1] for n in ("node.exe", "msedgewebview2.exe"))
        if mode == "idle":
            assert not sample[-1]["ffmpeg.exe"] and not sample[-1]["ffprobe.exe"]
    else:
        assert sample[-1]["msedgewebview2.exe"] and sample[-1]["node.exe"]
    return result


def hls_playlist(url, timeout):
    with NETWORK.open(url+"live.m3u8", timeout=timeout) as response:
        manifest = response.read(65000).decode()
    segments = []
    sequence = None
    duration = None
    for line in manifest.splitlines():
        line = line.strip()
        if line.startswith("#EXT-X-MEDIA-SEQUENCE:"):
            sequence = int(line.partition(":")[2])
        elif line.startswith("#EXTINF:"):
            duration = float(line.partition(":")[2].partition(",")[0])
        elif line and not line.startswith("#"):
            href = urljoin(url, line)
            assert href.startswith(url) and sequence is not None and duration and duration > 0
            segments.append((sequence + len(segments), duration, href))
    assert segments
    return segments


def hls_segment(href, timeout):
    with NETWORK.open(href, timeout=timeout) as response:
        body = response.read(5*MIB+1)
    assert 0 < len(body) <= 5*MIB
    return body


@contextmanager
def capture_viewer(url):
    stop = Event()

    def poll():
        received = []
        seen = None
        arrival_errors = Counter()
        payload = bytearray()
        while not stop.is_set():
            try:
                listing = hls_playlist(url, timeout=2)
                if seen is None:
                    seen = listing[-1][0] - 1
                assert listing[-1][0] >= seen, "HLS media sequence went backwards"
                for sequence, duration, href in listing:
                    if sequence <= seen:
                        continue
                    body = hls_segment(href, timeout=2)
                    received.append((sequence, duration, time.perf_counter()))
                    payload.extend(body)
                    assert len(payload) <= 32*MIB, "Unexpected volume from the HLS viewer"
                    seen = sequence
            except OSError as error:
                arrival_errors[str(getattr(error, "code", type(error).__name__))] += 1
            stop.wait(.35)
        return received, payload, arrival_errors

    # Poll as a local HLS viewer on the same cadence for both builds. Decode
    # the received bytes only after both timed live phases have ended.
    with ThreadPoolExecutor(max_workers=1) as pool:
        result = pool.submit(poll)
        try:
            yield result
        finally:
            stop.set()


def reference_colors():
    cmd = ["-threads", "2", "-i", str(ROOT / "sample.mp4"), "-map", "0:v:0",
           "-vf", "fps=1,scale=32:18:flags=area,format=rgb24", "-threads:v", "1",
           "-f", "rawvideo", "pipe:1"]
    reference = sp.run([str(ROOT / "ffmpeg.exe"), "-v", "error", "-filter_threads", "1", *cmd],
                       capture_output=True, timeout=30, check=True).stdout
    assert len(reference) == 75*FRAME_BYTES
    frames = [reference[p:p+FRAME_BYTES] for p in range(0, len(reference), FRAME_BYTES)]
    return [(min(channel), max(channel)) for channel in zip(*frames)]


def decoded_delivery(title, capture, colors, wall):
    received, payload, arrival_errors = capture.result()
    assert len(received) >= 20, (title, len(received), arrival_errors)
    sequence, durations, arrivals = zip(*received)
    assert sequence[-1] - sequence[0] + 1 == len(received), (title, "missing HLS segments", sequence)
    cmd = ["-v", "error", "-xerror", "-copyts", "-filter_threads", "1",
           "-threads", "2", "-f", "mpegts", "-i", "pipe:0",
           "-map", "0:v:0", "-vf", "scale=32:18:flags=area", "-pix_fmt", "rgb24",
           "-fps_mode", "passthrough", "-threads:v", "1", "-f", "rawvideo", "pipe:1",
           "-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "null", "NUL"]
    decoded = sp.run([str(ROOT / "ffmpeg.exe"), *cmd], input=payload, capture_output=True, timeout=50)
    assert decoded.returncode == 0 and not decoded.stderr.strip(), (
        title, "RGB/PCM decode", decoded.returncode, decoded.stderr[-1200:].decode(errors="replace"))

    # Read decoded-frame metadata from FFprobe's JSON. The frame counts and
    # original PTS are independent of filter console formatting and output muxing.
    fields = "stream=index,codec_type,time_base,sample_rate:frame=stream_index,pts,nb_samples"
    probe = sp.run([str(ROOT / "ffprobe.exe"), "-v", "error", "-threads", "2", "-f", "mpegts",
                    "-show_streams", "-show_frames", "-show_entries", fields, "-of", "json", "-i", "pipe:0"],
                   input=payload, capture_output=True, timeout=50)
    assert probe.returncode == 0 and not probe.stderr.strip(), (
        title, "decoded-frame probe", probe.returncode, probe.stderr[-1200:].decode(errors="replace"))
    details = json.loads(probe.stdout)
    tracks = {kind: [stream for stream in details.get("streams", []) if stream["codec_type"] == kind]
              for kind in ("video", "audio")}
    assert all(len(streams) == 1 for streams in tracks.values()), (title, "decoded tracks", tracks)
    video_track, = tracks["video"]
    audio_track, = tracks["audio"]
    frames = details.get("frames", [])
    video_frames = [frame for frame in frames if frame["stream_index"] == video_track["index"]]
    audio_frames = [frame for frame in frames if frame["stream_index"] == audio_track["index"]]
    raw_frames, raw_remainder = divmod(len(decoded.stdout), FRAME_BYTES)
    diagnostics = dict(segments=len(received), stream_bytes=len(payload), rgb_bytes=len(decoded.stdout),
                       rgb_frames=raw_frames, rgb_remainder_bytes=raw_remainder,
                       probe_video_frames=len(video_frames), probe_audio_frames=len(audio_frames),
                       video_pts_missing=sum("pts" not in frame for frame in video_frames),
                       audio_pts_missing=sum("pts" not in frame for frame in audio_frames),
                       audio_sample_counts_missing=sum("nb_samples" not in frame for frame in audio_frames),
                       video_time_base=video_track.get("time_base"), audio_time_base=audio_track.get("time_base"),
                       audio_sample_rate=audio_track.get("sample_rate"))
    print("DECODE_INPUT", title, json.dumps(diagnostics, sort_keys=True))
    assert raw_remainder == 0 and raw_frames == len(video_frames) > 2 and len(audio_frames) > 2, diagnostics
    assert not any(diagnostics[field] for field in ("video_pts_missing", "audio_pts_missing",
                                                    "audio_sample_counts_missing")), diagnostics
    video_base = Fraction(video_track["time_base"])
    audio_base = Fraction(audio_track["time_base"])
    sample_rate = int(audio_track["sample_rate"])
    video = [float(int(frame["pts"])*video_base) for frame in video_frames]
    audio = [(float(int(frame["pts"])*audio_base), int(frame["nb_samples"])/sample_rate) for frame in audio_frames]
    video_gaps = [b-a for a, b in zip(video, video[1:])]
    audio_gaps = [b-a-duration for (a, duration), (b, _) in zip(audio, audio[1:])]
    if min(video_gaps) <= 0:
        raise AssertionError((title, "decoded video PTS reversed or duplicated", min(video_gaps)))
    fps = (len(video)-1)/(video[-1]-video[0])
    av_drift = audio[-1][0] - audio[0][0] - (video[-1]-video[0])
    repeated = longest = 0
    previous = None
    outside = []
    for frame_index, offset in enumerate(range(0, len(decoded.stdout), FRAME_BYTES)):
        frame = decoded.stdout[offset:offset+FRAME_BYTES]
        repeated = repeated + 1 if frame == previous else 0
        longest = max(longest, repeated)
        previous = frame
        if frame_index % 15 == 0:
            outside.append(sum(max(lo-value, value-hi, 0)
                               for value, (lo, hi) in zip(frame, colors))/FRAME_BYTES)
    assert outside
    result = dict(segments=len(received), bytes=len(payload), video_frames=len(video), audio_frames=len(audio),
                  video_s=round(video[-1]-video[0]+1/fps, 3), decoded_fps=round(fps, 3),
                  video_p95_gap_ms=round(1000*statistics.quantiles(video_gaps, n=20, method="inclusive")[-1], 2),
                  video_max_gap_ms=round(1000*max(video_gaps), 2),
                  audio_max_gap_ms=round(1000*max(map(abs, audio_gaps)), 2),
                  av_drift_ms=round(1000*av_drift, 2),
                  manifest_s=round(sum(durations), 3), delivery_max_gap_ms=round(
                      1000*max(b-a for a, b in zip(arrivals, arrivals[1:])), 2),
                  repeated_frames=longest, source_color_error=round(max(outside), 2),
                  request_errors=dict(arrival_errors))
    print("DECODE", title, json.dumps(result, sort_keys=True))
    assert abs(result["video_s"] - wall) < 3 and abs(result["video_s"] - sum(durations)) < .5, result
    assert 29.5 <= fps <= 30.5 and result["video_p95_gap_ms"] < 36 and max(video_gaps) < .12, result
    assert all(b > a and duration > 0 for (a, duration), (b, _) in zip(audio, audio[1:])), result
    assert result["audio_max_gap_ms"] < 100 and abs(av_drift) < .15, result
    assert result["delivery_max_gap_ms"] < 2500 and longest < 8 and max(outside) < 24, result
    return result


def stream_profile(url, title, root):
    chunks = hls_playlist(url, timeout=5)
    payload = b"".join(hls_segment(href, timeout=4) for _, _, href in chunks[-2:])
    sampled = time.perf_counter()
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
                allowed = {"-preset", "-threads", "-threads:v", "-c:v", "-b:v", "-r", "-g", "-maxrate", "-bufsize", "-tune",
                           "-thread_queue_size", "-filter_threads", "-filter_complex_threads", "-readrate"}
                props = {k: v for k,v in zip(args,args[1:]) if k in allowed
                         and v.replace("_","").replace(".","").isalnum() and len(v)<=20}
                props.update(priority=p.nice().name, threads=p.num_threads(),
                             pinned=os.path.samefile(ROOT / "ffmpeg.exe", p.exe()), read_realtime="-re" in args,
                             pacing=[tag for tag in ("realtime", "arealtime", "fps=", "aresample", "scale=")
                                     if any(tag in arg for arg in args)])
                settings.append(props)
                if props["pinned"] and props.get("-c:v") == "libx264" and "-warm" in title:
                    ENCODERS.setdefault(title.split("-")[0], args[1:])
        except (psutil.NoSuchProcess, psutil.AccessDenied):
            pass
    print("PROFILE", title, track, "fps", round(fps,2), "video_kbps", round(rate,1),
          "keyframes", sum("K" in pkt["flags"] for pkt in frames), "encoder", settings)
    assert track["codec_name"] == "h264" and (track["width"], track["height"]) == (1280, 720)
    assert 29.5 <= fps <= 30.5
    assert settings and all(s["pinned"] for s in settings)
    encoders = [s for s in settings if s.get("-c:v") == "libx264"]
    assert len(encoders) == 1 and encoders[0].get("-b:v") == "2500k", settings
    if title.startswith("gpui-"):
        assert encoders[0].get("-threads:v")=="2", ("missing input format after reopening",title,settings)
    return pts[-1], sampled


def sample_running_threads(root, title, mode):
    # Separate from normal measurements: observing thread states costs CPU.
    # Use only the encoder belonging to the current synthetic broadcast.
    if not ACTIVITY or "-warm" not in title:
        return
    children = [p for p in tree(root) if p.name().lower()=="ffmpeg.exe"
                and os.path.samefile(ROOT / "ffmpeg.exe", p.exe()) and "libx264" in p.cmdline()]
    assert len(children)==1
    child, = children
    sample = sp.run([str(SAMPLER), str(child.pid)], stdout=sp.PIPE, text=True, timeout=16)
    print("THREAD_ACTIVITY",title,mode,sample.stdout.strip(),flush=True)
    sample.check_returncode()
    assert child.is_running()


def session(executable, title, env, collect_viewer=False):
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
        viewer = capture_viewer(url) if collect_viewer else nullcontext()
        with viewer as capture:
            samples["live"] = measure(proc, "live", 18, title)
            assert samples["live"]["processes"].get("ffmpeg.exe")
            sample_running_threads(proc, title, "live")
            p1,t1 = stream_profile(url, title, proc)
            UI.ShowWindow(hwnd, 6)
            time.sleep(2)
            assert UI.IsIconic(hwnd)
            samples["minimized"] = measure(proc, "minimized", 12, title)
            sample_running_threads(proc, title, "minimized")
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
        return samples, (capture, t2-t0) if capture is not None else None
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
                counters = cpu_accounting(handle)
                assert counters is not None
                cpu_ticks, process_cycles = counters
                cpu = cpu_ticks/CPU_TICKS_PER_SECOND
            finally:
                KERNEL.CloseHandle(handle)
        print("ENCODE", source, "paced", paced, "filter_threads", threads, "below_normal", below_normal,
              "frames", count, "seconds", round(elapsed, 2), "cpu_ms_frame", round(cpu*1000/count, 3),
              "mcycles_frame", round(process_cycles/(1e6*count), 3))

    variants = [("published", 0, False), ("gpui", 1, True), ("gpui", 1, False), ("gpui", 0, False)]
    for paced, order in [(False, variants), (False, reversed(variants)), (True, variants)]:
        for variant in order:
            replay(*variant, paced)


def print_repeat_summary(pairs):
    def spread(values):
        return dict(median=round(statistics.median(values), 3), min=min(values), max=max(values))

    def fields_for(runs, fields):
        return {field: spread([run[field] for run in runs]) for field in fields}

    for phase in ("idle", "live", "minimized", "returned", "decoded"):
        evidence = {}
        for build in ("published", "gpui"):
            runs = [pair[build][phase] for pair in pairs if phase in pair.get(build, {})]
            if not runs:
                evidence[build] = {"runs": 0}
                continue
            if phase == "decoded":
                evidence[build] = dict(runs=len(runs), **fields_for(
                    runs, ("decoded_fps", "video_p95_gap_ms", "video_max_gap_ms",
                           "audio_max_gap_ms", "av_drift_ms", "delivery_max_gap_ms")))
                continue
            rollup = fields_for(runs, PERF_FIELDS)
            rollup["runs"] = len(runs)
            for field in ("by_name", "mcycles_s_by_name", "processes"):
                names = set().union(*(run[field] for run in runs))
                rollup[field] = {name: spread([run[field].get(name, 0) for run in runs]) for name in names}
            rollup.update(fields_for(runs, ("started_pids", "exited_pids", "unreadable_pids", "sampled_cycle_pids")))
            evidence[build] = rollup
        print("ABBA", phase, json.dumps(evidence, sort_keys=True))


def main():
    prerequisites()
    if ACTIVITY:
        compiler = Path(os.environ["SystemRoot"])/"Microsoft.NET"/"Framework64"/"v4.0.30319"/"csc.exe"
        sp.run([str(compiler),"/nologo","/optimize+",f"/out:{SAMPLER}",
                str(Path(__file__).with_name("thread_sample.cs"))],check=True,timeout=30)
    profiles = {key: profile(key) for key in ["published", "gpui"]}
    builds = {"published": STABLE, "gpui": BRANCH}
    repeat = os.environ.get("VRCAST_PERF_REPEAT") == "1"
    colors = reference_colors() if repeat else None
    order_ab = "published", "gpui"
    order_ba = order_ab[::-1]
    schedule = [(order_ab, "cold")]
    if repeat:
        schedule.extend([(order_ab, "warm-1"), (order_ba, "warm-2")])
    else:
        schedule.append((order_ba, "warm"))
    pairs = []
    errors = []
    print("SCHEDULE", "ABBA warm" if repeat else "cold and warm", schedule)
    for order, tag in schedule:
        results = {}
        for key in order:
            title = key+"-"+tag
            try:
                samples, delivery = session(builds[key], title, profiles[key], repeat and tag != "cold")
            except Exception as error:
                traceback.print_exc()
                errors.append(f"{title} session: {type(error).__name__}")
                continue
            results[key] = samples
            if delivery is not None:
                capture, wall = delivery
                try:
                    samples["decoded"] = decoded_delivery(title, capture, colors, wall)
                except Exception as error:
                    traceback.print_exc()
                    errors.append(f"{title} delivery: {type(error).__name__}")
        if tag != "cold":
            pairs.append(results)
        if len(results) == 2:
            for phase in ("idle", "live", "minimized", "returned"):
                print("CHANGE", tag, phase, {
                    field: round(results["gpui"][phase][field]-results["published"][phase][field], 2)
                    for field in PERF_FIELDS})
    if repeat:
        print_repeat_summary(pairs)
    if not errors or ENCODERS.keys() == builds.keys():
        try:
            isolated_encoder_trials()
        except Exception as error:
            traceback.print_exc()
            errors.append(f"encoder trials: {type(error).__name__}")
    assert not errors, errors


if __name__ == "__main__":
    main()
