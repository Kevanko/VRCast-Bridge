"""Isolate the 4:2:0 repack between WGC and the pinned Windows encoder."""
from ctypes import WinDLL, byref, c_ulonglong, POINTER
from ctypes.wintypes import HANDLE
from pathlib import Path
import os
import statistics
import subprocess as sp
import tempfile
import time

assert __debug__ and os.environ.get("RUNNER_ENVIRONMENT")=="github-hosted"
assert os.environ.get("VRCAST_OFFLINE")=="1" and os.environ.get("GITHUB_ACTIONS")=="true"

KERNEL=WinDLL("kernel32",use_last_error=True)
KERNEL.GetProcessTimes.argtypes=(HANDLE,*(POINTER(c_ulonglong),)*4)
KERNEL.QueryProcessCycleTime.argtypes=(HANDLE,POINTER(c_ulonglong))
FF=["ffmpeg","-v","error","-nostdin","-filter_threads","1","-threads","1"]


def trial(root,width,height,fps,rate):
    size=f"{width}x{height}"
    source=root/"source.nv12"
    frames=180
    sp.run([*FF,"-y","-f","lavfi","-i",f"testsrc2=size={size}:rate={fps}",
            "-frames:v","30","-pix_fmt","nv12","-threads:v","1","-f","rawvideo",source],
           check=True,timeout=20)
    assert source.stat().st_size==width*height*3//2*30
    observed={"nv12":[],"yuv420p":[]}
    hashes=[]
    for fmt in ("yuv420p","nv12","nv12","yuv420p"):
        path=root/"compressed.h264"
        # Mirror WGC's tightly packed, already scaled input. Make a missing
        # direct NV12 path an error, never a silently inserted conversion.
        cmd=[*FF,"-y","-stream_loop","-1","-f","rawvideo","-pixel_format","nv12",
             "-video_size",size,"-framerate",str(fps),"-i",source,"-vf","setsar=1",
             "-frames:v",str(frames),"-r",str(fps),"-fps_mode","cfr",
             "-c:v","libx264","-preset","veryfast","-tune","zerolatency","-threads","2",
             "-sc_threshold","0","-b:v",rate,"-profile:v","main","-level:v","4.2" if height==1080 else "4.1",
             "-maxrate",rate,"-bufsize",rate,"-g",str(fps//2),"-keyint_min",str(fps//2),"-bf","0",
             "-pix_fmt","+nv12" if fmt=="nv12" else fmt,"-f","h264",path]
        started=time.perf_counter()
        with sp.Popen(cmd) as child:
            try:
                assert child.wait(timeout=45)==0
            except sp.TimeoutExpired:
                child.kill()
                raise
            wall=time.perf_counter()-started
            counters=[c_ulonglong() for _ in range(4)]
            cycles=c_ulonglong()
            assert KERNEL.GetProcessTimes(int(child._handle),*(byref(v) for v in counters))
            assert KERNEL.QueryProcessCycleTime(int(child._handle),byref(cycles))
        cpu=(counters[2].value+counters[3].value)/10000/frames
        observed[fmt].append([cpu,cycles.value/1e6/frames,wall*1000/frames])
        decoded=sp.check_output([*FF,"-xerror","-i",path,"-threads:v","1","-pix_fmt","yuv420p",
                                 "-f","framehash","pipe:1"],timeout=30)
        rows=[l.split(b",")[-1].strip() for l in decoded.splitlines() if not l.startswith(b"#")]
        assert len(rows)==frames and len(set(rows))>=30
        hashes.append(rows)
        print(f"PIXEL_INPUT size={size} fmt={fmt} cpu_ms={cpu:.3f} mcycles={observed[fmt][-1][1]:.3f} "
              f"us_frame={wall*1e6/frames:.0f} bytes={path.stat().st_size}",flush=True)
    mismatches=[sum(a!=b for a,b in zip(hashes[0],x)) for x in hashes[1:]]
    medians={k:[round(statistics.median(pair),3) for pair in zip(*v)] for k,v in observed.items()}
    print(f"PIXEL_RESULT size={size} frames={frames} changed={mismatches} "
          f"medians_cpu_ms_mcycles_wall_ms={medians}",flush=True)
    assert not any(mismatches), "different decoded bytes with the same encoder recipe"


if __name__=="__main__":
    for encoder in ("libx264","h264_nvenc","h264_amf","h264_qsv"):
        help_text=sp.check_output(["ffmpeg","-hide_banner","-h","encoder="+encoder],timeout=10)
        formats=next((x for x in help_text.splitlines() if b"Supported pixel formats:" in x),b"")
        print(f"PIXEL_SUPPORTED encoder={encoder} nv12={b'nv12' in formats.split()} hardware_invoked=false")
    with tempfile.TemporaryDirectory(dir=os.environ["RUNNER_TEMP"]) as folder:
        for params in [(854,480,30,"1500k"),(1280,720,60,"4800k"),(1920,1080,60,"8000k")]:
            trial(Path(folder),*params)
