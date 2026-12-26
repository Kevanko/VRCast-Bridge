import test from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { spawnSync } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { checkLink, isTrustedHost, judgeStreams, probeStream } from '../src/viewer-check.js';

const good = { streams: [
  { codec_type: 'video', codec_name: 'h264', profile: 'High', pix_fmt: 'yuv420p', bits_per_raw_sample: '8' },
  { codec_type: 'audio', codec_name: 'aac', channels: 2 }] };
const byId = (checks, id) => checks.find(c => c.id === id);

test('judgeStreams: H.264 High yuv420p 8 бит + AAC — всё хорошо', () => {
  const checks = judgeStreams(good);
  assert.ok(checks.every(c => c.ok), JSON.stringify(checks));
});

test('judgeStreams: HEVC, 10 бит и звук 7.1 ловятся с подсказкой', () => {
  const hevc = judgeStreams({ streams: [{ codec_type: 'video', codec_name: 'hevc', profile: 'Main 10', pix_fmt: 'yuv420p10le' },
    { codec_type: 'audio', codec_name: 'ac3', channels: 8 }] });
  assert.equal(byId(hevc, 'video-codec').ok, false);
  assert.equal(byId(hevc, 'pix-fmt').ok, false);
  assert.equal(byId(hevc, 'audio').ok, false);
  assert.match(byId(hevc, 'audio').fix, /AAC/);
  const tenBitH264 = judgeStreams({ streams: [{ codec_type: 'video', codec_name: 'h264', profile: 'High 10', pix_fmt: 'yuv420p10le' }] });
  assert.equal(byId(tenBitH264, 'video-codec').ok, false);
  assert.equal(byId(judgeStreams({ streams: [] }), 'video-codec').ok, false);
});

test('allowlist VRChat: свои домены не доверенные, youtube — доверенный', () => {
  assert.equal(isTrustedHost('www.youtube.com'), true);
  assert.equal(isTrustedHost('abc.trycloudflare.com'), false);
  assert.equal(isTrustedHost('evilyoutube.com'), false);
});

function hlsServer(handler) {
  return new Promise(resolve => {
    const server = createServer(handler).listen(0, '127.0.0.1', () => resolve({ server, base: `http://127.0.0.1:${server.address().port}` }));
  });
}

test('checkLink: локальный плейлист, фиктивный ffprobe, публичная ссылка и Quest', async () => {
  const { server, base } = await hlsServer((req, res) => { res.end('#EXTM3U\n#EXTINF:1,\nseg0.ts\n'); });
  try {
    const seen = [];
    const r = await checkLink({ hlsUrl: `${base}/stream/live.m3u8`, probe: async () => good,
      publicBase: 'https://x.trycloudflare.com', external: async (b, p) => { seen.push(b + p); return true; },
      mainUrl: 'rtspt://1.2.3.4:8554/live', questUrl: 'https://x.trycloudflare.com/stream/live.m3u8' });
    assert.equal(r.ok, true);
    assert.deepEqual(seen, ['https://x.trycloudflare.com/stream/live.m3u8']);
    for (const id of ['reachable', 'external', 'video-codec', 'pix-fmt', 'audio', 'https', 'quest-hls'])
      assert.equal(byId(r.checks, id)?.ok, true, id);
    const allow = byId(r.checks, 'allowlist');
    assert.equal(allow.ok, false); assert.equal(allow.level, 'warn'); assert.match(allow.fix, /Allow Untrusted URLs/);
    for (const c of r.checks) assert.ok('id' in c && 'ok' in c && 'message' in c && 'fix' in c);
  } finally { server.close(); }
});

test('checkLink: rtspt:// без HLS для Quest и нет эфира (404) — вердикт «не ок»', async () => {
  const { server, base } = await hlsServer((req, res) => { res.statusCode = 404; res.end('no'); });
  try {
    const r = await checkLink({ hlsUrl: `${base}/stream/live.m3u8`, probe: async () => { throw new Error('не должен вызываться'); },
      mainUrl: 'rtspt://1.2.3.4:8554/live', questUrl: '' });
    assert.equal(r.ok, false);
    assert.equal(byId(r.checks, 'reachable').ok, false);
    assert.match(byId(r.checks, 'reachable').message, /404/);
    const q = byId(r.checks, 'quest-hls');
    assert.equal(q.ok, false); assert.match(q.message, /rtspt/); assert.equal(byId(r.checks, 'https').ok, false);
  } finally { server.close(); }
});

test('checkLink: снаружи не открывается — ошибка external; страница вместо плейлиста', async () => {
  const { server, base } = await hlsServer((req, res) => { res.end('<!doctype html><html>warning</html>'); });
  try {
    const r = await checkLink({ hlsUrl: `${base}/x.m3u8`, publicBase: 'https://p.example', external: async () => false, probe: async () => good });
    assert.equal(byId(r.checks, 'reachable').ok, false);
    assert.equal(byId(r.checks, 'external').ok, false);
    assert.equal(r.ok, false);
  } finally { server.close(); }
});

test('checkLink: без ссылки — понятный отказ', async () => {
  const r = await checkLink({});
  assert.equal(r.ok, false); assert.match(r.checks[0].message, /Нет ссылки/);
});

test('probeStream: разбор JSON и ошибки через внедрённый запуск', async () => {
  const run = (cmd, args, opts, cb) => cb(null, JSON.stringify(good));
  assert.equal((await probeStream('u', { run })).streams.length, 2);
  await assert.rejects(probeStream('u', { run: (c, a, o, cb) => cb(new Error('boom')) }), /boom/);
  await assert.rejects(probeStream('u', { run: (c, a, o, cb) => cb(null, 'не json') }));
});

const hasTools = ['ffmpeg', 'ffprobe'].every(t => spawnSync(t, ['-version'], { windowsHide: true }).status === 0);
test('checkLink на настоящем HLS (libx264 на процессоре, 2 секунды) через реальный ffprobe', { skip: !hasTools && 'нет ffmpeg/ffprobe' }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'vrcast-viewer-'));
  const gen = spawnSync('ffmpeg', ['-v', 'error', '-f', 'lavfi', '-i', 'testsrc=size=320x180:rate=15:duration=2',
    '-f', 'lavfi', '-i', 'sine=frequency=440:duration=2', '-c:v', 'libx264', '-preset', 'ultrafast', '-profile:v', 'high', '-pix_fmt', 'yuv420p',
    '-c:a', 'aac', '-ac', '2', '-f', 'hls', '-hls_time', '1', '-hls_list_size', '0', join(dir, 'live.m3u8')], { windowsHide: true, timeout: 60000 });
  assert.equal(gen.status, 0, String(gen.stderr));
  const { server, base } = await hlsServer(async (req, res) => {
    try { res.end(await readFile(join(dir, req.url.split('?')[0].split('/').pop()))); } catch { res.statusCode = 404; res.end(); }
  });
  try {
    const r = await checkLink({ hlsUrl: `${base}/live.m3u8`, mainUrl: `${base}/live.m3u8` });
    for (const id of ['reachable', 'video-codec', 'pix-fmt', 'audio']) assert.equal(byId(r.checks, id)?.ok, true, `${id}: ${byId(r.checks, id)?.message}`);
    assert.equal(r.ok, true);
  } finally { server.close(); await rm(dir, { recursive: true, force: true }); }
});
