import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { mkdtemp, readdir, rm, stat, writeFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Отдельный порт и каталог: этот файл запускается своим процессом и не должен
// драться за 4717х-порт с основным набором тестов.
const port = Number(process.env.VRCAST_TEST_PORT || 38717) + 50;
let server;
let dataDirectory;

function launchServer(preload) {
  return spawn(process.execPath, ['--import', pathToFileURL(preload).href, 'src/server.js'], {
    cwd: new URL('..', import.meta.url),
    env: { ...process.env, VRCAST_PORT: String(port), LOCALAPPDATA: dataDirectory, XDG_DATA_HOME: dataDirectory },
    windowsHide: true, stdio: 'ignore',
  });
}

async function status() {
  return fetch(`http://127.0.0.1:${port}/api/status`).then(response => response.json());
}

async function waitForServer() {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    // Наш процесс уже умер (обычно EADDRINUSE) — отвечать может только чужой
    // сервер на том же порту. С ним тесты работать не должны.
    if (server.exitCode !== null) throw new Error(`Тестовый сервер завершился с кодом ${server.exitCode}: порт ${port} занят?`);
    try { if ((await fetch(`http://127.0.0.1:${port}/api/status`)).ok) return; } catch {}
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  throw new Error('Тестовый сервер не запустился');
}

async function post(path, body) {
  return fetch(`http://127.0.0.1:${port}${path}`, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
}

// Тяжёлый источник: 720p с движением, чтобы кодировщик реально упирался в
// заданный битрейт (на статичной картинке разницы между 800 и 6000 не видно).
// Долгая синхронная генерация блокировала обработку закрытия keep-alive
// и следующий POST уходил в уже закрытое соединение.
const generate = promisify(execFile);
async function makeHeavySource(file, seconds, fps = 60) {
  await generate('ffmpeg', ['-hide_banner', '-loglevel', 'error',
    '-f', 'lavfi', '-i', `testsrc2=size=1280x720:rate=${fps}`,
    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000',
    '-t', String(seconds), '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-shortest', '-y', file],
  { windowsHide: true, timeout: 40000 });
}

async function waitForPlaylist(timeout = 12000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const playlist = await fetch(`http://127.0.0.1:${port}/stream/live.m3u8`);
    if (playlist.ok && /#EXTINF/.test(await playlist.text())) return true;
    await new Promise(resolve => setTimeout(resolve, 150));
  }
  return false;
}

async function waitUntilPlaying(timeout = 12000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const state = await status();
    if (!state.playback.busy && state.activeKind === 'queue') return true;
    await new Promise(resolve => setTimeout(resolve, 150));
  }
  return false;
}

// Каталог данных пустой, и MediaMTX сначала скачивается с GitHub: сколько это
// займёт, зависит от сети (лимит API, медленный канал), а не от кода эфира.
// Скорость подъёма канала меряем от старта эфира, поэтому сначала ждём
// компонент — а если он не скачался, говорим именно это, а не «канал медленный».
async function waitForMediaMtx(timeout = 90000) {
  const deadline = Date.now() + timeout;
  let state;
  while (Date.now() < deadline) {
    state = await status();
    if (state.tools?.mediamtx) return;
    if (state.toolDownloads?.mediamtx?.state === 'error') break;
    await new Promise(resolve => setTimeout(resolve, 250));
  }
  assert.fail(`MediaMTX не скачался: ${JSON.stringify(state?.toolDownloads?.mediamtx ?? 'загрузка не начиналась')}`);
}

const hlsDir = () => join(dataDirectory, 'VRCastBridge', 'run', 'hls');

async function segmentStats() {
  const names = (await readdir(hlsDir()).catch(() => [])).filter(name => /^segment-\d+\.ts$/i.test(name));
  const entries = (await Promise.all(names.map(async name => {
    const info = await stat(join(hlsDir(), name));
    return { name, bytes: info.size, modified: info.mtimeMs };
  }))).sort((a, b) => a.modified - b.modified);
  return entries;
}

test.before(async () => {
  dataDirectory = await mkdtemp(join(tmpdir(), 'vrcast-lat-'));
  // Порт уже кто-то слушает — иначе тесты молча пошли бы к чужому серверу.
  const занят = await fetch(`http://127.0.0.1:${port}/api/status`).then(() => true, () => false);
  if (занят) throw new Error(`Порт ${port} уже занят другим процессом — задайте VRCAST_TEST_PORT`);
  // Воспроизводим медленное открытие только двух тестовых источников.
  // Файлы-маркеры позволяют проверить отмену без гонок по времени запуска.
  const preload = join(dataDirectory, 'hold-output.mjs');
  await writeFile(preload, `
    import cp from 'node:child_process';
    import { syncBuiltinESMExports } from 'node:module';
    import { existsSync, writeFileSync } from 'node:fs';
    const spawn = cp.spawn;
    cp.spawn = (cmd, args, opts) => {
      const child = spawn(cmd, args, opts);
      const file = args?.find(a => /hold-track-[ab]\\.mp4$/.test(a));
      if (file && args.includes('mpegts') && child.stdout) {
        child.stdout.pause();
        writeFileSync(file + '.started', '');
        const timer = setInterval(() => {
          if (!existsSync(file + '.resume')) return;
          clearInterval(timer);
          child.stdout.resume();
        }, 25);
        child.once('close', () => {
          clearInterval(timer);
          writeFileSync(file + '.closed', '');
        });
      }
      return child;
    };
    syncBuiltinESMExports();
  `);
  server = launchServer(preload);
  await waitForServer();
});

test.after(async () => {
  server?.kill();
  for (let attempt = 0; attempt < 5; attempt++) {
    try { await rm(dataDirectory, { recursive: true, force: true }); break; }
    catch { await new Promise(resolve => setTimeout(resolve, 500)); }
  }
});

test('запуск ждёт первый пакет, отменённый до старта ролик не возвращается в эфир', async () => {
  const files = ['a', 'b'].map(id => join(dataDirectory, 'hold-track-' + id + '.mp4'));
  async function marker(path, timeout = 6000) {
    const end = Date.now() + timeout;
    while (Date.now() < end) {
      if (await stat(path).catch(() => null)) return true;
      await new Promise(resolve => setTimeout(resolve, 40));
    }
    return false;
  }
  await waitForMediaMtx();
  for (const file of files) await makeHeavySource(file, 5, 30);
  try {
    assert.ok((await post('/api/queue/local', { paths: files })).ok);
    assert.ok((await post('/api/start/queue')).ok);
    assert.ok(await marker(files[0] + '.started'));
    await new Promise(resolve => setTimeout(resolve, 350));
    const first = await status();
    assert.equal(first.playback.busy, true);
    assert.equal(first.progress.elapsed, 0);
    assert.ok((await post('/api/playback', { action: 'next' })).ok);
    assert.ok(await marker(files[1] + '.started'));
    assert.ok(await marker(files[0] + '.closed', 2000), 'отменённый процесс остановлен до первого пакета следующего');
    const second = await status();
    assert.equal(second.currentId, second.queue[1].id);
    assert.equal(second.playback.busy, true);
    assert.equal(second.progress.elapsed, 0);
    await writeFile(files[1] + '.resume', '');
    assert.ok(await waitUntilPlaying());
    assert.equal((await status()).currentId, second.currentId);
  } finally {
    for (const file of files) await writeFile(file + '.resume', '');
    await post('/api/stop');
    await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  }
});

// ── Задержка близка к реальному времени ──────────────────────────────────
// Живой край HLS не должен отставать: свежий сегмент моложе ~2с означает, что
// от кодировщика до плеера проходит около секунды, а не «HLS-хвост» в 5–15с.
// Мгновенный RTSP-канал (именно его берёт AVPro в VRChat) должен подняться.
test('эфир идёт в реальном времени: живой край свежий и RTSP-канал поднимается', async () => {
  await post('/api/queue', undefined).catch(() => {});
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  await waitForMediaMtx();
  const source = join(dataDirectory, 'realtime.mp4');
  await makeHeavySource(source, 14, 30);
  await post('/api/queue/local', { paths: [source] });
  // При смене разрешения заставки первый плейлист нового релея
  // появится позже команды запуска. В это время зритель не должен получить 404.
  const before = (await status()).performance.outputProfile;
  const quality = before.quality === '480p' ? '720p' : '480p';
  const playlist = async () => {
    const response = await fetch(`http://127.0.0.1:${port}/stream/live.m3u8`);
    assert.equal(response.status, 200, 'плейлист доступен на всём стыке');
    const file = (await response.text()).match(/segment-\d+\.ts/g)?.at(-1);
    assert.ok(file, 'плейлист содержит видео');
    return file;
  };
  assert.ok(await waitForPlaylist());
  const standby = await playlist();
  await post('/api/config', { quality, mediaQuality: quality, fps: 30, mediaFps: 30 });
  await post('/api/start/queue');
  const until = Date.now() + 6000;
  let latest = standby;
  while (Date.now() < until && latest === standby) {
    latest = await playlist();
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  assert.notEqual(latest, standby, 'новый релей заменил заставку');
  assert.ok(await waitUntilPlaying(), 'эфир должен начать играть');
  assert.ok(await waitForPlaylist(), 'плейлист должен появиться');
  // При разных настройках экрана и видео релей работает в общем формате.
  // Без изменений настроек подсказки о предстоящем перезапуске быть не должно.
  const { performance, config } = await status();
  assert.equal(performance.outputProfile.quality, quality);
  assert.equal(performance.outputProfile.fps, Math.max(config.fps, config.mediaFps));
  assert.equal(performance.pendingProfile, false);

  // Даём каналу набрать сегменты и замеряем свежесть живого края несколько раз.
  const ages = [];
  const rtspLiveAt = { value: null };
  const deadline = Date.now() + 18000;
  const started = Date.now();
  while (Date.now() < deadline) {
    const state = await status();
    if (state.performance?.segmentAge !== null && state.performance?.segmentAge !== undefined) ages.push(state.performance.segmentAge);
    if (rtspLiveAt.value === null && state.rtsp?.live) rtspLiveAt.value = (Date.now() - started) / 1000;
    if (ages.length >= 6 && rtspLiveAt.value !== null) break;
    await new Promise(resolve => setTimeout(resolve, 400));
  }
  assert.ok(ages.length >= 6, 'нужно несколько замеров свежести края');
  const median = [...ages].sort((a, b) => a - b)[Math.floor(ages.length / 2)];
  assert.ok(median < 2.0, `живой край HLS должен быть свежим (медиана возраста ${median.toFixed(2)}с < 2с)`);
  assert.ok(rtspLiveAt.value !== null, 'мгновенный RTSP-канал (путь VRChat) должен подняться');
  assert.ok(rtspLiveAt.value < 15, `RTSP-канал должен подняться быстро (${(rtspLiveAt.value ?? 99).toFixed(1)}с)`);
  await post('/api/stop');
});

// ── Снижение битрейта увеличивает стабильность ──────────────────────────
// Стабильность на слабом канале = меньше данных на проводе. Замеряем реальный
// размер сегментов при 1500 и 8000 Кбит/с: низкий битрейт обязан давать заметно
// меньший поток, и при этом оставаться непрерывным (сегменты идут ровно, без
// провалов) — то есть меньший битрейт безопасен и стабилен, а не «рвётся».
async function measureStream(videoBitrate, seconds = 7) {
  // Настройки могут сохраниться до отдельного applyLive из интерфейса.
  const config = await post('/api/config', { videoBitrate, applyLive: false });
  assert.equal(config.status, 200);
  const applied = (await config.json()).config.videoBitrate;
  assert.equal(applied, videoBitrate, 'битрейт должен примениться');
  // Сбрасываем сегменты, снятые до выхода на режим, и копим свежие.
  await new Promise(resolve => setTimeout(resolve, 2000));
  const state = await status();
  assert.equal(state.performance.outputProfile.bitrateKbps, videoBitrate, 'профиль отражает текущий кодировщик');
  assert.equal(state.performance.targetBitrateKbps, videoBitrate);
  assert.equal(state.activeKind, 'queue');
  const baseline = new Set((await segmentStats()).map(entry => entry.name));
  await new Promise(resolve => setTimeout(resolve, seconds * 1000));
  const fresh = (await segmentStats()).filter(entry => !baseline.has(entry.name));
  assert.ok(fresh.length >= 4, `нужно достаточно свежих сегментов на ${videoBitrate}k (получено ${fresh.length})`);
  const avgBytes = fresh.reduce((sum, entry) => sum + entry.bytes, 0) / fresh.length;
  const gaps = fresh.slice(1).map((entry, index) => (entry.modified - fresh[index].modified) / 1000);
  const maxGap = gaps.length ? Math.max(...gaps) : 0;
  return { avgBytes, maxGap, count: fresh.length, currentId: state.currentId, clock: state.performance.streamClock };
}

test('смена битрейта в одном эфире уменьшает поток без сброса времени', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  await post('/api/config', { outputMode: 'local', mediaQuality: '720p', mediaFps: 60, videoBitrate: 8000 });
  const source = join(dataDirectory, 'bitrate-live.mp4');
  await makeHeavySource(source, 30, 60);
  await post('/api/queue/local', { paths: [source] });
  await post('/api/start/queue');
  assert.ok(await waitUntilPlaying());
  assert.ok(await waitForPlaylist());
  const high = await measureStream(8000);
  const low = await measureStream(1500);
  await post('/api/stop');
  assert.equal(low.currentId, high.currentId);
  assert.ok(low.clock > high.clock, 'не перезапускать канал ради битрейта');
  console.log(`  [битрейт] 8000k → ${Math.round(high.avgBytes / 1024)} КБ/сегм, макс.пауза ${high.maxGap.toFixed(2)}с; 1500k → ${Math.round(low.avgBytes / 1024)} КБ/сегм, макс.пауза ${low.maxGap.toFixed(2)}с; поток меньше в ${(high.avgBytes / low.avgBytes).toFixed(1)}×`);
  // Низкий битрейт обязан давать существенно меньше данных: меньше данных на
  // проводе — меньше шансов переполнить канал зрителя, то есть выше стабильность.
  assert.ok(low.avgBytes < high.avgBytes * 0.6,
    `1500k должен давать заметно меньший поток, чем 8000k: ${Math.round(low.avgBytes / 1024)}КБ/сегм против ${Math.round(high.avgBytes / 1024)}КБ/сегм`);
  // И тот и другой поток должны быть непрерывными (стабильность = ровный ритм).
  assert.ok(high.maxGap < 2.5, `8000k: сегменты должны идти ровно (макс. пауза ${high.maxGap.toFixed(2)}с)`);
  assert.ok(low.maxGap < 2.5, `1500k: сегменты должны идти ровно (макс. пауза ${low.maxGap.toFixed(2)}с)`);
});

// ── Восстановление после остановки ───────────────────────────────────────
// Флаг «идёт остановка» раньше залипал в true и навсегда выключал
// переподнятие мгновенного канала: после «Стоп» ссылка молча оставалась
// мёртвой. Здесь проверяем, что второй запуск снова поднимает RTSP-канал.
test('после остановки эфир и мгновенный канал поднимаются заново', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const source = join(dataDirectory, 'restart.mp4');
  await makeHeavySource(source, 14, 30);
  await post('/api/queue/local', { paths: [source] });

  const liveAgain = async () => {
    await post('/api/start/queue');
    assert.ok(await waitUntilPlaying(), 'эфир должен играть');
    const deadline = Date.now() + 15000;
    while (Date.now() < deadline) {
      if ((await status()).rtsp?.live) return true;
      await new Promise(resolve => setTimeout(resolve, 300));
    }
    return false;
  };

  assert.ok(await liveAgain(), 'RTSP-канал должен подняться при первом запуске');
  const stopped = await post('/api/stop');
  assert.equal(stopped.status, 200);
  assert.equal((await stopped.json()).running, false);
  await new Promise(resolve => setTimeout(resolve, 800));
  assert.ok(await liveAgain(), 'RTSP-канал должен подняться и после остановки — флаг stopping не должен залипать');
  await post('/api/stop');
});

// ── Задержка не накапливается со временем ────────────────────────────────
// Раньше через 20 минут задержка доходила до 22с. Гоняем короткий клип по
// кругу (каждый цикл — стык producer'ов, главный подозреваемый в дрейфе) и
// следим за перфом: живой край не должен уезжать вперёд от настенных часов, а
// телеметрия обязана считать это (liveLatencySec) и не показывать ложных фризов.
test('задержка живого края не растёт со временем на зацикленном эфире', async () => {
  await fetch(`http://127.0.0.1:${port}/api/queue`, { method: 'DELETE' });
  const source = join(dataDirectory, 'loop-drift.mp4');
  await makeHeavySource(source, 3, 30);
  await post('/api/queue/local', { paths: [source] });
  await post('/api/start/queue');
  await post('/api/playback', { action: 'loop', mode: 'all' });
  assert.ok(await waitUntilPlaying(), 'эфир должен играть');
  assert.ok(await waitForPlaylist(), 'плейлист должен появиться');

  const samples = [];
  const beforeLoop = new Set((await status()).logs);
  // Метрика живого края не видит короткие провалы на каждом стыке.
  // Измеряем интервалы между пакетами непосредственно на стороне зрителя.
  const viewer = generate('ffprobe', ['-v', 'error', '-rtsp_transport', 'tcp',
    '-read_intervals', '%+18', '-show_entries', 'packet=stream_index,pts_time', '-of', 'json',
    `rtsp://127.0.0.1:${process.env.VRCAST_RTSP_PORT || port + 1}/live`],
  { windowsHide: true, timeout: 29000 }).catch(error => ({ error }));
  let sawTelemetry = false;
  const deadline = Date.now() + 30000;
  while (Date.now() < deadline) {
    const perf = (await status()).performance;
    assert.ok(perf.quality && typeof perf.quality.freezes === 'number', 'телеметрия качества должна быть в статусе');
    assert.ok(Array.isArray(perf.events), 'журнал событий эфира должен быть массивом');
    if (typeof perf.liveLatencySec === 'number') {
      // Задержка отдаётся величиной, а не знаком: отставание потока (минус)
      // раньше проходило мимо и пика, и коррекции, и этой проверки.
      assert.ok(perf.liveLatencySec >= 0, `задержка должна быть величиной, пришло ${perf.liveLatencySec}`);
      samples.push(perf.liveLatencySec); sawTelemetry = true;
    }
    await new Promise(resolve => setTimeout(resolve, 1000));
  }
  const endState = await status();
  const final = endState.performance;
  await post('/api/stop');

  const result = await viewer;
  if (result.error) throw result.error;
  const packets = JSON.parse(result.stdout).packets;
  for (const track of [0, 1]) {
    const times = packets.filter(p => p.stream_index === track).map(p => Number(p.pts_time)).filter(Number.isFinite);
    assert.ok(times.at(-1) - times[0] > 15, `недостаточно данных RTSP для дорожки ${track}`);
    const gaps = times.slice(1).map((t, i) => t - times[i]);
    assert.ok(Math.min(...gaps) >= 0, 'метки RTSP не должны идти назад');
    const pauses = gaps.filter(gap => gap > 0.25);
    assert.ok(pauses.length <= 1, `повторяющиеся паузы на дорожке ${track}: ${pauses.join(', ')}`);
  }
  // При смене продюсера сброс счётчика MPEG-TS заставлял релей отбрасывать кадр.
  const damaged = endState.logs.filter(line => !beforeLoop.has(line) && /HLS relay:.*Packet corrupt/i.test(line));
  assert.deepEqual(damaged, [], 'стыки циклов не должны повреждать пакеты релея');
  assert.ok(sawTelemetry && samples.length >= 20, 'нужно достаточно замеров задержки');
  const peak = Math.max(...samples);
  // Живой край не должен разъезжаться с часами ни вперёд, ни назад: коррекция
  // дрейфа теперь держит в узде обе стороны.
  assert.ok(peak < 4.0, `задержка живого края не должна расти (пик ${peak.toFixed(1)}с за 30с прокрутки по кругу)`);
  // Тренд: последняя пятёрка не намного выше первой — накопления нет.
  const avg = arr => arr.reduce((a, b) => a + b, 0) / arr.length;
  const trend = avg(samples.slice(-5)) - avg(samples.slice(0, 5));
  assert.ok(trend < 2.0, `задержка не должна ползти вверх (прирост ${trend.toFixed(1)}с за прокрутку)`);
  // Синтетический источник не должен давать фризов на выходе на режим.
  assert.ok(final.quality.freezes <= 1, `на чистом источнике не должно быть фризов (насчитано ${final.quality.freezes})`);
  console.log(`  [дрейф] пик задержки ${peak.toFixed(1)}с, тренд ${trend >= 0 ? '+' : ''}${trend.toFixed(1)}с, фризов ${final.quality.freezes}, коррекций дрейфа ${final.quality.driftCorrections}`);
});

// Режим «Друзья»: включение без компонентов туннеля не должно ронять сервер
// (раньше throw в таймере смены режима убивал процесс), а статус обязан нести
// новые поля проверки ссылки (serves/verifying).
test('режим «Друзья» не роняет сервер и сообщает состояние ссылки', async () => {
  const before = await post('/api/config', { outputMode: 'tunnel' });
  assert.equal(before.status, 200);
  await new Promise(resolve => setTimeout(resolve, 1500));
  const alive = await fetch(`http://127.0.0.1:${port}/api/status`);
  assert.equal(alive.status, 200, 'сервер должен остаться живым в режиме туннеля');
  const s = await alive.json();
  assert.ok('serves' in s.tunnel, 'статус туннеля должен нести serves');
  assert.ok('verifying' in s.tunnel, 'статус туннеля должен нести verifying');
  assert.ok(['idle', 'starting', 'verifying', 'ready', 'error'].includes(s.tunnel.state), `неизвестное состояние туннеля: ${s.tunnel.state}`);
  await post('/api/config', { outputMode: 'local' });
});

// Обновление: запрос установки не должен ронять сервер, статус несёт поля
// нового потока (installing). Загрузка теперь по кнопке, а не сама.
test('запрос установки обновления не роняет сервер', async () => {
  const s0 = await status();
  assert.ok('installing' in s0.update, 'update.installing должно быть в статусе');
  assert.equal(s0.update.installing, false, 'без нажатия установка не идёт');
  const r = await post('/api/update/apply');
  assert.equal(r.status, 202, 'запрос установки принимается');
  await new Promise(resolve => setTimeout(resolve, 400));
  const alive = await fetch(`http://127.0.0.1:${port}/api/status`);
  assert.equal(alive.status, 200, 'сервер жив после запроса установки (нет VRCAST_EXE — просто ничего не ставится)');
});

// YouTube-cookies убраны целиком: в конфиге не должно остаться их следов.
test('настроек cookies для YouTube больше нет', async () => {
  const config = (await status()).config;
  assert.equal(config.cookiesBrowser, undefined, 'cookiesBrowser должен исчезнуть из конфига');
  assert.equal(config.cookiesFile, undefined, 'cookiesFile должен исчезнуть из конфига');
  // И сохранение конфига не должно их возвращать.
  const saved = await post('/api/config', { outputMode: 'local', cookiesBrowser: 'chrome', cookiesFile: 'C:/x.txt' });
  const back = (await saved.json()).config;
  assert.equal(back.cookiesBrowser, undefined, 'сервер не должен принимать cookiesBrowser');
  assert.equal(back.cookiesFile, undefined, 'сервер не должен принимать cookiesFile');
});
