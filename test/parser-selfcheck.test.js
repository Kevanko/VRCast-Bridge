import test from 'node:test';
import assert from 'node:assert/strict';
import { runSelfCheck, parsersMessage, validateEpisodes, validateVideoServers } from '../src/parser-selfcheck.js';
import { selfCheck } from '../src/anime.js';

// Тот же шифр, что в anime.js (сдвиг букв на 18, затем base64), в обратную сторону.
const encrypt = s => Buffer.from(s).toString('base64').replace(/[a-zA-Z]/g, c => {
  const base = c <= 'Z' ? 65 : 97;
  return String.fromCharCode((c.charCodeAt(0) - base - 18 + 26) % 26 + base);
});

const goodApi = async path => {
  if (path.startsWith('/constants')) return { videoServers: [{ id: 'main', url: 'https://video.example/' }] };
  if (path === '/episodes?anime_id=246--bleach-anime') return [{ id: 1, number: '1' }];
  if (path === '/episodes/1') return { players: [{ player: 'Kodik', src: '//kodik.example/seria/1/abc/720p' }] };
  throw new Error(`неожиданный путь ${path}`);
};

test('валидаторы формы AnimeLib', () => {
  assert.throws(() => validateVideoServers({}), /videoServers/);
  assert.throws(() => validateEpisodes([]), /пуст/);
  assert.throws(() => validateEpisodes([{ foo: 1 }]), /id\/number/);
  validateEpisodes([{ id: 1, number: '1' }]);
});

test('всё в порядке: оба парсера ok', async () => {
  const r = await runSelfCheck({ api: goodApi, resolveKodik: async () => ({ url: 'https://cdn.example/a/720.mp4:hls:manifest.m3u8' }), now: () => 42 });
  assert.deepEqual(r.animelib, { ok: true, checkedAt: 42, error: '' });
  assert.equal(r.kodik.ok, true);
  assert.match(parsersMessage(r), /отвечают как ожидалось/);
});

test('AnimeLib сменил форму — ошибка понятная, Kodik не проверялся', async () => {
  const api = async path => path.startsWith('/constants') ? { servers: [] } : goodApi(path);
  const r = await runSelfCheck({ api, resolveKodik: async () => { throw new Error('не должно вызываться'); } });
  assert.equal(r.animelib.ok, false); assert.match(r.animelib.error, /videoServers/);
  assert.equal(r.kodik.ok, null);
  assert.match(parsersMessage(r), /AnimeLib: сайт изменил ответы/);
});

test('шифр Kodik сменился — расшифровка не даёт адрес', async () => {
  const r = await runSelfCheck({ api: goodApi, resolveKodik: async () => ({ url: 'мусор' }) });
  assert.equal(r.animelib.ok, true); assert.equal(r.kodik.ok, false); assert.match(r.kodik.error, /шифр/);
});

test('в тестовых сериях нет Kodik — не проверялось, не ошибка', async () => {
  const api = async path => path.startsWith('/episodes/') ? { players: [{ player: 'Animelib' }] } : goodApi(path);
  const r = await runSelfCheck({ api, resolveKodik: async () => { throw new Error('нет'); } });
  assert.equal(r.kodik.ok, null); assert.match(r.kodik.error, /нет плеера Kodik/);
});

test('selfCheck целиком на подменённом fetch: API, страница Kodik, /ftor и шифр', async () => {
  const realFetch = globalThis.fetch;
  const hls = 'https://cdn.example/x/720.mp4:hls:manifest.m3u8';
  const kodikHtml = `<script>var urlParams = '${JSON.stringify({ d: 'd', d_sign: 's', pd: 'p', pd_sign: 's', ref: '', ref_sign: 's' })}';
    vInfo.type = 'seria'; vInfo.hash = 'h'; vInfo.id = '1';</script><title>Kodik</title>`;
  const calls = [];
  globalThis.fetch = async (url, options = {}) => {
    const u = new URL(url); calls.push(u.hostname + u.pathname);
    const json = body => new Response(JSON.stringify(body), { status: 200, headers: { 'content-type': 'application/json' } });
    if (u.hostname === 'api.cdnlibs.org') {
      const p = u.pathname.replace('/api', '');
      if (p === '/constants') return json({ data: { videoServers: [{ id: 'main', url: 'https://v.example/' }] } });
      if (p === '/episodes') return json({ data: [{ id: 7, number: '1' }] });
      if (p === '/episodes/7') return json({ data: { players: [{ player: 'Kodik', src: '//kodik.info/seria/1/h/720p' }] } });
    }
    if (u.hostname === 'kodik.info' && u.pathname === '/ftor') return json({ links: { 720: [{ src: encrypt(hls) }] } });
    if (u.hostname === 'kodik.info') return new Response(kodikHtml, { status: 200 });
    return new Response('not found', { status: 404 });
  };
  try {
    const r = await selfCheck({ timeoutMs: 5000 });
    assert.equal(r.animelib.ok, true, r.animelib.error);
    assert.equal(r.kodik.ok, true, r.kodik.error);
    assert.ok(calls.includes('kodik.info/ftor'));
  } finally { globalThis.fetch = realFetch; }
});

test('selfCheck не зависает: по таймауту возвращает «не проверено»', async () => {
  const realFetch = globalThis.fetch;
  globalThis.fetch = () => new Promise(() => {});
  try {
    const started = Date.now();
    const r = await selfCheck({ timeoutMs: 200 });
    assert.ok(Date.now() - started < 2000);
    assert.equal(r.kodik.ok, null); assert.equal(r.animelib.ok, null);
  } finally { globalThis.fetch = realFetch; }
});
