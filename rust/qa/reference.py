"""Reference frames from the published client on the hosted runner only.

Chromium is used only to run the original UI. No external requests or profiles.
The frames remain in the temporary workspace and never enter an artifact.
"""
from pathlib import Path
from urllib.parse import urlparse
import copy
import json
import mimetypes
import os
import sys

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
PUBLIC = (HERE / '../../public').resolve()
sys.path.insert(0, str(HERE.parent / 'tools'))
from fonts import paths, FAMILIES

POINTER = {
    'hoverTile': ('tileFile', '#tileFile', False),
    'pressSettings': ('openSettings', '#openSettings', True),
    'pressEco': ('eco', '[data-preset="eco"]', True),
}
CASES = {
    'hoverTile': [], 'pressSettings': [], 'pressEco': ['#playerSettings'],
    'idle': [],
    'quality': ['#playerSettings'],
    'advanced': ['#playerSettings', '#qualityAdvanced summary'],
    'delivery': ['#deliveryButton'],
    'routes': ['#deliveryButton', '#deliveryAdvanced summary'],
    'collections': ['#collectionButton'],
    'screen': ['#screenTab'],
    'logs': ['#showLogsBar'],
    'populated': [], 'current': [], 'paused': [], 'screenLive': ['#screenTab'],
    'tempoOpen': ['#speedSelect'], 'repeatOpen': ['#loopSelect'],
    'english': [], 'larger': [], 'ambient': [], 'lostTools': [], 'tunnel': [],
    'newLink': [], 'downloading': [], 'diskLow': [], 'update': ['#updateButton'],
    'linkError': ['#deliveryButton','#deliveryCheck','#checkChip'],
    'screenDirty': ['#screenTab'], 'moreLook': ['#openSettings','[data-section="setLook"]','#moreLook summary'],
    'moreNet': ['#openSettings','[data-section="setNet"]','#serverAdvanced summary'],
    'moreApp': ['#openSettings','[data-section="setApp"]','#appAdvanced summary'],
    'phoneReady':['#openSettings','[data-section="setPhone"]'],
    'serverAttach':['#openSettings','[data-section="setNet"]','#addServerToggle'],
    'serverDeploy':['#openSettings','[data-section="setNet"]','#addServerToggle','[data-mode="deploy"]'],
    **{m:['#screenTab'] for m in ('areaSource','appSource','deviceSource','silentSource')},
    **{f'palette-{key}': [] for key in ('minimal','minimal-light','night','broadcast','projector','stage','terminal','matrix')},
    **{section: ['#openSettings', f'[data-section="{section}"]']
       for section in ('setNet', 'setLook', 'setPhone', 'setDisk', 'setApp', 'setHelp')},
}
EXTENDED = os.environ.get('VRCAST_QA_FRAMES') == '1'
if EXTENDED:
    CASES.update({f'font-{face}': [] for face in (
        'golos', 'unbounded', 'exo', 'rubik', 'comfortaa', 'serif', 'lora', 'mono', 'pixel')})
    CASES['exitSettings'] = ['#openSettings', '[data-section="setNet"]']
ORIGINS = ('http://127.0.0.1:4717',)
SIZES = [(1180, 760), (980, 640), (1440, 900)]
IDLE = json.loads((HERE / 'idle.json').read_text('utf-8'))
ACTIVE = IDLE
SOURCES = {'monitors': [], 'windows': [], 'audioOutputs': [], 'audioDevices': []}
PAIRING = {'addresses':[ORIGINS[0]],'lanAccess':True,'pin':'000000'}
TRACKS = {'id':'clip1', 'audio':[{'index':0,'lang':'rus','codec':'aac'},{'index':1,'lang':'eng','codec':'aac'}],
          'audioTrack':0,'subtitles':[], 'external':[{'path':'sample.ru.srt','name':'sample.ru.srt','lang':'ru'}],
          'subtitle':None,'subStyle':'normal'}
FAILED_LINK = {'ok':False,'checks':[
    {'id':'reachable','ok':False,'level':'error','message':'Ссылка не открывается.',
     'fix':'Проверьте, что программа запущена и показ идёт.'},
    {'id':'https','ok':False,'level':'warn','message':'Ссылка без HTTPS — Quest обычно не играет такое.',
     'fix':'Для Quest нужна публичная ссылка.'},
    {'id':'video','ok':True,'level':'error','message':'Видео: H.264 High','fix':''}]}


def scenario(name):
    state = copy.deepcopy(IDLE)
    if name == 'phoneReady':
        state['config']['lanAccess']=True
    if name == 'areaSource':
        state['config'].update(captureMode='region',regionX=-200,regionY=100)
    if name == 'appSource':
        state['config'].update(captureMode='window',audioMode='process')
    if name in ('deviceSource','silentSource'):
        state['config']['audioMode']='device' if name=='deviceSource' else 'none'
    if name.startswith('palette-'):
        state['config']['theme'] = name[len('palette-'):]
    if name.startswith('font-'):
        state['config']['uiFont'] = name[len('font-'):]
    if name == 'larger':
        state['config']['uiScale'] = 1.2
        state['config']['uiFont'] = 'rubik'
    if name in ('lostTools','downloading'):
        state['tools']['ffmpeg'] = False
        state['linkReady'] = False
        state['delivery']['ready'] = False
    if name == 'downloading':
        state['toolDownloads']={'tools':{'state':'work','label':'Кодировщик','percent':52,'doneMb':52,'totalMb':100}}
    if name == 'diskLow':
        state['disk'].update(low=True, freeMb=261)
    if name == 'update':
        state['update']={'available':True,'version':'0.63.0','notes':'Исправления и улучшения.','checked':True,'installing':False}
    if name in ('tunnel','newLink'):
        link = 'https://sample.invalid/stream/live.m3u8'
        state.update(playbackUrl=link, tunnel={'state':'ready','url':link,'ready':True,'serves':True,'options':[],'speeds':{}})
        state['config']['outputMode'] = 'tunnel'
        state['delivery'].update(mode='tunnel', friendsCanSee=True, friendsReason='')
        if name == 'newLink':
            state['delivery']['tunnel']={'changedAt':1000,'friendsReason':'Предыдущий туннель отключился.'}
    if name in ('populated','current','paused','linkError','tempoOpen','repeatOpen'):
        state['queue'] = [
            {'id':'clip1', 'title':'Первый ролик', 'duration':126, 'local':True,'sourceUrl':'sample.mp4','hasVideo':True,'hasAudio':True},
            {'id':'clip2', 'title':'Следующий ролик', 'duration':658, 'local':True,'sourceUrl':'second.mp4','hasVideo':True,'hasAudio':True},
            {'id':'clip3', 'title':'Видео на отключённом диске', 'duration':315, 'local':True,'sourceUrl':'missing.mp4','unavailable':True},
        ]
        state['collections']['collections'][0].update(count=3,duration=1099)
    if name in ('current','paused','screenLive','screenDirty','linkError','tempoOpen','repeatOpen'):
        screen = name in ('screenLive','screenDirty')
        state.update(running=True, activeKind='screen' if screen else 'queue',currentId='' if screen else 'clip1',
                     progress={'elapsed':43, 'duration':0 if screen else 126, 'buffered':0, 'startedAt':0, 'speed':1})
        state['playback'].update(paused=name=='paused', revision=1)
        state['performance'].update(outputProfile=state['performance']['desiredProfile'])
        state['captureDirty'] = name == 'screenDirty'
        if name in ('tempoOpen','repeatOpen'):
            state['config'].update(loopMode='one',playbackSpeed=1.25)
            state['playback'].update(loopMode='one',speed=1.25)
            state['progress']['speed']=1.25
    pointer, _, press = POINTER.get(name, ('', '', False))
    return {'status':state,'lang':'en' if name=='english' else 'ru','ambient':name=='ambient',
            'closing':name=='exitSettings',
            'pointer':pointer, 'press':press, 'sources':SOURCES,
            'pairing':PAIRING if name=='phoneReady' else None,
            'tracks':TRACKS if name in ('current','paused','linkError','tempoOpen','repeatOpen') else None,
            'check':FAILED_LINK if name=='linkError' else None}

FONTS = {paths(f)[0]: (f, Path(os.environ['VRCAST_FONTS']).joinpath(*paths(f))) for f in FAMILIES}
CSS = '\n'.join(f'@font-face{{font-family:"{name}";src:url("{ORIGINS[0]}/qa-font/{key}") format("truetype");font-weight:100 900;font-style:normal}}'
                for key, (name, _) in FONTS.items())


def respond(route):
    url = urlparse(route.request.url)
    path = url.path
    if url.hostname == 'fonts.googleapis.com':
        return route.fulfill(content_type='text/css; charset=utf-8', body=CSS)
    if f'{url.scheme}://{url.netloc}' not in ORIGINS:
        return route.abort()
    if path.startswith('/qa-font/'):
        return route.fulfill(content_type='font/ttf', path=FONTS[path.split('/')[-1]][1])
    if path.startswith('/api/'):
        data = {
            '/api/capture-sources': SOURCES,
            '/api/capture-preview': {'unavailable': True},
            '/api/windows': [],
            '/api/collections': ACTIVE['collections'],
            '/api/queue/clip1/tracks': TRACKS,
            '/api/queue/clip2/tracks': dict(TRACKS,id='clip2',audio=[],external=[]),
            '/api/lan-info': {'addresses': PAIRING['addresses'] if ACTIVE['config']['lanAccess'] else []},
            '/api/pair/pin': {'pin': '000000', 'phones': 0},
            '/api/logs': {'lines': []},
            '/api/link/check': FAILED_LINK,
        }.get(path, ACTIVE)
        return route.fulfill(json=data)
    local = (PUBLIC / (path.lstrip('/') or 'index.html')).resolve()
    if PUBLIC not in local.parents or not local.is_file():
        return route.abort()
    ct = mimetypes.guess_type(str(local))[0] or 'application/octet-stream'
    if local.suffix == '.js':
        ct = 'application/javascript'
    return route.fulfill(path=local, content_type=ct)


# The same frozen time is passed to the GPUI painter. Capture transition start,
# intermediate frames and resting state. Browser chrome and mouse cursor are excluded.
FREEZE = """async ms => {
  const animations = document.getAnimations();
  for (const a of animations) {
    a.pause();
    a.currentTime = a.effect.getTiming().iterations === Infinity ? 0 : ms;
  }
  // Pausing is pending until Chromium commits the new compositor state.
  // Sample the painted backdrop and its dialog at the same requested time.
  await Promise.allSettled(animations.map(a => a.ready));
  await new Promise(resolve => requestAnimationFrame(() => resolve()));
}"""
MEASURE = """() => {
 const result = {};
 for (const element of document.querySelectorAll(
   '.app,.pick-menu,.brand,.brand-mark,.linkbar,.topbar,.toolbar,.side,.stage,.tabs,.hero-form,.hero-tiles,.queue-empty,.statusbar,.settings-nav,.settings-body,.deck-copy,.drop-hero h1,.hero-form button,[id],[data-section],[data-preset],[data-output],button[data-value],.adv summary,.queue-item,.track-card,[data-trk],[data-capture],[data-audio],[data-mode],.phone-copy,.phone-manual,.phone-copy b,.phone-copy small,.sub-title')) {
   const r = element.getBoundingClientRect();
   const style = getComputedStyle(element);
   if (!r.width || !r.height || style.visibility === 'hidden' || r.bottom <= 0 ||
       r.top >= innerHeight || r.left >= innerWidth || r.right <= 0 || element.classList.contains('sr')) continue;
   const section = element.id && element.id.startsWith('set') && element.matches('section');
   const row = element.matches('.queue-item') ? 'item:' + element.dataset.id : '';
   const popup = element.closest('.pick-menu');
   const prefix = popup ? (document.querySelector('#speedSelect[aria-expanded=true]')?'speed':'loop') : '';
   const choice = popup ? prefix+(popup===element?'Menu':':'+element.dataset.value) : '';
   const track = element.matches('[data-trk]') ? (element.dataset.trk==='audio'?'trackAudio':'trackSubtitle') : '';
   const card = element.dataset.capture ? 'capture:'+element.dataset.capture : element.dataset.audio ? 'audio:'+element.dataset.audio : '';
   const name = choice || row || track || card || element.dataset.mode || (section ? 'content-' + element.id : element.id) || element.dataset.section || element.dataset.preset ||
     element.dataset.output || (element.closest('[data-for]')?.dataset.for || '') + (element.dataset.value || '') ||
     (element.matches('.adv summary') ? element.parentNode.id + 'Summary' :
     element.matches('.hero-form button') ? 'heroAdd' : element.classList[0] || element.tagName);
   const item = {r: [r.x,r.y,r.width,r.height].map(n => Math.round(n*100)/100),
       fg: style.color, bg: style.backgroundColor, font: style.fontFamily.split(',')[0],
       px:parseFloat(style.fontSize), weight:parseInt(style.fontWeight), opacity: +style.opacity};
   if (element.children.length === 0 && element.textContent.length < 200)
     item.text = element.textContent.trim();
   if (name==='H1') {
     const range = document.createRange();
     range.selectNodeContents(element);
     item.lines = Array.from(range.getClientRects(), line => Math.round(line.width*100)/100);
     const marker=document.createElement('span');
     marker.style.cssText='display:inline-block;width:0;height:0;vertical-align:baseline;visibility:hidden';
     element.append(marker);
     try {
       const h=parseFloat(style.lineHeight);
       item.baseline=marker.getBoundingClientRect().top-element.getBoundingClientRect().bottom+h/2;
     } finally { marker.remove(); }
   }
   result[name] = item;
 }
 return result;
}"""


TYPE_METRICS = """() => {
  const box=document.createElement('div'), label=document.createElement('span');
  const marker=document.createElement('span');
  box.style.cssText='position:fixed;left:0;top:0;height:40px;width:300px;display:flex;align-items:center;visibility:hidden';
  marker.style.cssText='display:inline-block;width:0;height:0;vertical-align:baseline';
  label.append('Ящик 146',marker); box.append(label); document.body.append(box);
  try {
    return Array.from({length:9},(_,i)=>{
      const size=i+10;
      label.style.cssText='font-size:'+size+'px;font-weight:400';
      return [size,...[1,1.4,1.5].map(h=>{
        label.style.lineHeight=h;
        return marker.getBoundingClientRect().top-20;
      })];
    });
  } finally { box.remove(); }
}"""


def frame_times(name):
    if name == 'exitSettings':
        return [0,17,33,50,67,83,100,117,133,139]
    if name in POINTER:
        return [0,17,33,50,67,83,100,117,120,133,150,250]
    if name in ('quality', 'delivery', 'collections') or EXTENDED and name in ('tempoOpen','repeatOpen'):
        return [0, 17, 33, 50, 67, 83, 100, 117, 133, 140, 250]
    if name == 'setNet' or (EXTENDED and name in ('logs','setLook','setPhone','setDisk','setApp','setHelp')):
        return [0, 17, 33, 50, 67, 83, 100, 117, 133, 150, 167, 180, 250]
    return [250]


def capture(folder, full):
    global ACTIVE
    with sync_playwright() as pw:
        browser = pw.chromium.launch(args=['--disable-background-networking'])
        for w, h in SIZES:
            ctx = browser.new_context(viewport={'width': w, 'height': h}, locale='ru-RU', device_scale_factor=1)
            ctx.route('**/*', respond)
            errors = []
            page = ctx.new_page()
            page.on('pageerror', lambda e: errors.append(str(e)))
            for name, actions in CASES.items():
                if not full and w != 1180 and name != 'idle':
                    continue
                config = scenario(name)
                ACTIVE = config['status']
                if page.url == 'about:blank':
                    page.goto(ORIGINS[0], wait_until='load')
                page.evaluate("""cfg => {
                    localStorage.clear();
                    localStorage.setItem('ui-lang',cfg.lang==='en'?'en':'auto');
                    localStorage.setItem('theme',cfg.status.config.theme);
                    localStorage.setItem('ambient',cfg.ambient?'1':'0');
                }""", config)
                page.goto(ORIGINS[0], wait_until='load')
                view = '.queue-item' if ACTIVE['queue'] else '#stopLive' if ACTIVE['running'] else '#firstRun'
                page.locator(view).first.wait_for(state='visible', timeout=7000)
                if config['tracks']:
                    page.locator('[data-trk="audio"]').first.wait_for(state='visible',timeout=7000)
                page.evaluate('() => document.fonts.ready')
                page.evaluate(FREEZE, 500)
                for sel in actions:
                    # Dispatch via the real handlers. Avoid hover and focus-visible styling.
                    if sel=='#checkChip':
                        page.locator('#checkChip.bad').wait_for(state='visible',timeout=5000)
                    page.locator(sel).first.evaluate("""node => {
                        node.click();
                        // Capture CSS animations synchronously. A slow hosted
                        // desktop can otherwise finish a short transition
                        // before Playwright has returned from click().
                        for (const a of document.getAnimations()) {
                            if (a instanceof CSSAnimation) a.pause();
                        }
                    }""")
                if name == 'screenDirty':
                    page.locator('#monitorSource').dispatch_event('change')
                if name == 'phoneReady':
                    page.wait_for_function("() => document.querySelector('#phoneLinkCopy').dataset.url.endsWith('/m')",timeout=5000)
                page.wait_for_timeout(30)
                page.evaluate('() => document.fonts.ready')
                if name == 'exitSettings':
                    # Preserve the stylesheet's actual exit animation. The live
                    # click / timeout / focus path is covered in pipeline.py.
                    page.evaluate(FREEZE, 500)
                    page.locator('#settingsDialog[open]').evaluate("""node => {
                        node.classList.add('closing');
                        node.getAnimations().forEach(a => a.pause());
                    }""")
                if ACTIVE['queue']:
                    # The release defers off-screen rows via content-visibility:auto.
                    # Let Chromium compute visible tracks before measuring layout.
                    page.evaluate('() => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => done(true))))')
                if name in POINTER:
                    page.evaluate(FREEZE, 500)
                    _, selector, press = POINTER[name]
                    target = page.locator(selector).first
                    rect = target.bounding_box()
                    assert rect is not None, selector
                    page.mouse.move(rect['x'] + rect['width']/2, rect['y'] + rect['height']/2)
                    if press:
                        page.evaluate(FREEZE, 500)
                        page.mouse.down()
                    transitions = target.evaluate("""(node, press) => {
                        node.getBoundingClientRect();
                        const animations = node.getAnimations().filter(a =>
                            a instanceof CSSTransition && (!press || a.transitionProperty==='transform'));
                        for (const a of animations) {a.pause(); a.currentTime=0;}
                        window.interaction = animations;
                        return animations.length;
                    }""", press)
                    assert transitions, name
                for ms in frame_times(name) if full else [250]:
                    if name in POINTER:
                        page.evaluate("ms => window.interaction.forEach(a => a.currentTime = ms)", ms)
                    else:
                        page.evaluate(FREEZE, ms)
                    stem = f'{w}-{h}-{name}-{ms}'
                    metrics = page.evaluate(MEASURE)
                    if name == 'idle' and ms == 250:
                        metrics["app"]["typeMetrics"] = page.evaluate(TYPE_METRICS)
                    (folder / f'{stem}.json').write_text(json.dumps(metrics, ensure_ascii=False), 'utf-8')
                    if full:
                        page.screenshot(path=folder / f'{stem}.png')
                    if ms == 250:
                        print('reference', stem, len(metrics), 'visible elements')
                if name in POINTER:
                    page.mouse.move(0,0)
                    if press:
                        page.mouse.up()
                if errors:
                    raise RuntimeError(errors)
            ctx.close()
        browser.close()


if __name__ == '__main__':
    folder = Path(os.environ['RUNNER_TEMP']) / 'reference'
    folder.mkdir(exist_ok=True)
    capture(folder, '--frames' in sys.argv)
