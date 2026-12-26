'use strict';
// Оболочка VRCast Bridge для Linux: то же, что WebView2-окно на Windows —
// окно со страницей сервера, трей, диалоги выхода, выбор области и подсветка.
const { app, BrowserWindow, Menu, Notification, Tray, dialog, ipcMain, nativeImage, screen, shell } = require('electron');
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

// AppArmor в Ubuntu 24.04 запрещает песочнице Chromium без suid-помощника.
app.commandLine.appendSwitch('no-sandbox');

// В пакете (AppImage, .deb) файлы программы лежат рядом, в resources; из исходников — на уровень выше.
const ROOT = app.isPackaged ? process.resourcesPath : path.resolve(__dirname, '..');
const DATA_DIR = process.env.VRCAST_DATA_DIR ? path.resolve(process.env.VRCAST_DATA_DIR)
  : path.join(process.env.XDG_DATA_HOME || path.join(app.getPath('home'), '.local', 'share'), 'VRCastBridge');
const SERVER_LOG = path.join(DATA_DIR, 'logs', 'vrcast.log.stdout');
// Тот же порядок, что у сервера: переменная окружения, порт из настроек, 4717.
const validPort = value => Number.isInteger(value) && value >= 1024 && value <= 65400;
// Порт могут сменить в настройках на ходу, поэтому адрес считаем каждый раз.
function currentPort() {
  if (process.env.VRCAST_PORT) {
    const port = Number(process.env.VRCAST_PORT);
    if (!validPort(port)) throw new Error('VRCAST_PORT должен быть от 1024 до 65400.');
    return port;
  }
  try {
    const port = Number(JSON.parse(fs.readFileSync(path.join(DATA_DIR, 'config.json'), 'utf8')).port);
    if (validPort(port)) return port;
  } catch {}
  return 4717;
}
const urlBase = port => `http://127.0.0.1:${port}/`;
const GEOMETRY_FILE = path.join(DATA_DIR, 'window.txt');
const ICON = path.join(ROOT, 'launcher', 'assets', 'vrcast-icon.png');
const MEDIA_EXTENSIONS = ['mp4', 'mkv', 'webm', 'mov', 'avi', 'm4v', 'ts', 'mp3', 'm4a', 'aac', 'flac', 'wav', 'ogg', 'opus'];

let win = null, tray = null, serverChild = null;
let exiting = false, exitRequested = false, trayHintShown = false, broadcasting = false;

const primaryInstance = app.requestSingleInstanceLock();
if (!primaryInstance) app.quit();
app.on('second-instance', () => showWindow());

// Порт может принадлежать другой программе. Запускаем свой процесс только при
// отказе в подключении. Любой ответ HTTP проверяем до открытия окна и команд.
async function serverStatus() {
  const port = currentPort();
  let response;
  try {
    response = await fetch(`${urlBase(port)}api/status?logs=0`, { signal: AbortSignal.timeout(2500), redirect: 'manual' });
  } catch (error) {
    if (error.cause?.code === 'ECONNREFUSED') return null;
    throw new Error(`Не удалось проверить VRCast Bridge на порту ${port}.`);
  }
  const state = response.ok ? await response.json().catch(() => null) : null;
  if (typeof state?.appVersion !== 'string' || !state.appVersion.trim() || state.port !== port
      || typeof state.running !== 'boolean' || !state.config || typeof state.config !== 'object') {
    throw new Error(`Порт ${port} занят. Проверьте, какая программа его использует.`);
  }
  return state;
}

async function readState() {
  try {
    const root = await serverStatus();
    return root && { running: root.running, closeToTray: root.config.closeToTray !== false };
  } catch { return null; }
}

async function ensureServer() {
  const existing = await serverStatus();
  if (existing || exiting) return existing;
  fs.mkdirSync(path.dirname(SERVER_LOG), { recursive: true });
  const log = fs.openSync(SERVER_LOG, 'a');
  try {
    // Электрон сам умеет быть Node: отдельная установка Node.js не нужна.
    serverChild = spawn(process.execPath, [path.join(ROOT, 'src', 'server.js')], {
      cwd: ROOT, stdio: ['ignore', log, log],
      env: { ...process.env, VRCAST_DATA_DIR: DATA_DIR, ELECTRON_RUN_AS_NODE: '1' },
    });
  } finally { fs.closeSync(log); }
  const child = serverChild;
  child.once('exit', code => {
    if (serverChild !== child) return;
    serverChild = null;
    // Команда vrcast stop штатно закрывает сервер через API.
    if (code === 0 && !exiting) void quitAll();
  });
  child.once('error', () => { if (!child.pid && serverChild === child) serverChild = null; });
  const deadline = Date.now() + 20000;
  while (serverChild && !exiting && Date.now() < deadline) {
    const state = await serverStatus();
    if (state) return state;
    await new Promise(resolve => setTimeout(resolve, 200));
  }
  throw new Error(`Сервер не запустился. Журнал: ${SERVER_LOG}`);
}

function restoreGeometry(options) {
  try {
    const [x, y, width, height, maximized] = fs.readFileSync(GEOMETRY_FILE, 'utf8').split(',').map(Number);
    if (width < options.minWidth || height < options.minHeight) return;
    const area = { x, y, width, height };
    const visible = screen.getAllDisplays().some(({ workArea: w }) =>
      x < w.x + w.width && x + width > w.x && y < w.y + w.height && y + height > w.y);
    if (visible) Object.assign(options, area, { maximized: maximized === 1 });
  } catch {}
}

function saveGeometry() {
  if (!win) return;
  try {
    const b = win.getNormalBounds();
    fs.mkdirSync(path.join(DATA_DIR, 'logs'), { recursive: true });
    fs.writeFileSync(GEOMETRY_FILE, `${b.x},${b.y},${b.width},${b.height},${win.isMaximized() ? 1 : 0}`);
  } catch {}
}

const pageEvent = name => win?.webContents.executeJavaScript(`document.dispatchEvent(new Event('${name}'))`).catch(() => {});
const addFiles = paths => win?.webContents.executeJavaScript(`window.addLocalFiles(${JSON.stringify(paths)})`).catch(() => {});

function createWindow() {
  const options = { width: 1180, height: 760, minWidth: 980, minHeight: 640, maximized: false };
  restoreGeometry(options);
  win = new BrowserWindow({
    ...options, title: 'VRCast Bridge', icon: ICON, backgroundColor: '#0e0c18', autoHideMenuBar: true,
    webPreferences: { preload: path.join(__dirname, 'preload.js'), contextIsolation: true, devTools: false },
  });
  win.setMenu(null);
  if (options.maximized) win.maximize();
  win.loadURL('data:text/html;charset=utf-8,' + encodeURIComponent(
    '<!doctype html><meta charset="utf-8"><style>html,body{height:100%;margin:0;display:grid;place-items:center;'
    + 'background:#0e0c18;color:#c9c2e8;font:15px system-ui,sans-serif}</style>VRCast Bridge запускается…'));

  const { webContents } = win;
  webContents.setWindowOpenHandler(({ url }) => {
    if (/^https?:/i.test(url)) shell.openExternal(url);
    return { action: 'deny' };
  });
  webContents.on('will-navigate', (event, url) => {
    if (url.startsWith('data:')) return;
    event.preventDefault();
    if (url.startsWith('http://127.0.0.1:')) {
      // При смене порта берём адрес именно из проверенного ответа.
      serverStatus().then(state => {
        if (state && !exiting && url.startsWith(urlBase(state.port))) return win?.loadURL(url);
      }).catch(() => {});
      return;
    }
    if (/^vrcast:\/\/close\/?$/i.test(url)) win?.close();
    else if (url.startsWith('vrcast://select-region')) selectRegion();
    else if (url.startsWith('vrcast://pick-media')) pickMedia();
    else if (url.startsWith('vrcast://highlight')) highlight(url);
    else if (url.startsWith('vrcast://open-folder')) shell.openPath(path.join(DATA_DIR, 'logs'));
    else if (/^https?:/i.test(url)) shell.openExternal(url);
  });
  win.on('focus', () => pageEvent('vrcast-focus'));
  win.on('blur', () => pageEvent('vrcast-blur'));
  for (const name of ['hide', 'minimize']) win.on(name, () => pageEvent('vrcast-hidden'));
  for (const name of ['show', 'restore']) win.on(name, () => pageEvent('vrcast-shown'));
  win.on('close', onClose);
  win.on('closed', () => { win = null; });
}

function showWindow() {
  if (exiting) return;
  if (!win) return createWindow();
  if (win.isMinimized()) win.restore();
  win.show(); win.focus();
}

function onClose(event) {
  if (exiting) return;
  event.preventDefault();
  closeFlow().catch(() => {});
}

async function closeFlow() {
  const state = await readState();
  if (!exitRequested && state?.closeToTray && tray) return hideToTray();
  exitRequested = false;
  const parent = win?.isVisible() ? win : undefined;
  if (serverChild && state?.running) {
    const { response } = await dialog.showMessageBox(parent, { type: 'warning', buttons: ['Закрыть', 'Отмена'], cancelId: 1, defaultId: 1,
      title: 'VRCast Bridge', message: 'Сейчас идёт эфир — если закрыть программу, у зрителей он прервётся.', detail: 'Всё равно закрыть?' });
    if (response !== 0) return;
  }
  await quitAll();
}

function hideToTray() {
  win?.hide();
  if (trayHintShown || !Notification.isSupported()) return;
  trayHintShown = true;
  new Notification({ title: 'VRCast Bridge работает в трее', body: 'Эфир продолжается. Открыть окно — щелчок по значку.', icon: ICON }).show();
}

async function quitAll() {
  if (exiting) return;
  exiting = true;
  saveGeometry();
  win?.hide();
  // SIGTERM штатно сворачивает эфир в src/server.js. Внешний экземпляр
  // не принадлежит оболочке, а порт после перепривязки мог занять кто угодно.
  const child = serverChild;
  if (child) await new Promise(resolve => {
    const done = () => {
      clearTimeout(timer);
      child.off('exit', done);
      child.off('error', done);
      resolve();
    };
    // Оставляем время на возврат звука и закрытие соединений. Сигнал
    // принадлежит только порождённому нами процессу, независимо от порта.
    const timer = setTimeout(() => {
      if (serverChild === child && child.exitCode == null && child.signalCode == null) {
        try { child.kill('SIGKILL'); } catch {}
      }
      done();
    }, 6500);
    child.once('exit', done);
    child.once('error', done);
    try { if (!child.kill('SIGTERM')) done(); } catch { done(); }
  });
  app.exit(0);
}

async function stopBroadcast() {
  const state = await serverStatus();
  if (!state?.running || exiting) return;
  const response = await fetch(`${urlBase(state.port)}api/stop`, { method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: '{}', signal: AbortSignal.timeout(2500), redirect: 'error' });
  await response.body?.cancel();
}

function setupTray(initialState) {
  broadcasting = initialState.running;
  tray = new Tray(nativeImage.createFromPath(ICON).resize({ width: 24, height: 24 }));
  tray.setToolTip('VRCast Bridge');
  const build = () => tray.setContextMenu(Menu.buildFromTemplate([
    { label: 'Открыть', click: showWindow },
    { label: 'Остановить эфир', enabled: broadcasting, click: () => stopBroadcast().catch(() => {}) },
    { type: 'separator' },
    { label: 'Выйти', click: () => { exitRequested = true; showWindow(); win?.close(); } },
  ]));
  tray.on('click', showWindow);
  build();
  // Скрытую оболочку будим реже, но замечаем запуск с телефона.
  // При возврате в окно освежаем меню сразу. Запросы не накладываются.
  let timer = null, pending = false;
  const refresh = async () => {
    if (exiting || pending) return;
    clearTimeout(timer);
    pending = true;
    const state = await readState();
    pending = false;
    if (exiting) return;
    if (state && state.running !== broadcasting) { broadcasting = state.running; build(); }
    const idle = !broadcasting && (!win?.isVisible() || win.isMinimized());
    timer = setTimeout(refresh, idle ? 30000 : 3000);
    timer.unref();
  };
  win.on('show', refresh);
  win.on('restore', refresh);
  timer = setTimeout(refresh, 3000);
  timer.unref();
}

async function pickMedia() {
  const { canceled, filePaths } = await dialog.showOpenDialog(win, { title: 'Добавить файлы', properties: ['openFile', 'multiSelections'],
    filters: [{ name: 'Видео и аудио', extensions: MEDIA_EXTENSIONS }, { name: 'Все файлы', extensions: ['*'] }] });
  if (!canceled && filePaths.length) addFiles(filePaths);
}

function overlay(bounds, file, extra = {}) {
  const overlayWindow = new BrowserWindow({ ...bounds, frame: false, transparent: true, resizable: false, movable: false, skipTaskbar: true,
    alwaysOnTop: true, hasShadow: false, show: false, webPreferences: { preload: path.join(__dirname, 'preload.js'), contextIsolation: true, devTools: false }, ...extra });
  overlayWindow.setAlwaysOnTop(true, 'screen-saver');
  overlayWindow.setBounds(bounds);
  overlayWindow.loadFile(path.join(__dirname, file));
  return overlayWindow;
}

function virtualScreen() {
  const displays = screen.getAllDisplays().map(display => display.bounds);
  const x = Math.min(...displays.map(b => b.x)), y = Math.min(...displays.map(b => b.y));
  return { x, y, width: Math.max(...displays.map(b => b.x + b.width)) - x, height: Math.max(...displays.map(b => b.y + b.height)) - y };
}

// Electron измеряет рамки в DIP, а X11 — в пикселях. Пересекаем рамку
// с каждым дисплеем и учитываем реальное начало его пиксельной области.
function convertRegion(rect, toPixels) {
  const parts = [];
  for (const display of screen.getAllDisplays()) {
    const dip = display.bounds, scale = display.scaleFactor;
    const origin = display.nativeOrigin || { x: Math.round(dip.x * scale), y: Math.round(dip.y * scale) };
    const physical = { ...origin, width: Math.round(dip.width * scale), height: Math.round(dip.height * scale) };
    const from = toPixels ? dip : physical, to = toPixels ? physical : dip;
    const factor = toPixels ? scale : 1 / scale;
    const x = Math.max(from.x, rect.x), y = Math.max(from.y, rect.y);
    const right = Math.min(from.x + from.width, rect.x + rect.width);
    const bottom = Math.min(from.y + from.height, rect.y + rect.height);
    if (x >= right || y >= bottom) continue;
    parts.push({ x: Math.round(to.x + (x - from.x) * factor), y: Math.round(to.y + (y - from.y) * factor),
      right: Math.round(to.x + (right - from.x) * factor), bottom: Math.round(to.y + (bottom - from.y) * factor) });
  }
  if (!parts.length) return null;
  const x = Math.min(...parts.map(p => p.x)), y = Math.min(...parts.map(p => p.y));
  return { x, y, width: Math.max(...parts.map(p => p.right)) - x, height: Math.max(...parts.map(p => p.bottom)) - y };
}

function selectRegion() {
  const wasVisible = win?.isVisible();
  win?.hide();
  setTimeout(() => {
    const bounds = virtualScreen();
    const selector = overlay(bounds, 'region.html');
    selector.once('ready-to-show', () => { selector.show(); selector.focus(); });
    const finish = rect => {
      ipcMain.removeAllListeners('region-done');
      if (!selector.isDestroyed()) selector.close();
      if (wasVisible) showWindow();
      if (!rect || ![rect.x, rect.y, rect.width, rect.height].every(Number.isFinite)) return;
      const region = convertRegion({ ...rect, x: rect.x + bounds.x, y: rect.y + bounds.y }, true);
      if (!region || region.width < 64 || region.height < 64) return;
      win?.webContents.executeJavaScript(`window.applySelectedRegion(${JSON.stringify(region)})`).catch(() => {});
    };
    ipcMain.once('region-done', (_event, rect) => finish(rect));
    selector.on('closed', () => ipcMain.removeAllListeners('region-done'));
  }, 180);
}

function highlight(url) {
  const query = new URL(url).searchParams;
  const [x, y, width, height] = ['x', 'y', 'width', 'height'].map(key => parseInt(query.get(key), 10));
  if (![x, y, width, height].every(Number.isFinite) || width < 32 || height < 32) return;
  const bounds = convertRegion({ x, y, width, height }, false);
  if (!bounds) return;
  const outline = overlay(bounds, 'outline.html', { focusable: false });
  outline.setIgnoreMouseEvents(true);
  outline.once('ready-to-show', () => outline.showInactive());
  setTimeout(() => { if (!outline.isDestroyed()) outline.close(); }, 2200);
}

app.whenReady().then(async () => {
  if (!primaryInstance) return;
  Menu.setApplicationMenu(null);
  createWindow();
  try {
    const state = await ensureServer();
    if (exiting || !win || !state) return;
    try { setupTray(state); } catch {}
    await win.loadURL(urlBase(state.port));
  } catch (error) {
    if (exiting || !win) return;
    const message = String(error.message).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
    win.loadURL('data:text/html;charset=utf-8,' + encodeURIComponent(
      '<meta charset="utf-8"><body style="background:#0e0c18;color:#f0a0a0;font:15px system-ui;display:grid;place-items:center;height:100%;margin:0">'
      + message));
  }
});
app.on('window-all-closed', () => {});
app.on('before-quit', () => { if (!exiting) saveGeometry(); });
