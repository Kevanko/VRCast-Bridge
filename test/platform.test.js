import test from 'node:test';
import assert from 'node:assert/strict';
import { chmodSync, existsSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { EventEmitter } from 'node:events';
import { spawnSync } from 'node:child_process';
import { runInNewContext } from 'node:vm';
import { tmpdir } from 'node:os';
import { join, posix } from 'node:path';
import {
  IS_LINUX, exe, listAudioLinux, listWindowsX11, parseClientList, parsePactlShort, parsePwDump, parseXprop,
  parseXrandr, parseXwininfo, pulseSource, screenInput, toolSources, which,
} from '../src/platform.js';

// Проверяем настоящую точку входа оболочки без запуска Electron, сети и процессов.
function desktop({ env = {}, config = {}, status, spawnError = false, stuck = false, displays = [], timers }) {
  const views = [], requests = [], signals = [], logs = [], children = [];
  let start;
  const app = {
    commandLine: { appendSwitch() {} }, getPath: () => '/home/test', requestSingleInstanceLock: () => true,
    on() {}, whenReady: () => ({ then: fn => { start = fn; } }), exit() {},
  };
  const contents = Object.assign(new EventEmitter(), { setWindowOpenHandler() {} });
  class BrowserWindow extends EventEmitter {
    webContents = contents;
    loadURL(url) { views.push(decodeURIComponent(url)); }
    setMenu() {}
    hide() {}
    isVisible() { return false; }
    close() { contents.emit('close-requested'); }
  }
  const modules = {
    electron: { app, BrowserWindow, Menu: { setApplicationMenu() {} }, screen: { getAllDisplays: () => displays } },
    'node:path': posix,
    'node:fs': {
      readFileSync: file => file === '/custom/config.json' ? JSON.stringify(config) : '',
      mkdirSync() {}, openSync: path => { logs.push(path); return 42; }, closeSync() {},
    },
    'node:child_process': { spawn(exe, args, options) {
      const child = new EventEmitter();
      child.kill = signal => { signals.push(signal); if (!stuck || signal === 'SIGKILL') child.emit('exit'); return true; };
      children.push(options);
      if (spawnError) queueMicrotask(() => child.emit('error', new Error('spawn failed')));
      return child;
    } },
  };
  const context = {
    require: name => modules[name], process: { env, execPath: '/electron' }, __dirname: '/app/desktop',
    AbortSignal, setTimeout: fn => setImmediate(fn), clearTimeout: clearImmediate,
    fetch: async (url, opts = {}) => {
      requests.push([opts.method || 'GET', url]);
      return status(Number(new URL(url).port), children.length);
    },
  };
  if (timers) {
    class Tray extends EventEmitter { setToolTip() {} setContextMenu() {} }
    Object.assign(modules.electron, { Tray, nativeImage: { createFromPath: () => ({ resize() {} }) } });
    modules.electron.Menu.buildFromTemplate = items => items;
    context.setTimeout = (fn, delay) => {
      const timer = { fn, delay, unref() {} };
      timers.push(timer);
      return timer;
    };
    context.clearTimeout = () => {};
  }
  runInNewContext(readFileSync(new URL('../desktop/main.js', import.meta.url), 'utf8'), context);
  return { start, requests, views, signals, logs, children, contents, stop: context.quitAll, state: context.readState, convert: context.convertRegion };
}
const vrcast = port => Response.json({ appVersion: '0.61.6', port, running: false, config: { closeToTray: false } });

test('Electron: чужой ответ на занятом порту не открываем и не выключаем', async () => {
  for (const status of [
    () => Response.json({}), port => Response.json({ appVersion: '0.61.6', port, running: false, config: {} }, { status: 404 }),
    port => Response.json({ appVersion: ' ', port, running: false, config: {} }),
    port => vrcast(port + 1), () => new Response('not json'),
  ]) {
    const ui = desktop({ status });
    await ui.start();
    assert.match(ui.views.at(-1), /порт.*4717/i);
    assert.equal(ui.children.length, 0);
    await ui.stop();
    assert.equal(ui.requests.some(([method]) => method === 'POST'), false);
  }
});

test('Electron: привязка к уже работающему VRCast сохраняет его после выхода и учитывает смену порта', async () => {
  const config = { port: 4818 };
  const ui = desktop({ env: { VRCAST_DATA_DIR: '/custom' }, config, status: vrcast });
  await ui.start();
  assert.equal(ui.views.at(-1), 'http://127.0.0.1:4818/');
  config.port = 4820;
  assert.equal((await ui.state()).closeToTray, false);
  assert.match(ui.requests.at(-1)[1], /:4820\//);
  ui.contents.emit('will-navigate', { preventDefault() {} }, 'http://127.0.0.1:4820/');
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(ui.views.at(-1), 'http://127.0.0.1:4820/');
  await ui.stop();
  assert.equal(ui.children.length, 0);
  assert.equal(ui.requests.some(([method]) => method === 'POST'), false);
});

test('Electron: неверный VRCAST_PORT не затрагивает порт другого экземпляра', async () => {
  for (const port of ['abc', '1023', '4717.5', '65401']) {
    const ui = desktop({ env: { VRCAST_PORT: port }, status: vrcast });
    await ui.start();
    assert.match(ui.views.at(-1), /VRCAST_PORT/);
    await ui.stop();
    assert.equal(ui.children.length, 0);
    assert.equal(ui.requests.length, 0);
  }
});

const refused = () => { throw new TypeError('fetch failed', { cause: { code: 'ECONNREFUSED' } }); };

test('Electron: ошибка создания процесса оставляет окно с путём к журналу', async () => {
  const ui = desktop({ env: { VRCAST_DATA_DIR: '/custom' }, status: refused, spawnError: true });
  await ui.start();
  assert.ok(ui.views.at(-1).includes('/custom/logs/vrcast.log.stdout'));
  await ui.stop();
  assert.deepEqual(ui.signals, []);
});

test('Electron: собственный сервер закрывается по дескриптору и не затрагивает новый адрес', async () => {
  const env = { VRCAST_DATA_DIR: '/custom', VRCAST_PORT: '4819' };
  const ui = desktop({ env, config: { port: 4818 }, status: (port, children) => {
    if (!children) refused();
    return vrcast(port);
  } });
  await ui.start();
  assert.equal(ui.views.at(-1), 'http://127.0.0.1:4819/');
  assert.deepEqual(ui.logs, ['/custom/logs/vrcast.log.stdout']);
  assert.equal(ui.children.length, 1);
  await ui.stop();
  assert.deepEqual(ui.signals, ['SIGTERM']);
  assert.equal(ui.requests.some(([method]) => method === 'POST'), false);
});

test('Electron: схема close закрывает окно, зависший дочерний сервер останавливается после таймаута', async () => {
  const ui = desktop({ stuck: true, status: (port, children) => children ? vrcast(port) : refused() });
  await ui.start();
  let closed = 0;
  ui.contents.on('close-requested', () => closed++);
  for (const url of ['vrcast://close-other', 'vrcast://close/']) ui.contents.emit('will-navigate', { preventDefault() {} }, url);
  assert.equal(closed, 1);
  await ui.stop();
  assert.deepEqual(ui.signals, ['SIGTERM', 'SIGKILL']);
});

test('Electron: скрытый трей опрашивает сервер реже, во время эфира возвращается к штатному интервалу', async () => {
  const timers = [];
  let running = false;
  const ui = desktop({ timers, status: port => Response.json({ appVersion: '0.62.2', port, running, config: {} }) });
  await ui.start();
  await timers.shift().fn();
  assert.equal(timers[0].delay, 30000);
  running = true;
  await timers.shift().fn();
  assert.equal(timers[0].delay, 3000);
  await ui.stop();
  await timers.shift().fn();
  assert.equal(timers.length, 0);
});

test('Electron: выбор области и рамка используют начало и масштаб конкретного монитора X11', () => {
  const { convert } = desktop({ displays: [
    { bounds: { x: 0, y: 0, width: 1920, height: 1080 }, scaleFactor: 1 },
    { bounds: { x: 1920, y: 0, width: 1280, height: 720 }, nativeOrigin: { x: 1920, y: 0 }, scaleFactor: 2 },
  ] });
  const rect = { x: 2020, y: 50, width: 320, height: 180 };
  const pixels = { x: 2120, y: 100, width: 640, height: 360 };
  assert.deepEqual({ ...convert(rect, true) }, pixels);
  assert.deepEqual({ ...convert(pixels, false) }, rect);
  assert.deepEqual({ ...convert({ x: 1800, y: 0, width: 200, height: 60 }, true) }, { x: 1800, y: 0, width: 280, height: 120 });
  assert.equal(convert({ ...rect, x: -600 }, true), null);
});

// Подставляем curl в Bash, чтобы stop не трогал ни сеть, ни процессы пользователя.
test('Linux CLI проверяет экземпляр перед остановкой и читает порт только из корня конфига', () => {
  const gitBash = join(process.env.ProgramFiles || 'C:/Program Files', 'Git', 'bin', 'bash.exe');
  const bash = process.platform === 'win32' && existsSync(gitBash) ? gitBash : 'bash';
  const data = mkdtempSync(join(tmpdir(), 'vrcast-cli-'));
  writeFileSync(join(data, 'config.json'), JSON.stringify({ port: 4821, servers: [{ port: 8554 }] }));
  const run = body => spawnSync(bash, ['-c', `
    curl() {
      case "$*" in
        *127.0.0.1:4821/api/status*) echo "$RESPONSE";;
        *127.0.0.1:4821/api/shutdown*) echo "shutdown" >&2;;
        *) echo "unexpected request" >&2; return 1;;
      esac
    }
    pkill() { echo "unexpected pkill" >&2; return 1; }
    set -- stop
    source bin/vrcast
  `], { windowsHide: true, timeout: 10000, encoding: 'utf8',
    env: { ...process.env, VRCAST_DATA_DIR: data, VRCAST_PORT: '', RESPONSE: JSON.stringify(body) } });
  const foreign = run({ port: 4821 });
  assert.equal(foreign.status, 1);
  assert.equal(foreign.stderr, '');
  const owned = run({ port: 4821, appVersion: '0.62.2', running: true, config: {} });
  assert.equal(owned.status, 0, owned.stderr);
  assert.equal(owned.stderr.trim(), 'shutdown');
});

test('parseXrandr: мониторы со смещением, основной и отключённые', () => {
  const text = [
    'Screen 0: minimum 320 x 200, current 3840 x 1080, maximum 16384 x 16384',
    'eDP connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 344mm x 193mm',
    '   1920x1080     60.00*+',
    'HDMI-1 connected 1920x1080+1920+0 (normal left inverted right x axis y axis) 527mm x 296mm',
    'DP-1 disconnected (normal left inverted right x axis y axis)',
  ].join('\n');
  assert.deepEqual(parseXrandr(text), [
    { id: 'eDP', name: 'Основной монитор', x: 0, y: 0, width: 1920, height: 1080, primary: true },
    { id: 'HDMI-1', name: 'HDMI-1', x: 1920, y: 0, width: 1920, height: 1080, primary: false },
  ]);
});

test('parseXrandr: без primary основным становится первый, мусор даёт пустой список', () => {
  const [first, second] = parseXrandr('A connected 100x100+0+0\nB connected 200x200+100+0');
  assert.equal(first.primary, true);
  assert.equal(second.primary, false);
  assert.deepEqual(parseXrandr('Can\'t open display'), []);
});

test('parseClientList: идентификаторы окон из xprop -root', () => {
  assert.deepEqual(parseClientList('_NET_CLIENT_LIST(WINDOW): window id # 0x3a00007, 0x4800003'), [0x3a00007, 0x4800003]);
  assert.deepEqual(parseClientList('_NET_CLIENT_LIST:  not found.'), []);
});

test('parseXprop: заголовок, процесс, свёрнутость и служебные окна', () => {
  const info = parseXprop([
    '_NET_WM_NAME(UTF8_STRING) = "Видео \\"тест\\""',
    'WM_NAME(STRING) = "old"',
    '_NET_WM_PID(CARDINAL) = 4242',
    '_NET_WM_STATE(ATOM) = _NET_WM_STATE_HIDDEN, _NET_WM_STATE_FOCUSED',
    '_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_NORMAL',
    'WM_CLASS(STRING) = "chrome", "Google-chrome"',
  ].join('\n'));
  assert.deepEqual(info, { title: 'Видео "тест"', pid: 4242, hidden: true, className: 'Google-chrome', service: false });
  assert.equal(parseXprop('_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_DESKTOP').service, true);
  assert.equal(parseXprop('WM_NAME(STRING) = "только старое имя"').title, 'только старое имя');
});

test('parseXwininfo: абсолютные координаты и размер', () => {
  const text = '  Absolute upper-left X:  427\n  Absolute upper-left Y:  -75\n  Width: 930\n  Height: 667\n';
  assert.deepEqual(parseXwininfo(text), { x: 427, y: -75, width: 930, height: 667 });
  assert.equal(parseXwininfo('xwininfo: error'), null);
});

test('listWindowsX11: собирает окна, пропускает без заголовка, мелкие и служебные', async () => {
  const props = {
    100: '_NET_WM_NAME(UTF8_STRING) = "Б-окно"\n_NET_WM_PID(CARDINAL) = 1\n_NET_WM_STATE(ATOM) =\n',
    200: '_NET_WM_NAME(UTF8_STRING) = "А-окно"\n_NET_WM_PID(CARDINAL) = 2\n_NET_WM_STATE(ATOM) = _NET_WM_STATE_HIDDEN\n',
    300: '_NET_WM_PID(CARDINAL) = 3\n',
    400: '_NET_WM_NAME(UTF8_STRING) = "dock"\n_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_DOCK\n',
    500: '_NET_WM_NAME(UTF8_STRING) = "крошка"\n',
  };
  const size = { 500: [4, 4] };
  const run = async (command, args) => {
    if (command === 'xprop' && args[0] === '-root') return { status: 0, stdout: '_NET_CLIENT_LIST(WINDOW): window id # 0x64, 0xc8, 0x12c, 0x190, 0x1f4' };
    const id = Number(args[1]);
    if (command === 'xprop') return { status: 0, stdout: props[id] || '' };
    const [width, height] = size[id] || [800, 600];
    return { status: 0, stdout: `Absolute upper-left X: 10\nAbsolute upper-left Y: 20\nWidth: ${width}\nHeight: ${height}` };
  };
  const windows = await listWindowsX11(run);
  assert.deepEqual(windows.map(item => [item.title, item.handle, item.minimized]), [['А-окно', '200', true], ['Б-окно', '100', false]]);
  assert.deepEqual([windows[1].x, windows[1].y, windows[1].width, windows[1].height], [10, 20, 800, 600]);
});

test('parsePwDump: выходы, входы и выход по умолчанию', () => {
  const dump = JSON.stringify([
    { type: 'PipeWire:Interface:Metadata', metadata: [{ key: 'default.audio.sink', value: { name: 'sink.b' } }] },
    { type: 'PipeWire:Interface:Node', info: { props: { 'node.name': 'sink.a', 'node.description': 'Колонки', 'media.class': 'Audio/Sink' } } },
    { type: 'PipeWire:Interface:Node', info: { props: { 'node.name': 'sink.b', 'media.class': 'Audio/Sink' } } },
    { type: 'PipeWire:Interface:Node', info: { props: { 'node.name': 'mic.a', 'media.class': 'Audio/Source' } } },
    { type: 'PipeWire:Interface:Node', info: { props: { 'node.name': 'video', 'media.class': 'Video/Source' } } },
    { id: 7, info: null },
  ]);
  assert.deepEqual(parsePwDump(dump), {
    sinks: [{ id: 'sink.a', name: 'Колонки', isDefault: false }, { id: 'sink.b', name: 'sink.b', isDefault: true }],
    sources: ['mic.a'],
  });
});

test('parsePwDump: два склеенных массива (граф изменился во время дампа) и мусор', () => {
  const node = { type: 'PipeWire:Interface:Node', info: { props: { 'node.name': 'sink.a', 'media.class': 'Audio/Sink' } } };
  const glued = `${JSON.stringify([node], null, 2)}\n${JSON.stringify([{ id: 63, info: null }], null, 2)}\n`;
  assert.equal(parsePwDump(glued).sinks.length, 1);
  assert.deepEqual(parsePwDump('не json'), { sinks: [], sources: [] });
});

test('parsePactlShort и запасной путь через pactl, когда pw-dump нет', async () => {
  assert.deepEqual(parsePactlShort('1\tsink.a\tPipeWire\n2\tsink.b\tPipeWire\n'), ['sink.a', 'sink.b']);
  const run = async (command, args) => {
    if (command === 'pw-dump') throw new Error('ENOENT');
    return { status: 0, stdout: args[2] === 'sinks' ? '1\tout.a\tx\n' : '1\tin.a\tx\n2\tout.a.monitor\tx\n' };
  };
  const result = await listAudioLinux(run);
  assert.deepEqual(result.sinks.map(item => item.id), ['out.a']);
  assert.deepEqual(result.sources, ['in.a']);
});

test('pulseSource: источник звука по режиму', () => {
  assert.equal(pulseSource({ audioMode: 'system' }), '@DEFAULT_MONITOR@');
  assert.equal(pulseSource({ audioMode: 'process' }), '@DEFAULT_MONITOR@');
  assert.equal(pulseSource({ audioMode: 'output', audioOutputId: 'sink.a' }), 'sink.a.monitor');
  assert.equal(pulseSource({ audioMode: 'output' }), '@DEFAULT_MONITOR@');
  assert.equal(pulseSource({ audioMode: 'device', captureAudioDevice: 'mic.a' }), 'mic.a');
  assert.equal(pulseSource({ audioMode: 'device' }), null);
  assert.equal(pulseSource({ audioMode: 'none' }), null);
});

test('screenInput: аргументы ffmpeg для экрана, области и окна', { skip: !IS_LINUX && 'только Linux' }, () => {
  const display = process.env.DISPLAY || ':0';
  assert.deepEqual(screenInput({ fps: 30 }), ['-f', 'x11grab', '-draw_mouse', '1', '-framerate', '30', '-i', display]);
  assert.deepEqual(screenInput({ rect: { x: 1920, y: 10, width: 1280, height: 720 }, fps: 15 }),
    ['-f', 'x11grab', '-draw_mouse', '1', '-framerate', '15', '-video_size', '1280x720', '-i', `${display}+1920,10`]);
  assert.deepEqual(screenInput({ windowId: '50980409', fps: 5 }),
    ['-f', 'x11grab', '-draw_mouse', '1', '-framerate', '5', '-window_id', '0x309e639', '-i', display]);
});

test('exe, which и источники утилит', { skip: !IS_LINUX && 'только Linux' }, () => {
  assert.equal(exe('ffmpeg'), 'ffmpeg');
  const directory = mkdtempSync(join(tmpdir(), 'vrcast-which-'));
  const tool = join(directory, 'faketool');
  writeFileSync(tool, '#!/bin/sh\n');
  assert.equal(which('faketool', directory), '', 'без бита исполнения файл не считается утилитой');
  chmodSync(tool, 0o755);
  assert.equal(which('faketool', `/nonexistent:${directory}`), tool);
  const sources = toolSources();
  assert.deepEqual(Object.keys(sources).sort(), ['cloudflared', 'ffmpeg', 'mediamtx', 'yt-dlp']);
  // Только прямые ссылки: API GitHub упирается в лимит запросов на общих адресах.
  for (const source of Object.values(sources)) assert.ok(source.url?.startsWith('https://github.com/') && !source.github, JSON.stringify(source));
  assert.match(sources.mediamtx.url, new RegExp(`mediamtx_v[\\d.]+_linux_${process.arch === 'arm64' ? 'arm64' : 'amd64'}\\.tar\\.gz$`));
  assert.deepEqual(sources.ffmpeg.unpack, ['ffmpeg', 'ffprobe']);
});
