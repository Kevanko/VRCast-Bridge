"""Measure real-time decoder buffering independently of the encoder or UI."""
import os
import statistics
import subprocess as sp
from threading import Thread
import time

import psutil

if not (__debug__ and os.environ.get("GITHUB_ACTIONS")=="true"
        and os.environ.get("RUNNER_ENVIRONMENT")=="github-hosted"
        and os.environ.get("VRCAST_OFFLINE")=="1"):
    raise SystemExit("Synthetic media on offline GitHub-hosted guests only")

FF=["ffmpeg","-v","error","-nostdin","-filter_threads","1"]


def fixture(size,fps,bframes=0):
    # Generate a closed local transport with exactly one PES per picture.
    frames=fps*4
    raw=sp.run([*FF,"-f","lavfi","-i",f"testsrc2=size={size}:rate={fps}",
        "-frames:v",str(frames),"-c:v","libx264","-preset","veryfast","-threads:v","2",
        "-g",str(fps),"-bf",str(bframes),"-pix_fmt","yuv420p","-mpegts_start_pid","256",
        "-f","mpegts","pipe:1"],stdout=sp.PIPE,timeout=60,check=True).stdout
    assert len(raw)%188==0 and len(raw)<32<<20
    starts=[]
    for i in range(0,len(raw),188):
        assert raw[i]==0x47
        if raw[i+1]&0x40 and (raw[i+1]&31)*256+raw[i+2]==256:
            starts.append(i)
    assert len(starts)==frames
    starts[0]=0
    return [raw[a:b] for a,b in zip(starts,starts[1:]+[len(raw)])]


def test(pictures,fps,threads,filters=None):
    # Feed complete access units at their original cadence. Auto threading
    # sees identical bytes, timing and demux/probe limits to fixed counts.
    args=[*FF,"-fflags","+genpts","-probesize","2000000","-analyzeduration","1200000",
          "-threads:v",str(threads),"-f","mpegts","-i","pipe:0","-map","0:v:0","-an",
          *(["-vf",filters] if filters else []),
          "-fps_mode","passthrough","-c:v","rawvideo","-threads:v","1","-pix_fmt","yuv420p",
          "-flush_packets","1","-f","framecrc","pipe:1"]
    sent=[]
    decoded=[]
    def receive(pipe):
        for line in pipe:
            if line.startswith(b"0,"):
                decoded.append((time.perf_counter(),line))
    with sp.Popen(args,stdin=sp.PIPE,stdout=sp.PIPE) as child:
        process=psutil.Process(child.pid)
        reader=Thread(target=receive,args=(child.stdout,),daemon=True)
        reader.start()
        time.sleep(.15)
        start=time.perf_counter()
        rss=[]
        counts=[]
        cpu=[]
        try:
            for n,picture in enumerate(pictures):
                delay=start+n/fps-time.perf_counter()
                if filters is None and delay>0:
                    time.sleep(delay)
                sent.append(time.perf_counter())
                child.stdin.write(picture)
                child.stdin.flush()
                if n%4==0:
                    rss.append(process.memory_info().rss)
                    counts.append(process.num_threads())
                    times=process.cpu_times()
                    cpu.append((n,times.user+times.system))
            child.stdin.close()
            assert child.wait(timeout=10)==0
            reader.join(5)
            assert not reader.is_alive()
        finally:
            if child.poll() is None:
                child.kill()
    if filters:
        # A finite source with B frames, fed as quickly as the decoder
        # accepts it. Include the frame reorder queue and its final drain.
        assert len(decoded)==len(sent)//2,(threads,len(decoded),len(sent))
        return [line for _,line in decoded],[
            len(sent)/(decoded[-1][0]-start),1000*(decoded[0][0]-start),
            max(rss)/1048576,1000*cpu[-1][1]/(cpu[-1][0]+1),max(counts)]
    assert len(decoded)==len(sent),(threads,len(decoded),len(sent))
    # Exclude initial stream probing and the queue flush at EOF.
    points=range(fps*2,len(sent)-min(20,fps-1))
    delays=[1000*(decoded[n][0]-sent[n]) for n in points]
    assert min(delays)>-1
    early=next(row for row in cpu if row[0]>=fps*2)
    per_frame=1000*(cpu[-1][1]-early[1])/(cpu[-1][0]-early[0])
    result=[statistics.median(delays),max(delays),1000*(decoded[0][0]-sent[0]),
            max(rss)/1048576,per_frame,max(counts),1000*max(t-start-n/fps for n,t in enumerate(sent))]
    return [line for _,line in decoded],result


for size,fps in [("480x270",30),("1920x1080",60)]:
    pictures=fixture(size,fps)
    reference=None
    samples={0:[],1:[],2:[],4:[]}
    for threads in [0,1,2,4,4,2,1,0]:
        rows,result=test(pictures,fps,threads)
        if reference is None:
            reference=rows
        assert rows==reference,(size,threads,"frame content or timestamps changed")
        samples[threads].append(result)
    for threads,values in samples.items():
        median=[round(statistics.median(pair),2) for pair in zip(*values)]
        print("DECODE_PACING",size,"fps",fps,"threads",threads,"frames",len(reference),
              "identical True median_ms peak_ms first_ms rss_mib cpu_ms_frame workers send_late_ms",*median,flush=True)


# Isolate the effect of resizing discarded frames from the decoder setting.
# Reuse the same bitstream and compare every PTS, duration and frame checksum.
scale=("scale=1280:720:force_original_aspect_ratio=decrease:force_divisible_by=2:"
       "flags=fast_bilinear,pad=1280:720:(ow-iw)/2:(oh-ih)/2,setsar=1")
rate="settb=expr=1/3600000,fps=fps=30:round=near"
pictures=fixture("1920x1080",60,bframes=3)
reference=None
samples={(t,early):[] for t in (0,2) for early in (False,True)}
for threads,early in [*samples,*reversed(samples)]:
    filters=','.join((rate,scale) if early else (scale,rate))
    rows,result=test(pictures,60,threads,filters)
    if reference is None:
        reference=rows
    assert rows==reference,(threads,early,"finite frame content or timestamps changed")
    samples[threads,early].append(result)
for (threads,early),values in samples.items():
    median=[round(statistics.median(pair),2) for pair in zip(*values)]
    print("DECODE_FILE 1080p60-to-720p30 threads",threads,"early",early,"frames",len(reference),
          "identical True input_fps first_ms rss_mib cpu_ms_frame workers",*median,flush=True)
