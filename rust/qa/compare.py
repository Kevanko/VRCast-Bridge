"""Numerically compare genuine desktop frames and v0.62.6 at the same instant.

All inputs are test fixtures and all files stay in the hosted runner's temp
directory. Only aggregate pixel distances and UI geometry leave the runner.
"""
from pathlib import Path
from queue import Queue, Empty
from threading import Thread
import ctypes
import json
import os
import subprocess as sp
import sys
import time

import numpy as np
from PIL import Image, ImageGrab
import psutil

import reference

HERE = reference.HERE
TMP = Path(os.environ["RUNNER_TEMP"])
WINDOWS = sys.platform == "win32"
ACTIONS = {
    'pressEco':['playerSettings'],
    'idle': [], 'quality': ['playerSettings'],
    'advanced': ['playerSettings', 'qualityAdvancedSummary'],
    'delivery': ['deliveryButton'], 'routes': ['deliveryButton', 'deliveryAdvancedSummary'],
    'collections': ['collectionButton'], 'screen': ['screenTab'], 'logs': ['showLogsBar'],
    'tempoOpen':['speedSelect'], 'repeatOpen':['loopSelect'],
    'screenLive': ['screenTab'],
    'screenDirty': ['screenTab'], 'update':['updateButton'], 'linkError':['checkChip'],
    'moreLook':['openSettings','setLook','moreLookSummary'],
    'moreNet':['openSettings','setNet','serverAdvancedSummary'],
    'moreApp':['openSettings','setApp','appAdvancedSummary'],
    'phoneReady':['openSettings','setPhone'],
    'serverAttach':['openSettings','setNet','addServerToggle'],
    'serverDeploy':['openSettings','setNet','addServerToggle','deploy'],
    **{m:['screenTab'] for m in ('areaSource','appSource','deviceSource','silentSource')},
    **{s: ['openSettings', s] for s in reference.CASES if s.startswith('set')},
}
for _case in reference.CASES:
    ACTIONS.setdefault(_case, [])
if reference.EXTENDED:
    ACTIONS['exitSettings']=['openSettings', 'setNet']
REQUIRED = {
    'pressEco':['playerMenu','eco'], 'hoverTile':['tileFile'], 'pressSettings':['openSettings'],
    'idle': ['brand-mark', 'linkbar', 'copyUrl', 'openSettings', 'screenTab', 'queueTab',
             'playerSettings', 'monitor', 'heroUrl', 'heroAdd', 'tileFile', 'tileScreen',
             'queue-empty', 'hintDeck', 'showLogsBar'],
    'quality': ['playerMenu', 'auto', 'eco', 'max'],
    'advanced': ['qualityAdvancedSummary', 'quality720p', 'videoBitrate8000', 'fps60'],
    'screen': ['screenPanel', 'captureCards', 'monitorSource', 'audioCards', 'screenDeck'],
    'delivery': ['deliveryMenu', 'deliveryFix'], 'routes': ['local', 'tunnel', 'remote'],
    'collections': ['collectionMenu', 'collectionNewName'],
    'logs': ['logDialog', 'closeLogs'],
    'exitSettings':['settingsDialog','settingsBody','closeSettings'],
    'populated': ['mediaUrl','queueList','item:clip1','item:clip2','item:clip3'],
    'current': ['stopLive','togglePause','trackAudio','trackSubtitle','seekBar'],
    'tempoOpen': ['speedSelect','speedMenu','speed:0.5','speed:1.25','speed:2'],
    'repeatOpen': ['loopSelect','loopMenu','loop:once','loop:all','loop:one'],
    'paused': ['stopLive','togglePause','trackAudio','trackSubtitle','seekBar'],
    'screenLive': ['stopLive','screenPanel','applyCapture'],
    'screenDirty':['stopLive','screenPanel','applyCapture','applyHint'],
    'newLink':['linkChanged','linkChangedCopy','linkChangedClose'],
    'downloading':['toolProgress','linkbar'], 'diskLow':['statusPill','stateDot'],
    'update':['updateDialog','updateNow','updateSkip','updateLater','updateButton'],
    'linkError':['checkChip','checkMenu','checkAgain','checkList'],
    'moreLook':['settingsDialog','moreLookSummary'],
    'moreApp':['settingsDialog','appAdvancedSummary'],
    'moreNet':['settingsDialog','serverAdvancedSummary'],
    'phoneReady':['phoneCard','phoneQr','phoneLinkCopy','phonePin','phonePinNew'],
    'serverAttach':['serverHost','serverName','serverKey','addServerSubmit'],
    'serverDeploy':['serverHost','serverName','serverPassword','addServerSubmit'],
    'areaSource':['captureMoreCards','capture:region','regionX','regionWidth','selectRegion'],
    'appSource':['windowPickerButton','audio:process','capture:window'],
    'deviceSource':['audioCards','audio:device','audio:none'],
    'silentSource':['audioCards','audio:device','audio:none'],
}


class Desktop:
    title = 'VRCast Bridge'

    def __init__(self, mode='--visual-probe', env=None):
        exe = HERE.parent / 'target/debug' / ('vrcast-bridge.exe' if WINDOWS else 'vrcast-bridge')
        self.p = sp.Popen([str(exe), mode], stdin=sp.PIPE, stdout=sp.PIPE, env=env,
                          text=True, encoding='utf-8', bufsize=1)
        self.process = psutil.Process(self.p.pid)
        self.frames = Queue()
        Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.p.stdout:
            if line.startswith('VRCAST_FRAME '):
                self.frames.put(json.loads(line.split(' ', 1)[1]))
            else:
                print(line.rstrip()[:350])
        self.frames.put(None)

    def send(self, name, w, h, ms, keep=False, **options):
        self.p.stdin.write(json.dumps(dict(stem=name, actions=ACTIONS.get(name, []), w=w, h=h, ms=ms, keep=keep, **options)) + '\n')
        self.p.stdin.flush()
        try:
            frame = self.frames.get(timeout=40)
        except Empty:
            raise TimeoutError('No presented native frame, check display and renderer')
        assert frame is not None, f'native process exited with {self.p.wait(5)}'
        assert frame['name'] == name and frame['dpi'] == 1, frame['name']
        time.sleep(0.04)
        return frame

    def bounds(self):
        if WINDOWS:
            from ctypes import wintypes
            user = ctypes.windll.user32
            user.SetProcessDPIAware()
            user.FindWindowW.restype = wintypes.HWND
            hwnd = wintypes.HWND(user.FindWindowW(None, self.title))
            pid = wintypes.DWORD()
            user.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            assert pid.value == self.p.pid, 'Only the disposable GPUI window is allowed'
            box, origin = wintypes.RECT(), wintypes.POINT()
            assert user.GetClientRect(hwnd, ctypes.byref(box))
            assert user.ClientToScreen(hwnd, ctypes.byref(origin))
            if origin.x < 0 or origin.y < 0 or origin.x+box.right > user.GetSystemMetrics(0) or origin.y+box.bottom > user.GetSystemMetrics(1):
                outer = wintypes.RECT()
                assert user.GetWindowRect(hwnd, ctypes.byref(outer))
                assert user.SetWindowPos(hwnd, 0, outer.left-origin.x, outer.top-origin.y, 0, 0, 1)
                time.sleep(.15)
                origin = wintypes.POINT()
                assert user.ClientToScreen(hwnd, ctypes.byref(origin))
            return origin.x, origin.y, box.right, box.bottom
        windows = sp.check_output(['xdotool', 'search', '--onlyvisible', '--name', '^VRCast Bridge$'], text=True).split()
        props = sp.check_output(['xdotool', 'getwindowgeometry', '--shell', windows[-1]], text=True)
        values = dict(row.split('=', 1) for row in props.splitlines() if '=' in row)
        return tuple(int(values[k]) for k in ('X', 'Y', 'WIDTH', 'HEIGHT'))

    def grab(self, w, h):
        x, y, width, height = self.bounds()
        assert (w,h) == (width,height), (w,h,x,y,width,height)
        pixels = np.asarray(ImageGrab.grab(bbox=(x,y,x+w,y+h), all_screens=WINDOWS))[:,:,:3]
        assert pixels.std() > 5, 'Blank native surface'
        return pixels

    def stop(self):
        self.p.stdin.close()
        try:
            assert self.p.wait(12) == 0
        except sp.TimeoutExpired:
            self.p.kill()
            self.p.wait()
            raise


def region(image):
    sample = image[::max(1, image.shape[0]//48), ::max(1, image.shape[1]//64)]
    bg = np.median(sample, axis=(0, 1))
    # Text and icons are useful landmarks independent of container geometry.
    green = image[:, :, 1]
    ys, xs = np.where(green < bg[1]-54 if bg[1] > 170 else green > min(225, max(78, bg[1]+54)))
    ink = [int(xs.min()), int(ys.min()), int(xs.max()), int(ys.max()), len(xs)] if xs.size else []
    return {'bg': bg.tolist(), 'ink': ink}


def best_shift(a, b):
    # Offset to apply to the native content. Compare high-contrast shapes
    # inside the same reference bounds, independent of solid background hue.
    # Leave the actual full-frame difference and pass criteria untouched.
    rows, cols = a.shape
    if min(rows, cols) < 10 or rows*cols > 35000:
        return None
    y, x = np.where(np.abs(a[3:-3,3:-3]-int(np.median(a[::3,::3]))) >= 46)
    if len(x) < 20:
        return None
    step = max(1, len(x)//400)
    y, x = y[::step]+3, x[::step]+3
    dy, dx = np.mgrid[-3:4,-3:4].reshape(2,49,1)
    errors = np.abs(a[y,x]-b[y-dy,x-dx]).mean(axis=1)
    index = np.argmin(errors+.15*(abs(dy[:,0])+abs(dx[:,0])))
    if errors[24]-errors[index] < 2:
        return None
    return [int(dx[index,0]), int(dy[index,0]), round(float(errors[24]-errors[index]), 2)]


def compare(original, actual, reference_rects, rects, required, detail):
    assert original.shape == actual.shape
    delta = np.abs(original.astype(np.int16) - actual.astype(np.int16))
    diff = delta.max(axis=2)
    positions, parts, colors, shifts = {}, {}, {}, {}
    if detail:
        gray = [i[:,:,1].astype(np.int16) for i in [original,actual]]
    for key in required:
        assert key in rects and key in reference_rects, key
    for key in rects.keys() & reference_rects.keys():
        r = reference_rects[key]['r']
        positions[key] = round(max(abs(a-b) for a,b in zip(r,rects[key])), 3)
        x,y,w,h = map(round,r)
        area = np.s_[max(0,y):max(0,y+h),max(0,x):max(0,x+w)]
        sub = diff[area]
        if sub.size:
            parts[key] = round(float((sub > 24).mean()*100), 3)
            if detail:
                colors[key] = [region(i[area]) for i in [original,actual]]
                if parts[key] > 1:
                    shift = best_shift(*(g[area] for g in gray))
                    if shift:
                        shifts[key] = shift
    return {
        'mae': round(float(delta.mean()), 4),
        'different': round(float((diff > 0).mean()*100), 4),
        'over24': round(float((diff > 24).mean()*100), 4),
        'max_geometry_delta': max(positions.values()),
        'positions': positions, 'regions_over24': parts, 'colors': colors, 'shifts': shifts,
        'rects': rects,
        'reference_rects': {key: value['r'] for key,value in reference_rects.items()} if detail else {},
        'heading_lines': reference_rects.get('H1',{}).get('lines',[]) if detail else [],
        'heading_baseline': reference_rects.get('H1',{}).get('baseline') if detail else None,
        'rgb_mean': [np.round(i.mean((0,1)),2).tolist() for i in [original,actual]],
    }


def run():
    assert os.environ.get('GITHUB_ACTIONS') == 'true' and os.environ.get('RUNNER_ENVIRONMENT') == 'github-hosted'
    folder = TMP / 'reference'
    folder.mkdir(exist_ok=True)
    if WINDOWS:
        user = ctypes.windll.user32
        user.SetProcessDPIAware()
        width, height = user.GetSystemMetrics(0), user.GetSystemMetrics(1)
        reference.SIZES = [(w,h) for w,h in reference.SIZES if w <= width and h <= height]
        print('Windows hosted display', width, height, 'available client sizes', reference.SIZES, flush=True)
        assert reference.SIZES, 'The hosted display is smaller than the minimum desktop window'
    reference.capture(folder, True)
    driver = Desktop()
    results = {}
    regressions = []
    try:
        for w,h in reference.SIZES:
            for name in ACTIONS:
                for ms in reference.frame_times(name):
                    key = f'{w}-{h}-{name}-{ms}'
                    frame = driver.send(name, w, h, ms, fixture=reference.scenario(name))
                    original = np.asarray(Image.open(folder/f'{key}.png').convert('RGB'))
                    metrics = json.loads((folder/f'{key}.json').read_text('utf-8'))
                    native = driver.grab(w,h)
                    assert frame['rects']['app'] == [0,0,w,h], frame['rects']['app']
                    required = REQUIRED.get(name, ['settingsDialog','settingsBody','closeSettings']
                                            if name.startswith('set') else REQUIRED['idle'])
                    results[key] = compare(original, native, metrics, frame['rects'], required, ms == 250)
                    result = results[key]
                    if name == 'idle' and ms == 250:
                        result['type_metrics'] = [metrics['app']['typeMetrics'], frame['state']['typeMetrics']]
                        print('TYPE_METRICS CSS offsets and GPUI ascent/descent',result['type_metrics'],flush=True)
                    # Fixed public release as ground truth. These are regression
                    # ceilings, not a declaration of pixel-identical rendering.
                    # Preserve raw scores for the broken rows as well and verify
                    # the repaired controls geometrically below.
                    overflow = (name in ('downloading','diskLow','update')
                                and metrics['statusbar']['r'][2] > w + 0.1)
                    if name != 'newLink' and not overflow:
                        # Every installed font and theme must meet the same
                        # bounds. An unwanted line break can displace all
                        # controls below the heading by more than 25 pixels.
                        ceilings = (7,7.5,6)
                        scores = (result['mae'],result['over24'],result['max_geometry_delta'])
                        if any(actual > limit for actual,limit in zip(scores,ceilings)):
                            regressions.append((key,scores))
                    if ms == 250:
                        # Do not let a small group of shifted buttons disappear
                        # in the whole-window average. Assert their hit boxes
                        # independently on both text rendering backends.
                        controls = {
                            'idle': ['showLogsBar'],
                            'moreApp': ['encoderModeauto','encoderModecpu','encoderModegpu',
                                        'closeActiontray','closeActionexit','checkUpdate','showLogs'],
                            'setLook': ['uiLang'],
                            'collections': ['exportQueue','importQueue'],
                            'logs': ['openLogFolder','saveReport','logLevel'],
                            'phoneReady': ['phonePinNew'],
                            'screen': ['monitorPlaceholderAction'],
                            'tempoOpen': ['speedSelect','speedMenu','nowNext'],
                            'repeatOpen': ['loopSelect','loopMenu','loop:all'],
                            'tunnel': ['deliveryButton','deliveryLabel','copyUrl'],
                        }
                        required=controls.get(name,[])
                        if name.startswith('font-') or name in ('english','larger','palette-terminal'):
                            required+=['deliveryButton','deliveryLabel','copyUrl','goLive','goLiveLabel',
                                       'queueTab','screenTab','showLogsBar','untrustedHelp','playerSettings']
                        if name in ('current','paused','screenLive','screenDirty','tempoOpen','repeatOpen','linkError'):
                            required+=['healthChip','healthChipText']
                        if name in ('current','paused','populated','tempoOpen','repeatOpen','linkError'):
                            required+=['collectionButton','pickLocal']
                        if name in ('larger','font-serif'):
                            required+=['heroUrl','heroAdd']
                        if name=='linkError':
                            required+=['checkChip']
                            if w>=1180:
                                required+=['checkChipText']
                        if name=='update' and not overflow:
                            required+=['updateLater','updateSkip','updateNow']
                        for control in required:
                            delta = result['positions'].get(control)
                            if delta is None or delta > .25:
                                regressions.append((key,control,delta))
                    if 'stopLive' in frame['rects']:
                        r = frame['rects']
                        x,y,rw,rh = r['recoverVideo']
                        neighbor = r.get('checkChip',r['playerSettings'])
                        assert rw>=39.9 and rh>=39.9 and x>=r['tabs'][0]+r['tabs'][2]+7.9 and x+rw<=neighbor[0]-7.9, (name,'recovery target',w,h)
                        assert y>=r['toolbar'][1] and y+rh<=r['toolbar'][1]+r['toolbar'][3]+.1
                    if name == 'phoneReady' and ms == 250:
                        import zxingcpp
                        expected = reference.PAIRING['addresses'][0]+'/m#'+reference.PAIRING['pin']
                        for label, pixels in [('reference',original),('native',native)]:
                            codes = zxingcpp.read_barcodes(np.ascontiguousarray(pixels[:,:,1]))
                            assert any(code.text == expected for code in codes), (label,'Unreadable QR',w,h)
                        # The disposable 30-byte pairing URL is a 29x29 QR.
                        # Compare centers separately from SVG edge antialiasing.
                        assert 26<len(expected.encode())<=42
                        def modules(image,rect):
                            x,y,width,height=rect
                            points=(np.arange(29)+.5)/29
                            xs=(x+10+points*(width-20)).astype(int)
                            ys=(y+10+points*(height-20)).astype(int)
                            return image[ys[:,None],xs,1]<128
                        different=np.count_nonzero(modules(original,metrics['phoneQr']['r'])!=modules(native,frame['rects']['phoneQr']))
                        print('QR decoded both fixture images',w,h,'different_modules',different,flush=True)
                        assert different==0, ('pairing QR visual layout',different)
                    # In 0.62.6 the notification takes the main grid row and a
                    # tool download can grow the window beyond its client area.
                    # Keep both raw diffs and separately enforce usable controls.
                    if name in ('newLink','downloading','diskLow','update'):
                        for item in ['toolbar','monitor','openSettings','goLive','queueTab','playerSettings','statusbar']:
                            x,y,rw,rh = frame['rects'][item]
                            assert rw>0 and rh>0 and x>=0 and y>=0 and x+rw<=w+.1 and y+rh<=h+.1, (name,item,x,y,rw,rh)
                        if name == 'newLink':
                            _,y,_,rh=frame['rects']['linkChanged']
                            assert 36<=rh<=72 and y+rh<=frame['rects']['toolbar'][1]
                        if name=='downloading':
                            tl,_,tw,_=frame['rects']['toolProgress']
                            assert tl+tw<=frame['rects']['goLive'][0]
                    if ms == 250:
                        print('visual', key, result['mae'], result['over24'], result['max_geometry_delta'], flush=True)
        driver.send('idle',*reference.SIZES[0],250)
        driver.process.cpu_percent()
        time.sleep(5)
        print('VM idle probe (debug, display included) RSS MiB',round(driver.process.memory_info().rss / 1048576, 2),
              'single-core percent',driver.process.cpu_percent(), flush=True)
        print('compared frames', len(results))
        assert len(results) == sum(len(reference.frame_times(name)) for name in ACTIONS)*len(reference.SIZES)
        assert not regressions, (len(regressions), 'visual regressions', regressions[:16])
    finally:
        (TMP/'comparison.json').write_text(json.dumps(results), 'utf-8')
        driver.stop()


if __name__ == '__main__':
    run()
