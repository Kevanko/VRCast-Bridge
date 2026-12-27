"""Rendered video and retry behavior on the disposable /watch origin."""
import os
from pathlib import Path
import re
import shutil
import statistics
import sys
import time

from playwright.sync_api import sync_playwright

if not (__debug__ and sys.platform == "linux" and os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
        and os.environ.get("VRCAST_OFFLINE") == "1"):
    raise SystemExit("Only enabled for the isolated Linux job")
ORIGIN = sys.argv[1]
assert re.fullmatch(r"http://127\.0\.0\.1:\d{1,5}", ORIGIN)
REFERENCE = Path(__file__).resolve().parents[2] / "public" / "watch.html"

# Observe actual video frames submitted to the compositor. Read just 72x40
# pixels with two color guards and the ten-bit counter shared by FFmpeg tests.
COLLECT = """() => {
  const v = document.querySelector('#v'), c = document.createElement('canvas');
  c.width=72; c.height=40;
  const g=c.getContext('2d',{willReadFrequently:true});
  const m=window.sample={frames:[], waits:0, errors:0, sizes:[]};
  v.addEventListener('waiting',()=>m.waits++);
  v.addEventListener('error',()=>m.errors++);
  function frame(now,f) {
    v.requestVideoFrameCallback(frame);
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
    m.frames.push([Number(second),n,Math.round(performance.timeOrigin+f.expectedDisplayTime)]);
  }
  v.requestVideoFrameCallback(frame);
}"""
PLAYING = """() => {
    const v=document.querySelector('#v');
    return !v.paused && v.readyState>=2 && v.currentTime>0.1;
}"""


def player(browser, *, reference=False, fail_first=False):
    page=browser.new_page(viewport={"width":960, "height":760})
    manifests=[]

    def serve(route):
        url=route.request.url
        if not url.startswith(ORIGIN+"/"):
            return route.abort()
        if reference and url==ORIGIN+"/watch":
            return route.fulfill(path=REFERENCE,content_type="text/html; charset=utf-8")
        if url.split("?")[0]==ORIGIN+"/stream/live.m3u8":
            manifests.append(route.request.resource_type)
            if fail_first and len(manifests)==2:
                # The page's initial probe succeeds. Only the player's first
                # manifest is malformed. All subsequent requests are real.
                return route.fulfill(status=200,content_type="application/vnd.apple.mpegurl",
                                     body="incomplete manifest")
        return route.continue_()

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
        print(f"WATCH reference=0.62.6 failed_manifest=true reports_ok=true stopped={stopped} ready_state={state} requests={len(manifests)}")
        assert stopped and state==0 and len(manifests)==3
        page.locator("#retry").click()
    page.wait_for_function(PLAYING,timeout=12000)
    print(f"WATCH playing=true release={reference} failed_manifest={fail_first} manifests={len(manifests)}")
    page.evaluate(COLLECT)
    return page


def metrics(page,label):
    result=page.evaluate("""() => {
      const q=document.querySelector('#v').getVideoPlaybackQuality();
      return {...window.sample,dropped:q.droppedVideoFrames,total:q.totalVideoFrames};
    }""")
    frames=result.pop("frames")
    groups=[[row for row in frames if row[0]==k] for k in (0,1)]
    gaps=[right[2]-left[2] for left,right in zip(frames,frames[1:])]
    print(f"WATCH client={label} shown={[len(g) for g in groups]} peak_ms={max(gaps,default=0)} stats={result}")
    assert all(len(group)>65 for group in groups) and result["errors"]==0
    assert {720,480}.issubset(result["sizes"])
    assert all(a[0]<=b[0] for a,b in zip(frames,frames[1:]))
    for group in groups:
        assert all(a[1]<=b[1]<720 for a,b in zip(group,group[1:])), "unexpected picture replay"
    return {(clip,n):at for clip,n,at in frames}


def run():
    chrome=shutil.which("google-chrome") or shutil.which("google-chrome-stable")
    assert chrome, "Google Chrome is required for the AVC/AAC browser test"
    with sync_playwright() as pw:
        browser=pw.chromium.launch(headless=True,executable_path=chrome,args=[
            "--disable-backgrounding-occluded-windows","--disable-renderer-backgrounding",
            "--disable-background-timer-throttling","--disable-background-networking"])
        try:
            original=player(browser,reference=True,fail_first=True)
            original.context.close()
            first=player(browser,fail_first=True)
            print("WATCH_READY",flush=True)
            first.wait_for_timeout(2100)
            late=player(browser)
            end=time.monotonic()+26
            done="() => window.sample.frames.some(([clip,n])=>clip===1 && n>=330)"
            while time.monotonic()<end:
                if all(page.evaluate(done) for page in [first,late]):
                    break
                first.wait_for_timeout(200)
            a=metrics(first,"recovered")
            b=metrics(late,"late")
            delta=[abs(a[k]-b[k]) for k in a.keys() & b.keys()]
            assert len(delta)>100, "too few common displayed pictures"
            print(f"WATCH matched={len(delta)} display_delta_ms median={statistics.median(delta)} "
                  f"p99={sorted(delta)[int(.99*len(delta))]} max={max(delta)}")
        finally:
            browser.close()


if __name__=="__main__":
    run()
