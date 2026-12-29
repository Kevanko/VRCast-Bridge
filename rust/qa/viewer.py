"""Rendered video and retry behavior on the disposable /watch origin."""
import json
from bisect import bisect_left
from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import re
import select
import shutil
import signal
import socket
import statistics
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from urllib.request import ProxyHandler, build_opener

if not (__debug__ and sys.platform == "linux" and os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
        and os.environ.get("VRCAST_OFFLINE") == "1"):
    raise SystemExit("Only enabled for the isolated Linux job")
ORIGIN = sys.argv[1]
IDLE = int(sys.argv[2])
JOIN_MS = int(os.environ.get("VRCAST_WATCH_JOIN_MS","2100"))
assert 1800<=JOIN_MS<=3000
CLOCK = os.environ.get("VRCAST_WATCH_CLOCK")!="0"
PROBE_DROP = os.environ.get("VRCAST_WATCH_PROBE_DROP")=="1"
PLAIN = os.environ.get("VRCAST_WATCH_PLAIN")=="1"
SWITCH = os.environ.get("VRCAST_WATCH_SWITCH")=="1"
TITLES = int(os.environ.get("VRCAST_WATCH_TITLES","2"))
assert TITLES in (2,10,30,302)
assert re.fullmatch(r"http://127\.0\.0\.1:\d{1,5}", ORIGIN)
REFERENCE = Path(__file__).resolve().parents[2] / "public" / "watch.html"

TRACE = """() => {
  const m=window.trace={events:[],segments:[],recent:[],firstStall:null};
  for(const name of ["loadedmetadata","seeking","seeked","waiting","playing","error","pause"]){
    document.addEventListener(name,e=>{
      const v=e.target;
      if(v.tagName!=="VIDEO" || m.events.length>=24) return;
      const b=v.buffered;
      if(name==="waiting" && !m.firstStall && m.events.some(event=>event[0]==="playing")){
        // Keep the surrounding segment timings even if the run continues for an hour.
        m.firstStall={at:Math.round(performance.now()),prior:m.recent.slice(-6),next:[]};
      }
      m.events.push([name,Math.round(performance.now()),Math.round(v.currentTime*1000),
        b.length?Math.round((b.end(b.length-1)-v.currentTime)*1000):0]);
    },true);
  }
  new PerformanceObserver(list=>{
    for (const e of list.getEntries()){
      const n=e.name.match(/segment-(\\d+)\\.ts/);
      if(!n) continue;
      const sample=[Number(n[1]),Math.round(e.startTime),Math.round(e.responseEnd),e.decodedBodySize];
      if(m.segments.length<10) m.segments.push(sample);
      if(m.recent.length>=160) m.recent.shift();
      const v=document.querySelector('video'), b=v?.buffered;
      m.recent.push([...sample,b?.length?Math.round((b.end(b.length-1)-v.currentTime)*1000):0]);
      if(m.firstStall && m.firstStall.next.length<6) m.firstStall.next.push(m.recent.at(-1));
    }
  }).observe({type:"resource",buffered:true});
}"""

# Observe actual video frames submitted to the compositor. Read just 72x40
# pixels with two color guards and the ten-bit counter shared by FFmpeg tests.
COLLECT = """async () => {
  const v = document.querySelector('#v'), c = document.createElement('canvas');
  c.width=72; c.height=40;
  const g=c.getContext('2d',{willReadFrequently:true});
  const m=window.sample={frames:[], sound:[], waits:0, errors:0, sizes:[], overflow:false, title:0,
                         resets:0, sameSource:true};
  const source=v.currentSrc;
  v.addEventListener('emptied',()=>m.resets++);
  const limit=Math.min(%TITLES%*12+20,75);
  // Keep the actual HTMLMediaElement in the pipeline. Inspect the decoded
  // PCM in blocks of 10 ms without copying it out of the browser. The
  // worklet leaves its outputs silent and never uses a microphone.
  const ctx=new AudioContext({sampleRate:48000});
  const url=URL.createObjectURL(new Blob([%WORKLET%],{type:"text/javascript"}));
  await ctx.audioWorklet.addModule(url);
  URL.revokeObjectURL(url);
  const meter=new AudioWorkletNode(ctx,"meter");
  ctx.createMediaElementSource(v).connect(meter).connect(ctx.destination);
  meter.port.onmessage=({data:[sample,power,crossings]})=>{
    const ts=ctx.getOutputTimestamp();
    const base=ts.contextTime>0 ? ts.performanceTime-ts.contextTime*1000 : performance.now()-ctx.currentTime*1000;
    if(m.sound.length<limit*102) m.sound.push([sample,Math.round(performance.timeOrigin+base+sample/48),power,crossings]);
    else m.overflow=true;
  };
  await ctx.resume();
  window.meter={ctx,meter};
  v.muted=false;
  v.addEventListener('waiting',()=>m.waits++);
  v.addEventListener('error',()=>m.errors++);
  function frame(now,f) {
    v.requestVideoFrameCallback(frame);
    if(v.currentSrc!==source) m.sameSource=false;
    g.drawImage(v,0,0,72,40);
    const p=g.getImageData(0,0,72,40).data;
    const red=(i)=>p[i]>160 && p[i+1]<90 && p[i+2]<90;
    const blue=(i)=>p[i+2]>160 && p[i+1]<90 && p[i]<90;
    const a=4*(7*72+3), b=4*(7*72+68);
    const second=blue(a)&&red(b);
    if(!(second || red(a)&&blue(b))) return;
    if(p[5]<180 || p[13]>75) return;
    let n=0;
    for(let i=0;i<10;i++) if(p[(2*i+5)*4+1]>128) n|=(1<<i);
    if(!m.sizes.includes(v.videoHeight)) m.sizes.push(v.videoHeight);
    if(second !== (m.title%2===1)) ++m.title;
    if(m.frames.length<limit*62) {
      const sample=[m.title,n,Math.round(performance.timeOrigin+f.expectedDisplayTime)];
      if(%SWITCH%) sample.push(f.presentedFrames,v.videoHeight,Math.round(f.mediaTime*90000));
      m.frames.push(sample);
    } else m.overflow=true;
  }
  v.requestVideoFrameCallback(frame);
}"""
WORKLET = """
class Meter extends AudioWorkletProcessor {
  constructor(){super(); this.last=0; this.sum=0; this.n=0; this.cross=0;}
  process(inputs){
    const x=inputs[0][0];
    if(!x) return true;
    for(let i=0;i<x.length;i++){
      if(x[i]>0 && this.last<=0) this.cross++;
      this.last=x[i];
      this.sum+=x[i]*x[i];
      if(++this.n===480){
        const rms=Math.sqrt(this.sum/480);
        if(rms>0.012) this.port.postMessage([currentFrame+i-479,rms,this.cross]);
        this.sum=0; this.n=0; this.cross=0;
      }
    }
    return true;
  }
}
registerProcessor("meter",Meter);
"""
PLAYING = """() => {
    const v=document.querySelector('#v');
    return !v.paused && v.readyState>=2 && v.currentTime>0.1;
}"""


def player(browser, *, reference=False, fail_first=False):
    page=browser.new_page(viewport={"width":960, "height":760})
    manifests=0
    observe=False
    probes=0

    def serve(route):
        nonlocal manifests, probes
        url=route.request.url
        if not url.startswith(ORIGIN+"/"):
            return route.abort()
        if reference and url==ORIGIN+"/watch":
            return route.fulfill(path=REFERENCE,content_type="text/html; charset=utf-8")
        if url.split("?")[0]==ORIGIN+"/stream/live.m3u8":
            manifests+=1
            # HLS may use either XHR or fetch. Drop only the page's
            # redundant status probe, never the active media playlist.
            if observe and route.request.headers.get("x-vrcast-test-probe")=="1":
                probes+=1
                if probes==1:
                    return route.fulfill(status=503,body="temporary probe failure")
            if fail_first and manifests==2:
                # The page's initial probe succeeds. Only the player's first
                # manifest is malformed. All subsequent requests are real.
                return route.fulfill(status=200,content_type="application/vnd.apple.mpegurl",
                                     body="incomplete manifest")
        return route.continue_()

    page.add_init_script("("+TRACE+")()")
    if PROBE_DROP and fail_first:
        page.add_init_script("""(() => {
          const fetch=window.fetch.bind(window);
          window.fetch=(input,init) => {
            if (typeof input==="string" && init?.cache==="no-store") {
              const headers=new Headers(init.headers);
              headers.set("X-VRCast-Test-Probe","1");
              init={...init, headers};
            }
            return fetch(input,init);
          };
        })()""")
    page.route("**/*",serve)
    page.goto(ORIGIN+"/watch",wait_until="domcontentloaded",timeout=12000)
    assert page.evaluate("() => window.Hls && Hls.isSupported()"), "AVC playback unavailable"
    if fail_first:
        page.wait_for_function("() => document.querySelector('#dot').classList.contains('bad')",timeout=9000)
        page.wait_for_function("() => document.querySelector('#dot').classList.contains('ok')",timeout=8500)
    if reference:
        page.wait_for_timeout(700)
        stopped=not page.evaluate(PLAYING)
        state=page.evaluate("() => document.querySelector('#v').readyState")
        print(f"WATCH reference=0.62.6 failed_manifest=true reports_ok=true stopped={stopped} ready_state={state} requests={manifests}")
        assert stopped and state==0 and manifests==3
        page.locator("#retry").click()
    page.wait_for_function(PLAYING,timeout=12000)
    print(f"WATCH playing=true release={reference} failed_manifest={fail_first} manifests={manifests}")
    if PROBE_DROP and fail_first:
        page.evaluate("""() => {
          const v=document.getElementById("v");
          window.playbackCheck={src:v.currentSrc, at:v.currentTime, resets:0};
          v.addEventListener("emptied",()=>window.playbackCheck.resets++);
        }""")
        observed_at=manifests
        observe=True
        page.wait_for_timeout(22500)
        observe=False
        result=page.evaluate("""() => {
          const v=document.getElementById("v"), prior=window.playbackCheck;
          return {same_source:prior.src===v.currentSrc, resets:prior.resets,
                  progress:v.currentTime-prior.at, playing:!v.paused && v.readyState>=2};
        }""")
        media=manifests-observed_at-probes
        print(f"WATCH_PROBE release={reference} probes={probes} manifests={media} result={result}",flush=True)
        assert media>=10, "expected ongoing live playlist requests"
        if reference:
            assert probes>=2 and not result["same_source"] and result["resets"]>0
        else:
            assert probes==0 and result["same_source"] and result["resets"]==0
            assert result["progress"]>21 and result["playing"]
    if not reference:
        page.evaluate(COLLECT.replace("%WORKLET%",json.dumps(WORKLET)).replace("%TITLES%",str(TITLES))
                      .replace("%SWITCH%",json.dumps(SWITCH)))
    return page


def drain(page, samples):
    # Keep a rolling window in each browser. Transfer numeric markers
    # in short batches so a long test never copies an hour of history
    # in the renderer or hides an unbounded MediaSource back buffer.
    result=json.loads(page.evaluate("""() => {
      const v=document.querySelector('#v'), b=v.buffered, m=window.sample;
      const q=v.getVideoPlaybackQuality();
      const row=JSON.stringify({...m, dropped:q.droppedVideoFrames, total:q.totalVideoFrames,
          history:b.length ? v.currentTime-b.start(0) : 0});
      m.frames=[]; m.sound=[];
      return row;
    }"""))
    samples[0].extend(result.pop("frames"))
    samples[1].extend(result.pop("sound"))
    return result


def metrics(page,label,play,samples):
    result=drain(page,samples)
    frames,sound=samples
    old=[row for row in sound if row[1]<play]
    before=[row for row in frames if row[2]<play]
    frames=[row for row in frames if row[2]>=play]
    sound=[row for row in sound if row[1]>=play]
    trace=page.evaluate("window.trace")
    print(f"WATCH start={label} events_name_ms_position_ahead={trace['events']} segments_id_start_end_bytes={trace['segments']}")
    first_play=next(event for event in trace["events"] if event[0]=="playing")
    stalled=[ms for event,ms,*_ in trace["events"] if event=="waiting" and ms>first_play[1]]
    if trace["firstStall"]:
        print(f"WATCH first_stall={label} id_start_end_bytes_ahead_ms={trace['firstStall']}",flush=True)
    if SWITCH or stalled:
        recent=trace['recent']
        for i in range(0,len(recent),20):
            print(f"WATCH delivery={label} id_start_end_bytes_ahead_ms={recent[i:i+20]}")
    print(f"WATCH startup={label} first_play_ms={first_play[1]} ahead_ms={first_play[3]} "
          f"waits_after_start={stalled}")
    groups=[[] for _ in range(TITLES)]
    for row in frames:
        assert 0<=row[0]<TITLES, "unexpected change of source marker"
        groups[row[0]].append(row)
    gaps=[right[2]-left[2] for left,right in zip(frames,frames[1:])]
    shown=[len(g) for g in groups]
    if TITLES>30:
        shown=[shown[0],min(shown[1:-1]),max(shown[1:-1]),shown[-1]]
    print(f"WATCH client={label} before={len(before)} shown={shown} peak_ms={max(gaps,default=0)} stats={result}")
    assert not result["overflow"], "unbounded active content during standby"
    if IDLE and label=="recovered":
        assert len(before)>100 and all(row[0]==0 for row in before)
        assert abs(frames[0][2]-before[-1][2]-IDLE*1000)<2300, "wrong visible standby duration"
        assert len(old)>400 and abs(sound[0][1]-old[-1][1]-IDLE*1000)<2300, "wrong audible standby duration"
    assert all(len(group)>65 for group in groups) and result["errors"]==0 and result["title"]==TITLES-1
    assert {720,480}.issubset(result["sizes"])
    assert all(a[0]<=b[0] for a,b in zip(frames,frames[1:]))
    for group in groups:
        assert all(a[1]<=b[1]<720 for a,b in zip(group,group[1:])), "unexpected picture replay"
    lag=[at-play-(clip*12000+n*1000/60) for clip,n,at,*_ in frames]
    print(f"WATCH playout={label} source_to_display_ms min={min(lag):.0f} median={statistics.median(lag):.0f} "
          f"max={max(lag):.0f} first_s={statistics.median(lag[:30]):.0f} last_s={statistics.median(lag[-30:]):.0f}")
    # Validate that the tone, not merely the audio clock, survived. Check
    # the center of each title away from AAC priming at entry and cut.
    broken=max(gaps,default=0)>=200 or result["resets"]!=0 or not result["sameSource"]
    if SWITCH:
        assert 1080 in result["sizes"], "1080p never reached the viewer"
        broken |= bool(result["waits"])
        sizes=(480,720,720,720,1080,1080,480,720)
        cuts=os.environ.get("VRCAST_WATCH_CUTS")
        for i,rate in enumerate((60,60,60,60,30,60,30,30),1):
            around=[r for r in groups[i] if 120<=r[1]<360]
            body=[r for r in groups[i] if 360<=r[1]<660]
            assert len(body)>100 and all(r[4]==sizes[i-1] for r in body)
            if i==6 and cuts and Path(cuts).exists():
                # The dedicated overload trial records the two actual source
                # PTS at the publisher. Validate both sides independently.
                start,end=json.loads(Path(cuts).read_text())
                assert 3<=start<end<12 and end-start>1
                fast=[r for r in groups[i] if start+.1<=r[1]/60<end-.1]
                slow=[r for r in groups[i] if end+.1<=r[1]/60<11.95]
                slow+=[[n,t+720,*rest] for n,t,*rest in groups[i+1] if t<120]
                for segment,expected in [(fast,60),(slow,30)]:
                    assert len(segment)>=24 and all(r[4]==1080 for r in segment)
                    a,b=segment[0],segment[-1]
                    count=b[3]-a[3]
                    rates=(count*1000/(b[2]-a[2]),count*90000/(b[5]-a[5]),count*60/(b[1]-a[1]))
                    print(f"WATCH_ADAPT client={label} fps={expected} display_media_source={rates} frames={count}")
                    broken |= any(abs(r-expected)>expected*.05 for r in rates)
                continue
            # A busy renderer may not invoke JS on every compositor frame.
            # Read the browser's cumulative counter over this exact interval
            # and compare the source, media and display clocks independently.
            submitted=body[-1][3]-body[0][3]
            callbacks=len(body)-1
            display_ms=body[-1][2]-body[0][2]
            rate_on_screen=submitted*1000/display_ms
            media_rate=submitted*90000/(body[-1][5]-body[0][5])
            sampled=len({row[1] for row in body})/5
            worst=max((b[2]-a[2] for a,b in zip(around,around[1:])),default=9999)
            source_gap=max((b[1]-a[1] for a,b in zip(around,around[1:])),default=9999)
            print(f"WATCH_SWITCH client={label} edit={i} target_fps={rate} "
                  f"presented_fps={rate_on_screen:.1f} media_fps={media_rate:.1f} "
                  f"sampled_fps={sampled:.1f} missed_callbacks={submitted-callbacks} "
                  f"peak_ms={worst} source_step_60hz={source_gap}")
            broken |= any(abs(r-rate)>rate*.05 for r in (rate_on_screen,media_rate))
            broken |= submitted<callbacks or worst>=200 or source_gap>=12
    if TITLES>2:
        drift=statistics.median(lag[-300:])-statistics.median(lag[:300])
        audio_gap=max(((a[0]-b[0])/48-10 for b,a in zip(sound,sound[1:])),default=0)
        print(f"WATCH long={label} shown_s={(frames[-1][2]-frames[0][2])/1000:.1f} "
              f"delay_change_ms={drift:.1f} longest_silence_including_cuts_ms={audio_gap:.1f}")
        broken |= abs(drift)>=200 or audio_gap>=100 or any(len(group)<300 for group in groups[1:-1])
    cursor=0
    for k,group in enumerate(groups):
        begin,end=group[0][2]+300,group[-1][2]-300
        while cursor<len(sound) and sound[cursor][1]<=begin:
            cursor+=1
        left=cursor
        while cursor<len(sound) and sound[cursor][1]<end:
            cursor+=1
        body=sound[left:cursor]
        missing=max([(b[0]-a[0])//48-10 for a,b in zip(body,body[1:])],default=0)
        hz=sum(row[3] for row in body)*100/max(1,len(body))
        bad=len(body)<=140 or abs(hz-(883 if k%2 else 617))>=35 or missing>=100
        if TITLES<=30 or k%30==0 or bad:
            print(f"WATCH audio={label} title={k} blocks={len(body)} tone_hz={hz:.1f} max_silence_ms={missing}")
        broken |= bad
    rises=[i for i in range(1,len(sound)) if sound[i-1][2]<.14<=sound[i][2]]
    peaks=[sound[i][1] for i in rises]
    if SWITCH:
        # A 150 ms flash/tone starts at .300 in every source second.
        # Retain short recrossings too. They can otherwise look like a
        # second, very late A/V cue without showing the actual PCM dip.
        close=[(a,b) for a,b in zip(rises,rises[1:]) if sound[b][0]-sound[a][0]<24000]
        for a,b in close[:10]:
            env=[round(row[2]*1000) for row in sound[max(0,a-1):b+4]]
            print(f"WATCH envelope={label} at_ms={sound[a][1]-play} "
                  f"separation_ms={(sound[b][0]-sound[a][0])/48:.1f} rms_milli={env}")
    flashes=[at-(n%60-18)*1000/60 for _,n,at,*_ in frames if 18<=n%60<27]
    flashes.sort()
    offsets=[]
    for at in peaks:
        if flashes and flashes[0]-200<=at<=flashes[-1]+200:
            i=bisect_left(flashes,at)
            offsets.append(at-min(flashes[max(0,i-1):i+1],key=lambda x:abs(x-at)))
    if offsets:
        print(f"WATCH sync={label} peak_ms={max(map(abs,offsets)):.1f} "
              f"median_ms={statistics.median(offsets):.1f} drift_ms={statistics.median(offsets[-30:])-statistics.median(offsets[:30]):.1f}")
    print(f"WATCH cues={label} count={len(offsets)} audio_minus_video_ms={[round(x) for x in offsets[:28]]}")
    broken |= len(offsets)<10+10*(TITLES-2) or max(map(abs,offsets),default=1000)>=200
    return {(clip,n):at for clip,n,at,*_ in frames},broken


def browser_pss(groups=None, *, plain_pid=None, exclude=None):
    # Measure the driver tree and the unmanaged browser tree separately.
    waiting=[(plain_pid or os.getpid(),0)]
    seen=set()
    total=0
    while waiting:
        pid,depth=waiting.pop()
        if pid in seen or pid==exclude:
            continue
        seen.add(pid)
        proc=Path("/proc")/str(pid)
        try:
            for entry in (proc/"task").glob("*/children"):
                try:
                    waiting.extend((int(child),depth+1) for child in entry.read_text().split())
                except OSError:
                    pass
            if plain_pid or depth:
                for line in (proc/"smaps_rollup").read_text().splitlines():
                    if line.startswith("Pss:"):
                        kb=int(line.split()[1])
                        total+=kb
                        if groups is not None:
                            kind="driver" if depth==1 else "browser"
                            if depth>1:
                                # Chromium may rewrite argv as one process title.
                                for arg in (proc/"cmdline").read_bytes().replace(b"\0",b" ").split():
                                    if arg.startswith(b"--type="):
                                        role=arg[7:].decode("ascii","replace")
                                        kind=role if role in ("renderer","utility","gpu-process","zygote") else "other"
                                        break
                            groups[kind]=groups.get(kind,0)+kb
                        break
        except OSError:
            pass
    return round(total/1024,1)

def memory_sample(page,phase,elapsed,plain=None):
    # Rust test process also hosts the simulated edge. Exclude this
    # observer (including both browser trees) from the publisher PSS.
    # utime and stime below refer to the Rust parent alone, not FFmpeg.
    parent=os.getppid()
    if parent>1:
        pss=browser_pss(plain_pid=parent,exclude=os.getpid())
        raw=(Path("/proc")/str(parent)/"stat").read_text().rsplit(")",1)[1].split()
        cpu=(int(raw[11])+int(raw[12]))/os.sysconf("SC_CLK_TCK")
        print(f"WATCH_PUBLISHER {phase} elapsed_s={elapsed:.0f} tree_pss_mib={pss} rust_test_cpu_s={cpu:.3f}",flush=True)
    groups={}
    total=browser_pss(groups,exclude=plain.worker.pid if plain else None)
    stats=page.evaluate("""() => ({
        heap_mib:Math.round((performance.memory?.usedJSHeapSize||0)/1048576),
        dom:document.getElementsByTagName("*").length,
        resource_entries:performance.getEntriesByType("resource").length,
        frames:window.sample.frames.length, sound:window.sample.sound.length
    })""")
    breakdown={k:round(v/1024,1) for k,v in sorted(groups.items())}
    print(f"WATCH_MEMORY {phase} elapsed_s={elapsed:.0f} pss_mib={total} components={breakdown} page={stats}",flush=True)
    if plain:
        pss=browser_pss(plain_pid=plain.pid)
        assert pss>0 and breakdown.get("driver",0)>0 and total>breakdown["driver"], "incomplete PSS sample"
        driver=breakdown["driver"]
        print(f"WATCH_PLAIN_MEMORY {phase} elapsed_s={elapsed:.0f} pss_mib={pss} "
              f"playwright_browser_pss_mib={total-driver:.1f} playwright_driver_pss_mib={driver} "
              f"media={plain.last}",flush=True)
    return total


def plain_worker(chrome):
    # A separate supervisor sees EOF even when the Rust timeout kills the
    # Python runner. The Chrome group leader stays unreaped until cleanup.
    signal.signal(signal.SIGTERM,lambda sig,_frame: sys.exit(128+sig))
    root=Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
    with TemporaryDirectory(prefix="watch-plain-",dir=root) as profile, socket.socket() as blocked:
        blocked.bind(("127.0.0.1",0))  # Keep the proxy port reserved and closed.
        env=dict(os.environ,XDG_CACHE_HOME=profile,XDG_CONFIG_HOME=profile,TMPDIR=profile)
        chrome_child=subprocess.Popen([
            chrome,"--headless=new",f"--user-data-dir={profile}","--window-size=980,860",
            "--no-first-run","--no-default-browser-check","--disable-background-networking",
            "--disable-component-update","--disable-features=MediaRouter","--disable-quic",
            "--disable-breakpad","--disable-crash-reporter","--disable-dev-shm-usage",
            "--disable-backgrounding-occluded-windows","--disable-renderer-backgrounding",
            "--disable-background-timer-throttling","--autoplay-policy=no-user-gesture-required",
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
            f"--proxy-server=http://127.0.0.1:{blocked.getsockname()[1]}",
            "--proxy-bypass-list=<-loopback>;127.0.0.1",
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
            ORIGIN+"/watch-plain"], env=env, start_new_session=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        pid=chrome_child.pid

        def exited():
            return os.waitid(os.P_PID,pid,os.WEXITED|os.WNOHANG|os.WNOWAIT)

        try:
            print(pid,flush=True)
            while not select.select([sys.stdin],[],[],0.5)[0]:
                status=exited()
                if status is not None:
                    raise RuntimeError(f"plain Chrome exited: {status.si_status}")
        finally:
            try:
                os.killpg(pid,signal.SIGTERM)
                until=time.monotonic()+2
                while exited() is None and time.monotonic()<until:
                    time.sleep(.05)
                os.killpg(pid,signal.SIGKILL)
            except ProcessLookupError:
                pass
            finally:
                chrome_child.wait(timeout=3)


class PlainWatch:
    def __init__(self,worker,pid):
        self.worker=worker
        self.pid=pid
        self.last=None
        self.next_check=0
        self.advanced=time.monotonic()
        self.http=build_opener(ProxyHandler({}))

    def observe(self, *, force=False):
        now=time.monotonic()
        assert self.worker.poll() is None, "plain Chrome supervisor exited"
        if not force and now<self.next_check:
            return self.last
        self.next_check=now+1.5
        with self.http.open(ORIGIN+"/watch-plain/metrics",timeout=2) as reply:
            row=json.load(reply)
        if row is not None:
            assert row["viewport"]==[960,760] and not row["error"], row
            assert row["max_history"]<36, row
            if self.last is None:
                if row["ready"] and row["frames"]>0 and row["ahead"]>0:
                    self.advanced=now
                    self.last=row
            elif row["ms"]>self.last["ms"]:
                if row["at"]>self.last["at"] and row["frames"]>self.last["frames"]:
                    self.advanced=now
                self.last=row
        assert self.last is None or now-self.advanced<6, f"plain playback stopped: {self.last}"
        return self.last


@contextmanager
def plain_browser(chrome):
    worker=subprocess.Popen([sys.executable,"-u",__file__,ORIGIN,str(IDLE),"--plain-worker",chrome],
                            stdin=subprocess.PIPE,stdout=subprocess.PIPE,text=True)
    try:
        pid=worker.stdout.readline()
        assert pid, "plain Chrome did not start"
        yield PlainWatch(worker,int(pid))
    finally:
        worker.stdin.close()
        worker.stdout.close()
        worker.wait(timeout=8)
    assert worker.returncode==0, "plain Chrome supervisor failed"


def standby(first,plain=None):
    # Keep servicing intercepts throughout real-time standby and sample
    # retained media without saving frames or PCM from the idle interval.
    deadline=time.monotonic()+IDLE+20
    samples=[]
    memory=[]
    next_check=time.monotonic()+10
    while not select.select([sys.stdin],[],[],0)[0]:
        assert time.monotonic()<deadline, "no start signal"
        first.wait_for_timeout(120)
        if plain:
            plain.observe()
        if time.monotonic()>=next_check:
            wall=time.monotonic()
            check=first.evaluate("""() => {
              const v=document.querySelector('#v'), b=v.buffered;
              const q=v.getVideoPlaybackQuality();
              return [v.currentTime,b.length?v.currentTime-b.start(0):0,q.totalVideoFrames,q.droppedVideoFrames,
                      window.sample.errors,window.sample.waits];
            }""")
            if samples:
                previous=samples[-1]
                assert check[2]>previous[3] and check[0]>previous[1], "standby display froze"
                assert abs((wall-samples[0][0])-(check[0]-samples[0][1]))<2, "standby latency drift"
            samples.append([wall]+check)
            if len(samples)%4==1:
                memory.append(memory_sample(first,"standby",wall-samples[0][0],plain))
            else:
                memory.append(browser_pss(exclude=plain.worker.pid if plain else None))
            next_check=wall+30
    if samples:
        print(f"WATCH standby samples={len(samples)} behind_s={[round(a[2]) for a in samples[::4]]} "
              f"frames_drops_errors_waits={samples[-1][3:]}")
        history=max(a[2] for a in samples)
        print(f"WATCH retained_max_s={history:.1f} browser_driver_pss_mib={memory[::4]} "
              f"pss_peak_mib={max(memory)} pss_end_mib={memory[-1]}")
        assert history<36, "MSE retained old live segments"
    return int(sys.stdin.readline())


def replay_join(browser):
    """Replay the 31-minute standby late join and its stalled variant."""
    startup=(Path(__file__).resolve().parents[1]/"src"/"watch_start.js").read_text(encoding="utf-8")
    # Keep Chrome's AbortController and event binding. Only time, segment
    # arrivals and the initially paused video surface are deterministic.
    code="""([deliver,full]) => {
      let t=full?1096:565, end=full?8.867:8, played=[], id=0;
      const tasks=new Map(), listeners=new Map();
      const performance={now:()=>t};
      const setTimeout=(fn,ms)=>{ tasks.set(++id,{at:t+ms,fn}); return id; };
      const clearTimeout=k=>tasks.delete(k);
      function advance(to) {
        while(tasks.size) {
          const [k,v]=[...tasks.entries()].sort((a,b)=>a[1].at-b[1].at)[0];
          if(v.at>to) break;
          tasks.delete(k); t=v.at; v.fn();
        }
        t=to;
      }
      const video=Object.assign(new EventTarget(),{
        currentTime:full?7.871:7.667, readyState:3, seeking:false,
        buffered:{length:1,start:()=>7,end:()=>end},
        play(){played.push([Math.round(t),Math.round(this.currentTime*1000),Math.round((end-this.currentTime)*1000)]);
               this.dispatchEvent(new Event('play')); return Promise.resolve();}
      });
      const Hls={Events:{LEVEL_LOADED:1,FRAG_BUFFERED:2,DESTROYING:3}};
      const hls={config:{},playingDate:new Date(full?97300:97074),once:(k,f)=>listeners.set(k,f),
                 on:(k,f)=>listeners.set(k,f),off:k=>listeners.delete(k)};
    """+startup+"""
      listeners.get(1)(null,{stats:{loading:{start:251,first:301}},
        details:{startTimeOffset:-2.25},networkDetails:{getResponseHeader:()=>100276}});
      const arrivals=full?[[1096,8.867],[1758,9.867],[2430,10.867],[3090,11.467],[3712,12.467]]
                         :[[565,8],[920,8.667],[1572,9.667],[2441,10.667],[3056,11.667]];
      for (const [ms,tail] of arrivals){
        if(!deliver && ms>arrivals.at(-2)[0]) break;
        advance(ms); end=tail; listeners.get(2)?.();
      }
      advance(8000);
      return played;
    }"""
    page=browser.new_page()
    try:
        aligned=page.evaluate(code,[True,False])
        stalled=page.evaluate(code,[False,False])
        active=page.evaluate(code,[True,True])
        print(f"WATCH replay_join played_at_position_ahead_ms={aligned} stalled={stalled} active={active}",flush=True)
        assert aligned==[[3056,10649,1018]], aligned
        assert stalled==[[3715,9727,940]], stalled
        assert active==[[3712,11283,1184]], active
    finally:
        page.context.close()


def run():
    from playwright.sync_api import sync_playwright

    print(f"WATCH trial path={os.environ.get('VRCAST_WATCH_PATH','tunnel')} clock={CLOCK} idle={IDLE} join_ms={JOIN_MS}")
    chrome=shutil.which("google-chrome") or shutil.which("google-chrome-stable")
    assert chrome, "Google Chrome is required for the AVC/AAC browser test"
    with sync_playwright() as pw, ExitStack() as cleanup:
        browser=pw.chromium.launch(headless=True,executable_path=chrome,args=[
            "--disable-backgrounding-occluded-windows","--disable-renderer-backgrounding",
            "--disable-background-timer-throttling","--disable-background-networking",
            "--autoplay-policy=no-user-gesture-required"])
        try:
            replay_join(browser)
            original=player(browser,reference=True,fail_first=True)
            original.context.close()
            plain=cleanup.enter_context(plain_browser(chrome)) if PLAIN else None
            first=player(browser,fail_first=True)
            if plain:
                deadline=time.monotonic()+14
                while plain.observe() is None:
                    assert time.monotonic()<deadline, "plain viewer did not confirm playback"
                    first.wait_for_timeout(120)
                plain_before=plain.last
                memory_sample(first,"ready",0,plain)
            print("WATCH_READY",flush=True)
            play=standby(first,plain)
            if plain:
                resumed=plain.observe(force=True)
                if IDLE:
                    assert resumed["at"]-plain_before["at"]>IDLE-3 and resumed["frames"]>plain_before["frames"], resumed
                memory_sample(first,"resume",IDLE,plain)
            first.wait_for_timeout(JOIN_MS)
            late=player(browser)
            started=time.monotonic()
            end=started+26+12*(TITLES-2)
            next_batch=started+24
            samples=[([],[]),([],[])]
            done=f"() => window.sample.frames.some(([clip,n])=>clip==={TITLES-1} && n>=330)"
            while time.monotonic()<end:
                if plain:
                    plain.observe()
                if all(page.evaluate(done) for page in [first,late]):
                    break
                if time.monotonic()>=next_batch and time.monotonic()<end-12:
                    summary=[drain(page,records) for page,records in zip([first,late],samples)]
                    assert all(not row["overflow"] and row["history"]<36 for row in summary), summary
                    elapsed=time.monotonic()-started
                    if elapsed<32 or elapsed%120<24:
                        total=memory_sample(first,"active",elapsed,plain)
                        print(f"WATCH active_s={elapsed:.0f} history_s={[round(r['history'],1) for r in summary]} "
                              f"titles={[r['title'] for r in summary]} pss_mib={total}",flush=True)
                    next_batch+=24
                first.wait_for_timeout(200)
            if plain:
                final=plain.observe(force=True)
                memory_sample(first,"final",time.monotonic()-started,plain)
            a,x=metrics(first,"recovered",play,samples[0])
            b,y=metrics(late,"late",play,samples[1])
            common=sorted(a.keys() & b.keys())
            delta=[abs(a[k]-b[k]) for k in common]
            assert len(delta)>100, "too few common displayed pictures"
            print(f"WATCH matched={len(delta)} display_delta_ms median={statistics.median(delta)} "
                  f"p99={sorted(delta)[int(.99*len(delta))]} max={max(delta)} "
                  f"first_30={statistics.median(delta[:30])} last_30={statistics.median(delta[-30:])}")
            if CLOCK and os.environ.get("VRCAST_WATCH_PATH","tunnel")=="tunnel":
                assert statistics.median(delta)<=250, "median viewer skew exceeded 250 ms on matching pictures"
            if TITLES>2:
                minute_delta={}
                for key in a.keys() & b.keys():
                    minute_delta.setdefault(key[0]//5,[]).append(a[key]-b[key])
                medians=[statistics.median(minute_delta[key]) for key in sorted(minute_delta)]
                print(f"WATCH signed_delta_per_minute_ms first={medians[0]} last={medians[-1]} "
                      f"min={min(medians)} max={max(medians)} count={len(medians)}")
            assert not x and not y, "missing audio, discontinuity or displaced browser marker"
            if plain:
                assert final["ready"] and final["at"]-resumed["at"]>8 and final["frames"]-resumed["frames"]>60, final
                assert {480,720}.issubset(final["heights"]), final
        finally:
            browser.close()


if __name__=="__main__":
    if len(sys.argv)==5 and sys.argv[3]=="--plain-worker":
        assert PLAIN
        plain_worker(sys.argv[4])
    else:
        run()
