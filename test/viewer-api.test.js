import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Порты тестов — ниже динамического диапазона Windows.
const port = Number(process.env.VRCAST_TEST_PORT || 38717) + 300;
const base = `http://127.0.0.1:${port}`;
let server, dir;

test.before(async () => {
  dir = await mkdtemp(join(tmpdir(), 'vrcast-viewer-api-'));
  server = spawn(process.execPath, ['src/server.js'], { cwd: new URL('..', import.meta.url),
    env: { ...process.env, VRCAST_PORT: String(port), LOCALAPPDATA: dir, XDG_DATA_HOME: dir }, windowsHide: true, stdio: 'ignore' });
  const deadline = Date.now() + 8000;
  for (;;) {
    if (server.exitCode !== null) throw new Error(`сервер завершился с кодом ${server.exitCode}`);
    if (await fetch(`${base}/api/status`).then(r => r.ok, () => false)) break;
    if (Date.now() > deadline) throw new Error('сервер не запустился');
    await new Promise(r => setTimeout(r, 100));
  }
});
test.after(async () => {
  server?.kill();
  for (let i = 0; i < 5; i++) { try { await rm(dir, { recursive: true, force: true }); break; } catch { await new Promise(r => setTimeout(r, 500)); } }
});

const post = (path, body = {}) => fetch(`${base}${path}`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });

test('состояние: авто-доставка по умолчанию, friendsCanSee=false с причиной, ссылка Quest, parsers', async () => {
  const s = await fetch(`${base}/api/status?logs=0`).then(r => r.json());
  assert.equal(s.delivery.auto, true);
  assert.equal(s.delivery.friendsCanSee, false);
  assert.equal(typeof s.delivery.friendsReason, 'string'); assert.ok(s.delivery.friendsReason.length > 5);
  assert.equal(s.delivery.quest.available, false); assert.ok(s.delivery.quest.note);
  assert.equal(typeof s.parsers.message, 'string');
});

test('явный выбор способа доставки выключает авто, POST /api/delivery/auto возвращает', async () => {
  await post('/api/config', { outputMode: 'tunnel' });
  let s = await fetch(`${base}/api/status?logs=0`).then(r => r.json());
  assert.equal(s.delivery.auto, false); assert.equal(s.config.outputMode, 'tunnel');
  await post('/api/config', { outputMode: 'local' });
  const back = await post('/api/delivery/auto', { auto: true }).then(r => r.json());
  assert.equal(back.auto, true);
  s = await fetch(`${base}/api/status?logs=0`).then(r => r.json());
  assert.equal(s.delivery.auto, true);
});

test('POST /api/link/check: структура вердикта без эфира', async () => {
  const r = await post('/api/link/check').then(x => x.json());
  assert.equal(typeof r.ok, 'boolean'); assert.ok(Array.isArray(r.checks) && r.checks.length >= 3);
  for (const c of r.checks) { assert.equal(typeof c.id, 'string'); assert.equal(typeof c.ok, 'boolean'); assert.equal(typeof c.message, 'string'); assert.equal(typeof c.fix, 'string'); }
  assert.equal(r.scope, 'local');
  assert.ok(r.checks.some(c => c.id === 'quest-hls') && r.checks.some(c => c.id === 'allowlist'));
});

test('страница зрителя /watch и hls.js отдаются', async () => {
  const page = await fetch(`${base}/watch`);
  assert.equal(page.status, 200); assert.match(page.headers.get('content-type'), /text\/html/);
  assert.match(await page.text(), /\/vendor\/hls\.min\.js/);
  assert.equal((await fetch(`${base}/vendor/hls.min.js`)).status, 200);
});
