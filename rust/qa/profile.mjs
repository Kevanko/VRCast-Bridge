// CI-only compatibility oracle. The shipped Rust binaries never depend on Node.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createCollections } from '../../src/collections.js';

assert.equal(process.env.GITHUB_ACTIONS, 'true', 'This interoperability fixture runs only on CI.');
const version = JSON.parse(readFileSync(new URL('../../package.json', import.meta.url), 'utf8')).version;
assert.equal(version, '0.62.6');
const sandbox = mkdtempSync(join(tmpdir(), 'vrcast-interop-'));
const rust = fileURLToPath(new URL('../', import.meta.url));
const root = join(sandbox, 'Данные приложения', 'VRCastBridge');
const lists = join(root, 'collections');
const recovery = join(root, 'recovery', '0.62.x');
const configPath = join(root, 'config.json');
const open = () => {
  const lib = createCollections(lists, { legacyDir: root, defaultLoop: 'once' });
  lib.init(() => []);
  return lib;
};
const json = file => JSON.parse(readFileSync(file, 'utf8'));
const save = (file, value) => writeFileSync(file, JSON.stringify(value, null, 2));
const fixture = randomUUID();

function native(phase) {
  const proc = spawnSync('cargo', ['test', '--locked', '--lib', 'library::tests::profile_0626_interop',
    '--', '--ignored', '--exact', '--nocapture'], {
    cwd: rust, stdio: 'inherit', timeout: 240_000,
    env: { ...process.env, VRCAST_DATA_DIR: root, VRCAST_TOOLS_DIR: join(root, 'tools'),
      VRCAST_QA_PROFILE: root, VRCAST_QA_FIXTURE: fixture, VRCAST_QA_PHASE: phase,
      VRCAST_OFFLINE: '1', VRCAST_NO_TOOL_DOWNLOAD: '1', VRCAST_NO_PREFETCH: '1', VRCAST_NO_OPEN: '1' },
  });
  if (proc.error) throw proc.error;
  assert.equal(proc.status, 0, 'Rust profile phase ' + phase + ' failed.');
}

try {
  for (const dir of ['WebView2', 'uploads', 'thumbs', 'tools', 'logs', 'media-cache', 'Коллекция 🎬']) {
    mkdirSync(join(root, dir), { recursive: true });
  }
  const marker = join(root, 'WebView2', 'synthetic-only');
  writeFileSync(marker, fixture);
  const untouched = ['logs/legacy.log', 'uploads/0123abcd-local.mp4', 'media-cache/fixture', 'thumbs/local-film.jpg',
    'tools/fixture', 'Коллекция 🎬/Тестовый фильм.mkv', 'Коллекция 🎬/Тестовый фильм.ru.srt', 'media-info.json'];
  for (const file of untouched) writeFileSync(join(root, file), 'synthetic');
  const settings = {
    uiLang: 'en', uiScale: 1.1, uiFont: 'rubik', theme: 'minimal-light',
    outputMode: 'remote', activeServerId: 'staging', loopMode: 'one',
    routeAuto: true, deliveryAuto: false, videoBitrate: 4500, mediaQuality: '1080p', mediaFps: 60,
    captureMode: 'window', captureWindowHandle: '80421', captureMonitorId: 'synthetic-monitor',
    audioMode: 'process', audioProcessId: '304', localAppVolume: 0.6, muteLocalApp: true,
    servers: [{ id: 'staging', host: 'server.invalid', name: 'Пробный', publishKey: 'fixture-only',
      channel: 'studio-'.repeat(45), permanentLink: false, rtspPort: 8554, owner: 'operator' }],
    deviceId: 'test-device', deviceName: 'ПК студии', accessPin: '3210', lanAccess: true,
    pairedPhones: [{ id: 'p1', name: 'Телефон', hash: 'fixture-only', kind: 'phone', at: 1720000000000 }],
    extension: { enabled: true },
  };
  save(configPath, settings);
  const legacy = open();
  const main = legacy.active;
  legacy.save([{ id: 'network', title: 'Короткий ролик', sourceUrl: 'https://media.invalid/demo.mp4',
    direct: true, duration: 7.5 }], { loopMode: 'once' });
  const selected = legacy.create('Кино и звук 🎬', [
    { id: 'local-film', local: true, sourceUrl: join(root, 'Коллекция 🎬', 'Тестовый фильм.mkv'),
      title: 'Тестовый фильм', duration: 1925.125, probed: true, thumbnail: '/thumbs/local-film.jpg?v=2',
      hasAudio: true, hasVideo: true, audioTrack: 1, subStyle: 'large',
      audioTracks: [{ index: 0, language: 'eng' }, { index: 1, language: 'rus' }],
      subtitle: { kind: 'external', path: join(root, 'Коллекция 🎬', 'Тестовый фильм.ru.srt') },
      extension: { label: 'editor-only' } },
    { id: 'missing', local: true, sourceUrl: join(root, 'Отключённый диск', 'Ролик из отпуска.mp4'),
      title: 'Отключённый диск', duration: 170, missing: true, unavailable: true,
      subtitle: { kind: 'embedded', index: 2, bitmap: true } },
    { id: 'metadata', sourceUrl: 'https://open.spotify.com/track/fixture',
      title: 'Локальная запись', search: 'Локальная запись', hasVideo: false, duration: 125 },
  ], { activate: true, loopMode: 'one' }).id;
  const third = legacy.create('Пустой список', [], { loopMode: 'all' }).id;
  const original = ['config.json', ...readdirSync(lists).map(f => join('collections', f))]
    .map(file => [file, readFileSync(join(root, file))]);
  function verifyRollback() {
    for (const [file, image] of original) assert.deepEqual(readFileSync(join(recovery, file)), image);
    for (const file of untouched) assert.equal(readFileSync(join(root, file), 'utf8'), 'synthetic');
    assert.equal(readFileSync(marker, 'utf8'), fixture);
    assert.deepEqual(readdirSync(recovery).sort(), ['.complete', 'collections', 'config.json']);
    assert.deepEqual(readdirSync(join(root, 'recovery')), ['0.62.x']);
  }
  native('read');
  assert(!existsSync(recovery));
  for (const [file, image] of original) assert.deepEqual(readFileSync(join(root, file)), image);
  native('write');
  verifyRollback();
  const restored = open();
  assert.equal(restored.active, selected);
  assert.deepEqual(restored.list().map(row => row.id), [main, selected, third]);
  assert.deepEqual(restored.list().map(row => row.count), [1, 3, 0]);
  const queue = restored.read(selected);
  assert.deepEqual(queue.items.map(item => item.id), ['missing', 'metadata', 'local-film']);
  assert.equal(queue.items[2].audioTrack, 1);
  assert.equal(queue.items[2].extension.label, 'editor-only');
  assert.equal(queue.items[2].subtitle.path, join(root, 'Коллекция 🎬', 'Тестовый фильм.ru.srt'));
  assert.equal(queue.items[0].subtitle.bitmap, true);
  const updated = json(configPath);
  for (const [key, value] of Object.entries(settings)) assert.deepEqual(updated[key], value);
  assert.equal(updated.mediaVolume, 0.75);
  // A rollback to 0.62.6 edits the same files, then another native startup
  // must see the legacy changes without replacing the original snapshot.
  restored.rename(third, 'Переименовано в 0.62.6');
  restored.activate(main);
  save(configPath, { ...updated, uiLang: 'ru', uiScale: 0.9, loopMode: 'once' });
  native('return');
  assert.equal(json(configPath).mediaVolume, 1.25);
  verifyRollback();
  assert.equal(open().allItems().length, 4);
  console.log('0.62.6 -> Rust -> 0.62.6 -> Rust passed: settings, 3 collections, 4 sources, private rollback.');
} finally {
  // Only the uniquely generated CI sandbox, never an externally supplied path.
  rmSync(sandbox, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
}
