import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { createServer as createTcpServer } from 'node:net';
import { createServer as createHttpServer, request as httpRequest } from 'node:http';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { mkdtemp, readdir, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Порты тестов — ниже 49152: выше динамический диапазон Windows, где Hyper-V
// резервирует блоки («listen EACCES»), и тесты падали случайно.
const port = Number(process.env.VRCAST_TEST_PORT || 38717);
const noCapture = process.env.VRCAST_NO_GPU === '1' && 'захват отключён через VRCAST_NO_GPU';
let server;
let dataDirectory;

function launchServer() {
  return spawn(process.execPath, ['src/server.js'], {
    cwd: new URL('..', import.meta.url),
    env: { ...process.env, VRCAST_PORT: String(port), LOCALAPPDATA: dataDirectory, XDG_DATA_HOME: dataDirectory },
    windowsHide: true, stdio: 'ignore',
  });
}

async function waitForServer() {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    // Наш процесс уже умер (обычно EADDRINUSE) — отвечать может только чужой
    // сервер на том же порту. С ним тесты работать не должны.
    if (server.exitCode !== null) throw new Error(`Тестовый сервер завершился с кодом ${server.exitCode}: порт ${port} занят?`);
    try {
      const response = await fetch(`http://127.0.0.1:${port}/api/status`);
      if (response.ok) return;
    } catch {}
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  throw new Error('Тестовый сервер не запустился');
}

test.before(async () => {
  dataDirectory = await mkdtemp(join(tmpdir(), 'vrcast-test-'));
  // Порт уже кто-то слушает — иначе тесты молча пошли бы к чужому серверу.
  const занят = await fetch(`http://127.0.0.1:${port}/api/status`).then(() => true, () => false);
  if (занят) throw new Error(`Порт ${port} уже занят другим процессом — задайте VRCAST_TEST_PORT`);
  server = launchServer();
  await waitForServer();
});

async function closeTestServer() {
  if (!server || server.exitCode !== null || server.signalCode !== null) return;
  const exited = once(server, 'exit');
  const timeout = setTimeout(() => server.kill(), 8000);
  try {
    await fetch(`http://127.0.0.1:${port}/api/shutdown`, {
      method: 'POST', body: '{}', signal: AbortSignal.timeout(2000),
    }).then(response => response.body?.cancel()).catch(() => {});
    await exited;
  } finally { clearTimeout(timeout); }
}

test.after(async () => {
  await closeTestServer();
  for (let attempt = 0; attempt < 5; attempt++) {
    try { await rm(dataDirectory, { recursive: true, force: true }); break; }
    catch { await new Promise(resolve => setTimeout(resolve, 500)); }
  }
});

test('возвращает состояние инструментов и адрес потока', async () => {
  const response = await fetch(`http://127.0.0.1:${port}/api/status`);
  assert.equal(response.status, 200);
  const state = await response.json();
  assert.equal(typeof state.tools.ffmpeg, 'boolean');
  assert.equal(state.localPlaybackUrl, `http://127.0.0.1:${port}/stream/live.m3u8`);
  assert.match(state.playbackUrl, /^(rtsp:\/\/127\.0\.0\.1:\d+\/live|http:\/\/127\.0\.0\.1:\d+\/stream\/live\.m3u8)$/);
  assert.deepEqual(state.queue, []);
  assert.deepEqual(state.playback, { paused: false, busy: false, buffering: false, revision: 0, speed: 1, loopMode: 'once', canSeek: false });
});

test('localhost отдаёт скрипт своему источнику и отклоняет чужой источник', async () => {
  const statusFor = origin => new Promise((resolve, reject) => {
    const req = httpRequest({
      hostname: '127.0.0.1', port, path: '/app.js',
      headers: { Host: `localhost:${port}`, Origin: origin },
    }, response => { response.resume(); resolve(response.statusCode); });
    req.on('error', reject);
    req.end();
  });
  assert.equal(await statusFor(`http://localhost:${port}`), 200);
  assert.equal(await statusFor('http://example.invalid'), 403);
});

test('VRCAST_NO_GPU не запускает предпросмотр захвата', { skip: process.env.VRCAST_NO_GPU !== '1' }, async () => {
  const response = await fetch(`http://127.0.0.1:${port}/api/capture-preview`, { method: 'POST' });
  assert.equal(response.status, 200);
  const preview = await response.json();
  assert.equal(preview.unavailable, true);
  assert.match(preview.reason, /VRCAST_NO_GPU/);
});

test('готовит рабочую ссылку до выбора источника', async () => {
  const deadline = Date.now() + 8000;
  let state;
  while (Date.now() < deadline) {
    state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
    if (state.stream?.ready) break;
    await new Promise(resolve => setTimeout(resolve, 200));
  }
  assert.equal(state.stream.ready, true, 'нейтральный HLS должен запускаться с первой попытки вместе с приложением');
  const playlist = await fetch(`http://127.0.0.1:${port}/stream/live.m3u8`);
  assert.equal(playlist.status, 200);
  assert.ok(((await playlist.text()).match(/#EXTINF/g) || []).length >= 3);
});

test('короткий замер туннеля отдаёт только первые 64 КиБ контрольного блока', async () => {
  const speed = 'http://127.0.0.1:' + port + '/stream/speedtest.bin';
  const full = Buffer.from(await (await fetch(speed)).arrayBuffer());
  const short = await fetch(speed + '?sample=1&123');
  assert.equal(full.length, 384 * 1024);
  assert.equal(short.headers.get('cache-control'), 'no-store');
  assert.equal(Number(short.headers.get('content-length')), 65536);
  assert.ok(Buffer.from(await short.arrayBuffer()).equals(full.subarray(0, 65536)));
});

test('отдаёт интерфейс и отклоняет неправильную ссылку', async () => {
  const page = await fetch(`http://127.0.0.1:${port}/`);
  assert.equal(page.status, 200);
  const html = await page.text();
  assert.match(html, /VRCast Bridge/);
  // Версия в адресах стилей и скриптов подставляется сервером: по метке WebView
  // понимает, что после обновления файлы новые.
  assert.ok(!html.includes('__V__'), 'метка версии подставлена');
  assert.match(html, /\/app\.js\?v=\d+\.\d+\.\d+-\w+"/);
  assert.match(html, /\/styles\.css\?v=\d+\.\d+\.\d+-\w+"/);
  assert.equal(page.headers.get('cache-control'), 'no-store');
  assert.match(html, /id="seekBar"/);
  assert.match(html, /id="speedSelect"/);
  assert.match(html, /id="loopSelect"/);
  assert.match(html, /id="monitorSource"/);
  assert.match(html, /id="audioOutput"/);
  assert.match(html, /id="mediaVolume"/);
  assert.match(html, /id="captureVolume"/);
  assert.match(html, /id="encoderMode"/);
  assert.match(html, /id="applyCapture"/);
  assert.match(html, /id="exportQueue"/);
  assert.match(html, /id="importQueue"/);
  assert.match(html, /data-output="tunnel"/);

  const response = await fetch(`http://127.0.0.1:${port}/api/queue`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ url: 'не ссылка' }),
  });
  assert.equal(response.status, 400);
  assert.match((await response.json()).error, /http/);
});

test('сохраняет отдельную громкость медиа и захвата', async () => {
  const response = await fetch(`http://127.0.0.1:${port}/api/config`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ captureVolume: 2.25, mediaVolume: 0.65 }),
  });
  assert.equal(response.status, 200);
  const state = await response.json();
  assert.equal(state.config.captureVolume, 2.25);
  assert.equal(state.config.mediaVolume, 0.65);
});

test('не включает управление плеером без запущенной очереди', async () => {
  const response = await fetch(`http://127.0.0.1:${port}/api/playback`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ action: 'pause' }),
  });
  assert.equal(response.status, 400);
  assert.match((await response.json()).error, /не играет/);
});

test('публичный адрес не открывает панель управления', async () => {
  const statusCode = await new Promise((resolve, reject) => {
    const request = httpRequest({ hostname: '127.0.0.1', port, path: '/api/status', headers: { Host: 'demo.trycloudflare.com' } }, response => { response.resume(); resolve(response.statusCode); });
    request.on('error', reject); request.end();
  });
  assert.equal(statusCode, 404);
});

test('очередь переживает перезапуск, экспорт в файл и импорт добавляют ролики в конец', async () => {
  const mediaFile = join(dataDirectory, 'saved-queue.wav');
  const generated = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000', '-t', '0.5', '-y', mediaFile], { windowsHide: true });
  assert.equal(generated.status, 0);
  const added = await fetch(`http://127.0.0.1:${port}/api/queue/local`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ paths: [mediaFile] }) });
  assert.equal(added.status, 201);

  await closeTestServer();
  server = launchServer(); await waitForServer();
  let state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
  assert.equal(state.queue.length, 1);

  const exported = await fetch(`http://127.0.0.1:${port}/api/queue/export`);
  assert.equal(exported.status, 200);
  assert.match(exported.headers.get('content-disposition') || '', /attachment; filename="vrcast-queue-[\d-]+\.json"/);
  const file = await exported.json();
  assert.equal(file.items.length, 1);
  assert.equal(file.items[0].sourceUrl, state.queue[0].sourceUrl);

  // Импорт добавляет к очереди, а не заменяет её; мусор в файле не принимается.
  const imported = await fetch(`http://127.0.0.1:${port}/api/queue/import`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(file) });
  assert.equal(imported.status, 200);
  const result = await imported.json();
  assert.equal(result.added, 1);
  assert.equal(result.status.queue.length, 2);
  assert.notEqual(result.status.queue[1].id, result.status.queue[0].id);
  const broken = await fetch(`http://127.0.0.1:${port}/api/queue/import`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ items: 'нет' }) });
  assert.equal(broken.status >= 400, true);
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
});

test('аудиопоток и HLS-сегменты идут без многосекундных провалов', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const mediaFile = join(dataDirectory, 'audio-continuity.mp4');
  const generated = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30',
    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000', '-t', '18', '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-y', mediaFile],
  { windowsHide: true, timeout: 30000 });
  assert.equal(generated.status, 0);
  await fetch(`http://127.0.0.1:${port}/api/queue/local`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ paths: [mediaFile] }) });
  await fetch(`http://127.0.0.1:${port}/api/start/queue`, { method: 'POST' });
  const readyDeadline = Date.now() + 10000;
  while (Date.now() < readyDeadline) {
    const state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
    if (!state.playback.busy && state.activeKind === 'queue') break;
    await new Promise(resolve => setTimeout(resolve, 150));
  }
  const playlistDeadline = Date.now() + 10000;
  while (Date.now() < playlistDeadline) {
    const playlist = await fetch(`http://127.0.0.1:${port}/stream/live.m3u8`);
    if (playlist.ok && /#EXTINF/.test(await playlist.text())) break;
    await new Promise(resolve => setTimeout(resolve, 150));
  }
  const startedAt = Date.now();
  // Не блокируем обработку закрытия простаивающих HTTP-соединений на 8 с.
  const audioClient = spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-nostdin', '-i', `http://127.0.0.1:${port}/stream/live.m3u8`,
    '-map', '0:a:0', '-t', '8', '-f', 'null', '-'], { windowsHide: true, timeout: 16000, stdio: ['ignore', 'ignore', 'pipe'] });
  let audioErrors = '';
  audioClient.stderr.on('data', chunk => { audioErrors = (audioErrors + chunk).slice(-2000); });
  const [audioStatus] = await once(audioClient, 'close');
  const wallSeconds = (Date.now() - startedAt) / 1000;
  assert.equal(audioStatus, 0, audioErrors);
  assert.ok(wallSeconds < 12, `8 секунд звука не должны растягиваться из-за зависаний: ${wallSeconds.toFixed(2)} с`);
  const hlsDirectory = join(dataDirectory, 'VRCastBridge', 'run', 'hls');
  // В каталоге могут оставаться сегменты предыдущего релея. Проверяем
  // порядок текущего плейлиста, не скрывая перестановку сортировкой по mtime.
  const url = `http://127.0.0.1:${port}/stream/`;
  const manifest = await fetch(url + 'preview.m3u8').then(r => r.text());
  const segments = manifest.split(/\r?\n/).filter(name => /^segment-\d+\.ts$/i.test(name)).slice(-10);
  const recent = await Promise.all(segments.map(async name => ({ name, modified: (await stat(join(hlsDirectory, name))).mtimeMs })));
  const gaps = recent.slice(1).map((entry, index) => (entry.modified - recent[index].modified) / 1000);
  assert.ok(recent.length >= 8, 'должно быть достаточно сегментов для проверки ритма');
  assert.ok(gaps.every(gap => gap >= 0 && gap < 2.5),
    `интервалы HLS вне [0, 2.5) с, первый ${segments[0]}, интервалы ${gaps.map(x => x.toFixed(3))}, клиент ${wallSeconds} с`);
  const segment = url + segments.at(-1);
  const [head, get] = await Promise.all([fetch(segment, { method: 'HEAD' }), fetch(segment)]);
  assert.equal(head.status, 200);
  assert.equal(get.status, 200);
  const bytes = (await get.arrayBuffer()).byteLength;
  assert.ok(bytes > 0 && bytes % 188 === 0);
  assert.equal(head.headers.get('content-length'), String(bytes));
  assert.equal(get.headers.get('content-length'), String(bytes));
  assert.equal((await head.arrayBuffer()).byteLength, 0);
  assert.equal((await fetch(url + 'segment-0.ts')).status, 404);
  await fetch(`http://127.0.0.1:${port}/api/stop`, { method: 'POST' });
});

test('серия обратных перемоток не останавливает эфир и HLS', async t => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const mediaFile = join(dataDirectory, 'seek-stress.mp4');
  const generated = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30', '-f', 'lavfi', '-i', 'sine=frequency=660:sample_rate=48000', '-t', '12', '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-y', mediaFile], { windowsHide: true, timeout: 30000 });
  assert.equal(generated.status, 0);
  const added = await fetch(`http://127.0.0.1:${port}/api/queue/local`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ paths: [mediaFile] }) });
  assert.equal(added.status, 201);
  const started = await fetch(`http://127.0.0.1:${port}/api/start/queue`, { method: 'POST' });
  assert.equal(started.status, 200);
  const playlistReadyDeadline = Date.now() + 10000;
  while (Date.now() < playlistReadyDeadline) {
    const candidate = await fetch(`http://127.0.0.1:${port}/stream/live.m3u8`);
    if (candidate.ok && /#EXTINF/.test(await candidate.text())) break;
    await new Promise(resolve => setTimeout(resolve, 200));
  }
  let clientProgress = '';
  const liveClient = spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-i', `http://127.0.0.1:${port}/stream/live.m3u8`, '-map', '0:v:0', '-f', 'null', '-', '-progress', 'pipe:1'], { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
  t.after(() => liveClient.kill('SIGTERM'));
  liveClient.stdout.setEncoding('utf8');
  liveClient.stdout.on('data', chunk => { clientProgress = (clientProgress + chunk).slice(-12000); });
  const latestClientTime = () => Number([...clientProgress.matchAll(/out_time_us=(\d+)/g)].at(-1)?.[1] || 0);
  let visualOutput = '';
  const visualClient = spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-i', `http://127.0.0.1:${port}/stream/live.m3u8`, '-map', '0:v:0', '-vf', 'fps=2,scale=64:36', '-f', 'framemd5', 'pipe:1'], { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
  t.after(() => visualClient.kill('SIGTERM'));
  visualClient.stdout.setEncoding('utf8'); visualClient.stdout.on('data', chunk => { visualOutput = (visualOutput + chunk).slice(-30000); });
  const frameHashes = () => [...visualOutput.matchAll(/,\s*([a-f0-9]{32})\s*$/gim)].map(match => match[1]);
  const clientReadyDeadline = Date.now() + 10000;
  while (latestClientTime() === 0 && Date.now() < clientReadyDeadline) await new Promise(resolve => setTimeout(resolve, 200));
  assert.ok(latestClientTime() > 0, 'непрерывный клиент должен начать декодирование');
  const pauseResponse = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'pause', position: 3.25 }) });
  assert.equal(pauseResponse.status, 200);
  const pausedState = await pauseResponse.json();
  assert.equal(pausedState.playback.paused, true);
  assert.equal(pausedState.progress.elapsed, 3.25, 'пауза должна фиксировать отображаемую, а не скрытую live-позицию');
  const beforePauseStreamTime = latestClientTime();
  const pauseProgressDeadline = Date.now() + 6000;
  while (latestClientTime() - beforePauseStreamTime <= 800000 && Date.now() < pauseProgressDeadline) await new Promise(resolve => setTimeout(resolve, 200));
  const duringPauseStreamTime = latestClientTime();
  assert.ok(duringPauseStreamTime - beforePauseStreamTime > 800000, 'HLS должен продолжать идти во время паузы');
  assert.equal(liveClient.exitCode, null, 'непрерывный клиент не должен завершаться на паузе');
  const resumeResponse = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'resume' }) });
  assert.equal(resumeResponse.status, 200);
  const frozenHash = frameHashes().at(-1);
  assert.ok(frozenHash, 'визуальный HLS-клиент должен получить кадр до продолжения');
  await new Promise(resolve => setTimeout(resolve, 5000));
  assert.ok(frameHashes().slice(-8).some(hash => hash !== frozenHash), 'непрерывный клиент должен снова получать меняющиеся кадры после продолжения');
  const rapidPause = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'pause' }) });
  assert.equal(rapidPause.status, 200);
  assert.ok((await rapidPause.json()).progress.elapsed > 4, 'пауза без позиции сохраняет ход ролика');
  const rapidResume = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'resume' }) });
  assert.equal(rapidResume.status, 200);
  const seekBeforePause = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'seek', position: 7 }) });
  assert.equal(seekBeforePause.status, 200);
  const pausePendingSeek = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'pause' }) });
  assert.equal(pausePendingSeek.status, 200);
  const combinedState = await pausePendingSeek.json();
  assert.equal(combinedState.playback.paused, true);
  assert.equal(combinedState.progress.elapsed, 7, 'пауза сразу после перемотки должна сохранить выбранную позицию');
  const beforeCombinedPause = latestClientTime();
  await new Promise(resolve => setTimeout(resolve, 4000));
  assert.ok(latestClientTime() - beforeCombinedPause > 1000000, 'эфир должен продолжаться на стоп-кадре после комбинации перемотка → пауза');
  const resumePendingSeek = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'resume' }) });
  assert.equal(resumePendingSeek.status, 200);
  for (const position of [8, 2, 6, 1, 7]) {
    const response = await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'seek', position }) });
    assert.equal(response.status, 200);
    if (position !== 1) await new Promise(resolve => setTimeout(resolve, 90));
  }
  const deadline = Date.now() + 10000;
  let state;
  while (Date.now() < deadline) {
    state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
    if (state.running && !state.playback.busy && state.progress?.elapsed >= 1) break;
    await new Promise(resolve => setTimeout(resolve, 200));
  }
  assert.equal(state.running, true);
  assert.equal(state.activeKind, 'queue');
  assert.equal(state.playback.busy, false);
  assert.ok(state.progress.elapsed >= 7, 'из двух быстрых перемоток применяется последняя');
  assert.equal(liveClient.exitCode, null, 'клиент не должен отключаться после перемоток');
  await t.test('смена источника и области захвата', { skip: noCapture }, async () => {
    const beforeSourceSwitch = latestClientTime();
    const captureConfig = await fetch(`http://127.0.0.1:${port}/api/config`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ outputMode: 'local', quality: '720p', fps: 30, captureMode: 'region', regionX: 0, regionY: 0, regionWidth: 320, regionHeight: 240, audioMode: 'none' }) });
    assert.equal(captureConfig.status, 200);
    const screenStarted = await fetch(`http://127.0.0.1:${port}/api/start/screen`, { method: 'POST' });
    assert.equal(screenStarted.status, 200);
    await new Promise(resolve => setTimeout(resolve, 2500));
    const afterSourceSwitch = latestClientTime();
    state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
    assert.equal(state.activeKind, 'screen');
    assert.equal(liveClient.exitCode, null, 'клиент не должен отключаться при смене медиа на захват');
    assert.ok(afterSourceSwitch - beforeSourceSwitch > 800000, 'HLS должен продолжаться после смены источника');
    const beforeLiveReconfigure = latestClientTime();
    const reconfigured = await fetch(`http://127.0.0.1:${port}/api/config`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ outputMode: 'local', quality: '720p', fps: 60, captureMode: 'region', regionX: 10, regionY: 10, regionWidth: 320, regionHeight: 240, audioMode: 'none', applyLive: true }) });
    assert.equal(reconfigured.status, 200);
    await new Promise(resolve => setTimeout(resolve, 2500));
    const afterLiveReconfigure = latestClientTime();
    assert.equal(liveClient.exitCode, null, 'клиент не должен отключаться при живой смене области и FPS');
    assert.ok(afterLiveReconfigure - beforeLiveReconfigure > 800000, 'HLS должен продолжаться после живой перенастройки захвата');
    // Живая смена FPS осознанно перезапускает релей (новый формат сессии) — даём
    // новому плейлисту отрасти дальше live-окна перед проверкой предпросмотра.
    await new Promise(resolve => setTimeout(resolve, 4500));
  });
  const playlist = await fetch(`http://127.0.0.1:${port}/stream/live.m3u8`);
  assert.equal(playlist.status, 200);
  const playlistText = await playlist.text();
  assert.match(playlistText, /#EXTINF/);
  assert.match(playlistText, /#EXT-X-START:TIME-OFFSET=-1.5/);
  const targetDuration = Number(playlistText.match(/#EXT-X-TARGETDURATION:(\d+)/)?.[1]);
  assert.ok(targetDuration >= 1, 'HLS TARGETDURATION должен быть положительным для VRChat/AVPro');
  assert.ok((playlistText.match(/#EXTINF/g) || []).length <= 4, 'VRChat получает минимальное по задержке, но устойчивое live-окно');
  const previewPlaylist = await fetch(`http://127.0.0.1:${port}/stream/preview.m3u8`).then(response => response.text());
  // Предпросмотр по умолчанию идёт вживую (задержка 0), поэтому смещение
  // минимальное. Отдельное окно у него остаётся — оно длиннее эфирного.
  assert.match(previewPlaylist, /#EXT-X-START:TIME-OFFSET=-2/);
  assert.doesNotMatch(previewPlaylist, /#EXT-X-DISCONTINUITY/, 'таймлайн непрерывен: live-разрывы ломают AVPro в VRChat и требуют resync');
  assert.ok((previewPlaylist.match(/#EXTINF/g) || []).length > (playlistText.match(/#EXTINF/g) || []).length, 'предпросмотр сохраняет задержанное окно');
  state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
  assert.ok(state.performance.realtimeRatio >= 0.8, `эфир должен идти в реальном времени, получено ${state.performance.realtimeRatio}`);
  // Мелкие поправки на микросекунды релей делает сам, и они не слышны.
  // Ломает AVPro другое — крупный разрыв шкалы (когда-то он достигал 95000 с),
  // поэтому проверяем величину скачка, а не сам факт предупреждения.
  const dtsJumps = [...state.logs.join(String.fromCharCode(10)).matchAll(/previous: (\d+), current: (\d+)/g)]
    .map(match => Math.abs(Number(match[1]) - Number(match[2])));
  const worstJump = dtsJumps.length ? Math.max(...dtsJumps) : 0;
  assert.ok(worstJump < 90000, `шкала эфира не должна рваться больше чем на секунду, получено ${(worstJump / 90000).toFixed(2)} с`);
  await fetch(`http://127.0.0.1:${port}/api/stop`, { method: 'POST' });
});

test('сбор списка окон не блокирует event loop и статус-эндпоинт', async () => {
  const sourcesPromise = fetch(`http://127.0.0.1:${port}/api/capture-sources`);
  await new Promise(resolve => setTimeout(resolve, 300));
  const started = Date.now();
  const response = await fetch(`http://127.0.0.1:${port}/api/status`);
  const elapsed = Date.now() - started;
  assert.equal(response.status, 200);
  assert.ok(elapsed < 500, `статус должен отвечать мгновенно во время сбора источников, заняло ${elapsed} мс`);
  const sources = await (await sourcesPromise).json();
  assert.ok(Array.isArray(sources.windows));
  assert.ok(Array.isArray(sources.monitors));
});

test('удаление играющего трека переключает эфир на следующий', async () => {
  const first = join(dataDirectory, 'del-a.wav');
  const second = join(dataDirectory, 'del-b.wav');
  for (const file of [first, second]) {
    const made = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000', '-t', '30', '-y', file], { windowsHide: true });
    assert.equal(made.status, 0);
  }
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  await fetch(`http://127.0.0.1:${port}/api/queue/local`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ paths: [first, second] }) });
  await fetch(`http://127.0.0.1:${port}/api/start/queue`, { method: 'POST' });
  await new Promise(resolve => setTimeout(resolve, 2500));
  let state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
  const playingId = state.currentId;
  assert.ok(playingId, 'трек должен играть');
  await fetch(`http://127.0.0.1:${port}/api/queue/${playingId}`, { method: 'DELETE' });
  await new Promise(resolve => setTimeout(resolve, 2500));
  state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
  assert.equal(state.running, true, 'эфир не должен останавливаться');
  assert.ok(state.currentId && state.currentId !== playingId, 'должен играть следующий трек');
  assert.ok(state.queue.some(item => item.id === state.currentId), 'currentId обязан существовать в очереди');
  await fetch(`http://127.0.0.1:${port}/api/stop`, { method: 'POST' });
});

test('ошибка старта не оставляет зомби-состояние эфира', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const failed = await fetch(`http://127.0.0.1:${port}/api/start/queue`, { method: 'POST' });
  assert.equal(failed.status, 400);
  const state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
  assert.equal(state.running, false, 'после ошибки старта эфир не должен числиться запущенным');
  await fetch(`http://127.0.0.1:${port}/api/queue/local`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ paths: [join(dataDirectory, 'seek-stress.mp4')] }) });
  const recovered = await fetch(`http://127.0.0.1:${port}/api/start/queue`, { method: 'POST' });
  assert.equal(recovered.status, 200, 'после возврата в local эфир должен запускаться');
  await new Promise(resolve => setTimeout(resolve, 2000));
  const live = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
  assert.equal(live.running, true);
  assert.notEqual(live.stream.state, 'offline', 'релей обязан подняться заново');
  await fetch(`http://127.0.0.1:${port}/api/stop`, { method: 'POST' });
});

test('формат TS-потока не меняется при смене источников (иначе AVPro требует resync)', async () => {
  const plain = join(dataDirectory, 'fmt-plain.mp4');
  const weird = join(dataDirectory, 'fmt-weird.mp4');
  spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30',
    '-f', 'lavfi', '-i', 'sine=frequency=300', '-t', '40', '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-y', plain], { windowsHide: true });
  spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=720x576:rate=25',
    '-f', 'lavfi', '-i', 'sine=frequency=500:sample_rate=44100', '-t', '40', '-vf', 'setsar=16/11',
    '-c:v', 'libx264', '-preset', 'ultrafast', '-ac', '6', '-c:a', 'aac', '-y', weird], { windowsHide: true });
  const hlsDirectory = join(dataDirectory, 'VRCastBridge', 'run', 'hls');
  const probeLatest = async () => {
    const names = (await readdir(hlsDirectory)).filter(name => /^segment-\d+\.ts$/.test(name));
    const dated = [];
    for (const name of names) dated.push({ name, modified: (await stat(join(hlsDirectory, name))).mtimeMs });
    dated.sort((left, right) => right.modified - left.modified);
    const result = spawnSync('ffprobe', ['-v', 'error', '-show_entries',
      'stream=codec_type,codec_name,width,height,sample_aspect_ratio,channels,sample_rate,r_frame_rate', '-of', 'json', join(hlsDirectory, dated[0].name)],
    { windowsHide: true, encoding: 'utf8' });
    const data = JSON.parse(result.stdout || '{}');
    const video = data.streams?.find(stream => stream.codec_type === 'video') || {};
    const audio = data.streams?.find(stream => stream.codec_type === 'audio') || {};
    return `${video.width}x${video.height} sar=${video.sample_aspect_ratio} ${video.r_frame_rate} | ${audio.codec_name} ${audio.channels}ch ${audio.sample_rate}`;
  };
  // Два ffmpeg выше блокируют тест дольше 5 с: сервер успевает закрыть простаивающее соединение, и первый запрос на нём обрывается. Повторяем.
  const resetQueue = () => fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  await resetQueue().catch(resetQueue);
  await fetch(`http://127.0.0.1:${port}/api/queue/local`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ paths: [plain, weird] }) });
  await fetch(`http://127.0.0.1:${port}/api/start/queue`, { method: 'POST' });
  await new Promise(resolve => setTimeout(resolve, 6000));
  const before = await probeLatest();
  const state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
  await fetch(`http://127.0.0.1:${port}/api/playback`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ action: 'jump', id: state.queue[1].id }) });
  await new Promise(resolve => setTimeout(resolve, 6000));
  const after = await probeLatest();
  assert.equal(after, before, `формат эфира изменился при смене трека: ${before} -> ${after}`);
  assert.match(before, /sar=1:1/, 'SAR обязан нормализоваться к 1:1');
  assert.match(before, /2ch/, 'звук обязан нормализоваться к стерео');
  await fetch(`http://127.0.0.1:${port}/api/stop`, { method: 'POST' });
});

test('мгновенный RTSP-канал публикуется и отдаётся как основная ссылка', { timeout: 120000 }, async () => {
  // В Linux MediaMTX докачивается из сети в свежую папку данных теста.
  const deadline = Date.now() + (process.platform === 'win32' ? 15000 : 90000);
  let state;
  while (Date.now() < deadline) {
    state = await fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
    if (state.rtsp?.available) break;
    await new Promise(resolve => setTimeout(resolve, 300));
  }
  assert.equal(state.tools.mediamtx, true, 'RTSP-сервер должен поставляться вместе с приложением');
  assert.equal(state.rtsp.available, true, 'RTSP-канал должен подниматься автоматически');
  assert.match(state.rtsp.url, /^rtsp:\/\/127\.0\.0\.1:\d+\/live$/);
  assert.equal(state.playbackUrl, state.rtsp.url, 'в локальном режиме основная ссылка — мгновенный RTSP');

  const probe = spawnSync('ffprobe', ['-v', 'error', '-rtsp_transport', 'tcp', '-show_entries', 'stream=codec_name',
    '-of', 'csv=p=0', state.rtsp.url], { windowsHide: true, encoding: 'utf8', timeout: 20000 });
  assert.equal(probe.status, 0, `RTSP-поток должен открываться плеером: ${probe.stderr}`);
  assert.match(probe.stdout, /h264/, 'RTSP обязан отдавать H.264 для AVPro');
  assert.match(probe.stdout, /aac/, 'RTSP обязан отдавать AAC-звук');
});

test('принимает прямые ссылки на медиа без разбора через yt-dlp', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  // Собственный HLS-поток приложения — удобная прямая ссылка без внешней сети
  const added = await fetch(`http://127.0.0.1:${port}/api/queue`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ url: `http://127.0.0.1:${port}/stream/live.m3u8` }),
  });
  assert.equal(added.status, 201, 'прямая ссылка на плейлист должна приниматься');
  const state = (await added.json()).status;
  const item = state.queue.at(-1);
  assert.equal(item.direct, true, 'такая ссылка не должна идти через разбор страницы');
  assert.equal(item.live, true, 'плейлист .m3u8 считается потоком и не кешируется');

  // Прямую ссылку на файл (не поток) программа сразу открывает и проверяет:
  // мёртвую отклоняет с понятным сообщением, а не кладёт вслепую в список,
  // где человек узнал бы о поломке, только когда очередь до неё дойдёт.
  const file = await fetch(`http://127.0.0.1:${port}/api/queue`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ url: 'https://example.invalid/clip.mp4' }),
  });
  assert.equal(file.status, 400, 'недоступная прямая ссылка на файл отклоняется, а не добавляется молча');
  assert.match((await file.json()).error, /не открыва|ссылк/i, 'сообщение объясняет, что ссылка не открылась');
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
});

test('белый IP даёт другу прямую ссылку через интернет', async () => {
  const ответ = await fetch(`http://127.0.0.1:${port}/api/config`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ whiteIp: '91.210.44.7' }),
  });
  const состояние = await ответ.json();
  const прямые = состояние.rtsp.direct || {};
  assert.match(прямые.white, /^rtspt:\/\/91\.210\.44\.7:\d+\/live$/, 'белый IP даёт ссылку через интернет');
  // Локальная ссылка — одна и не на белый IP, а на адрес своей сети.
  if (прямые.local) assert.doesNotMatch(прямые.local, /91\.210\.44\.7/, 'локальная ссылка отдельно от интернет-ссылки');
  await fetch(`http://127.0.0.1:${port}/api/config`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ whiteIp: '' }),
  });
});

test('«при закрытии окна» хранится в настройках и принимает только булево', async () => {
  const задать = body => fetch(`http://127.0.0.1:${port}/api/config`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
  }).then(r => r.json());
  const исходно = await fetch(`http://127.0.0.1:${port}/api/status?logs=0`).then(r => r.json());
  assert.equal(исходно.config.closeToTray, true, 'по умолчанию окно прячется в трей');
  assert.equal((await задать({ closeToTray: false })).config.closeToTray, false, 'выход сохраняется');
  assert.equal((await задать({ closeToTray: 'yes' })).config.closeToTray, false, 'строка не меняет настройку');
  assert.equal((await задать({})).config.closeToTray, false, 'запрос без поля не сбрасывает выбор');
  assert.equal((await задать({ closeToTray: true })).config.closeToTray, true);
});

test('порт программы: сохраняется только допустимый, работающий порт не меняется до перезапуска', async () => {
  const задать = body => fetch(`http://127.0.0.1:${port}/api/config`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
  }).then(r => r.json());
  const before = await fetch(`http://127.0.0.1:${port}/api/status?logs=0`).then(r => r.json());
  assert.equal(before.port, port, 'статус показывает работающий порт');
  assert.equal((await задать({ port: 5123 })).config.port, 5123);
  assert.equal((await задать({ port: 80 })).config.port, 5123, 'привилегированный порт отклоняется');
  assert.equal((await задать({ port: 'abc' })).config.port, 5123, 'не число отклоняется');
  assert.equal((await задать({ port: 70000 })).config.port, 5123, 'слишком большой отклоняется');
  assert.equal((await задать({})).config.port, 5123, 'запрос без поля не сбрасывает порт');
  const after = await fetch(`http://127.0.0.1:${port}/api/status?logs=0`).then(r => r.json());
  assert.equal(after.port, port, 'сервер продолжает работать на прежнем порту');
  await задать({ port: 4717 });
});

// Дочерние процессы тестового сервера: по ним видно, что реально запущено.
function serverChildren() {
  if (process.platform !== 'win32') {
    const result = spawnSync('ps', ['-o', 'pid=,comm=,args=', '--ppid', String(server.pid)], { encoding: 'utf8', timeout: 20000 });
    return String(result.stdout || '').split(/\r?\n/).map(line => line.trim().match(/^(\d+)\s+(\S+)\s+(.*)$/)).filter(Boolean)
      .map(m => ({ pid: Number(m[1]), name: m[2], commandLine: m[3] }));
  }
  const result = spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
    `Get-CimInstance Win32_Process -Filter "ParentProcessId=${server.pid}" -ErrorAction Stop | ForEach-Object { "$($_.ProcessId)|$($_.Name)|$($_.CommandLine)" }`],
  { windowsHide: true, encoding: 'utf8', timeout: 20000 });
  assert.equal(result.status, 0, 'Не удалось получить дочерние процессы тестового сервера через Get-CimInstance');
  return String(result.stdout || '').split(/\r?\n/).filter(Boolean).map(line => {
    const [pid, name, ...rest] = line.split('|');
    return { pid: Number(pid), name, commandLine: rest.join('|') };
  });
}

const api = (path, body) => fetch(`http://127.0.0.1:${port}${path}`, { method: 'POST', headers: { 'Content-Type': 'application/json' },
  body: body === undefined ? undefined : JSON.stringify(body) });
const currentStatus = () => fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());

test('«Стоп» во время запуска захвата не поднимает захват поверх остановки', { skip: noCapture || process.platform === 'linux' && !process.env.DISPLAY && 'нужен X11-дисплей (DISPLAY)' }, async () => {
  // Монитор: запуск ждёт список мониторов от PowerShell — именно в это окно
  // раньше проваливался «Стоп», и захват всё равно выходил в эфир.
  await api('/api/config', { outputMode: 'local', quality: '480p', fps: 30, captureMode: 'monitor', audioMode: 'none' });
  const starting = api('/api/start/screen');
  await new Promise(resolve => setTimeout(resolve, 100));
  assert.equal((await api('/api/stop')).status, 200);
  assert.equal((await starting).status, 200, 'отменённый запуск — не ошибка');
  await new Promise(resolve => setTimeout(resolve, 2500));
  const state = await currentStatus();
  assert.equal(state.running, false, `после «Стоп» эфир не должен идти (activeKind=${state.activeKind})`);
  assert.ok(!serverChildren().some(child => /gdigrab|ddagrab|x11grab/.test(child.commandLine)), 'процесс захвата экрана не должен остаться');
  await api('/api/stop');
});

test('живая перенастройка захвата не убивает помощника системного звука', { skip: noCapture || !existsSync(new URL('../tools/VRCast.AudioCapture.exe', import.meta.url)) }, async () => {
  // Область запускается без ожидания PowerShell: новый ffmpeg стартует раньше,
  // чем приходит close старого, и тот раньше гасил перецепленного помощника.
  const settings = { outputMode: 'local', quality: '480p', fps: 30, captureMode: 'region', regionX: 0, regionY: 0, regionWidth: 320, regionHeight: 240, audioMode: 'system' };
  await api('/api/config', settings);
  assert.equal((await api('/api/start/screen')).status, 200);
  await new Promise(resolve => setTimeout(resolve, 2500));
  const helpers = () => serverChildren().filter(child => /AudioCapture/i.test(child.name)).map(child => child.pid);
  const before = helpers();
  assert.equal(before.length, 1, 'помощник звука должен работать');
  assert.equal((await api('/api/config', { ...settings, captureVolume: 1.2, applyLive: true })).status, 200);
  await new Promise(resolve => setTimeout(resolve, 2500));
  assert.deepEqual(helpers(), before, 'тот же помощник звука обязан пережить перенастройку, а не умереть молча');
  await api('/api/stop');
  await api('/api/config', { ...settings, captureVolume: 1.5, audioMode: 'none' });
});

test('упавший релей поднимается сам, эфир не останавливается', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  // Автоснижение качества выключено: раньше только оно случайно пересобирало
  // релей, а без него эфир умирал с «Cannot read properties of null».
  await api('/api/config', { outputMode: 'local', autoQuality: false });
  await api('/api/queue/local', { paths: [join(dataDirectory, 'seek-stress.mp4')] });
  await api('/api/config', { outputMode: 'local', loopMode: 'all', autoQuality: false });
  assert.equal((await api('/api/start/queue')).status, 200);
  await new Promise(resolve => setTimeout(resolve, 4000));
  const relay = serverChildren().find(child => /-c copy/.test(child.commandLine) && /-f hls/.test(child.commandLine));
  assert.ok(relay, 'релей должен работать');
  process.kill(relay.pid);
  let state;
  const deadline = Date.now() + 12000;
  await new Promise(resolve => setTimeout(resolve, 1500));
  while (Date.now() < deadline) {
    state = await currentStatus();
    if (state.stream.state === 'ready' && state.activeKind === 'queue') break;
    await new Promise(resolve => setTimeout(resolve, 300));
  }
  assert.equal(state.activeKind, 'queue', 'эфир не должен останавливаться из-за упавшего релея');
  assert.equal(state.stream.state, 'ready', 'HLS должен подняться снова');
  assert.ok(!state.logs.some(line => /Cannot read properties of null/.test(line)), 'без ошибок обращения к пустому релею');
  await api('/api/stop');
  await api('/api/config', { outputMode: 'local', loopMode: 'once', autoQuality: true });
});

test('«Стоп» на паузе возвращает заставку вместо стоп-кадра', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  await api('/api/queue/local', { paths: [join(dataDirectory, 'seek-stress.mp4')] });
  await api('/api/start/queue');
  await new Promise(resolve => setTimeout(resolve, 3000));
  await api('/api/playback', { action: 'pause' });
  await new Promise(resolve => setTimeout(resolve, 2500));
  assert.ok(serverChildren().some(child => /pause-frame\.png/.test(child.commandLine)), 'на паузе в эфире стоп-кадр');
  await api('/api/stop');
  await new Promise(resolve => setTimeout(resolve, 2000));
  const children = serverChildren();
  assert.ok(!children.some(child => /pause-frame\.png/.test(child.commandLine)), 'после «Стоп» стоп-кадр трека не должен оставаться в эфире');
  // Заставка должна оставаться живой без повторного кодирования каждого кадра.
  assert.ok(children.some(child => /standby\.mp4/.test(child.commandLine) && /-c:v copy/.test(child.commandLine)),
    'после «Стоп» повторяется готовая заставка без перекодирования');
});

test('Range «bytes=-N» отдаёт последние N байт файла', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const file = join(dataDirectory, 'seek-stress.mp4');
  const added = await api('/api/queue/local', { paths: [file] }).then(response => response.json());
  const response = await fetch(`http://127.0.0.1:${port}/api/local-media/${added.added[0].id}`, { headers: { Range: 'bytes=-100' } });
  assert.equal(response.status, 206);
  const body = Buffer.from(await response.arrayBuffer());
  const whole = readFileSync(file);
  assert.equal(body.length, 100);
  assert.ok(body.equals(whole.subarray(whole.length - 100)), 'должен прийти хвост файла, а не начало');
  assert.equal(response.headers.get('content-range'), `bytes ${whole.length - 100}-${whole.length - 1}/${whole.length}`);
});

test('старт эфира не лишает прогреваемый ролик кеша', async () => {
  // Медленный «сайт» с роликом без расширения в адресе: он идёт через yt-dlp.
  const clip = join(dataDirectory, 'slow-remote.mp4');
  const made = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30',
    '-f', 'lavfi', '-i', 'sine=frequency=500', '-t', '40', '-b:v', '2500k', '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-shortest', '-movflags', '+faststart', '-y', clip], { windowsHide: true, timeout: 60000 });
  assert.equal(made.status, 0);
  const data = readFileSync(clip);
  const site = createHttpServer((req, res) => {
    const range = /bytes=(\d+)-(\d*)/.exec(req.headers.range || '');
    const from = range ? Number(range[1]) : 0, to = range && range[2] ? Number(range[2]) : data.length - 1;
    res.writeHead(range ? 206 : 200, { 'Content-Type': 'video/mp4', 'Accept-Ranges': 'bytes', 'Content-Length': to - from + 1,
      ...(range ? { 'Content-Range': `bytes ${from}-${to}/${data.length}` } : {}) });
    if (req.method === 'HEAD') return res.end();
    let position = from;
    const pump = () => {
      if (res.destroyed) return;
      const chunk = data.subarray(position, Math.min(to + 1, position + 16384)); position += chunk.length;
      if (!chunk.length) return res.end();
      res.write(chunk); setTimeout(pump, 100);
    };
    pump();
  });
  await new Promise(resolve => site.listen(0, '127.0.0.1', resolve));
  try {
    await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
    await api('/api/queue/local', { paths: [join(dataDirectory, 'seek-stress.mp4')] });
    const added = await api('/api/queue', { url: `http://127.0.0.1:${site.address().port}/watch/clip` });
    assert.equal(added.status, 201);
    const remoteId = (await added.json()).added[0].id;
    const downloading = async timeout => {
      const deadline = Date.now() + timeout;
      while (Date.now() < deadline) {
        if ((await currentStatus()).cache.downloading.includes(remoteId)) return true;
        await new Promise(resolve => setTimeout(resolve, 250));
      }
      return false;
    };
    assert.ok(await downloading(15000), 'ролик должен начать прогреваться сразу после добавления');
    // Старт эфира обрывает фоновые загрузки — ради канала. Но это не отказ
    // источника: как только трек заиграл, прогрев следующего обязан вернуться.
    await api('/api/start/queue');
    await new Promise(resolve => setTimeout(resolve, 1000));
    assert.ok(await downloading(15000), 'после старта эфира прогрев ролика должен продолжиться, а не откладываться на минуты');
  } finally {
    await api('/api/stop');
    await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
    site.closeAllConnections?.(); site.close();
  }
});

test('испорченный файл на повторе не перезапускается без конца', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const file = join(dataDirectory, 'broken-later.wav');
  const made = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '5', '-y', file], { windowsHide: true });
  assert.equal(made.status, 0);
  await api('/api/queue/local', { paths: [file] });
  // Файл портится уже после добавления (перезаписан, диск отвалился).
  writeFileSync(file, Buffer.alloc(4096, 7));
  await api('/api/playback', { action: 'loop', mode: 'one' });
  await api('/api/start/queue');
  await new Promise(resolve => setTimeout(resolve, 6000));
  const state = await currentStatus();
  const attempts = state.logs.filter(line => /Подготовка: broken-later\.wav/.test(line)).length;
  assert.ok(attempts <= 4, `трек не должен перезапускаться по кругу (попыток за 6 с: ${attempts})`);
  assert.equal(state.running, false, 'эфир из одних неоткрывающихся треков должен остановиться');
  await api('/api/playback', { action: 'loop', mode: 'once' }).catch(() => {});
  await api('/api/config', { outputMode: 'local', loopMode: 'once' });
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
});

test('неудачное переключение на захват не гасит идущий эфир видео', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const file = join(dataDirectory, 'switch-guard.mp4');
  const made = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30',
    '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '20', '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-shortest', '-y', file], { windowsHide: true, timeout: 30000 });
  assert.equal(made.status, 0);
  await api('/api/queue/local', { paths: [file] });
  await api('/api/start/queue');
  for (let i = 0; i < 40 && (await currentStatus()).activeKind !== 'queue'; i++) await new Promise(resolve => setTimeout(resolve, 250));
  try {
    // Окно не выбрано — захват запускать нельзя, но и эфир видео трогать нельзя.
    await api('/api/config', { captureMode: 'window', captureWindowHandle: '', audioMode: 'none' });
    const окно = await api('/api/start/screen');
    assert.equal(окно.status, 400);
    assert.match((await окно.json()).error, /окно/i);
    assert.equal((await currentStatus()).activeKind, 'queue', 'эфир видео должен продолжиться');
    // Звук окна без процесса — раньше молча уходил весь системный звук.
    await api('/api/config', { captureMode: 'monitor', audioMode: 'process', audioProcessId: '' });
    const звук = await api('/api/start/screen');
    assert.equal(звук.status, 400);
    assert.match((await звук.json()).error, /звука приложения/i);
    assert.equal((await currentStatus()).activeKind, 'queue', 'эфир видео должен продолжиться');
  } finally {
    await api('/api/config', { captureMode: 'monitor', audioMode: 'system' });
    await api('/api/stop');
    await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  }
});

test('упавший продюсер локального ролика продолжает тот же трек с места', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const file = join(dataDirectory, 'crash-resume.mp4');
  const made = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=30',
    '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '30', '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-shortest', '-y', file], { windowsHide: true, timeout: 60000 });
  assert.equal(made.status, 0);
  const added = await api('/api/queue/local', { paths: [file] }).then(response => response.json());
  const producer = () => serverChildren().find(child => /ffmpeg/i.test(child.name) && child.commandLine.includes('crash-resume.mp4') && /mpegts/.test(child.commandLine));
  try {
    assert.equal((await api('/api/start/queue')).status, 200);
    let first;
    for (let i = 0; i < 40 && !first; i++) { await new Promise(resolve => setTimeout(resolve, 250)); first = producer(); }
    assert.ok(first, 'продюсер ролика должен запуститься');
    await new Promise(resolve => setTimeout(resolve, 3000));
    process.kill(first.pid, 'SIGKILL');
    let second;
    const deadline = Date.now() + 10000;
    while (Date.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, 300));
      second = producer();
      if (second && second.pid !== first.pid) break;
    }
    const state = await currentStatus();
    assert.ok(second && second.pid !== first.pid, 'после аварии продюсер должен подняться заново');
    assert.equal(state.activeKind, 'queue', 'эфир не должен останавливаться');
    assert.equal(state.currentId, added.added[0].id, 'играет тот же трек, а не следующий');
    assert.ok(state.progress.elapsed >= 2, `продолжение с места падения, а не с начала (позиция ${state.progress.elapsed})`);
  } finally {
    await api('/api/stop');
    await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  }
});

test('упавший захват экрана поднимается сам, а после «Стоп» — нет', { skip: noCapture || process.platform === 'linux' && !process.env.DISPLAY && 'нужен X11-дисплей (DISPLAY)' }, async () => {
  const settings = { outputMode: 'local', quality: '480p', fps: 30, captureMode: 'region', regionX: 0, regionY: 0, regionWidth: 320, regionHeight: 240, audioMode: 'none' };
  await api('/api/config', settings);
  const capture = () => serverChildren().find(child => /gdigrab|ddagrab|x11grab/.test(child.commandLine));
  try {
    assert.equal((await api('/api/start/screen')).status, 200);
    let first;
    for (let i = 0; i < 40 && !first; i++) { await new Promise(resolve => setTimeout(resolve, 250)); first = capture(); }
    assert.ok(first, 'захват должен запуститься');
    process.kill(first.pid);
    let second;
    const deadline = Date.now() + 10000;
    while (Date.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, 300));
      second = capture();
      if (second && second.pid !== first.pid) break;
    }
    assert.ok(second && second.pid !== first.pid, 'после аварии захват должен подняться заново');
    assert.equal((await currentStatus()).activeKind, 'screen');
    await api('/api/stop');
    await new Promise(resolve => setTimeout(resolve, 3500));
    assert.equal((await currentStatus()).running, false, '«Стоп» не должен перезапускать захват');
    assert.ok(!capture(), 'после «Стоп» процесса захвата быть не должно');
  } finally {
    await api('/api/stop');
    await api('/api/config', { ...settings, captureMode: 'monitor', audioMode: 'system' });
  }
});

// Очередь живёт в активной коллекции: <данные>/collections/<id>.json.
const activeQueueFile = () => {
  const folder = join(dataDirectory, 'VRCastBridge', 'collections');
  return join(folder, `${JSON.parse(readFileSync(join(folder, 'index.json'), 'utf8')).active}.json`);
};
const writeActiveQueue = items => {
  const file = activeQueueFile();
  writeFileSync(file, JSON.stringify({ ...JSON.parse(readFileSync(file, 'utf8')), items }), 'utf8');
};

test('пропавший локальный файл остаётся в очереди недоступным, а не удаляется', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const present = join(dataDirectory, 'seek-stress.mp4');
  const missing = join(dataDirectory, 'нет-диска', 'unplugged.mp4');
  await closeTestServer();
  const queueFile = activeQueueFile();
  writeActiveQueue([
    { id: 'missing-1', title: 'unplugged.mp4', sourceUrl: missing, local: true, duration: 10 },
    { id: 'present-1', title: 'seek-stress.mp4', sourceUrl: present, local: true },
  ]);
  server = launchServer(); await waitForServer();
  let state = await currentStatus();
  const пропавший = state.queue.find(item => item.id === 'missing-1');
  assert.ok(пропавший, 'трек с отключённого диска не должен исчезать из очереди');
  assert.equal(пропавший.unavailable, true, 'он помечен недоступным');
  // Любое изменение очереди сохраняет файл — трек обязан пережить и это.
  await api('/api/queue/local', { paths: [present] });
  const saved = JSON.parse(readFileSync(queueFile, 'utf8')).items;
  assert.ok(saved.some(item => item.id === 'missing-1'), 'сохранение очереди не должно стирать недоступный трек');
  assert.ok(!existsSync(`${queueFile}.tmp`), 'временный файл после сохранения не остаётся');
  // Эфир пропускает недоступный трек и играет следующий.
  try {
    assert.equal((await api('/api/start/queue')).status, 200);
    for (let i = 0; i < 40; i++) {
      state = await currentStatus();
      if (state.currentId === 'present-1' && state.activeKind === 'queue') break;
      await new Promise(resolve => setTimeout(resolve, 250));
    }
    assert.equal(state.currentId, 'present-1', 'недоступный трек пропускается');
    assert.equal(state.activeKind, 'queue');
  } finally {
    await api('/api/stop');
    await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  }
});

test('при повторе всей очереди недоступный трек в хвосте не останавливает эфир', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const short = join(dataDirectory, 'loop-short.wav');
  const made = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000', '-t', '2', '-y', short], { windowsHide: true });
  assert.equal(made.status, 0);
  await api('/api/config', { outputMode: 'local', loopMode: 'all' });
  await closeTestServer();
  // Хвост очереди: пропавший файл и файл, который не прочитал ffprobe.
  writeActiveQueue([
    { id: 'loop-ok', title: 'loop-short.wav', sourceUrl: short, local: true, duration: 2, probed: true, hasVideo: false, hasAudio: true },
    { id: 'loop-missing', title: 'gone.wav', sourceUrl: join(dataDirectory, 'нет-диска', 'gone.wav'), local: true, duration: 5 },
  ]);
  server = launchServer(); await waitForServer();
  try {
    assert.equal((await api('/api/start/queue')).status, 200);
    // Трек длиной 2 с успевает доиграть несколько раз: после него очередь
    // обязана вернуться в начало, а не остановиться на пропавшем файле.
    await new Promise(resolve => setTimeout(resolve, 8000));
    const state = await currentStatus();
    assert.equal(state.activeKind, 'queue', 'эфир не должен останавливаться');
    assert.ok(!state.logs.some(line => /не осталось доступных треков/.test(line)), 'рабочий трек в начале очереди должен найтись');
    // Одинаковые записи журнала склеиваются в одну со счётчиком (×N), поэтому считаем по счётчику.
    const журнал = await (await fetch(`http://127.0.0.1:${port}/api/logs?level=all&limit=500`)).json();
    const запусков = журнал.entries.filter(e => /Сейчас играет: loop-short\.wav/.test(e.message)).reduce((сумма, e) => сумма + e.count, 0);
    assert.ok(запусков >= 2, `рабочий трек должен повторяться по кругу (запусков: ${запусков})`);
  } finally {
    await api('/api/stop');
    await api('/api/config', { outputMode: 'local', loopMode: 'once' });
    await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  }
});

// Сервер должен подтвердить протокол. Добавление и удаление не прерывают локальный эфир.
test('подключение своего сервера проверяет RTSP и сохраняет локальный канал', async t => {
  const sockets = new Set();
  let valid = false;
  const origin = createTcpServer(socket => {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
    socket.on('error', () => {});
    socket.once('data', data => socket.end(valid && data.toString().startsWith('OPTIONS ')
      ? 'RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n' : 'HTTP/1.1 200 OK\r\n\r\n'));
  });
  origin.listen(0, '127.0.0.1');
  await once(origin, 'listening');
  t.after(() => { for (const socket of sockets) socket.destroy(); origin.close(); });
  const body = { host: '127.0.0.1', rtspPort: origin.address().port, key: 'test-only' };
  await api('/api/config', { outputMode: 'local', deliveryAuto: false, remoteBindAddress: '' });
  const before = await currentStatus();
  const bad = await api('/api/servers/attach', body);
  assert.match((await bad.json()).error, /RTSP/);
  assert.equal((await currentStatus()).config.servers.length, before.config.servers.length);
  valid = true;
  const added = await api('/api/servers/attach', body);
  assert.equal(added.status, 201);
  const { server: entry, status } = await added.json();
  assert.equal(status.config.activeServerId, entry.id);
  assert.equal(status.rtsp.available, before.rtsp.available);
  assert.equal((await api(`/api/servers/${entry.id}/remove`, {})).status, 200);
});

test('пароль из адреса не попадает в журналы', async () => {
  // Сервер отвечает 404 — ffprobe сдаётся сразу, и адрес уходит в журнал ошибок.
  const заглушка = createHttpServer((req, res) => { res.statusCode = 404; res.end(); });
  await new Promise(resolve => заглушка.listen(0, '127.0.0.1', resolve));
  try {
    const адрес = `http://vrcast:тайный-ключ-123@127.0.0.1:${заглушка.address().port}/clip.mp4`;
    const response = await api('/api/queue', { url: адрес });
    assert.notEqual(response.status, 201);
    const журналы = ['vrcast.log', 'vrcast-debug.log']
      .map(name => join(dataDirectory, 'VRCastBridge', 'logs', name))
      .filter(file => existsSync(file)).map(file => readFileSync(file, 'utf8')).join('\n');
    assert.ok(журналы.includes('//***@127.0.0.1'), 'адрес должен попасть в журнал со скрытым паролем');
    assert.ok(!журналы.includes('тайный-ключ-123'), 'пароль не должен оказаться в журнале');
  } finally {
    заглушка.close();
  }
});
