"""Two new links during a real broadcast. Hosted runner, generated media only."""
import contextlib
import hashlib
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
from socketserver import BaseRequestHandler, ThreadingTCPServer
import subprocess as sp
import sys
import threading
import time

import numpy as np

import pipeline as ui

ROOT = ui.TMP / 'vrcast-video-links' / 'vrcast-ui-profile'
TOOLS = ROOT / 'tools'
WHEEL = 'yt-dlp==2026.12.6 --hash=sha256:68889fa4cd4a5fc89487cd0c53bb7e33ec1ec8213df249604a6a6bb7adde1992'
TAGS = ('old', 'second-local', 'one', 'two', 'audio', 'expired')
TONES = (440, 712, 910, 1140, 1330, 1510)
COLORS = ((255,0,0), (0,0,255), (255,255,0), (255,0,255), (8,6,17), (0,255,255))


class SilentEndpoint(BaseRequestHandler):
    def handle(self):
        # A local TLS listener receives a handshake and never replies. No
        # certificate, trust store, proxy or external endpoint is involved.
        self.request.settimeout(4)
        if self.request.recv(1)==b'\x16':
            Origin.stalls+=1
            Origin.released.wait(24)


class Origin(BaseHTTPRequestHandler):
    assets = {}
    offline = False
    missed_cache = 0
    reject_next = False
    skipped = [0,0]
    primary = 0
    refused_cache = 0
    require_auth = False
    auth_requests = 0
    higher = 0
    denied = 0
    stalls = 0
    alternate = 0
    block_video = False
    released = threading.Event()

    def log_message(self, *_):
        pass

    def do_GET(self, head=False):
        if self.path=='/one.mp4':
            Origin.primary+=1
        if Origin.reject_next and self.path in ('/one.mp4','/two.mp4'):
            Origin.skipped[int(self.path=='/two.mp4')]+=1
            self.send_error(401)
            return
        if Origin.offline:
            Origin.missed_cache+=1
            self.send_error(503)
            return
        if self.path=='/higher.mp4':
            Origin.higher+=1
        if self.path in ('/two.m4a','/two.mp4'):
            expected='sound' if self.path.endswith('.m4a') else 'picture'
            if self.headers.get('Referer')!=f'http://127.0.0.1:{self.server.server_port}/{expected}':
                self.send_error(403)
                return
        if self.path=='/one.mp4' and Origin.require_auth:
            Origin.auth_requests+=1
            self.send_error(401)
            return
        if self.path=='/refused.mp4':
            Origin.refused_cache+=1
            self.send_error(403)
            return
        if self.path=='/two.mp4' and Origin.block_video:
            self.send_response(302)
            self.send_header('Location',f'https://127.0.0.1:{Origin.tls_port}/blocked.mp4')
            self.send_header('Content-Length','0')
            self.end_headers()
            return
        if self.path=='/combined.mp4':
            Origin.alternate += 1
        if self.path == '/expired.mp4':
            Origin.denied += 1
            (TOOLS/'expired.denied').touch()
            self.send_error(403)
            return
        asset = self.assets.get(self.path)
        if asset is None:
            self.send_error(404)
            return
        r = re.fullmatch(r'bytes=(\d+)-(\d*)', self.headers.get('Range',''))
        lo,hi = (int(r[1]), min(int(r[2] or len(asset)-1),len(asset)-1)) if r else (0,len(asset)-1)
        if lo > hi:
            self.send_error(416)
            return
        self.send_response(206 if r else 200)
        if r:
            self.send_header('Content-Range',f'bytes {lo}-{hi}/{len(asset)}')
        self.send_header('Accept-Ranges','bytes')
        self.send_header('Content-Length',str(hi+1-lo))
        self.send_header('Content-Type','audio/mp4' if self.path.endswith('.m4a') else 'video/mp4')
        self.end_headers()
        if not head:
            with contextlib.suppress(BrokenPipeError,ConnectionResetError):
                self.wfile.write(asset[lo:hi+1])

    def do_HEAD(self):
        self.do_GET(True)


def fixtures(port):
    ui.PROFILE = ROOT
    app_port = ui.prepare()
    cfg = json.loads((ROOT/'config.json').read_text('utf-8'))
    cfg.update(quality='480p',mediaQuality='480p',fps=30,mediaFps=30,videoBitrate=1500,mediaVolume=1)
    (ROOT/'config.json').write_text(json.dumps(cfg),'utf-8')
    TOOLS.mkdir(exist_ok=True)
    spec = ROOT / 'wheel.txt'
    spec.write_text(WHEEL+'\n','ascii')
    sp.run([sys.executable,'-m','pip','install','-q','--no-deps','--only-binary=:all:',
            '--require-hashes','-r',str(spec)],check=True)
    sp.run(['rustc','--edition=2021',str(Path(__file__).with_name('extractor_fixture.rs')),
            '-o',str(TOOLS / ('yt-dlp.exe' if ui.WINDOWS else 'yt-dlp'))],check=True)
    os.environ['VRCAST_QA_PYTHON'] = sys.executable
    base=f'http://127.0.0.1:{port}/'
    for i,tag in enumerate(TAGS[2:],2):
        formats=[]
        kinds={'two':['video','audio','av'],'one':['av','higher'],'audio':['audio']}
        for kind in kinds.get(tag,['av']):
            name='renewed' if tag=='expired' else 'combined' if tag=='two' and kind=='av' else 'higher' if kind=='higher' else tag
            asset=name+('.m4a' if kind=='audio' else '.mp4')
            url=base+asset
            cmd=['ffmpeg','-v','error']
            spec={'format_id':kind,'url':url,'ext':asset.split('.')[-1],'vcodec':'none','acodec':'none'}
            if tag=='two' and kind in ('video','audio'):
                spec['http_headers']={'Referer':base+('sound' if kind=='audio' else 'picture')}
            if kind!='audio':
                color='%02x%02x%02x'%COLORS[i]
                # With equal dimensions yt-dlp's bv* may prefer the muxed
                # file outright. Exercise a separate high rendition with an
                # independently encoded lower resolution fallback.
                width,height={'combined':(160,90),'higher':(1280,720)}.get(name,(320,180))
                signal=f'color=c=0x{color}:size={width}x{height}:rate=30'
                if name=='higher':
                    signal+=',drawbox=x=96:y=96:w=240:h=180:color=0x00ff00:t=fill'
                cmd+=['-f','lavfi','-i',signal]
                spec.update(vcodec='avc1.42001e',width=width,height=height,fps=30)
            if kind!='video':
                cmd+=['-f','lavfi','-i',f'sine=frequency={TONES[i]}:sample_rate=48000']
                spec.update(acodec='mp4a.40.2',abr=128)
            sp.run(cmd+['-t','36','-c:v','libx264','-threads','2','-preset','ultrafast','-g','15',
                        '-c:a','aac','-movflags','+faststart',str(ROOT/asset)],check=True)
            Origin.assets['/'+asset]=(ROOT/asset).read_bytes()
            formats.append(spec)
        # Even the extractor's fallback page is loopback-only.
        info={'title':'Synthetic '+tag,'id':tag,'duration':36,'webpage_url':base+'unavailable',
              'extractor':'generic','extractor_key':'Generic','formats':formats}
        if tag=='expired':
            (TOOLS/'renewed.json').write_text(json.dumps(info),'utf-8')
            formats[0]['url']=base+'expired.mp4'
        (TOOLS/(tag+'.json')).write_text(json.dumps(info),'utf-8')
        if tag=='two':
            info['id']='cached'
            formats[0]['url']=base+'refused.mp4'
            (TOOLS/'cached.json').write_text(json.dumps(info),'utf-8')
    return app_port


def tail(path, count):
    if not path.exists() or path.stat().st_size<count:
        return None
    with path.open('rb') as f:
        f.seek(-count,2)
        return f.read(count)


def observe(viewer, index, seconds=9,output=ROOT,*,reference_stall_count=None):
    until=time.monotonic()+seconds
    observed=None
    good=0
    while time.monotonic()<until:
        if viewer.poll() is not None:
            # Only the historical control can end the subscription. Require
            # an actual failed handshake on the second link to attribute it.
            if reference_stall_count is not None and Origin.stalls>reference_stall_count:
                print('LINK_REFERENCE subscriber_exited',viewer.returncode,flush=True)
                return False
            raise AssertionError('the persistent HLS decoder exited')
        rgb=tail(output/'seen.rgb',64*36*3*4)
        pcm=tail(output/'seen.pcm',8000)
        if rgb and pcm:
            pixels=np.frombuffer(rgb,np.uint8).reshape((4,36,64,3))[:,17:19,30:34].mean((0,1,2))
            samples=np.frombuffer(pcm,'<i2').astype(float)
            hz=int(np.argmax(np.abs(np.fft.rfft(samples*np.hanning(len(samples))))))*2
            observed=(pixels.round().astype(int).tolist(),hz)
            if abs(hz-TONES[index])<=3 and np.max(np.abs(pixels-COLORS[index]))<42 and samples.std()>120:
                if good and (output/'seen.rgb').stat().st_size>good+64*36*3*6:
                    print('LINK_VIEW source',TAGS[index],'center_rgb_hz',observed,'same_decoder',True,flush=True)
                    return True
                if not good:
                    good=(output/'seen.rgb').stat().st_size
            else:
                good=0
        time.sleep(.15)
    print('LINK_VIEW missing',TAGS[index],'last_center_rgb_hz',observed,flush=True)
    return False


def subscribe(port,output):
    url=f'http://127.0.0.1:{port}/stream/live.m3u8'
    cmd=['ffmpeg','-nostdin','-v','error','-xerror','-threads','2','-live_start_index','-2','-i',url,
         '-map','0:v:0','-vf','scale=64:36:flags=area','-fps_mode','passthrough',
         '-pix_fmt','rgb24','-threads:v','1','-flush_packets','1','-f','rawvideo',str(output/'seen.rgb'),
         '-map','0:a:0','-ac','1','-ar','8000','-flush_packets','1','-f','s16le',str(output/'seen.pcm')]
    return sp.Popen(cmd)


def stream_continuity(tracks):
    """Check all the decoded samples between successful cue detections."""
    for label,seq,step in [('video',tracks[256],3000),('audio',tracks[257],1920)]:
        gaps=[(i,round((t-seq[0])/90),round((u-t)/90,2)) for i,(t,u) in enumerate(zip(seq,seq[1:]))
              if abs(u-t-step)>9]
        print('LINK_PTS',label,'packets',len(seq),'irregular',len(gaps),gaps[:6],flush=True)
    # On Windows the decoder may be terminated in the middle of the final
    # write. Score whole frames and 20 ms audio blocks only.
    raw=np.fromfile(ROOT/'seen.rgb',np.uint8)
    frames=raw[:len(raw)//6912*6912].reshape(-1,36,64,3)
    center=frames[:,17:19,30:34].mean((1,2))
    dist=np.abs(center[:,None,:]-np.asarray(COLORS)).max(axis=2)
    video=np.argmin(dist,axis=1)
    video[dist.min(axis=1)>42]=-1
    samples=np.fromfile(ROOT/'seen.pcm','<i2').astype(float)
    windows=np.lib.stride_tricks.sliding_window_view(samples,160)[::80]
    bins=np.abs(np.fft.rfft(windows*np.hanning(160),axis=1))
    distance=np.abs((bins.argmax(axis=1)*50)[:,None]-np.asarray(TONES))
    tones=distance.argmin(axis=1)
    tones[(windows.std(axis=1)<120)|(distance.min(axis=1)>35)]=-1
    sounding=np.flatnonzero(np.abs(samples)>120)
    longest=np.diff(sounding).argmax()
    quiet=round((sounding[longest+1]-sounding[longest]-1)/8,3)

    def changes(values,period,start=0):
        events=[]
        for i,k in enumerate(values[start:-2],start):
            if k>=0 and (not events or events[-1][0]!=k) and values[i+1]==k==values[i+2]:
                events.append((int(k),round(i*period,1)))
        return events
    # -live_start_index -2 also returns the tail of the startup poster.
    # Its dark centre overlaps the audio-only background, but it contains
    # no 1330 Hz tone. Keep the original timebase on both streams.
    first=int(np.flatnonzero(video==0)[0])
    assert first<=90 and np.all((video[:first]<0)|(video[:first]==4))
    pictures=changes(video,1000/30,first)
    audio=changes(tones,10)
    offsets=[round(a-v,1) for (j,a),(k,v) in zip(audio,pictures) if j==k]
    print('LINK_CONTINUITY frames',len(frames),'poster',first,'invalid',int(np.count_nonzero(video[first:]<0)),
          'quiet_ms',quiet,'at_ms',round(sounding[longest]/8),'relative_audio_ms',offsets,flush=True)
    print('LINK_CUES video',pictures[:16],'audio',audio[:16],flush=True)
    expected=[0,2,3,0,3,4,5,1,2,1]
    assert [i for i,_ in pictures]==[i for i,_ in audio]==expected
    assert len(tracks[256])>500 and len(tracks[257])>800
    assert np.all(video[first:]>=0) and quiet<=25 and max(map(abs,offsets))<=85
    assert all(abs(u-t-step)<=9 for pid,step in ((256,3000),(257,1920))
               for t,u in zip(tracks[pid],tracks[pid][1:]))


def verify_input_change(app,viewer):
    # Independent marker within the 720p source. A resized SD image and a
    # correctly changed encoder profile alone cannot pass this assertion.
    assert Origin.higher==0
    app.click('playerSettings')
    app.wait('show online quality',lambda f,s:f['panel']=='Quality')
    if 'quality720p' not in app.frame()['rects']:
        app.click('qualityAdvancedSummary')
    missing=False
    for action,hd in [('quality720p',True),('eco',False)]:
        before=app.frame()['state']
        app.click(action)
        now=app.wait('live input '+action,lambda f,s:s['running'] and s['current']==2
            and not s['pending'] and not s['replacing'] and s['handoffs']==before['handoffs']+1
            and s['profile']['quality']==('720p' if hd else '480p'))['state']
        until=time.monotonic()+7
        matched=0
        prior=0
        while time.monotonic()<until:
            assert viewer.poll() is None
            rgb=tail(ROOT/'seen.rgb',64*36*3*4)
            size=(ROOT/'seen.rgb').stat().st_size
            if rgb and size>prior:
                pixels=np.frombuffer(rgb,np.uint8).reshape((4,36,64,3))[:,6:11,6:15].mean((0,1,2))
                expected=(0,255,0) if hd else COLORS[2]
                matched=matched+1 if np.max(np.abs(pixels-expected))<38 else 0
                prior=size
                if matched>=2:
                    break
            time.sleep(.15)
        print('LINK_INPUT',action,'requests_hd',Origin.higher,'matched',matched,
              'profile',now['profile']['quality'],'marker',pixels.round().astype(int).tolist(),flush=True)
        missing|=matched<2
    app.escape()
    app.wait('online quality closed',lambda f,s:f['panel']=='None')
    assert observe(viewer,2)
    return not missing and Origin.higher>0


def release_control(origin):
    # Unmodified 0.62.6 backend, on the very same guest and FFmpeg. Use
    # loopback watch pages so even a page fallback stays in the fixture.
    blob=sp.check_output(['git','rev-parse','HEAD:src/server.js'],text=True).strip()
    assert blob=='8830edcaeaac06ae8ff420926c493397d5bbd95f'
    home=ROOT.parent/'release-control'
    home.mkdir(mode=0o700)
    port=ui.free_port()
    cfg=json.loads((ROOT/'config.json').read_text('utf-8-sig'))
    cfg.update(port=port,outputMode='local',lanAccess=False,deliveryAuto=False)
    (home/'config.json').write_text(json.dumps(cfg),'utf-8')
    env=dict(os.environ,VRCAST_PORT=str(port),VRCAST_RTSP_PORT=str(port+1),VRCAST_NO_UPDATE='1',
             VRCAST_DATA_DIR=str(home),VRCAST_TOOLS_DIR=str(TOOLS),VRCAST_QA_RELEASE_ORIGIN=origin)
    old=sp.Popen(['node','../src/server.js'],env=env,stdout=sp.DEVNULL,stderr=sp.DEVNULL)
    def call(path,body=None):
        conn=HTTPConnection('127.0.0.1',port,timeout=12)
        try:
            conn.request('POST' if body is not None else 'GET',path,
                         json.dumps(body) if body is not None else None,{'Content-Type':'application/json'})
            reply=conn.getresponse()
            payload=reply.read()
            assert reply.status in (200,201),(path,reply.status)
            return json.loads(payload)
        finally:
            conn.close()
    viewer=None
    try:
        for _ in range(120):
            assert old.poll() is None
            try:
                assert call('/api/status?logs=0')['appVersion']=='0.62.6'
                break
            except OSError:
                time.sleep(.15)
        else:
            raise AssertionError('reference startup')
        local=call('/api/queue/local',{'paths':[str(ROOT/'clip.mp4'),str(ROOT/'next.mp4')]})['added']
        assert len(local)==2 and all(not row.get('unavailable') for row in local)
        call('/api/start/queue',{'id':local[0]['id']})
        for _ in range(120):
            if (home/'run'/'hls'/'live.m3u8').is_file():
                break
            time.sleep(.12)
        print('LINK_REFERENCE backend=0.62.6 api=true',flush=True)
        viewer=subscribe(port,home)
        assert observe(viewer,0,14,home)
        ids=[call('/api/queue',{'url':origin+'/watch?v='+v})['added'][0]['id']
             for v in ('vrcTest001a','vrcTest002b')]
        call('/api/playback',{'action':'jump','id':ids[0]})
        assert observe(viewer,2,14,home)
        tls,combined=Origin.stalls,Origin.alternate
        start=time.monotonic()
        call('/api/playback',{'action':'jump','id':ids[1]})
        ok=observe(viewer,3,18,home,reference_stall_count=tls)
        assert old.poll() is None, 'reference server exited'
        assert call('/api/status?logs=0')['appVersion']=='0.62.6'
        print('LINK_REFERENCE second_viewed',ok,'tls_stalls',Origin.stalls-tls,
              'alternate_requests',Origin.alternate-combined,'elapsed_ms',round((time.monotonic()-start)*1000),flush=True)
        assert Origin.stalls>tls or ok
    finally:
        if viewer is not None:
            viewer.terminate()
            viewer.wait(timeout=6)
        with contextlib.suppress(Exception):
            call('/api/shutdown',{})
        try:
            old.wait(timeout=10)
        except sp.TimeoutExpired:
            old.terminate()
            old.wait(timeout=5)


def exercise(app,port):
    app.ready()
    app.frame(import_test_clip=True)
    seed=app.wait('old queue ready',lambda f,s:s['queue']==2 and not s['running'])
    app.click('item:'+seed['state']['queueOrder'][0],fraction=.44)
    app.click('goLive')
    app.wait('original file live',lambda f,s:s['running'] and s['current']==0 and (s['elapsed'] or 0)>.4)
    viewer=subscribe(port,ROOT)
    failed=[]
    stop=threading.Event()
    pool=ThreadPoolExecutor(max_workers=1)
    try:
        assert observe(viewer,0,12)
        wire=pool.submit(ui.source_packets,port,stop)
        order=seed['state']['queueOrder']
        def append(index):
            nonlocal order
            app.click('mediaUrl')
            app.frame(edit_fixture='link-'+TAGS[index])
            app.key('ctrl+v')
            if index%2:
                app.click('addButton')
            else:
                app.key('Return')
            app.wait('add '+TAGS[index],lambda f,s:s['queue']==index+1 and not s['adding'] and s['running'])
            updated=app.frame()['state']['queueOrder']
            assert updated[:-1]==order and len(set(updated))==index+1
            order=updated
            print('LINK_ADD',TAGS[index],len(order),flush=True)
        append(2)
        append(3)
        for index in (2,3,0,3,4,5,1):
            retry=index==3 and Origin.block_video
            if index==4:
                append(4)
                append(5)
            frame=app.frame()
            assert frame['state']['queueOrder']==order and frame['state']['running']
            started=time.monotonic()
            app.click('item:'+order[index],fraction=.44)
            if retry:
                # The outgoing source must continue to reach the original
                # decoder while the new address accepts TCP but sends nothing.
                prior=(ROOT/'seen.rgb').stat().st_size
                assert observe(viewer,0,3.4)
                assert (ROOT/'seen.rgb').stat().st_size>prior
                print('LINK_WAIT outgoing_continued',True,'stall_count',Origin.stalls,flush=True)
            until=time.monotonic()+8
            while time.monotonic()<until:
                s=app.frame()['state']
                if s['current']==index and not s['opening'] and (s['elapsed'] or 0)>.35:
                    break
                time.sleep(.12)
            else:
                failed.append(TAGS[index])
                print('LINK_SELECTION failed',TAGS[index],{k:s.get(k) for k in
                    ('current','opening','selectedIndex','busy','running','failedSource')},flush=True)
                continue
            if not observe(viewer,index):
                failed.append(TAGS[index])
            if index==2 and os.environ.get('VRCAST_LINK_QUALITY')=='1':
                if not verify_input_change(app,viewer):
                    failed.append('quality-input')
            if index==3:
                print('LINK_ROUTE second_attempt',retry,'stalls',Origin.stalls,
                      'alternate_requests',Origin.alternate,'viewer_ms',round((time.monotonic()-started)*1000),flush=True)
                if retry:
                    assert Origin.stalls>0 and Origin.alternate>0
                else:
                    assert Origin.alternate==0
                    Origin.block_video=True
        def attempts(path):
            return len(path.read_bytes().splitlines()) if path.exists() else 0
        opened={name:attempts(TOOLS/(name+'.resolve')) for name in TAGS[2:]}
        refreshed=attempts(TOOLS/'expired.refresh')
        print('LINK_SUMMARY attempts',opened,'denied',Origin.denied,'refreshed',refreshed,'missing',failed,flush=True)
        assert Origin.denied>0 and refreshed==1 and not failed
        # A permanent refusal occurs after the desktop action succeeded.
        # Confirm both the notice and what the still-connected viewer sees.
        Origin.require_auth=True
        try:
            app.click('item:'+order[2],fraction=.44)
            app.wait('failed selection rolls back with a notice',lambda f,s:s['queueIssue']=='denied'
                and s['error'] and s['current']==1 and s['running'] and not s['opening']
                and s['selectedIndex'] is None)
            assert observe(viewer,1)
            assert attempts(TOOLS/'one.resolve')==opened['one'] and Origin.auth_requests==1
        finally:
            Origin.require_auth=False
        for button,index in [('nextTrack',2),('previousTrack',1)]:
            app.click(button)
            app.wait(button+' after rejection',lambda f,s:s['running'] and not s['opening']
                     and s['queueOrder']==order and s['current']==index and not s['queueIssue'] and not s['error'])
            assert observe(viewer,index)
        print('LINK_RECOVERY refused_once=true notice=true previous_audio_video=true next_previous=true',flush=True)
    finally:
        stop.set()
        if viewer.poll() is None:
            viewer.terminate()
        viewer.wait(timeout=6)
        pool.shutdown()
    stream_continuity(wire.result())
    app.click('stopLive')
    app.wait('stop mixed queue',lambda f,s:not s['running'] and s['queue']==6)
    return order


def delayed_controls(app,order):
    # Fresh process, no resolution cache. Hold the extractor before it
    # returns media URLs. The original source remains on air.
    hold=TOOLS/'two.hold'
    held=TOOLS/'two.held'
    app.click('item:'+order[0],fraction=.44)
    app.click('goLive')
    app.wait('original live again',lambda f,s:s['running'] and s['current']==0 and (s['elapsed'] or 0)>.55)
    hold.touch()
    def blocked():
        count=held.stat().st_size if held.exists() else 0
        app.click('item:'+order[3],fraction=.44)
        app.wait('extractor held',lambda f,s:held.is_file() and held.stat().st_size>count,5)

    def within(duration,check):
        end=time.monotonic()+duration
        while time.monotonic()<end:
            if check(app.frame()['state']):
                return True
            time.sleep(.09)
        return False

    try:
        blocked()
        app.click('togglePause')
        paused=within(1.7,lambda s:s['current']==0 and s['paused'])
        app.click('item:'+order[1],fraction=.44)
        selected=within(2.5,lambda s:s['current']==1 and not s['opening'] and not s['paused'])
        print('LINK_PENDING paused',paused,'newer_played',selected,'held',hold.is_file(),flush=True)
        if selected:
            blocked()
            app.click('item:'+order[0],fraction=.44)
        app.click('stopLive')
        app.wait('Stop while resolving',lambda f,s:not s['running'],4)
    finally:
        hold.unlink(missing_ok=True)
    restarted=within(3.2,lambda s:s['running'] or s['opening'])
    print('LINK_PENDING restarted_after_stop',restarted,flush=True)
    assert paused and selected and not restarted


def missing_local_controls(port,order):
    # Move only this fixture's disposable second file, between launches,
    # so the first entry and the first remote one are separated by a hole.
    absent=ROOT/'next.not-connected'
    (ROOT/'next.mp4').rename(absent)
    home=ROOT.parent/'missing-control'
    home.mkdir(mode=0o700)
    viewer=app=None
    try:
        app=ui.Live()
        app.ready()
        app.wait('missing entry kept',lambda f,s:s['queueOrder']==order and not s['running'])
        app.click('goLive')
        app.wait('start without stale selection',lambda f,s:s['running'] and s['current']==0 and (s['elapsed'] or 0)>.55)
        viewer=subscribe(port,home)
        assert observe(viewer,0,12,home)
        app.click('nextTrack')
        app.wait('Next skips missing local',lambda f,s:s['running'] and s['current']==2 and not s['opening'])
        assert observe(viewer,2,12,home)
        app.click('item:'+order[0],fraction=.44)
        assert observe(viewer,0,12,home)
        app.click('remove:'+order[0])
        app.wait('removal skips missing local',lambda f,s:s['running'] and s['current']==1
                 and s['queueOrder']==order[1:] and not s['opening'])
        assert observe(viewer,2,12,home)
        print('LINK_MISSING next=true delete_current=true same_decoder=true',flush=True)
        app.click('stopLive')
        app.wait('stop after removal',lambda f,s:not s['running'])
    finally:
        if viewer is not None:
            viewer.terminate()
            viewer.wait(timeout=6)
        if app is not None:
            app.stop()
        absent.rename(ROOT/'next.mp4')


def consecutive_failures(port,order):
    # Both pages resolve and the controls accept the items. Only the
    # decoder of each prepared source learns about the failed inputs.
    home=ROOT.parent/'next-after-errors'
    home.mkdir(mode=0o700)
    viewer=app=None
    Origin.reject_next=True
    try:
        app=ui.Live()
        app.ready()
        app.wait('queue for auto progression',lambda f,s:s['queueOrder']==order[1:])
        app.click('item:'+order[1],fraction=.44)
        app.click('goLive')
        app.wait('starting from old local',lambda f,s:s['running'] and s['current']==0 and (s['elapsed'] or 0)>.55)
        viewer=subscribe(port,home)
        assert observe(viewer,1,12,home)
        app.click('seekBar',fraction=.90)
        app.wait('close to end',lambda f,s:s['running'] and (s['elapsed'] or 0)>38)
        end=time.monotonic()+14
        while time.monotonic()<end:
            s=app.frame()['state']
            if s['current']==3 and s['running'] and not s['opening']:
                break
            time.sleep(.12)
        print('LINK_SKIP attempts',Origin.skipped,'current',s['current'],'running',s['running'],
              'opening',s['opening'],'decoder_alive',viewer.poll() is None,flush=True)
        assert s['current']==3 and s['running'] and s['queueOrder']==order[1:] and Origin.skipped==[1,1]
        assert observe(viewer,4,10,home)
        app.click('stopLive')
        app.wait('stopped after skipped sources',lambda f,s:not s['running'])
    finally:
        Origin.reject_next=False
        if viewer is not None:
            viewer.terminate()
            viewer.wait(timeout=6)
        if app is not None:
            app.stop()


def open_list(app):
    app.click('mediaUrl')
    app.key('ctrl+a')
    app.frame(edit_fixture='link-list')
    app.key('ctrl+v')
    app.key('Return')
    app.wait('confirm a twelve-item list',lambda f,s:f['panel']=='Add' and
             all(k in f['rects'] for k in ('addDialogClose','addSingle','addConfirm')))


def cached_controls(port,order):
    # Keep one local title and the first remote one. Select the second
    # from the middle of a list, never the first entry by accident.
    app=ui.Live()
    try:
        app.ready()
        app.wait('old queue persisted after removal',lambda f,s:s['queueOrder']==order[1:])
        for i in (5,4,3):
            app.click('remove:'+order[i])
            app.wait('remove fixture '+str(i),lambda f,s:s['queueOrder']==order[1:i])
        open_list(app)
        app.click('addDialogClose')
        app.wait('cancel list',lambda f,s:f['panel']=='None' and not s['adding'] and s['queueOrder']==order[1:3])
        open_list(app)
        app.click('addSingle')
        final=app.wait('add only requested fourth entry',lambda f,s:f['panel']=='None' and not s['adding']
                       and s['queue']==3 and s['queueOrder'][:2]==order[1:3])['state']['queueOrder']
    finally:
        app.stop()
    prior,refused=Origin.alternate,Origin.refused_cache
    sp.run(['cargo','test','--offline','--locked','--lib',
            'library::tests::prefetch_two_new_desktop_rows_while_the_viewer_is_offline',
            '--','--ignored','--exact','--nocapture'],check=True,timeout=72)
    assert Origin.refused_cache>refused and Origin.alternate>prior
    home=ROOT.parent/'cached-control'
    home.mkdir(mode=0o700)
    viewer=app=None
    Origin.offline=True
    try:
        app=ui.Live()
        app.ready()
        app.wait('cold queue after download',lambda f,s:s['queueOrder']==final and not s['running'])
        app.click('item:'+final[0],fraction=.44)
        app.click('goLive')
        app.wait('local from disk',lambda f,s:s['running'] and s['current']==0 and (s['elapsed'] or 0)>.5)
        viewer=subscribe(port,home)
        assert observe(viewer,1,12,home)
        for i in (1,2,1,0):
            app.click('item:'+final[i],fraction=.44)
            app.wait('offline switch '+str(i),lambda f,s:s['running'] and s['current']==i and not s['opening'])
            assert observe(viewer,i+1,12,home)
        assert Origin.missed_cache==0
        print('LINK_DISK same_decoder=true movies=2 old_restored=true media_requests=0',flush=True)
        app.click('stopLive')
        app.wait('stopped after offline queue',lambda f,s:not s['running'])
        open_list(app)
        app.click('addConfirm')
        added=app.wait('add whole list',lambda f,s:f['panel']=='None' and not s['adding']
                       and s['queue']==15 and s['queueOrder'][:3]==final)['state']['queueOrder']
        assert len(set(added))==15
        print('LINK_LIST cancel=true single=4 all=12 unique=15',flush=True)
    finally:
        Origin.offline=False
        if viewer is not None:
            viewer.terminate()
            viewer.wait(timeout=6)
        if app is not None:
            app.stop()


def damaged_cache_controls(port):
    # This profile, key and source are created above inside RUNNER_TEMP.
    # Retain the actual downloaded file and restore it between launches.
    source=b'https://www.youtube.com/watch?v=vrcTest001a'
    key='u'+hashlib.sha1(source,usedforsecurity=False).hexdigest()[:24]
    path=ROOT/'media-cache'/key/'source.mp4'
    assert ROOT.resolve().is_relative_to(ui.TMP.resolve()) and path.resolve().is_relative_to(ROOT.resolve())
    assert path.is_file() and 1024<path.stat().st_size<4*1024*1024
    clean=path.read_bytes()
    full=(ROOT/'one.mp4').read_bytes()
    # Metadata describes both streams and the original duration but the
    # interleaved payload is gone, as after a partially restored old cache.
    broken=full[:full.index(b'mdat')+4]
    assert b'moov' in broken and 1024<len(broken)<len(full)
    home=ROOT.parent/'damaged-cache-control'
    home.mkdir(mode=0o700)
    viewer=app=None
    path.write_bytes(broken)
    try:
        info=json.loads(sp.check_output(['ffprobe','-v','quiet','-show_entries',
            'stream=codec_type:format=duration','-of','json',str(path)],timeout=6))
        assert {s['codec_type'] for s in info['streams']}=={'audio','video'}
        assert float(info['format']['duration'])>=35
        app=ui.Live()
        app.ready()
        order=app.wait('same desktop queue',lambda f,s:s['queue']==15)['state']['queueOrder']
        app.click('item:'+order[0],fraction=.44)
        app.click('goLive')
        app.wait('original file before damaged cache',lambda f,s:s['running'] and s['current']==0 and (s['elapsed'] or 0)>.55)
        viewer=subscribe(port,home)
        assert observe(viewer,1,12,home)
        prior=Origin.primary
        app.click('item:'+order[1],fraction=.44)
        seen=observe(viewer,2,12,home)
        state=app.frame()['state']
        print('LINK_DAMAGED streams=2 viewed',seen,'requests',Origin.primary-prior,
              'current',state['current'],'notice',state['queueIssue'],'decoder_alive',viewer.poll() is None,flush=True)
        assert seen and state['current']==1 and state['running'] and state['queueOrder']==order
        assert Origin.primary>prior and not state['queueIssue']
        assert path.read_bytes()==broken
        app.click('item:'+order[2],fraction=.44)
        assert observe(viewer,3,12,home)
        app.click('stopLive')
        app.wait('stopped after damaged file',lambda f,s:not s['running'])
    finally:
        if viewer is not None:
            viewer.terminate()
            viewer.wait(timeout=6)
        if app is not None:
            app.stop()
        path.write_bytes(clean)


def main():
    ui.check_environment()
    assert os.environ['VRCAST_QA_LINKS']=='1'
    ROOT.mkdir(mode=0o700,parents=True)
    with ThreadingHTTPServer(('127.0.0.1',0), Origin) as server, ThreadingTCPServer(('127.0.0.1',0),SilentEndpoint) as tls:
        app_port=fixtures(server.server_port)
        Origin.tls_port=tls.server_address[1]
        threading.Thread(target=tls.serve_forever,daemon=True).start()
        threading.Thread(target=server.serve_forever,daemon=True).start()
        try:
            app=ui.Live()
            try:
                order=exercise(app,app_port)
            finally:
                app.stop()
            prior,refused=Origin.alternate,Origin.refused_cache
            try:
                sp.run(['cargo','test','--offline','--locked','--lib',
                        'library::tests::cache_recovers_a_denied_split_media_file_without_publishing_a_partial',
                        '--','--ignored','--exact','--nocapture'],check=True,timeout=80)
            finally:
                print('LINK_CACHE denied',Origin.refused_cache-refused,'combined',Origin.alternate-prior,flush=True)
            assert Origin.refused_cache>refused and Origin.alternate>prior
            app=ui.Live()
            try:
                app.ready()
                app.wait('same queue after restart',lambda f,s:s['queueOrder']==order and not s['running'])
                delayed_controls(app,order)
            finally:
                app.stop()
            missing_local_controls(app_port,order)
            if os.environ.get('VRCAST_LINK_NEXT')=='1':
                consecutive_failures(app_port,order)
            if os.environ.get('VRCAST_LINK_LIBRARY')=='1':
                cached_controls(app_port,order)
                if os.environ.get('VRCAST_LINK_DAMAGED')=='1':
                    damaged_cache_controls(app_port)
            # Evaluate the unmodified baseline last. A failure during
            # reference startup must not skip the candidate's controls.
            if os.environ.get('VRCAST_LINK_REFERENCE')=='1':
                release_control(f'http://127.0.0.1:{server.server_port}')
        finally:
            Origin.released.set()
            server.shutdown()
            tls.shutdown()


if __name__=='__main__':
    main()
