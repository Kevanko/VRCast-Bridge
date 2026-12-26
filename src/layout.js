// Раскладка файлов программы на диске: где лежат инструменты и служебные
// файлы. Вынесено из server.js, чтобы проверяться без запуска сервера.
//
// Новая раскладка (Windows):
//   <папка программы>\VRCast Bridge.exe
//   <папка программы>\app\<версия>\   — src, public, package.json (это ROOT сервера)
//   <папка программы>\tools\          — ffmpeg, yt-dlp, mediamtx, cloudflared, plink, помощники
//   <папка программы>\runtime\node\   — Node.js
//   %LOCALAPPDATA%\VRCastBridge\      — данные пользователя (config, очередь, кэш, превью)
//     run\ — рабочие файлы эфира (hls, mediamtx-*.yml), tmp\ — временные кадры
// Старая раскладка: инструменты в <данные>\tools, помощники в runtime\<версия>\tools
// (то есть <ROOT>\tools). Ищем и там, и там: старый лаунчер + новый сервер работают.
import { existsSync, readdirSync, rmSync } from 'node:fs';
import { basename, dirname, join, resolve } from 'node:path';

// Папка инструментов: явная (её задаёт лаунчер), либо рядом с app\<версия>,
// либо по-старому в данных пользователя.
export function toolDirs({ root, dataDir, env = process.env, exists = existsSync }) {
  const base = resolve(root);
  // Метка .payload ставится лаунчером при распаковке: обычная папка app в чужом пути её не имеет.
  const inAppFolder = basename(dirname(base)).toLowerCase() === 'app' && exists(join(base, '.payload'));
  const primary = env.VRCAST_TOOLS_DIR
    || (inAppFolder ? join(dirname(dirname(base)), 'tools') : join(dataDir, 'tools'));
  const search = [...new Set([primary, join(dataDir, 'tools'), join(base, 'tools')])];
  return { primary, search };
}

// Полный путь к инструменту в первой папке, где он есть, или ''.
export function findTool(dirs, name, exists = existsSync) {
  for (const directory of dirs.search) {
    const candidate = join(directory, name);
    if (exists(candidate)) return candidate;
  }
  return '';
}

// Служебный мусор старых версий лежал прямо в данных: mediamtx-<порт>.yml
// (по файлу на каждый порт, десятками), hls, кадры. Теперь это run\ и tmp\.
// Возвращает, что удалено — для журнала.
export function cleanLegacyData(dataDir, { rm = rmSync, list = readdirSync } = {}) {
  const removed = [];
  const drop = path => { try { rm(path, { recursive: true, force: true }); removed.push(path); } catch {} };
  try {
    for (const name of list(dataDir)) {
      if (/^mediamtx(-\d+)?\.yml$/.test(name)) drop(join(dataDir, name));
    }
  } catch {}
  for (const name of ['hls', 'pause-frame.png', 'capture-preview.jpg', 'pinggy-runtime']) {
    const path = join(dataDir, name);
    if (existsSync(path)) drop(path);
  }
  return removed;
}

// Конфиг mediamtx в run\ нужен только на момент запуска: чужие порты не держим.
export function cleanStaleRun(runDir, { keep = '', rm = rmSync, list = readdirSync } = {}) {
  const removed = [];
  try {
    for (const name of list(runDir)) {
      if (/^mediamtx-\d+\.yml$/.test(name) && name !== keep) {
        try { rm(join(runDir, name), { force: true }); removed.push(name); } catch {}
      }
    }
  } catch {}
  return removed;
}
