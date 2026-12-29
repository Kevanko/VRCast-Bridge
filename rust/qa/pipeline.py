"""Exercise a real GPUI window and stream on disposable hosted desktops."""
import ctypes
from ctypes import wintypes as wt
import json
import os
from pathlib import Path
import socket
import subprocess as sp
import time
import psutil
from urllib.request import build_opener, ProxyHandler

from compare import Desktop, TMP, WINDOWS, reference
from ports import free_port

PROFILE = TMP / 'vrcast-ui-profile'
LIVE_SOURCES = os.environ.get('VRCAST_QA_LIVE_SOURCES')=='1'
if WINDOWS:
    UI = ctypes.windll.user32
    UI.SetProcessDPIAware()
    for api in (UI.FindWindowW, UI.GetForegroundWindow, UI.WindowFromPoint, UI.GetAncestor):
        api.restype = wt.HWND


def check_environment():
    assert os.environ.get('GITHUB_ACTIONS') == 'true'
    assert os.environ.get('RUNNER_ENVIRONMENT') == 'github-hosted'
    assert os.environ.get('VRCAST_OFFLINE') == '1'
    assert os.environ.get('VRCAST_NO_OPEN') == '1'


def prepare():
    for name, pattern, freq in [('clip.mp4', 'testsrc2', 440), ('next.mp4', 'smptebars', 712)]:
        color = 'red' if name == 'clip.mp4' else 'blue'
        sp.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', f'{pattern}=size=320x180:rate=30',
                '-f', 'lavfi', '-i', f'sine=frequency={freq}:sample_rate=48000',
                '-f', 'lavfi', '-i', f'sine=frequency={freq+100}:sample_rate=48000', '-t', '45',
                '-map','0:v','-map','1:a','-map','2:a','-metadata:s:a:0','language=rus','-metadata:s:a:1','language=eng',
                '-vf', f'drawbox=x=136:y=74:w=48:h=32:color={color}:t=fill',
                '-codec:v', 'libx264', '-threads', '2', '-preset', 'ultrafast', '-g', '15',
                '-codec:a', 'aac', str(PROFILE / name)], check=True)
        (PROFILE / name).with_suffix('.ru.srt').write_text('1\n00:00:00,000 --> 00:00:34,000\nCI subtitles\n\n', encoding='utf-8')
    port = free_port()
    (PROFILE / 'config.json').write_text(json.dumps({
        'port': port, 'outputMode': 'local', 'deliveryAuto': False, 'lanAccess': False,
        **({'captureMode':'monitor','audioMode':'none'} if LIVE_SOURCES else {}),
        'encoderMode': 'cpu', 'quality': '720p', 'mediaQuality': '720p', 'videoBitrate': 0,
        'fps': 60, 'mediaFps': 60, 'theme': 'midnight', 'uiLang': 'ru', 'closeToTray': False,
    }), encoding='utf-8')
    return port


def xdo(*args):
    return sp.check_output(['xdotool', *[str(arg) for arg in args]], text=True, timeout=5).strip()


class Live(Desktop):
    def __init__(self):
        env = dict(os.environ, VRCAST_DATA_DIR=str(PROFILE), VRCAST_TOOLS_DIR=str(PROFILE / 'tools'),
                   VRCAST_NO_UPDATE='1',VRCAST_QA_TRAY='1')
        self.environment=env
        super().__init__('--pipeline-probe', env=env)
        self.n = 0

    def frame(self, **kw):
        self.n += 1
        w,h = (980,640) if WINDOWS else (1180,760)
        return self.send(str(self.n), w, h, 250, keep=True, **kw)

    def window(self):
        hwnd = wt.HWND(UI.FindWindowW(None, self.title))
        pid = wt.DWORD()
        UI.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        assert pid.value == self.p.pid and UI.IsWindowVisible(hwnd)
        if UI.GetForegroundWindow()!=hwnd.value:
            UI.SetForegroundWindow(hwnd)
            time.sleep(.15)
        assert UI.GetForegroundWindow()==hwnd.value, 'Only the disposable GPUI window is allowed'
        return hwnd

    def tap(self, x, y, clicks=1):
        if not WINDOWS:
            if clicks > 1:
                return xdo('mousemove', x, y, 'click', '--repeat', clicks, '--delay', 60, 1)
            return xdo('mousemove', x, y, 'mousedown', 1, 'mouseup', 1)
        hwnd = self.window()
        assert UI.GetAncestor(wt.HWND(UI.WindowFromPoint(wt.POINT(x,y))), 2)==hwnd.value
        assert UI.SetCursorPos(x,y)
        time.sleep(.04)
        for i in range(clicks):
            if i:
                time.sleep(.06)
            UI.mouse_event(2,0,0,0,0)
            time.sleep(.04)
            UI.mouse_event(4,0,0,0,0)

    def reopen_existing(self):
        state=self.frame()['state']
        assert state['trayAttached']
        icon=state['trayIcon']
        hwnd=self.window()
        if icon:
            self.click('closeActiontray')
            self.wait('close to tray enabled',lambda f,s:s['closeToTray'] and not s['pending'])
            assert UI.PostMessageW(hwnd,0x10,0,0)
        else:
            # A Server VM with no notification area must not hide a window.
            UI.ShowWindow(hwnd,6)
        until=time.monotonic()+5
        while time.monotonic()<until:
            assert self.p.poll() is None
            hidden = not UI.IsWindowVisible(hwnd) if icon else bool(UI.IsIconic(hwnd))
            if hidden:
                break
            time.sleep(.05)
        else:
            raise AssertionError('window did not hide or minimize')
        # A second launch must restore the existing GPUI window and exit
        # before creating a service or writing another copy of the profile.
        duplicate=sp.run(self.p.args, env=self.environment, input=b'', capture_output=True, timeout=12)
        assert duplicate.returncode==0 and b'VRCAST_FRAME ' not in duplicate.stdout
        until=time.monotonic()+5
        while time.monotonic()<until and (not UI.IsWindowVisible(hwnd) or UI.IsIconic(hwnd)):
            time.sleep(.05)
        assert UI.IsWindowVisible(hwnd) and not UI.IsIconic(hwnd)
        assert self.window().value==hwnd.value
        self.wait('same window and profile after second launch',lambda f,s:s['active'] and f['section']=='setApp')
        if icon:
            self.click('closeActionexit')
            self.wait('restore exit on close',lambda f,s:not s['closeToTray'] and not s['pending'])
        print('TRAY restored_by_duplicate=true icon_present='+str(icon),flush=True)

    def key(self, key):
        if WINDOWS:
            self.window()
            *modifiers, key = key.split('+')
            modifier_codes = [{'ctrl':0x11, 'shift':0x10}[name] for name in modifiers]
            code = ord(key.upper()) if len(key)==1 and key.isascii() and key.isalnum() else {
                'Escape':0x1B, 'Home':0x24, 'End':0x23, 'Return':0x0D, 'space':0x20,
                'Up':0x26, 'Down':0x28, 'Left':0x25, 'Right':0x27, 'Tab':0x09, 'BackSpace':0x08,
            }[key]
            flags = int(0x23 <= code <= 0x28)
            for modifier in modifier_codes:
                UI.keybd_event(modifier,0,0,0)
            try:
                UI.keybd_event(code,0,flags,0)
                UI.keybd_event(code,0,flags | 2,0)
            finally:
                for modifier in reversed(modifier_codes):
                    UI.keybd_event(modifier,0,2,0)
        else:
            xdo('key', key)
        time.sleep(.06)

    def escape(self):
        self.key('Escape')

    def wait(self, name, condition, timeout=14):
        deadline = time.monotonic() + timeout
        while True:
            frame = self.frame()
            state = frame['state']
            if condition(frame, state):
                print('passed', name, flush=True)
                return frame
            if time.monotonic() >= deadline:
                raise RuntimeError(f'{name} panel={frame["panel"]} state={state}')
            time.sleep(.13)

    def click(self, name, fraction=.5, clicks=1):
        frame = self.frame()
        matches = [key for key in frame['rects'] if key.startswith(name)] if name.endswith(':') else [name]
        assert matches and matches[0] in frame['rects'], (name, frame['panel'], frame['state'])
        x, y, w, h = frame['rects'][matches[0]]
        left, top, width, height = self.bounds()
        dx, dy = round(x+w*fraction), round(y+h*.5)
        assert 0 < dx < width and 0 < dy < height, (name, dx, dy)
        self.tap(left+dx, top+dy, clicks)
        time.sleep(.23)

    def ready(self):
        self.wait('service and viewer link', lambda f, s: s['startup'] and s['ready'])
        if WINDOWS:
            self.window()
        else:
            window = xdo('search', '--onlyvisible', '--name', '^VRCast Bridge$').split()[-1]
            xdo('windowfocus', '--sync', window)
        self.wait('active window', lambda f, s: s['active'])

    def media_children(self):
        # Inspect only this disposable app's own workers. Return roles and
        # timing, never a command line, input filename, URL or device name.
        found = []
        for p in self.process.children(recursive=True):
            try:
                worker = Path(p.name()).stem.lower()
                if worker not in ('ffmpeg','ffprobe','vrcast-window-capture','vrcast.windowcapture'):
                    continue
                role = worker
                if worker == 'ffmpeg':
                    args = p.cmdline()[1:]
                    if args == ['-hide_banner','-list_devices','true','-f','dshow','-i','dummy']:
                        role = 'device-list'
                    elif 'rawvideo' in args and 'bgra' in args:
                        role = 'raw-preview'
                    elif 'mpegts' in args:
                        role = 'stream'
                cpu = p.cpu_times()
                found.append((p.pid,role,round((time.time()-p.create_time())*1000),
                              round((cpu.user+cpu.system)*1000)))
            except psutil.NoSuchProcess:
                pass
            except psutil.AccessDenied:
                # Never report a child we could not inspect as idle.
                found.append((p.pid,'unverified',None,None))
        return found

    def measure(self, seconds):
        begin = self.frame()['state']
        before = self.media_children()
        self.process.cpu_percent()
        time.sleep(seconds)
        cpu = self.process.cpu_percent()
        self.paint_stats(begin,seconds,'idle')
        children = self.process.children(recursive=True)
        media = self.media_children()
        print('IDLE_MEDIA',seconds,'before',before,'after',media,'capture',begin['capturePreview'],
              'request',begin['sourceRequest'],'reply',begin['sourceReply'],flush=True)
        assert not media, ('idle encoder or decoder',media)
        print('desktop idle (debug)', 'D3D' if WINDOWS else 'Vulkan', 'RSS_MiB', round(self.process.memory_info().rss / 1048576, 2),
              'single_core_pct', cpu, 'child_count', len(children), flush=True)

    def paint_stats(self,begin,seconds,label):
        end = self.frame()['state']
        # A probe always requests two presents. Count other frames separately.
        n = max(0,end['renders']-begin['renders']-2)
        print('RENDER',label,'seconds',seconds,'software',end['software'],'draws',n,
              'updates',end['updates']-begin['updates'],'fps',round(n/seconds,2),flush=True)


class CompactWindow(Live):
    """Offline UI fixture only. Real pointer, wheel and keyboard input."""
    def __init__(self):
        Desktop.__init__(self, '--visual-probe', env=dict(os.environ, VRCAST_DATA_DIR=str(PROFILE)))
        self.n = 0

    def frame(self):
        self.n += 1
        return self.send(str(self.n), 980, 640, 250, keep=True)

    def scroll_to_end(self, area):
        x,y,w,h = self.frame()['rects'][area]
        left,top,width,height = self.bounds()
        dx,dy = round(x+w/2),round(y+h/2)
        assert 0 < dx < width and 0 < dy < height
        if WINDOWS:
            hwnd=self.window()
            point=wt.POINT(left+dx,top+dy)
            assert UI.GetAncestor(wt.HWND(UI.WindowFromPoint(point)),2)==hwnd.value
            assert UI.SetCursorPos(point.x,point.y)
            time.sleep(.04)
            for _ in range(10):
                UI.mouse_event(0x0800,0,0,-120,0)
                time.sleep(.025)
        else:
            xdo('mousemove',left+dx,top+dy,'click','--repeat',10,'--delay',30,5)
        time.sleep(.18)


class SmallWindow(Live):
    """Keep the viewport that the OS and initial_bounds actually supplied."""
    def __init__(self):
        profile=TMP/'small'/'vrcast-ui-profile'
        profile.mkdir(mode=0o700,parents=True,exist_ok=True)
        Desktop.__init__(self, '--visual-probe', env=dict(os.environ, VRCAST_DATA_DIR=str(profile)))

    def frame(self):
        return self.send('current-size',0,0,250,keep=True)


def update_navigation(app):
    """Deliver real update status changes into the same window and use its buttons."""
    notes=(Path(__file__).resolve().parents[2]/'docs/releases/0.63.0.md').read_text('utf-8')[:400]
    offer=dict(checked=True,available=True,version='0.63.0',notes=notes,
               installing=False,ready=False,percent=0,totalMb=35,doneMb=0)
    state=reference.scenario('idle')['status']
    state['config'].update(uiFont='rubik',uiScale=1.2)
    app.send('idle',0,0,250,fixture={'status':state})
    def push(**changes):
        state['update']={**offer,**changes}
        return app.send('release-state',0,0,250,keep=True,status_event=state)

    def check(frame, enabled, actions=True, bar=False):
        r=frame['rects']
        assert frame['panel']=='Update', frame['panel']
        def inside(parent,child):
            x,y,w,h=r[parent]
            a,b,c,d=r[child]
            assert min(c,d)>0 and min(a-x,b-y,x+w-a-c,y+h-b-d)>=-.51, (parent,child,r[parent],r[child])
        inside('app','updateDialog')
        buttons=['updateNow','updateLater','updateSkip']
        for key in ['updateTitle','updateVersion','updateNotes','updateProgress',*buttons]:
            inside('updateDialog',key)
        assert ('updateBar' in r)==bar
        if bar: inside('updateDialog','updateBar')
        for i,key in enumerate(buttons):
            x,y,w,h=r[key]
            for other in buttons[i+1:]:
                a,b,c,d=r[other]
                assert x+w<=a+.1 or y+h<=b+.1 or a+c<=x+.1 or b+d<=y+.1, (key,other,r[key],r[other])
            assert y>=sum(r['updateBar' if bar else 'updateProgress'][1::2])-.1
            hit=next((v for v in reversed(frame['state']['hits'])
                      if v[1]<=x+w/2<v[1]+v[3] and v[2]<=y+h/2<v[2]+v[4]),None)
            assert hit and hit[0]==key and hit[-1]==(enabled if i==0 else actions), (key,hit)

    state.update(running=True,activeKind='screen')
    assert push()['panel']=='None', 'unexpected popup over a broadcast'
    app.click('updateButton')
    check(push(),False)
    app.escape()
    state.update(running=False,activeKind='')
    check(push(),True)
    app.click('updateLater')
    later=push()
    assert later['panel']=='None' and later['state']['updateSnoozed']
    app.click('updateButton')
    check(push(installing=True,percent=47,doneMb=16),False,False,True)
    check(push(installing=True,percent=100,doneMb=35),False,False,True)
    check(push(installing=True,percent=100,doneMb=35,ready=True),False,False)
    check(push(error='Не удалось подтвердить подпись файла. Повторите загрузку.'),True)
    app.click('updateSkip')
    skipped=push()
    assert skipped['panel']=='None' and skipped['state']['updateSkipped']
    print('UPDATE_UI viewport',skipped['rects']['app'],
          'on_air_guard=true later=true progress=true verify=true retry=true skip=true',flush=True)


def small_navigation():
    check_environment()
    app=SmallWindow()
    issues=[]
    try:
        for scenario in ('idle','newLink','larger','appSource','screenLive','current','downloading'):
            fixture=reference.scenario(scenario)
            if scenario in ('screenLive','current'):
                fixture['check']=reference.FAILED_LINK
                fixture['status']['config'].update(uiFont='rubik',uiScale=1.2,captureMode='window')
            frame=app.send(scenario,0,0,250,fixture=fixture)
            r=frame['rects']
            hits=frame['state']['hits']
            width,height=app.bounds()[2:]
            assert r['app']==[0,0,width,height] and 760<=width<=820 and 490<=height<=550, (r['app'],width,height)
            def contains(parent,child):
                x,y,w,h=r[parent]
                a,b,c,d=r[child]
                if min(c,d)<=0 or a<x-.5 or b<y-.5 or a+c>x+w+.5 or b+d>y+h+.5:
                    issues.append((scenario,parent,child,r[parent],r[child]))
            for name in ('monitor','toolbar','hintDeck','screenDeck'):
                if name in r:
                    contains('stage',name)
            for name in ('dropHero','previewToggle','heroUrl','heroAdd','tileFile','tileScreen'):
                if name in r:
                    contains('monitor',name)
            if 'screenDeck' in r:
                for name in ('highlightSource','refreshPreview','captureTitle','captureSub'):
                    contains('screenDeck',name)
                assert r['captureTitle'][2]>=150 and r['monitor'][3]>=170, (scenario,r['captureTitle'],r['monitor'])
            row=[name for name in ('queueTab','screenTab','recoverVideo','checkChip','playerSettings') if name in r]
            for name in row:
                contains('toolbar',name)
            for a,b in zip(row,row[1:]):
                if r[a][0]+r[a][2]>r[b][0]+.5:
                    issues.append((scenario,'overlap',a,b,r[a],r[b]))
            for name in row+['openSettings','goLive','stopLive','tileScreen','previewToggle',
                            'linkChangedClose','refreshPreview','highlightSource','heroAdd']:
                if name not in r:
                    continue
                x,y,w,h=r[name]
                top=next((k for k,a,b,c,d,_ in reversed(hits) if a<=x+w/2<a+c and b<=y+h/2<b+d),None)
                if top!=name:
                    issues.append((scenario,'hit',name,top))
            print('SMALL',scenario,'viewport',r['app'],'dpi',frame['dpi'],'monitor',r['monitor'],
                  'controls',row,'issues',len(issues),flush=True)
            if scenario=='newLink':
                assert r['linkChanged'][3]==53 and 'hintDeck' in r
                app.click('linkChangedClose')
                restored=app.frame()['rects']
                assert 'linkChanged' not in restored and 'hintDeck' in restored
                assert abs(restored['monitor'][3]-r['monitor'][3]-53)<.5
                print('SMALL banner dismissed with onboarding unchanged',flush=True)
        update_navigation(app)
        app.send('idle',0,0,250,fixture=reference.scenario('idle'))
        app.click('tileScreen')
        app.wait('small screen tile',lambda f,s:f['tab']=='Screen',4)
        app.click('queueTab')
        app.wait('small video tab',lambda f,s:f['tab']=='Queue',4)
        app.click('openSettings')
        app.wait('small settings',lambda f,s:f['panel']!='None',4)
        app.escape()
        app.click('playerSettings')
        app.wait('small quality',lambda f,s:'playerMenu' in f['rects'],4)
        app.escape()
        app.click('deliveryButton')
        app.wait('small delivery',lambda f,s:'deliveryMenu' in f['rects'],4)
        app.escape()
    finally:
        print('SMALL layout conflicts',len(issues),issues[:16],flush=True)
        app.stop()
    assert not issues, 'small viewport controls clipped or overlapping'


def rapid_quality_edit(app):
    """Two quick choices at the original targets, as with a real mouse."""
    opening=app.frame()
    initial=opening['state']
    targets=('fps60','videoBitrate2500')
    assert (initial['height'],initial['fps'],initial['kbps'])==(480,30,1500)
    left,top,width,height=app.bounds()
    def tap_original(key):
        x,y,w,h=opening['rects'][key]
        dx,dy=round(x+w/2),round(y+h/2)
        assert 0<dx<width and 0<dy<height
        app.tap(left+dx,top+dy)
    tap_original(targets[0])
    start=time.monotonic()
    middle=app.frame()
    tap_original(targets[1])
    interval=round((time.monotonic()-start)*1000)
    latest=app.frame()
    # The press animation scales about the target's centre. The click itself
    # uses integer screen pixels, independent of animated border positions.
    def centres(frame):
        return [(round(x+w/2),round(y+h/2)) for key in targets for x,y,w,h in [frame['rects'][key]]]
    positions=[centres(f) for f in (opening,middle,latest)]
    print('LIVE_RAPID interval_ms',interval,'fps_bitrate_xy',positions,
          'choice',latest['state']['fps'],latest['state']['kbps'],flush=True)
    assert positions[0]==positions[1]==positions[2], 'quality control moved between pointer clicks'
    applied=app.wait('combine FPS and bitrate on air',lambda f,s:
        f['panel']=='Quality' and s['running'] and s['linkCopied'] and not s['pending'] and not s['replacing']
        and (s['height'],s['fps'],s['kbps'])==(480,60,2500)
        and s['profile']['fps']==60 and s['profile']['bitrateKbps']==2500)
    final=applied['state']
    assert centres(applied)==positions[0]
    assert initial['current']==final['current'] and initial['queue']==final['queue']
    assert initial['manualRestarts']==final['manualRestarts'] and final['elapsed']>initial['elapsed']
    cuts=final['handoffs']-initial['handoffs']
    assert cuts==1 or (interval>=250 and cuts==2),(interval,cuts)
    print('LIVE_RAPID applied',final['profile']['fps'],final['profile']['bitrateKbps'],
          'handoffs',cuts,'same_link',final['linkCopied'],flush=True)
    app.click('eco')
    app.wait('return to economy preset without reopening the viewer',lambda f,s:
        s['running'] and s['linkCopied'] and not s['pending'] and not s['replacing']
        and s['profile']['fps']==30 and s['profile']['bitrateKbps']==1500)


def live_encoder_controls(app):
    """On a guest without NVENC, all three choices can keep the same x264 process."""
    app.click('openSettings')
    app.click('setApp')
    if 'encoderModeauto' not in app.frame()['rects']:
        app.click('appAdvancedSummary')
    before=app.wait('encoder settings during broadcast',lambda f,s:
        f['panel']=='Settings' and s['running'] and s['encoderChoice']=='cpu'
        and not s['pending'] and not s['replacing'] and s['hwEncoder'] is False)['state']
    for mode in ('auto','gpu','cpu'):
        app.click('encoderMode'+mode)
        after=app.wait('choose encoder '+mode,lambda f,s:
            f['panel']=='Settings' and s['running'] and s['linkCopied']
            and s['encoderChoice']==mode and s['profile']['encoderMode']==mode
            and not s['pending'] and not s['replacing'] and s['elapsed']>before['elapsed'])['state']
        assert after['current']==before['current'] and after['queue']==before['queue']
        assert after['manualRestarts']==before['manualRestarts'] and not after['paused']
        if not (after['hwEncoder'] or before['hwEncoder']):
            assert after['encoder']==before['encoder'] and after['handoffs']==before['handoffs']
        print('LIVE_ENCODER choice',mode,'actual',after['encoder'],'hardware',after['hwEncoder'],
              'handoffs',after['handoffs']-before['handoffs'],'same_link',after['linkCopied'],flush=True)
        before=after
    app.escape()
    app.wait('leave encoder settings during playback',lambda f,s:f['panel']=='None' and s['running'])


def source_packets(port,stop):
    """Observe origin PES timestamps, independently of the continuous decoder."""
    import re
    opener=build_opener(ProxyHandler({}))
    origin=f'http://127.0.0.1:{port}/stream/'
    seen=set()
    tracks={256:[],257:[]}
    while True:
        with opener.open(origin+'live.m3u8',timeout=3) as response:
            names=re.findall(r'^segment-(\d+)\.ts$',response.read(65536).decode('utf-8'),re.M)
        assert names
        if not seen:
            # Mirror -live_start_index -2 on every poll. Older playlist
            # entries are history, never insert them after the live edge.
            seen.update(names[:-2])
            names=names[-2:]
        for n in names:
            if n in seen: continue
            with opener.open(origin+'segment-'+n+'.ts',timeout=3) as response:
                data=response.read(4*1024*1024)
            assert data and len(data)%188==0
            seen.add(n)
            for i in range(0,len(data),188):
                assert data[i]==0x47
                pid=(data[i+1]&0x1f)*256+data[i+2]
                if pid not in tracks or not data[i+1]&64 or not data[i+3]&16: continue
                p=i+4+(1+data[i+4] if data[i+3]&32 else 0)
                assert data[p:p+3]==b'\0\0\1' and data[p+7]&128
                a,b,c,d,e=data[p+9:p+14]
                stamp=((a&14)<<29)|(b<<22)|((c&254)<<14)|(d<<7)|(e>>1)
                tracks[pid].append(stamp)
        if stop.wait(.35): break
    return tracks


def describe_screen(frames,labels,reference,diff,baseline,screen,onset):
    """Keep the independent image observations separate from the decoded PCM."""
    import numpy as np
    observations=onset.result() if onset is not None else []
    anomalies=[i for i,kind in enumerate(labels) if kind=='other']
    within=range(int(screen[0]),int(screen[-1])+1) if len(screen) else []
    worst=max(within,key=lambda i:diff[i],default=None)
    print('LIVE_SCREEN samples',len(observations),'limit_mae',round(float(baseline*.62),2),
          'unknown',len(anomalies),'worst_index',worst,
          'worst_mae',None if worst is None else round(float(diff[worst]),2),flush=True)
    for i in sorted(set(anomalies[:6]+([] if worst is None else [worst]))):
        image=frames[i].astype(np.int16)
        def distance(other):
            return round(float(np.abs(image-other).mean()),2)
        closest=min(((distance(sample),t) for t,sample in observations),default=None)
        rows=np.abs(image-reference).reshape(6,9,96,3).mean(axis=(1,2,3))
        print('LIVE_PIXELS index',i,'label',labels[i],'mae',distance(reference),
              'closest_mae_ms',closest,
              'prev_next_mae',[distance(frames[j]) for j in (i-1,i+1) if 0<=j<len(frames)],
              'rgb_mean',image.mean(axis=(0,1)).round(1).tolist(),
              'rgb_std',image.std(axis=(0,1)).round(1).tolist(),
              'rows_mae',rows.round(1).tolist(),flush=True)
    if onset is not None:
        assert observations, 'missing independent desktop samples'


def live_source_controls(app,port,observe=False):
    """Keep one local HLS decoder running through Queue > Screen > Queue."""
    import itertools
    import tempfile
    import threading
    from concurrent.futures import ThreadPoolExecutor
    import numpy as np
    from PIL import Image, ImageGrab, ImageOps
    check_environment()
    def desktop_pixels():
        return np.asarray(ImageOps.pad(ImageGrab.grab().convert('RGB'),(96,54),
                                       method=Image.Resampling.BOX),dtype=np.int16)

    def sample_onset():
        # A separate observer for the disposable monitor. Only aggregate
        # differences are printed. Never use these samples to bypass the
        # stable desktop reference or the continuous decoder checks.
        started=time.monotonic()
        pictures=[]
        while time.monotonic()-started<1.8:
            pictures.append((round(1000*(time.monotonic()-started)),desktop_pixels()))
            time.sleep(.04)
        return pictures

    before=app.wait('playing a file before screen switch',lambda f,s:
        s['running'] and s['sourceKind']=='queue' and not s['replacing'] and s['elapsed']>2)['state']
    assert before['captureAudio']=='none' and before['linkCopied'] and not before['preview']
    assert before['profile']['fps']==30
    with tempfile.TemporaryDirectory(dir=TMP) as private, ThreadPoolExecutor(max_workers=3) as pool:
        pcm=Path(private)/'synthetic.pcm'
        vt,at=Path(private)/'video.pts',Path(private)/'audio.pts'
        args=['ffmpeg','-v','error','-nostdin','-xerror','-copyts','-start_at_zero',
              '-filter_threads','1','-threads:v','1','-rw_timeout','5000000','-live_start_index','-2',
              '-i',f'http://127.0.0.1:{port}/stream/live.m3u8',
              '-map','0:v:0','-vf','scale=96:54:flags=area,format=rgb24',
              '-stats_enc_pre:v',str(vt),'-stats_enc_pre_fmt:v','{pts} {tb}',
              # With -copyts an HLS demuxer can start at a positive timestamp.
              # Decode a complete 16 s sample from the first available picture.
              '-fps_mode','passthrough','-frames:v','480','-threads:v','1','-f','rawvideo','pipe:1',
              '-map','0:a:0','-stats_enc_pre:a',str(at),'-stats_enc_pre_fmt:a','{pts} {tb}',
              '-frames:a','750','-ac','1','-ar','48000','-f','s16le',str(pcm)]
        with sp.Popen(args,stdout=sp.PIPE,stderr=sp.PIPE) as client:
            read=pool.submit(client.communicate,timeout=35)
            stop=threading.Event()
            raw_pts=pool.submit(source_packets,port,stop)
            try:
                time.sleep(2)
                onset=None
                for tab,kind in [('screenTab','screen'),('queueTab','queue')]:
                    app.click(tab)
                    app.wait('show switch option '+kind,lambda f,s:
                        s['running'] and s['linkCopied'] and 'goLive' in f['rects'])
                    if kind=='screen' and observe:
                        onset=pool.submit(sample_onset)
                    clicked=time.monotonic()
                    app.click('goLive')
                    active=app.wait('on-air source '+kind,lambda f,s:
                        s['sourceKind']==kind and not s['replacing'] and s['running'] and s['linkCopied'])['state']
                    assert active['manualRestarts']==before['manualRestarts'] and active['queue']==before['queue']
                    print('LIVE_SOURCE kind',kind,'applied_ms',round((time.monotonic()-clicked)*1000),
                          'same_link',active['linkCopied'],'lag_ms',round(active['edgeLagSec']*1000),flush=True)
                    if kind=='screen':
                        assert active['captureAudio']=='none'
                        time.sleep(1.3)
                        # Only this disposable hosted monitor, reduced in memory.
                        # No pictures or media files leave the job.
                        reference=desktop_pixels()
                        time.sleep(2.)
                    else:
                        for delay in (1.,3.):
                            time.sleep(delay)
                            sample=app.wait('measure queue pacing',lambda f,s:s['sourceKind']=='queue' and s['running'])['state']
                            print('LIVE_SOURCE running_sec',round(sample['elapsed'],2),'lag_ms',round(sample['edgeLagSec']*1000),flush=True)
                        final_lag=sample['edgeLagSec']
                raw,log=read.result(timeout=30)
            finally:
                stop.set()
                if client.poll() is None:
                    client.kill()
                    read.result(timeout=5)
        tracks=raw_pts.result(timeout=8)
        assert client.returncode==0,(client.returncode,log[-600:])
        pcm_samples=np.fromfile(pcm,dtype='<i2').astype(np.int32)
        def timeline(file):
            entries=[]
            for record in file.read_text('ascii').splitlines():
                pts,tb=record.split()
                num,den=map(int,tb.split('/'))
                entries.append(int(pts)*num/den)
            return entries
        video,audio=timeline(vt),timeline(at)
    frames=np.frombuffer(raw,dtype=np.uint8).reshape((-1,54,96,3))
    print('LIVE_TIMELINE video',len(video),video[:1],video[-1:],'audio',len(audio),audio[:1],audio[-1:],
          'raw_frames',len(frames),'samples',len(pcm_samples),flush=True)
    assert len(video)==len(frames)==480 and len(audio)>=750 and len(pcm_samples)>=750*1024
    for label,seq,tb,step in [('wire_v',tracks[256],90000,3000),('wire_a',tracks[257],90000,1920),
                              ('decode_v',video,1,1/30),('decode_a',audio,1,1024/48000)]:
        jumps=[(i,round((t-seq[0])*1000/tb),round((u-t)*1000/tb,2))
               for i,(t,u) in enumerate(zip(seq,seq[1:])) if abs(u-t-step)>.0001*tb]
        print('LIVE_TIMELINE',label,'n',len(seq),'jumps',len(jumps),jumps[:6],flush=True)
    gap=[round(max(np.diff(times))*1000,3) for times in (video,audio)]
    # The test movies have a solid red or blue centre patch. The screen
    # must match the captured desktop, not merely a dark standby picture.
    rgb=frames[:,25:29,46:50,:].mean(axis=(1,2))
    movie=(np.maximum(rgb[:,0],rgb[:,2])>155) & (rgb[:,1]<85)
    diff=np.abs(frames.astype(np.int16)-reference).mean(axis=(1,2,3))
    baseline=np.abs(reference-np.median(reference,axis=(0,1))).mean()
    labels=np.where(diff<baseline*.62,'screen',np.where(movie,'video','other')).tolist()
    runs=[(key,len(list(group))) for key,group in itertools.groupby(labels)]
    print('LIVE_TIMELINE runs',runs[:15],'total_runs',len(runs),flush=True)
    screen=np.flatnonzero(diff<baseline*.62)
    if WINDOWS:
        if observe:
            assert onset is not None
        describe_screen(frames,labels,reference,diff,baseline,screen,onset)
    assert len(screen)>30,(len(screen),float(min(diff)),baseline)
    start,end=screen[0],screen[-1]
    blocks=np.abs(pcm_samples[:len(pcm_samples)//480*480].reshape(-1,480)).max(axis=1)
    a,b=round(start/30*100),round(end/30*100)
    tone=[int((part>500).sum()) for part in (blocks[:a],blocks[a+40:b-40],blocks[b:])]
    visible=[int(movie[:start].sum()),len(screen),int(movie[end+1:].sum())]
    print('LIVE_SOURCE decoded',len(frames),'frames_by_source',visible,'tone_10ms',tone,
          'peak_pts_step_ms',gap,'min_screen_mae',round(float(min(diff)),2),flush=True)
    assert min(visible)>40 and min(tone[0],tone[2])>120 and tone[1]==0 and b>a+150
    assert [kind for kind,_ in runs]==['video','screen','video'], runs[:12]
    assert max(abs(video[i]-audio[i]) for i in [0,-1])<.08
    for pid,step in [(256,3000),(257,1920)]:
        assert len(tracks[pid])>400 and all(b-a==step for a,b in zip(tracks[pid],tracks[pid][1:]))
    assert all(min(np.diff(t))>0 for t in (video,audio)) and gap[0]<50 and gap[1]<25
    assert abs(final_lag)<.100,final_lag


def first_link_replacement(app):
    """Same GPUI window, real pointer, no dismissal before the link changes."""
    first=reference.scenario('tunnel')
    before=app.send('tunnel',980,640,250,fixture=first)['rects']
    assert 'linkChanged' not in before and 'hintDeck' in before and 'heroUrl' in before

    def replace(name,changed_at,previous):
        state=reference.scenario('newLink')['status']
        state['playbackUrl']=f'https://{name}.invalid/stream/live.m3u8'
        state['tunnel']['url']=state['playbackUrl']
        state['delivery']['tunnel'].update(changedAt=changed_at,previousUrl=previous,reason='dropped')
        return app.send(name,980,640,250,keep=True,status_event=state)['rects']

    old=first['status']['playbackUrl']
    shown=replace('replacement',1000,old)
    assert shown['linkChanged'][3]==53 and 'hintDeck' in shown
    for key in ('heroUrl','heroAdd','hintDeck','linkChangedClose'):
        x,y,w,h=shown[key]
        assert x>=0 and y>=0 and w>=24 and h>=24 and x+w<=980.1 and y+h<=640.1,(key,shown[key])
    assert sum(shown['linkChangedClose'][1::2])<=shown['toolbar'][1]+.1
    app.click('linkChangedClose')
    restored=replace('replacement',1000,old)
    assert 'linkChanged' not in restored
    for key in ('heroUrl','hintDeck','monitor'):
        assert before[key]==restored[key],(key,before[key],restored[key])
    again=replace('successor',2000,'https://replacement.invalid/stream/live.m3u8')
    assert again['linkChanged']==shown['linkChanged'] and 'heroUrl' in again
    print('FIRST_LINK first_input',before['heroUrl'],'banner',shown['linkChanged'],
          'close',shown['linkChangedClose'],'input',shown['heroUrl'],'restored',restored['heroUrl'],
          'same_event_stays_closed new_event_visible', flush=True)


def compact_navigation():
    app=CompactWindow()
    try:
        first_link_replacement(app)
        update_navigation(app)
        fixture=reference.scenario('newLink')
        status=fixture['status']
        status.update(running=True,activeKind='screen')
        status['config'].update(uiFont='rubik',uiScale=1.2)
        status['performance'].update(outputProfile=status['performance']['desiredProfile'],
                                     pendingProfile=True,bitrateLimited=True)
        status['delivery'].update(friendsCanSee=False,phase='failed',
            error='Ссылка временно недоступна. Проверяем маршрут до сервера и готовность потока для друзей.',
            quest={'available':True,'url':status['playbackUrl'],'note':'Проверка HTTPS не завершена.'})
        initial=app.send('newLink',980,640,250,fixture=fixture)['rects']
        assert initial['linkChanged'][3]==53 and initial['monitor'][3]>100
        assert initial['linkChangedClose'][1]+initial['linkChangedClose'][3] <= initial['toolbar'][1]+.1
        app.click('playerSettings')
        app.click('qualityAdvancedSummary')
        quality=app.frame()['rects']
        assert quality['playerMenu'][1]+quality['playerMenu'][3] <= 640
        if 'qualityScroll' in quality:
            app.scroll_to_end('qualityScroll')
        bottom=app.frame()['rects']
        assert sum(bottom['bitrateHint'][1::2]) <= sum(bottom['playerMenu'][1::2])+.5
        app.escape()
        app.wait('quality Escape restores focus',lambda f,s:f['panel']=='None' and f['focus']=='playerSettings')
        app.click('deliveryButton')
        app.click('deliveryAdvancedSummary')
        delivery=app.frame()['rects']
        assert 'deliveryScroll' in delivery and sum(delivery['deliveryMenu'][1::2])<=640
        app.scroll_to_end('deliveryScroll')
        bottom=app.frame()['rects']
        assert bottom['manageServers'][1] < delivery['manageServers'][1]
        assert sum(bottom['manageServers'][1::2]) <= sum(bottom['deliveryMenu'][1::2])+.5
        app.click('manageServers')
        app.wait('links at bottom of compact popup',lambda f,s:f['panel']=='Settings' and f['section']=='setNet')
        app.escape()
        app.wait('back to changed address',lambda f,s:f['panel']=='None' and 'linkChangedClose' in f['rects'])
        app.click('linkChangedClose')
        closed=app.wait('53 DIP banner closes without hiding workspace',lambda f,s:'linkChanged' not in f['rects'])
        assert abs(closed['rects']['monitor'][3]-initial['monitor'][3]-53)<.1
        print('COMPACT changed_link=53 quality_visible=true links_scroll=true workspace_restored=true',flush=True)
    finally:
        app.stop()


class SetupWindow(Live):
    title = 'Установка VRCast Bridge'

    def __init__(self):
        Desktop.__init__(self, '--setup-probe', env=dict(os.environ, VRCAST_DATA_DIR=str(PROFILE)))
        self.n = 0

    def frame(self):
        self.n += 1
        return self.send(str(self.n),520,270,250,keep=True)


def setup_navigation():
    # Real opening and keyboard/mouse handling. The offline, untrusted
    # build must reject Install and leave the empty destination untouched.
    app = SetupWindow()
    try:
        first = app.frame()
        assert first['state']['viewport'] == [520,270] and not first['state']['trayAttached']
        assert first['state']['setup'] == dict(desktop=True,menu=True,busy=False,failed=False)
        assert not first['state']['startup'] and not list(PROFILE.iterdir())
        assert app.bounds()[2:] == (520,270)
        expected = {'installFolder':[20,76,380,26], 'installBrowse':[408,75,92,28],
                    'installDesktop':[20,118,480,24], 'installMenu':[20,144,480,24],
                    'installNow':[380,216,120,34]}
        for key, rect in expected.items():
            assert first['rects'][key]==rect,(key,first['rects'][key])
        before = app.grab(520,270)
        for key in expected:
            app.key('Tab')
            app.wait('installer focus '+key,lambda f,s:f['focus']==key)
            if key=='installDesktop':
                app.key('space')
                app.wait('installer keyboard checkbox',lambda f,s:not s['setup']['desktop'])
        app.click('installMenu',.02)
        app.wait('installer mouse checkbox',lambda f,s:not s['setup']['menu'] and not s['setup']['desktop'])
        after = app.grab(520,270)
        for top in (118,144):
            assert (before[top:top+24,20:34]!=after[top:top+24,20:34]).any(axis=2).sum()>35
        app.click('installNow')
        app.wait('untrusted setup rejected',lambda f,s:s['setup']['failed'] and not s['setup']['busy'])
        assert not list(PROFILE.iterdir()) and not app.process.children(recursive=True)
        app.escape()
        assert app.p.wait(8)==0
        print('SETUP native_offline window=520x270 shortcuts=off untrusted_rejected=true profile_empty=true',flush=True)
    finally:
        app.stop()


def long_queue(app):
    # A disposable collection. Live playlist URLs are entered as text only.
    # Nothing here should start playback or contact a remote media server.
    def paste(i):
        app.frame(paste_example=i)
        if WINDOWS:
            app.window()
            UI.keybd_event(0x11, 0, 0, 0)
            try:
                UI.keybd_event(0x56, 0, 0, 0)
                UI.keybd_event(0x56, 0, 2, 0)
            finally:
                UI.keybd_event(0x11, 0, 2, 0)
        else:
            xdo('key', 'ctrl+v')
        time.sleep(.09)

    app.click('screenTab')
    paste(0)
    app.wait('paste in screen tab adds URL without a second click',
             lambda f,s: f['tab']=='Queue' and s['queue']==1 and not s['running'])
    app.click('mediaUrl')
    paste(24)
    app.click('queueTab')
    assert app.frame()['state']['queue']==1, 'paste inside an input added an unwanted item'
    for i in range(1,18):
        paste(i)
        app.wait('add via clipboard '+str(i),lambda f,s:s['queue']==i+1 and not s['running'])
    before=app.frame()['state']['queueOrder']
    assert len(set(before))==18

    def drag(item, towards_end, cancel):
        frame=app.frame()
        x,y,w,h=frame['rects']['item:'+item]
        qx,qy,qw,qh=frame['rects']['queueScroll']
        left,top,_,_=app.bounds()
        def move(x,y):
            x,y=left+round(x),top+round(y)
            if WINDOWS:
                hwnd=app.window()
                assert UI.GetAncestor(wt.HWND(UI.WindowFromPoint(wt.POINT(x,y))),2)==hwnd.value
                assert UI.SetCursorPos(x,y)
            else:
                xdo('mousemove',x,y)
            time.sleep(.08)
        def hold(down):
            if WINDOWS:
                UI.mouse_event(2 if down else 4,0,0,0,0)
            else:
                xdo('mousedown' if down else 'mouseup',1)
            time.sleep(.08)
        move(x+w*.6,y+h/2)
        hold(True)
        try:
            move(qx+qw*.6,qy+(qh-9 if towards_end else 9))
            app.wait('drag auto-scroll to edge',lambda f,s:s['queueDragging'] and s['queueEnd']>0
                     and s['queueScroll']==(s['queueEnd'] if towards_end else 0))
            if cancel:
                app.escape()
                app.wait('escape cancels active drag',lambda f,s:not s['queueDragging'])
        finally:
            hold(False)
    drag(before[0],True,False)
    moved=before[1:]+before[:1]
    app.wait('move first row to last in one gesture',lambda f,s:s['queueOrder']==moved)
    drag(moved[-1],False,True)
    time.sleep(.3)
    assert app.frame()['state']['queueOrder']==moved
    print('QUEUE global_paste=18 focused_paste_preserved=true edge_scroll=both escape=preserved',flush=True)


def collections(app):
    app.click('collectionButton')
    app.wait('original collection', lambda f,s: f['panel']=='Collections' and s['collectionCount']==1)
    app.click('collectionNewName')
    for key in ('1','2','3','Return'):
        app.key(key)
    app.wait('new collection by keyboard',lambda f,s: s['testName'] and s['queue']==0 and f['panel']=='None')
    long_queue(app)
    app.click('collectionButton')
    app.click('rename:')
    app.wait('rename opened', lambda f,s:s['editingCollection'])
    app.key('1')
    app.escape()
    app.wait('cancel rename', lambda f,s: not s['editingCollection'] and s['testName'] and f['panel']=='Collections')
    app.click('rename:')
    for key in ('4','5','6','Return'):
        app.key(key)
    app.wait('save rename',lambda f,s: s['renamed'] and not s['editingCollection'])
    app.click('delete:')
    app.wait('confirm deletion', lambda f,s:f['panel']=='Confirm')
    app.click('confirmCancel')
    app.wait('cancel deletion',lambda f,s: s['collectionCount']==2 and f['panel']=='Collections' and s['renamed'])
    app.click('delete:')
    app.click('confirmOk')
    app.wait('original queue restored',lambda f,s:s['collectionCount']==1 and s['queue']==2 and f['panel']=='Collections')
    app.key('Home')
    app.click('duplicate:')
    app.wait('copy collection',lambda f,s:s['collectionCount']==2 and not s['collectionBusy'])
    app.key('End')
    app.key('Return')
    app.wait('switch to copy',lambda f,s:f['panel']=='None' and s['queue']==2)
    app.click('collectionButton')
    app.click('clear:')
    app.escape()
    app.wait('cancel clear queue',lambda f,s:f['panel']=='Collections' and s['queue']==2)
    app.click('clear:')
    app.click('confirmOk')
    app.wait('clear copy only',lambda f,s:f['panel']=='Collections' and s['queue']==0 and s['collectionCount']==2)
    app.click('delete:')
    app.click('confirmOk')
    app.wait('delete copy only',lambda f,s:f['panel']=='Collections' and s['collectionCount']==1 and s['queue']==2)
    app.escape()
    app.wait('collection list closed', lambda f,s:f['panel']=='None')


def appearance_keys(app):
    def focused(target, theme=None, font=None):
        app.wait('appearance keyboard ' + target, lambda f,s: f['panel']=='Settings'
                 and f['focus']==target and (theme is None or f['theme']==theme)
                 and (font is None or s['font']==font) and not s['pending'], 6)

    app.click('theme:minimal-light')
    focused('theme:minimal-light', theme='minimal-light')
    app.key('End')
    focused('theme:minimal', theme='minimal')
    app.key('Right')
    focused('theme:midnight', theme='midnight')
    app.key('Tab')
    app.key('Tab')
    focused('moreLookSummary')
    app.key('Return')
    app.key('Tab')
    focused('theme:stage', theme='midnight')
    app.key('End')
    focused('theme:projector', theme='projector')
    app.key('Home')
    focused('theme:stage', theme='stage')
    app.key('Tab')
    focused('font:', font='')
    app.key('End')
    focused('font:pixel', font='pixel')
    app.key('Home')
    focused('font:', font='')
    app.key('shift+Tab')
    app.key('shift+Tab')
    focused('moreLookSummary')
    app.key('Return')
    app.click('theme:midnight')
    focused('theme:midnight', theme='midnight', font='')


def text_editing(app):
    def paste(fixture):
        app.frame(edit_fixture=fixture)
        app.key('ctrl+v')

    def expect(name, match):
        app.wait(name, lambda f,s: f['focus']=='heroUrl' and not s['queue']
                 and s.get('editFixture', {}).get(match) is True, 5)

    app.click('heroUrl')
    try:
        paste('words')
        expect('synthetic text entered by keyboard paste', 'words')
        app.key('ctrl+shift+Left')
        expect('one Unicode word selected', 'lastWord')
        app.key('BackSpace')
        expect('only selected word deleted', 'wordRemoved')
        app.key('ctrl+BackSpace')
        expect('emoji deleted as one word', 'emojiRemoved')
        app.key('ctrl+a')
        paste('long')
        app.wait('long input scrolled to its last word', lambda f,s: 'editProbeWord' in f['rects'], 5)
        app.click('editProbeWord', clicks=2)
        expect('double click selects scrolled word only', 'longWord')
        app.key('BackSpace')
        expect('scrolled word removed', 'longWordRemoved')
        app.click('queueTab')
        app.click('heroUrl', fraction=.01)
        expect('first click after refocus places caret at the left edge', 'cursorStart')
    finally:
        if app.p.poll() is None:
            frame = app.frame(edit_fixture='clear')
            if frame['focus']!='heroUrl' and 'heroUrl' in frame['rects']:
                app.click('heroUrl')
            app.key('ctrl+a')
            app.key('BackSpace')
    expect('synthetic text cleared without enqueuing a source', 'empty')


def playback_menus(app):
    for panel, field, initial, changed, forward, backward in (
        ('Loop', 'loopMode', 'once', 'one', 'shift+Tab', 'Tab'),
        ('Speed', 'playbackSpeed', 1, 1.25, 'Tab', 'shift+Tab'),
    ):
        prefix = panel.lower()
        anchor, menu = prefix+'Select', prefix+'Menu'

        def opened(value):
            app.wait(panel + ' opens at current choice', lambda f,s: f['panel']==panel
                     and menu in f['rects'] and f['focus']==f'{prefix}:{value}'
                     and s['running'] and s['paused'] and s[field]==value, 6)

        def closed(value):
            app.wait(panel + ' returns focus to opener', lambda f,s: f['panel']=='None'
                     and menu not in f['rects'] and f['focus']==anchor
                     and s['running'] and s['paused'] and s[field]==value, 8)

        app.click(anchor)
        opened(initial)
        app.key(forward)
        app.key('Return')
        closed(changed)
        app.key('Return')
        opened(changed)
        app.escape()
        closed(changed)
        app.key('Return')
        opened(changed)
        app.key(backward)
        app.key('Return')
        closed(initial)


def port_settings(app, original):
    def enter_port(port):
        app.click('portInput')
        app.wait('port field focused', lambda f,s: f['focus']=='portInput', 5)
        app.key('ctrl+a')
        for digit in str(port):
            app.key(digit)

    def saved(port, close_to_tray):
        cfg = json.loads((PROFILE / 'config.json').read_text(encoding='utf-8-sig'))
        return cfg['port']==port and cfg['closeToTray'] is close_to_tray

    def origin_responds(port):
        with build_opener(ProxyHandler({})).open(f'http://127.0.0.1:{port}/stream/ping', timeout=3) as response:
            return response.read()==b'vrcast'

    requested = free_port()
    app.wait('no previous error before port edit', lambda f,s: not s['error'], 8)
    with socket.socket() as blocker:
        if WINDOWS:
            blocker.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        blocker.bind(('127.0.0.1', requested))
        blocker.listen(1)
        enter_port(requested)
        # Mouse-down commits the draft on blur. Mouse-up saves another
        # setting before the normal config debounce could flush the port.
        app.click('closeActiontray')
        app.wait('refused port preserves original listener and adjacent edit',
                 lambda f,s: s['error'] and s['closeToTray'] and not s['pending'] and saved(original, True), 6)
        assert origin_responds(original)

    enter_port(requested)
    app.key('Return')
    app.wait('valid port binds and persists after retry',
             lambda f,s: not s['pending'] and saved(requested, True), 6)
    assert origin_responds(requested)
    enter_port(original)
    app.click('closeActionexit')
    app.wait('original port and close behavior restored',
             lambda f,s: not s['closeToTray'] and not s['pending'] and saved(original, False), 6)
    assert origin_responds(original)


def windows_cache_drive():
    # A disposable drive letter backed by a directory inside the job, not a
    # physical volume. Never proceed on a workstation or a self-hosted runner.
    if not (WINDOWS and __debug__ and os.environ.get('RUNNER_ENVIRONMENT')=='github-hosted'
            and os.environ.get('GITHUB_ACTIONS')=='true' and os.environ.get('VRCAST_OFFLINE')=='1'):
        raise RuntimeError("Only supported on an isolated hosted Windows desktop")
    volume = PROFILE / 'тестовый-диск'
    volume.mkdir()
    mask=ctypes.windll.kernel32.GetLogicalDrives()
    assert mask and PROFILE.resolve().is_relative_to(Path(os.environ['RUNNER_TEMP']).resolve())
    drive=next(chr(65+n)+':' for n in range(25,2,-1) if not (mask & 1<<n))
    root=drive+'\\'
    subst=str(Path(os.environ['SystemRoot'])/'System32'/'subst.exe')
    sp.run([subst,drive,str(volume)],check=True,timeout=10)
    os.environ['VRCAST_QA_DRIVE']=root
    try:
        assert Path(root).samefile(volume)
        store=volume/'VRCastBridge-cache'
        for restore in (False,True):
            app=Live()
            try:
                app.ready()
                app.click('openSettings')
                app.click('setDisk')
                state=app.wait('disposable drive detected',lambda f,s:s.get('storage',{}).get('testChoice')
                               and s['storage']['label'])['state']['storage']
                assert state['selected']==restore and state['default']!=restore
                app.click('cacheRoot')
                index=state['testChoice']
                app.wait('drive selection on open',lambda f,s:f['focus']=='option:'+str(index if restore else 0))
                if restore:
                    app.key('Home')
                    app.key('Return')
                else:
                    app.click(f'option:{index}')
                app.wait('cache root persisted',lambda f,s:f['panel']=='Settings' and not s['pending']
                         and s['storage']['label'] and (s['storage']['default'] if restore else s['storage']['selected']))
                assert store.is_dir()
                sentinel=store/'unrelated.txt'
                if not restore:
                    sentinel.write_bytes(b'preserve')
                else:
                    assert sentinel.read_bytes()==b'preserve'
            finally:
                app.stop()
            cfg=json.loads((PROFILE/'config.json').read_text(encoding='utf-8-sig'))
            assert cfg['cacheRoot']==('' if restore else root)
        print('CACHE_DRIVE selected=true writable=true reopen=true restored=true unrelated=preserved')
    finally:
        os.environ.pop('VRCAST_QA_DRIVE',None)
        if Path(root).samefile(volume):
            sp.run([subst,drive,'/D'],check=True,timeout=10)


def run():
    check_environment()
    PROFILE.mkdir(mode=0o700)
    if WINDOWS:
        setup_navigation()
    compact_navigation()
    port = prepare()
    with socket.socket() as blocker:
        if WINDOWS:
            blocker.setsockopt(socket.SOL_SOCKET,socket.SO_EXCLUSIVEADDRUSE,1)
        blocker.bind(("127.0.0.1", port))
        blocker.listen(1)
        app = Live()
        try:
            app.wait("port conflict remains actionable", lambda f, s: "retryStartup" in f["rects"] and not s["startup"])
            assert "goLive" not in app.frame()["rects"]
        except Exception:
            app.stop()
            raise
    try:
        app.click("retryStartup")
        app.ready()
        app.measure(6)
        app.click('screenTab')
        app.wait('screen navigation', lambda f, s: f['tab'] == 'Screen')
        app.click('previewToggle')
        app.wait('private screen preview', lambda f,s: s['preview'] and s['frame'] and not s['running'])
        print('ACTIVE_PREVIEW',app.media_children(),flush=True)
        app.click('previewToggle')
        app.wait('screen stopped before leaving picker', lambda f,s: not s['preview'] and not s['frame'])
        app.measure(2)
        if WINDOWS and os.environ.get('VRCAST_QA_REPEAT_SOURCES')=='1':
            for attempt in range(3):
                app.click('previewToggle')
                app.wait('reopen screen preview',lambda f,s:s['preview'] and s['frame'] and not s['running'])
                print('ACTIVE_PREVIEW',attempt+2,app.media_children(),flush=True)
                app.click('previewToggle')
                app.wait('hide screen preview',lambda f,s:not s['preview'] and not s['frame'])
                app.measure(2)
        app.click('queueTab')
        app.click('openSettings')
        app.click('setLook')
        app.wait('appearance tab', lambda f, s: f['section'] == 'setLook' and f['panel'] == 'Settings')
        appearance_keys(app)
        app.escape()
        app.wait('back from appearance',lambda f,s:f['panel']=='None')
        text_editing(app)
        app.click('deliveryButton')
        app.click('deliveryAdvancedSummary')
        app.click('remote')
        app.wait('first server opens attachment directly',lambda f,s:f['panel']=='Settings'
                 and f['section']=='setNet' and 'addServerForm' in f['rects'])
        app.wait('attach form focuses address',lambda f,s: f['focus']=='serverHost' and 'serverKey' in f['rects'])
        app.click('deploy')
        app.wait('server form switch only', lambda f,s: 'serverPassword' in f['rects'] and 'serverKey' not in f['rects'])
        app.click('addServerCancel')
        app.click('serverAdvancedSummary')
        app.click('addServerToggle')
        start = app.wait('reopen in attach mode',lambda f,s: f['focus']=='serverHost' and 'serverKey' in f['rects'])
        # No credentials or real network changes. Tab past the end of the
        # visible panel, including controls that initially have no hit area.
        for _ in range(16):
            app.key('Tab')
            frame = app.frame()
            if frame['focus']=='netAdvancedSummary':
                break
        assert frame['focus']=='netAdvancedSummary', frame['focus']
        _, y, _, h = frame['rects']['netAdvancedSummary']
        _, top, _, height = frame['rects']['settingsBody']
        assert top <= y and y+h <= top+height
        assert y < start['rects']['netAdvancedSummary'][1]
        assert 'tunnelProviderSelect' not in frame['rects']
        app.key('Return')
        app.wait('advanced network options',lambda f,s:'tunnelProviderSelect' in f['rects'])
        app.key('Tab')
        frame=app.wait('reach service selector',lambda f,s:f['focus']=='tunnelProviderSelect')
        _, y, _, h = frame['rects']['tunnelProviderSelect']
        assert top <= y and y+h <= top+height
        print('passed tab into previously clipped settings',flush=True)
        app.click('setNet')
        app.click('addServerCancel')
        app.click('serverAdvancedSummary')
        for section in ('setHelp', 'setPhone', 'setDisk'):
            app.click(section)
            app.wait('navigate to ' + section, lambda f,s: f['section'] == section and f['panel'] == 'Settings')
        app.wait('automatic cache location has a visible label',lambda f,s:s.get('storage',{}).get('label')
                 and s['storage']['default'] and 'cacheHint' not in f['rects'])
        app.click('cacheLimit')
        app.wait('open disk options', lambda f,s: f['panel'] == 'Select')
        app.escape()
        app.wait('return to disk settings', lambda f,s: f['section'] == 'setDisk' and f['panel'] == 'Settings')
        app.click('cacheLimit')
        app.key('End')
        app.wait('last disk option', lambda f,s: f['focus']=='option:5')
        app.key('Home')
        app.key('Down')
        app.key('Return')
        app.wait('choose 1 GB with keyboard', lambda f,s: f['panel']=='Settings' and f['focus']=='cacheLimit'
                 and not s['pending'] and s['cacheLimit']==1)
        app.click('cacheLimit')
        app.wait('current disk option', lambda f,s: f['focus']=='option:1')
        app.key('Home')
        app.key('Return')
        app.wait('restore automatic cache', lambda f,s:s['cacheLimit']==0 and not s['pending'])
        app.click('setApp')
        if WINDOWS:
            app.reopen_existing()
        app.click('appAdvancedSummary')
        app.click('showLogs')
        app.wait('nested log', lambda f,s: f['panel'] == 'Logs')
        app.click('closeLogs')
        app.wait('restore advanced settings', lambda f,s: f['panel'] == 'Settings'
                 and f['section'] == 'setApp' and 'showLogs' in f['rects'])
        port_settings(app, port)
        app.escape()
        app.wait('settings dismissed', lambda f, s: f['panel'] == 'None')
        app.click('playerSettings')
        app.click('eco')
        app.wait('persist quality', lambda f, s: (s['height'],s['fps'],s['kbps']) == (480,30,1500) and not s['pending'])
        app.escape()
        app.wait('quality dismissed', lambda f, s: f['panel'] == 'None')
        app.frame(import_test_clip=True)
        app.wait('two imported files', lambda f, s: s['queue'] == 2 and not s['running'])
        app.wait('subtitle badges before selecting any file',lambda f,s:s['subtitleBadges']==2)
        app.click('previewToggle')
        # Probe marks are sorted by ID, whereas the playlist is sorted by
        # on-screen position. Exercise both sources and the single paused
        # picture after closing and reopening the private monitor.
        rects = app.frame()['rects']
        items = sorted((key for key in rects if key.startswith('item:')), key=lambda key:rects[key][1])
        assert len(items) == 2
        def verify_private(i):
            def picture(frame, s):
                if not (s['selectedIndex']==i and s['hasLocal'] and s['localIndex']==i and s['localReady'] and s['localVideo']
                        and s['frame'] and s['paused'] and not s['running'] and not s['previewError']):
                    return False
                # The UI and decoder are asynchronous. A stale texture can
                # pass every state check but show the previous file forever.
                x,y,w,h = frame['rects']['monitor']
                cx,cy = round(x+w/2),round(y+h/2)
                rgb = app.grab(*map(round,frame['rects']['app'][2:]))[cy-4:cy+4,cx-4:cx+4].mean((0,1))
                return rgb[i*2] > 170 and rgb[1] < 65 and rgb[2-i*2] < 65
            app.wait(f'private file {i} displayed in color',picture)

        private_ms=[]
        for attempt in range(6 if os.environ.get('VRCAST_QA_PREVIEWS') == '1' else 1):
            for sequence in ([(1,0,1),(0,)] if attempt%2 else [(0,),(1,),(0,)]):
                for i in sequence:
                    started=time.monotonic()
                    app.click(items[i])
                verify_private(sequence[-1])
                private_ms.append(round(1000*(time.monotonic()-started)))
            app.click('previewToggle')
            app.wait('clear paused picture', lambda f,s:not s['hasLocal'] and not s['frame'] and not s['preview'])
            app.click('previewToggle')
            verify_private(0)
        print(f'PREVIEW_UI first_ms={private_ms[0]} max_ms={max(private_ms)} click_to_check_ms={private_ms}',flush=True)
        assert not {'previousTrack','nextTrack','loopSelect','speedSelect'} & app.frame()['rects'].keys()
        # 0.62.6 automatically selects the best matching file on first import.
        app.wait('audio and automatic sidecar', lambda f,s: 'trackAudio' in f['rects']
                 and 'trackSubtitle' in f['rects'] and s['subtitles']=='external')
        app.click('trackAudio')
        app.click('option:1')
        app.wait('second audio selected on pause',lambda f,s:s['track']==1 and not s['tracksPending'] and s['paused'])
        def caption():
            frame=app.frame()
            s=frame['state']
            if not (s['localReady'] and s['frame'] and s['paused'] and not s['previewError']):
                return None
            x,y,w,h=frame['rects']['monitor']
            area=app.grab(*map(round,frame['rects']['app'][2:]))
            return area[round(y+.63*h):round(y+.98*h),round(x+.25*w):round(x+.75*w)].astype('int16')

        # Compare actual glyphs on the same paused picture. Changing the
        # selector by itself cannot make these image checks pass.
        verify_private(0)
        initial=caption()
        assert initial is not None
        def difference(before):
            current=caption()
            if current is None or before.shape!=current.shape:
                return None
            return int((abs(current-before).max(axis=2)>28).sum())
        app.click('trackSubtitle')
        app.click('option:0')
        app.wait('automatic subtitle off',lambda f,s:s['subtitles'] is None
                 and not s['tracksPending'] and 'enableSidecar' in f['rects'])
        app.wait('subtitle disappears from paused video',lambda f,s:(difference(initial) or 0)>35)
        without=caption()
        assert without is not None
        app.click('enableSidecar')
        app.wait('adjacent subtitle enabled',lambda f,s:s['subtitles']=='external' and not s['tracksPending'])
        app.wait('subtitle returns to the same paused frame',
                 lambda f,s: (n:=difference(initial)) is not None and n<=12 and (difference(without) or 0)>35)
        print('PREVIEW_CAPTION changed_pixels='+str(difference(without)),flush=True)
        app.click('subStyle:large')
        app.wait('subtitle size',lambda f,s:s['subStyle']=='large' and not s['tracksPending'])
        app.wait('larger glyphs are rendered',lambda f,s:(difference(initial) or 0)>35
                 and (difference(without) or 0)>35)
        app.click('trackSubtitle')
        app.click('option:0')
        app.wait('subtitle off',lambda f,s:s['subtitles'] is None and not s['tracksPending'])
        app.click('togglePause')
        app.wait('local playback', lambda f, s: not s['paused'] and s['elapsed'] > .25 and not s['running'])
        app.click('previewToggle')
        app.wait('decoder closed', lambda f, s: not s['hasLocal'] and not s['frame'] and not s['preview'])
        app.click('goLive')
        app.wait('broadcast begins', lambda f, s: s['running'] and s['elapsed'] is not None and s['elapsed'] > .4)
        app.wait('exact viewer link on disposable clipboard', lambda f,s:s['linkCopied'])
        viewer = build_opener(ProxyHandler({}))
        with viewer.open(f'http://127.0.0.1:{port}/stream/live.m3u8',timeout=5) as response:
            assert b'.ts' in response.read(65000)
        begin = app.frame()['state']
        time.sleep(6)
        app.paint_stats(begin,6,'live')
        app.wait('automatic stream verification', lambda f,s:s['linkVerified'] and not s['checking'],24)
        assert not app.frame()['state']['meter']
        app.click('openSettings')
        app.click('setLook')
        app.click('ambientToggle')
        app.wait('enable reactive wallpaper',lambda f,s:s['ambient'])
        app.escape()
        light=app.wait('wallpaper follows mixed AAC with private preview off',lambda f,s:
                       f['panel']=='None' and not s['preview'] and s['running'] and s['active']
                       and (not s['meter'] and s['energy']==0 if s['reduced']
                            else s['meter'] and s['energy']>25))['state']
        print('AMBIENT reduced',light['reduced'],'meter',light['meter'],'energy',light['energy'],flush=True)
        app.click('playerSettings')
        before=app.wait('open quality during broadcast',lambda f,s:f['panel']=='Quality')['state']
        app.click('recoverVideo')
        app.wait('video recovery on the same viewer link', lambda f,s:
                 f['panel']=='None' and s['running'] and s['manualRestarts']==before['manualRestarts']+1
                 and s['handoffs']>before['handoffs'] and not s['replacing'] and s['linkCopied']
                 and s['current']==before['current'] and s['queue']==before['queue']
                 and s['profile']==before['profile'] and s['elapsed']>=before['elapsed'])
        # Exercise the real popup while the same title is playing. The UI
        # updates optimistically. Wait for encoder confirmation as well.
        app.click('playerSettings')
        app.wait('quality controls after video recovery',lambda f,s:f['panel']=='Quality')
        if 'fps60' not in app.frame()['rects']:
            app.click('qualityAdvancedSummary')
        for action,height,fps,kbps in [('fps60',480,60,1500),('videoBitrate2500',480,60,2500),
                                       ('quality720p',720,60,2500),('auto',720,30,0),('eco',480,30,1500)]:
            previous=app.frame()['state']
            changed_at=time.monotonic()
            app.click(action)
            current=app.wait('live quality '+action,lambda f,s:
                f['panel']=='Quality' and s['running'] and s['linkCopied']
                and (s['height'],s['fps'],s['kbps'])==(height,fps,kbps) and not s['pending']
                and not s['replacing'] and s['profile']['quality']==f'{height}p'
                and s['profile']['fps']==fps and s['profile']['bitrateKbps']==(kbps or 3200)
                and s['handoffs']==previous['handoffs']+1)['state']
            assert current['manualRestarts']==previous['manualRestarts']
            assert current['current']==before['current'] and current['queue']==before['queue']
            assert current['elapsed']>previous['elapsed'] and not current['paused']
            print('LIVE_QUALITY',action,'applied_ms',round((time.monotonic()-changed_at)*1000),
                  'fps',fps,'kbps',current['profile']['bitrateKbps'],'same_link',current['linkCopied'],flush=True)
        rapid_quality_edit(app)
        app.escape()
        app.wait('leave quality during playback',lambda f,s:f['panel']=='None')
        live_encoder_controls(app)
        app.click('togglePause')
        app.wait('on-air pause', lambda f, s: s['paused'] and s['running'] and not s['meter'] and s['energy']==0)
        playback_menus(app)
        app.click('trackAudio')
        app.click('option:0')
        app.wait('on-air track change keeps pause',lambda f,s:s['track']==0 and not s['tracksPending'] and s['paused'] and s['running'])
        app.click('togglePause')
        app.wait('on-air resume', lambda f, s: not s['paused'] and s['running']
                 and (s['reduced'] or s['meter'] and s['energy']>25))
        app.click('seekBar', .4)
        app.wait('seek applied', lambda f, s: (s['elapsed'] or 0) > 15 and s['running'])
        app.click('previewToggle')
        app.wait('on-air preview', lambda f, s: s['frame'] and s['running'])
        app.click('previewToggle')
        app.wait('broadcast unaffected by monitor', lambda f, s: not s['frame'] and s['running'])
        previous = app.frame()['state']['current']
        app.click('nextTrack' if previous == 0 else 'previousTrack')
        app.wait('change track', lambda f, s: s['running'] and s['current'] is not None and s['current'] != previous)
        if LIVE_SOURCES:
            # Keep the original four trials uninstrumented, then repeat with
            # a second observer to locate transient changes on the desktop.
            for attempt in range(8 if WINDOWS and os.environ.get('VRCAST_QA_REPEAT_SOURCES')=='1' else 1):
                print('LIVE_SOURCE trial',attempt+1,flush=True)
                live_source_controls(app,port,observe=attempt>=4)
        app.click('playerSettings')
        app.wait('open quality before stop',lambda f,s:f['panel']=='Quality')
        app.click('stopLive')
        app.wait('stopped with one click',lambda f,s:f['panel']=='None' and not s['running']
                 and not s['busy'] and not s['meter'] and s['energy']==0)
        assert 'recoverVideo' not in app.frame()['rects']
        app.measure(5)
        collections(app)
    finally:
        app.stop()
    app = Live()
    try:
        app.ready()
        app.wait('profile after restart',lambda f,s: s['queue'] == 2 and s['kbps'] == 1500 and not s['running'])
        app.click('showLogsBar')
        app.wait('important log filter',lambda f,s:f['panel'] == 'Logs' and s['logLevel']=='important' and s['logCount']>0)
        important = app.frame()['state']['logCount']
        app.click('all')
        app.wait('full log filter',lambda f,s:s['logLevel']=='all' and s['logCount']>=important)
        ordinary = app.frame()['state']['logCount']
        app.click('debug')
        app.wait('debug details',lambda f,s:s['logLevel']=='debug' and s['logCount']>ordinary)
        app.click('saveReport')
        report = PROFILE/'logs'/'vrcast-report.txt'
        app.wait('support report',lambda f,s:report.is_file())
        text=report.read_text('utf-8')
        assert 'VRCast Bridge' in text and 'SESSION_START' in text
        assert all(v not in text for v in ('clip.mp4','next.mp4',str(PROFILE),'://'))
        app.click('important')
        app.wait('important log filter restored',lambda f,s:s['logLevel']=='important')
        app.click('closeLogs')
        app.wait('logs dismissed',lambda f,s:f['panel'] == 'None')
        app.click('playerSettings')
        frame = app.frame()
        x, y, w, h = frame['rects']['max']
        left, top, _, _ = app.bounds()
        # Closing within the 250ms debounce used to lose this last edit.
        app.tap(left+round(x+w/2),top+round(y+h/2))
        app.wait('quick edit before exit',lambda f,s:s['kbps']==8000)
    finally:
        app.stop()
    saved = json.loads((PROFILE / 'config.json').read_text(encoding='utf-8-sig'))
    assert saved['videoBitrate'] == 8000 and saved['mediaQuality'] == '1080p'
    print('passed pending edit survives window close')
    if WINDOWS:
        windows_cache_drive()


if __name__ == '__main__':
    if os.environ.get('VRCAST_QA_SMALL_WINDOW')=='1':
        small_navigation()
    else:
        run()
