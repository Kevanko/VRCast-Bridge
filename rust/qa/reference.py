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

CASES = {
    'idle': [],
    'quality': ['#playerSettings'],
    'advanced': ['#playerSettings', '#qualityAdvanced summary'],
    'delivery': ['#deliveryButton'],
    'routes': ['#deliveryButton', '#deliveryAdvanced summary'],
    'collections': ['#collectionButton'],
    'screen': ['#screenTab'],
    'logs': ['#showLogsBar'],
    'populated': [], 'current': [], 'paused': [], 'screenLive': ['#screenTab'],
    'english': [], 'larger': [], 'ambient': [], 'lostTools': [], 'tunnel': [],
    **{f'palette-{key}': [] for key in ('minimal','minimal-light','night','broadcast','projector','stage','terminal','matrix')},
    **{section: ['#openSettings', f'[data-section="{section}"]']
       for section in ('setNet', 'setLook', 'setPhone', 'setDisk', 'setApp', 'setHelp')},
}
ORIGINS = ('http://127.0.0.1:4717',)
SIZES = [(1180, 760), (980, 640), (1440, 900)]
IDLE = json.loads((HERE / 'idle.json').read_text('utf-8'))
ACTIVE = IDLE
TRACKS = {'id':'clip1', 'audio':[{'index':0,'lang':'rus','codec':'aac'},{'index':1,'lang':'eng','codec':'aac'}],
          'audioTrack':0,'subtitles':[], 'external':[{'path':'sample.ru.srt','name':'sample.ru.srt','lang':'ru'}],
          'subtitle':None,'subStyle':'normal'}


def scenario(name):
    state = copy.deepcopy(IDLE)
    if name.startswith('palette-'):
        state['config']['theme'] = name[len('palette-'):]
    if name == 'larger':
        state['config']['uiScale'] = 1.2
        state['config']['uiFont'] = 'rubik'
    if name == 'lostTools':
        state['tools']['ffmpeg'] = False
        state['linkReady'] = False
        state['delivery']['ready'] = False
    if name == 'tunnel':
        link = 'https://sample.invalid/stream/live.m3u8'
        state.update(playbackUrl=link, tunnel={'state':'ready','url':link,'ready':True,'serves':True,'options':[],'speeds':{}})
        state['config']['outputMode'] = 'tunnel'
        state['delivery'].update(mode='tunnel', friendsCanSee=True, friendsReason='')
    if name in ('populated','current','paused'):
        state['queue'] = [
            {'id':'clip1', 'title':'Первый ролик', 'duration':126, 'local':True,'sourceUrl':'sample.mp4','hasVideo':True,'hasAudio':True},
            {'id':'clip2', 'title':'Следующий ролик', 'duration':658, 'local':True,'sourceUrl':'second.mp4','hasVideo':True,'hasAudio':True},
            {'id':'clip3', 'title':'Видео на отключённом диске', 'duration':315, 'local':True,'sourceUrl':'missing.mp4','unavailable':True},
        ]
        state['collections']['collections'][0].update(count=3,duration=1099)
    if name in ('current','paused','screenLive'):
        screen = name == 'screenLive'
        state.update(running=True, activeKind='screen' if screen else 'queue',currentId='' if screen else 'clip1',
                     progress={'elapsed':43, 'duration':0 if screen else 126, 'buffered':0, 'startedAt':0, 'speed':1})
        state['playback'].update(paused=name=='paused', revision=1)
        state['performance'].update(outputProfile=state['performance']['desiredProfile'])
    return {'status':state,'lang':'en' if name=='english' else 'ru','ambient':name=='ambient',
            'tracks':TRACKS if name in ('current','paused') else None}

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
            '/api/capture-sources': {'monitors': [], 'windows': [], 'audioOutputs': [], 'audioDevices': []},
            '/api/capture-preview': {'unavailable': True},
            '/api/windows': [],
            '/api/collections': ACTIVE['collections'],
            '/api/queue/clip1/tracks': TRACKS,
            '/api/queue/clip2/tracks': dict(TRACKS,id='clip2',audio=[],external=[]),
            '/api/lan-info': {'addresses': []},
            '/api/pair/pin': {'pin': '000000', 'phones': 0},
            '/api/logs': {'lines': []},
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
FREEZE = """ms => {
  for (const a of document.getAnimations()) {
    a.pause();
    a.currentTime = a.effect.getTiming().iterations === Infinity ? 0 : ms;
  }
}"""
MEASURE = """() => {
 const result = {};
 for (const element of document.querySelectorAll(
   '.app,.brand,.brand-mark,.linkbar,.topbar,.toolbar,.side,.stage,.tabs,.hero-form,.hero-tiles,.queue-empty,.statusbar,.settings-nav,.settings-body,.deck-copy,.drop-hero h1,.hero-form button,[id],[data-section],[data-preset],[data-output],button[data-value],.adv summary,.queue-item,.track-card,[data-trk]')) {
   const r = element.getBoundingClientRect();
   const style = getComputedStyle(element);
   if (!r.width || !r.height || style.visibility === 'hidden' || r.bottom <= 0 ||
       r.top >= innerHeight || r.left >= innerWidth || r.right <= 0 || element.classList.contains('sr')) continue;
   const section = element.id && element.id.startsWith('set') && element.matches('section');
   const row = element.matches('.queue-item') ? 'item:' + element.dataset.id : '';
   const track = element.matches('[data-trk]') ? (element.dataset.trk==='audio'?'trackAudio':'trackSubtitle') : '';
   const name = row || track || (section ? 'content-' + element.id : element.id) || element.dataset.section || element.dataset.preset ||
     element.dataset.output || (element.closest('[data-for]')?.dataset.for || '') + (element.dataset.value || '') ||
     (element.matches('.adv summary') ? element.parentNode.id + 'Summary' :
     element.matches('.hero-form button') ? 'heroAdd' : element.classList[0] || element.tagName);
   const item = {r: [r.x,r.y,r.width,r.height].map(n => Math.round(n*100)/100),
       fg: style.color, bg: style.backgroundColor, font: style.fontFamily.split(',')[0],
       px:parseFloat(style.fontSize), weight:parseInt(style.fontWeight), opacity: +style.opacity};
   if (element.children.length === 0 && element.textContent.length < 200)
     item.text = element.textContent.trim();
   result[name] = item;
 }
 return result;
}"""


def frame_times(name):
    if name in ('quality', 'delivery', 'collections'):
        return [0, 17, 33, 50, 67, 83, 100, 117, 133, 140, 250]
    if name == 'setNet':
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
                    page.locator(sel).first.evaluate('node => node.click()')
                page.wait_for_timeout(30)
                page.evaluate('() => document.fonts.ready')
                for ms in frame_times(name) if full else [250]:
                    page.evaluate(FREEZE, ms)
                    stem = f'{w}-{h}-{name}-{ms}'
                    metrics = page.evaluate(MEASURE)
                    (folder / f'{stem}.json').write_text(json.dumps(metrics, ensure_ascii=False), 'utf-8')
                    if full:
                        page.screenshot(path=folder / f'{stem}.png')
                    if ms == 250:
                        print('reference', stem, len(metrics), 'visible elements')
                if errors:
                    raise RuntimeError(errors)
            ctx.close()
        browser.close()


if __name__ == '__main__':
    folder = Path(os.environ['RUNNER_TEMP']) / 'reference'
    folder.mkdir(exist_ok=True)
    capture(folder, '--frames' in sys.argv)
