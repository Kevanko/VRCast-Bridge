// Раскладка файлов: инструменты находятся и по новой раскладке (tools\ рядом с
// app\<версия>), и по старой (<данные>\tools, runtime\<версия>\tools); мусор
// старых версий убирается из корня данных.
import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { cleanLegacyData, cleanStaleRun, findTool, toolDirs } from '../src/layout.js';

const touch = (...parts) => { const file = join(...parts); mkdirSync(join(file, '..'), { recursive: true }); writeFileSync(file, 'x'); return file; };
const temp = () => mkdtempSync(join(tmpdir(), 'vrcast-layout-'));

test('новая раскладка: tools рядом с app\\<версия>', () => {
  const program = temp(), data = temp();
  try {
    const withMarker = path => path.endsWith('.payload') || existsSync(path); // метку ставит лаунчер
    const dirs = toolDirs({ root: join(program, 'app', '0.62.0') + '\\', dataDir: data, env: {}, exists: withMarker });
    assert.equal(toolDirs({ root: join(program, 'app', 'repo'), dataDir: data, env: {} }).primary, join(data, 'tools'), 'папка app без метки лаунчера — не наша');
    assert.equal(dirs.primary, join(program, 'tools'));
    const helper = touch(program, 'tools', 'VRCast.AudioCapture.exe');
    assert.equal(findTool(dirs, 'VRCast.AudioCapture.exe'), helper);
    assert.equal(findTool(dirs, 'нет-такого.exe'), '');
  } finally { rmSync(program, { recursive: true, force: true }); rmSync(data, { recursive: true, force: true }); }
});

test('старая раскладка читается: инструмент в <данные>\\tools, помощник в runtime\\<версия>\\tools', () => {
  const data = temp();
  try {
    const root = join(data, 'runtime', '0.61.6');
    const dirs = toolDirs({ root, dataDir: data, env: {} });
    assert.equal(dirs.primary, join(data, 'tools'), 'без app\\ первичная папка — старая');
    const ffmpeg = touch(data, 'tools', 'ffmpeg.exe');
    const helper = touch(root, 'tools', 'VRCast.WindowCapture.exe');
    assert.equal(findTool(dirs, 'ffmpeg.exe'), ffmpeg);
    assert.equal(findTool(dirs, 'VRCast.WindowCapture.exe'), helper);
  } finally { rmSync(data, { recursive: true, force: true }); }
});

test('новый сервер при старой копии инструмента: сначала tools\\, потом старое место', () => {
  const program = temp(), data = temp();
  try {
    const dirs = toolDirs({ root: join(program, 'app', '1.0.0'), dataDir: data, env: {}, exists: path => path.endsWith('.payload') || existsSync(path) });
    const old = touch(data, 'tools', 'yt-dlp.exe');
    assert.equal(findTool(dirs, 'yt-dlp.exe'), old, 'в tools\\ ещё нет — берём из старого места');
    const fresh = touch(program, 'tools', 'yt-dlp.exe');
    assert.equal(findTool(dirs, 'yt-dlp.exe'), fresh, 'после переезда приоритет у tools\\');
  } finally { rmSync(program, { recursive: true, force: true }); rmSync(data, { recursive: true, force: true }); }
});

test('VRCAST_TOOLS_DIR главнее; Linux (ресурсы без app) остаётся на <данные>\\tools', () => {
  const dirs = toolDirs({ root: '/opt/VRCast Bridge/resources', dataDir: '/home/u/.local/share/VRCastBridge', env: { VRCAST_TOOLS_DIR: '/x/tools' } });
  assert.equal(dirs.primary, '/x/tools');
  const linux = toolDirs({ root: '/opt/VRCast Bridge/resources', dataDir: '/home/u/.local/share/VRCastBridge', env: {} });
  assert.match(linux.primary.replaceAll('\\', '/'), /\.local\/share\/VRCastBridge\/tools$/);
});

test('cleanLegacyData: убирает mediamtx-*.yml, hls и кадры из корня данных, остальное не трогает', () => {
  const data = temp();
  try {
    for (const name of ['mediamtx.yml', 'mediamtx-4718.yml', 'mediamtx-4767.yml', 'pause-frame.png', 'capture-preview.jpg']) touch(data, name);
    touch(data, 'hls', 'live.m3u8');
    touch(data, 'pinggy-runtime', 'a.bin');
    for (const name of ['config.json', 'queue.json', 'templates.json', 'servers.json']) touch(data, name);
    touch(data, 'media-cache', 'a.mp4');
    const removed = cleanLegacyData(data);
    assert.equal(removed.length, 7);
    for (const name of ['mediamtx.yml', 'mediamtx-4718.yml', 'hls', 'pause-frame.png', 'pinggy-runtime']) assert.equal(existsSync(join(data, name)), false, name);
    for (const name of ['config.json', 'queue.json', 'templates.json', 'servers.json', 'media-cache']) assert.equal(existsSync(join(data, name)), true, `${name} должен остаться`);
    assert.deepEqual(cleanLegacyData(data), [], 'повторный запуск ничего не ломает');
  } finally { rmSync(data, { recursive: true, force: true }); }
});

test('cleanStaleRun: чужие конфиги mediamtx убираются, свой и hls остаются', () => {
  const run = temp();
  try {
    touch(run, 'mediamtx-4718.yml'); touch(run, 'mediamtx-4740.yml'); touch(run, 'hls', 'live.m3u8');
    assert.deepEqual(cleanStaleRun(run, { keep: 'mediamtx-4740.yml' }), ['mediamtx-4718.yml']);
    assert.equal(existsSync(join(run, 'mediamtx-4740.yml')), true);
    assert.equal(existsSync(join(run, 'hls', 'live.m3u8')), true);
  } finally { rmSync(run, { recursive: true, force: true }); }
});
