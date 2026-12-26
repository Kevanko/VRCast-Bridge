import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { classifyProbe, createTunnelWatchdog, friendsReason, InvalidSegment, verifyTransportStream, fetchTransportStream,
  playlistTiming, segmentWindow, tunnelVideoBudget, initialTunnelBudget, adjustTunnelBudget, tunnelFallingBehind, nearPlaylistExpiry, measureTunnelSpeed } from '../src/tunnel-watchdog.js';
import { isNewer, parseVersion, updateCloudflared } from '../src/cloudflared-update.js';

const OK = { ok: true, kind: 'ok' };
const D530 = { ok: false, kind: 'edge-down', status: 530, detail: '530/1033', definitive: true };
const TIMEOUT = { ok: false, kind: 'timeout', detail: 'timeout', definitive: false };

// Ограничение потока и оценка задержки по плейлисту, который получит зритель.
test('Бюджет туннеля учитывает ожидание ответа на каждый сегмент и звук', () => {
  for (const speed of [0, -1, null, NaN, Infinity]) assert.equal(tunnelVideoBudget(speed, 100), 0);
  assert.equal(tunnelVideoBudget(1500, 100), 600);
  assert.equal(tunnelVideoBudget(10000, 200), 3372);
  assert.equal(tunnelVideoBudget(10000, 500), 1872);
  assert.equal(tunnelVideoBudget(10000, NaN), 3872);
  assert.equal(tunnelVideoBudget(50000, 1200), 600);
  assert.equal(tunnelVideoBudget(50000, 50), 8000);
});

test('Высокий профиль оставляет запас на проверку видео, исходный потолок сохраняется', () => {
  assert.equal(tunnelVideoBudget(26886, 392), 6701);
  assert.equal(initialTunnelBudget(26886, 392), 4500);
  assert.equal(initialTunnelBudget(9447, 327), 2579);
  assert.equal(initialTunnelBudget(50000, 50), 8000);
  assert.equal(initialTunnelBudget(50000, 360), 8000);
  assert.equal(initialTunnelBudget(0, 320), 0);
  const first = adjustTunnelBudget({ streak: 0, rate: 4500, budget: 4500, elapsedMs: 925, durationSec: 1 });
  assert.deepEqual(first, { budget: 4500, streak: 1 });
  assert.ok(adjustTunnelBudget({ ...first, rate: 4500, elapsedMs: 940, durationSec: 1 }).budget < 4500);
});

test('Отставание до края окна заметно и при перемешанных запросах двух плееров', () => {
  for (const index of [89, 92, 94]) assert.equal(nearPlaylistExpiry(index, 100), true);
  for (const index of [0, 88, 95, 100, 101, NaN, 94.2]) assert.equal(nearPlaylistExpiry(index, 100), false);
  assert.equal(nearPlaylistExpiry(94, NaN), false);
});

test('Две загрузки помещаются в канал с запасом на TS на всех пресетах', () => {
  for (const [speed, target] of [[3300, 1500], [6700, 3200], [16000, 8000]]) {
    const video = Math.min(tunnelVideoBudget(speed, 80), target);
    assert.ok(2 * (video + 128) * 1.1 / speed + 0.08 < 1);
    assert.ok(tunnelVideoBudget(25000, 80) >= target);
  }
});

test('При сильной просадке и таймауте защита срабатывает на первом сегменте', () => {
  const args = { streak: 0, rate: 8000, budget: 8000, ceiling: 8000, durationSec: 1 };
  assert.deepEqual(adjustTunnelBudget({ ...args, elapsedMs: 2000, bytes: 500000 }), { streak: 0, budget: 1372 });
  assert.equal(adjustTunnelBudget({ ...args, elapsedMs: 9000, timeout: true }).budget, 600);
  assert.equal(adjustTunnelBudget({ ...args, elapsedMs: 1200, bytes: 500000 }).budget, 8000);
  assert.equal(adjustTunnelBudget({ ...args, elapsedMs: 1600, durationSec: 2 }).budget, 8000);
  assert.equal(adjustTunnelBudget({ ...args, elapsedMs: Infinity }).budget, 8000);
  const quiet = { ...args, rate: 1600, budget: 1600, streak: -2, elapsedMs: 180 };
  assert.deepEqual(adjustTunnelBudget({ ...quiet, bytes: 18800 }), { streak: 0, budget: 1600 });
  assert.equal(adjustTunnelBudget({ ...quiet, bytes: 210000 }).budget, 1920);
});

test('Проверку вызывают последовательные запросы с отставанием от готового видео', () => {
  const last = { at: 10000, index: 20 };
  assert.ok(tunnelFallingBehind(last, 21, 11400, 22, 11350));
  assert.ok(tunnelFallingBehind(last, 21, 11400, 21, 10800));
  assert.ok(!tunnelFallingBehind(last, 21, 11400, 21, 11300));
  for (const index of [19, 20, 22, 33]) assert.ok(!tunnelFallingBehind(last, index, 11400, 34, 11100));
  for (const now of [10300, 11000, 20000]) assert.ok(!tunnelFallingBehind(last, 21, now, 22, 9900));
  assert.ok(!tunnelFallingBehind(null, 21, 11400, 22, 11350));
  assert.ok(!tunnelFallingBehind(last, 21, 11400, NaN, 10200));
});

test('Холодный старт TLS перепроверяет только задержку. Отмена и битые ответы не повышают оценку', async () => {
  const ctl = new AbortController();
  const cold = { ttfbMs: 1484, rawKbps: 28860 };
  const warm = { ttfbMs: 208, rawKbps: 90000 };
  const result = await measureTunnelSpeed(short => short ? warm : cold, ctl.signal);
  assert.deepEqual(result, { ttfbMs: 208, rawKbps: 28860 });
  assert.equal(tunnelVideoBudget(result.rawKbps, result.ttfbMs), 8000);
  assert.deepEqual(await measureTunnelSpeed(short => short ? { ...warm, rawKbps: 0 } : cold, ctl.signal), cold);
  assert.deepEqual(await measureTunnelSpeed(short => { assert.ok(!short); return warm; }, ctl.signal), warm);
  const cancelled = await measureTunnelSpeed(short => { if (short) ctl.abort(); return cold; }, ctl.signal);
  assert.equal(cancelled.rawKbps, 0);
});

test('При старте до замера три быстрых полных сегмента позволяют выйти за начальный лимит', () => {
  const sample = { streak: -2, rate: 2200, budget: 0, ceiling: 0, elapsedMs: 210, durationSec: 1 };
  assert.equal(adjustTunnelBudget({ ...sample, bytes: 301000 }).budget, 2640);
  assert.equal(adjustTunnelBudget({ ...sample, bytes: 15000 }).budget, 0);
  assert.equal(adjustTunnelBudget({ ...sample, bytes: 301000, ceiling: 2200 }).budget, 0);
});

test('Битрейт возвращается постепенно после восстановления туннеля', () => {
  let state = { streak: 0, budget: 4500 };
  const probe = (elapsedMs, durationSec = 1) => {
    state = adjustTunnelBudget({ ...state, rate: state.budget, ceiling: 4500, elapsedMs, durationSec });
    return state.budget;
  };
  assert.equal(probe(1050), 4500);
  assert.equal(probe(720), 4500);
  assert.equal(probe(540, 0.5), 4500);
  assert.equal(probe(1050), 3150);
  assert.equal(probe(200), 3150);
  assert.equal(probe(200), 3150);
  assert.equal(probe(200), 3780);
  for (let n = 0; n < 6; n++) probe(200);
  assert.equal(state.budget, 4500);
  for (let n = 0; n < 20; n++) probe(1400);
  assert.equal(state.budget, 600);
});

test('Окно HLS сохраняет сегменты при задержке сети, точка старта зависит от канала', () => {
  const limit = 12;
  for (const [speed, ttfb, offset] of [
    [4500, 250, 2], [4499, 250, 2.5], [8000, 251, 2.5], [1800, 450, 2.5],
    [1799, 50, 3], [8000, 451, 3], [0, 100, 3], [NaN, 20, 3],
    [8000, 0, 3], [8000, undefined, 3],
  ]) {
    assert.deepEqual(segmentWindow(speed, ttfb), { limit, offset });
    assert.ok(limit - Math.ceil(offset) >= 5, 'доступен следующий сегмент после паузы на 4 с');
    assert.ok(limit <= 12, 'релей хранит только 12 сегментов в плейлисте');
  }
});

test('Задержка считается от конца последнего полного сегмента до получения данных', () => {
  const now = Date.parse('2026-01-01T00:00:06.000Z');
  const lines = [
    '#EXTM3U', '#EXT-X-START:TIME-OFFSET=-2.5,PRECISE=YES',
    '#EXTINF:1.75,', '#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:01.000Z', 'a.ts',
    '#EXTINF:1.5,', 'b.ts',
    '#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:04.250Z', '#EXTINF:1.25,', 'c.ts?x=1',
    '#EXTINF:1.0,', '#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:05.500Z',
  ];
  assert.deepEqual(playlistTiming(lines, now, 3), { audienceLatencySec: 3, audienceLatencyMaxSec: 5, durationSec: 1.25 });
  lines[1] = '#EXT-X-START:PRECISE=YES,TIME-OFFSET=1.5';
  assert.equal(playlistTiming(lines, now, 3).audienceLatencySec, 3.5);
  const sparse = lines.slice(2, 10);
  for (const pdt of [1, 5]) {
    const oneAnchor = sparse.filter((_, index) => index !== pdt);
    assert.deepEqual(playlistTiming(oneAnchor, now, 3), { audienceLatencySec: 3.5, audienceLatencyMaxSec: 5, durationSec: 1.25 });
  }
});

test('Короткий плейлист ограничивает отступ, отсутствие дат не даёт ложного нуля', () => {
  const now = Date.parse('2026-01-01T00:00:02Z');
  const lines = ['#EXTINF:1,', '#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z', 'a.ts'];
  assert.deepEqual(playlistTiming(lines, now, 3), { audienceLatencySec: 2, audienceLatencyMaxSec: 2, durationSec: 1 });
  assert.deepEqual(playlistTiming(lines, now - 1800, 0.5), { audienceLatencySec: 0.5, audienceLatencyMaxSec: 1, durationSec: 1 });
  lines[1] = '#EXT-X-PROGRAM-DATE-TIME:bad';
  assert.deepEqual(playlistTiming(lines, now, 3), { audienceLatencySec: null, audienceLatencyMaxSec: null, durationSec: 1 });
  assert.deepEqual(playlistTiming([], now, 3), { audienceLatencySec: null, audienceLatencyMaxSec: null, durationSec: null });
});

// Регрессии проверки видео при смене активной ссылки и подмене ответа заглушкой.
test('Проверка сегмента MPEG-TS', async t => {
  const packet = Buffer.alloc(188);
  packet[0] = 0x47;
  const controller = new AbortController();
  const verify = body => verifyTransportStream(new Response(body), controller.signal);
  await t.test('после получения плейлиста обрыв соединения и таймаут означают сбой видео', async () => {
    const reset = new TypeError('ECONNRESET');
    const broken = new ReadableStream({ start(c) { c.error(reset); } });
    for (const request of [async () => { throw reset; }, async () => new Response(broken)]) {
      await assert.rejects(fetchTransportStream('local', controller.signal, request),
        e => e instanceof InvalidSegment && e.cause === reset);
    }
    const abort = async (_, { signal }) => signal.throwIfAborted();
    const timeout = AbortSignal.abort(new DOMException('timeout', 'TimeoutError'));
    await assert.rejects(fetchTransportStream('local', timeout, abort), InvalidSegment);
    await assert.rejects(fetchTransportStream('local', AbortSignal.abort(), abort), { name: 'AbortError' });
  });
  await t.test('границы сетевых блоков не совпадают с пакетами', async () => {
    const data = Buffer.concat([packet, packet, packet]);
    const bytes = await verify(new ReadableStream({ start(c) {
      c.enqueue(data.subarray(0, 10)); c.enqueue(data.subarray(10, 300)); c.enqueue(data.subarray(300)); c.close();
    } }));
    assert.equal(bytes, data.length);
  });
  await t.test('HTTP 200 с HTML, битым или оборванным видео не означает готовность', async () => {
    for (const body of ['<html>'.repeat(100), Buffer.concat([packet, Buffer.alloc(188)]), packet.subarray(0, 187), '']) {
      await assert.rejects(verify(body), InvalidSegment);
    }
  });
  await t.test('отмена при смене ссылки отбрасывает даже правильное видео', async () => {
    const pending = verify(packet);
    controller.abort();
    await assert.rejects(pending, { name: 'AbortError' });
  });
});

test('при смене адреса и остановке сторож отменяет отложенные проверки', () => {
  const timers = new Map();
  let next = 0;
  const dog = createTunnelWatchdog({
    setTimer(fn, ms) { timers.set(++next, ms); return next; },
    clearTimer(id) { timers.delete(id); },
  });
  dog.start();
  dog.setTarget({ service: 'a', url: 'https://one.example' });
  dog.setTarget({ service: 'b', url: 'https://two.example' });
  assert.deepEqual([...timers.values()], [1000, 1500]);
  assert.equal(timers.has(2), false);
  dog.reset();
  assert.deepEqual([...timers.values()], [1000]);
  dog.setTarget({ service: 'a', url: 'https://three.example' });
  dog.stop();
  assert.equal(timers.size, 0);
});

// Фейковые часы и сон: время идёт только когда его двигает тест.
function harness({ script, options = {}, restart, switchService, outside, own } = {}) {
  const clock = { t: 1_000_000 };
  const events = [], calls = { probe: 0, restart: 0, switch: 0, outside: 0 };
  const queue = [...(script || [])];
  const dog = createTunnelWatchdog({
    now: () => clock.t,
    wait: async ms => { clock.t += ms; },
    probe: async () => { calls.probe++; const next = queue.length > 1 ? queue.shift() : queue[0]; return typeof next === 'function' ? next() : next; },
    confirmOutside: outside ? async () => { calls.outside++; return outside(); } : undefined,
    restart: async args => { calls.restart++; return restart ? restart(args, dog) : true; },
    switchService: async args => { calls.switch++; return switchService ? switchService(args, dog) : null; },
    offerOwnServer: own,
    onEvent: event => events.push(event),
  }, options);
  // Один «оборот» раз в интервал.
  const step = async (n = 1) => { const out = []; for (let i = 0; i < n; i++) { clock.t += 15000; out.push(await dog.tick()); } return out; };
  return { dog, clock, events, calls, queue, step, types: () => events.map(event => event.type) };
}

test('classifyProbe: успех, 530/1033, 502, тайм-аут, заглушка', () => {
  assert.deepEqual(classifyProbe({ status: 200, body: 'vrcast\n' }).kind, 'ok');
  const cloudflare = classifyProbe({ status: 530, body: 'error code: 1033' });
  assert.equal(cloudflare.kind, 'edge-down'); assert.equal(cloudflare.detail, '530/1033'); assert.equal(cloudflare.definitive, true);
  assert.equal(classifyProbe({ status: 502, body: '' }).kind, 'edge-down');
  assert.equal(classifyProbe({ error: Object.assign(new Error('x'), { name: 'TimeoutError' }) }).kind, 'timeout');
  assert.equal(classifyProbe({ error: Object.assign(new Error('fetch failed'), { code: 'ECONNRESET' }) }).kind, 'network');
  // 200, но не наш ответ: страница-заглушка сервиса
  assert.equal(classifyProbe({ status: 200, body: '<!DOCTYPE html><html>Welcome</html>' }).kind, 'stub');
  assert.equal(classifyProbe({ status: 200, body: 'что-то другое' }).ok, false);
  assert.equal(classifyProbe({ status: 403, body: 'no' }).kind, 'http');
});

test('При смене адреса устаревшие пробы не перезапускают новый туннель', async () => {
  for (const phase of ['outside', 'wait', 'retry']) {
    const restarts = [];
    let attempts = 0;
    const replace = stage => { if (phase === stage) dog.setTarget({ service: 'B', url: 'https://new.invalid' }); };
    const dog = createTunnelWatchdog({
      probe: async () => { if (++attempts === 2) replace('retry'); return D530; },
      confirmOutside: async () => { replace('outside'); return false; },
      wait: async () => replace('wait'),
      restart: async current => restarts.push(current),
    }, { graceMs: 0, definitiveThreshold: 1 });
    dog.setTarget({ service: 'A', url: 'https://old.invalid' });
    await dog.tick();
    assert.deepEqual(restarts, [], phase);
    assert.equal(dog.snapshot().url, 'https://new.invalid');
    assert.equal(dog.fails, 0);
  }
});

test('здоровая ссылка: действий нет, состояние ok', async () => {
  const h = harness({ script: [OK] });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(10);
  assert.equal(h.dog.state, 'ok');
  assert.deepEqual([h.calls.restart, h.calls.switch, h.calls.outside], [0, 0, 0]);
  assert.equal(h.dog.snapshot().lastProbeAt > 0, true);
});

test('гистерезис: два тайм-аута подряд и успех — ничего не делаем', async () => {
  const h = harness({ script: [TIMEOUT, TIMEOUT, OK] });
  h.dog.setTarget({ service: 'Serveo', url: 'https://x.serveousercontent.com' });
  await h.step(2);
  assert.equal(h.dog.state, 'checking');
  await h.step(1);
  assert.equal(h.dog.state, 'ok');
  assert.equal(h.calls.restart, 0);
});

test('одиночный 530 — тоже не повод дёргаться (явный сбой требует двух промахов)', async () => {
  const h = harness({ script: [D530, OK] });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(2);
  assert.equal(h.dog.state, 'ok'); assert.equal(h.calls.restart, 0);
});

test('явный сбой: 2 промаха → повтор → переподключение того же сервиса, новый адрес → честная смена', async () => {
  let url = 'https://a.trycloudflare.com';
  const h = harness({
    script: [D530],
    restart: (_, dog) => { dog.setTarget({ service: 'Cloudflare', url: 'https://b.trycloudflare.com' }); url = 'https://b.trycloudflare.com'; return true; },
  });
  h.queue[0] = () => (url.startsWith('https://a') ? D530 : OK);
  h.dog.setTarget({ service: 'Cloudflare', url });
  await h.step(2);
  assert.equal(h.calls.restart, 1);
  assert.equal(h.calls.switch, 0);
  const snap = h.dog.snapshot();
  assert.equal(snap.url, 'https://b.trycloudflare.com');
  assert.equal(snap.previousUrl, 'https://a.trycloudflare.com');
  assert.ok(snap.changedAt > 0);
  assert.match(snap.friendsReason, /подключил её заново/);
  assert.ok(h.types().includes('url-changed'));
  await h.step(1);
  assert.equal(h.dog.state, 'ok');
  assert.ok(h.types().includes('recovered'));
});

test('пока адрес не поменялся, ссылка снова ожила на повторной проверке — перезапуска нет', async () => {
  const h = harness({ script: [D530, D530, OK] });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(2);
  assert.equal(h.calls.restart, 0);
  assert.equal(h.dog.state, 'ok');
  assert.equal(h.dog.snapshot().previousUrl, '');
});

test('перезапуск не помог → смена сервиса, причина называет оба', async () => {
  const h = harness({
    script: [D530],
    restart: () => true,
    switchService: (_, dog) => { dog.setTarget({ service: 'Serveo', url: 'https://s.serveousercontent.com' }); return { service: 'Serveo' }; },
    options: { graceMs: 40000 },
  });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(2);           // рung 'перезапуск'
  assert.equal(h.calls.restart, 1);
  await h.step(3);           // 45 с льготы, затем снова 2 промаха — идёт смена
  const out = await h.step(2);
  assert.equal(h.calls.switch, 1, JSON.stringify(out));
  const snap = h.dog.snapshot();
  assert.equal(snap.service, 'Serveo');
  assert.equal(snap.reason, 'switched');
  assert.match(snap.friendsReason, /«Cloudflare».*«Serveo»/);
});

test('льгота после действия: промахи, пока поднимается новая ссылка, не считаются', async () => {
  const h = harness({ script: [D530], restart: () => true, options: { graceMs: 60000 } });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(2);
  assert.equal(h.calls.restart, 1);
  const out = await h.step(3);
  assert.ok(out.every(item => item.grace), JSON.stringify(out));
  assert.equal(h.calls.restart, 1);
});

test('зрители снаружи открывают ссылку (zapret/VPN у нас): ложная тревога, никаких действий', async () => {
  const h = harness({ script: [TIMEOUT], outside: () => true });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(6);
  assert.equal(h.calls.restart + h.calls.switch, 0);
  assert.ok(h.calls.outside >= 1);
  assert.equal(h.dog.state, 'ok');
  assert.ok(h.types().includes('false-alarm'));
});

test('квота и пауза: ничего не получается — failed, дальше не зацикливаемся', async () => {
  const h = harness({ script: [D530], switchService: () => null, options: { graceMs: 1000, cooldownMs: 300000 } });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(12);
  assert.equal(h.dog.state, 'failed');
  const before = h.calls.restart + h.calls.switch;
  assert.ok(before <= 6, `действий ${before}`);
  assert.ok(h.calls.restart <= 2, 'не больше двух перезапусков одного сервиса');
  assert.match(h.dog.snapshot().friendsReason, /Восстанавливаю автоматически/);
  await h.step(5);           // пауза 300 с: 5 оборотов по 15 с — действий нет
  assert.equal(h.calls.restart + h.calls.switch, before);
  // пауза прошла, ссылка всё ещё мертва → лестница снова идёт
  await h.step(20);
  assert.ok(h.calls.restart + h.calls.switch > before);
});

test('в состоянии failed ссылка ожила сама — возвращаемся в ok', async () => {
  const h = harness({ script: [D530], switchService: () => null, options: { graceMs: 1000, cooldownMs: 600000 } });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(8);
  assert.equal(h.dog.state, 'failed');
  h.queue.length = 0; h.queue.push(OK);
  await h.step(1);
  assert.equal(h.dog.state, 'ok');
});

test('нет запасных, но есть свой сервер: предлагаем, режим не меняем', async () => {
  const h = harness({ script: [D530], switchService: () => null, own: async () => ({ name: 'Барсик' }), options: { graceMs: 1000 } });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  await h.step(8);
  const offer = h.events.find(event => event.type === 'own-server-offer');
  assert.equal(offer?.name, 'Барсик');
  assert.equal(h.dog.snapshot().ownServerOffer, 'Барсик');
});

test('адрес сменился без участия сторожа: причина из сервера (оборвал / вышло время)', () => {
  const h = harness({ script: [OK] });
  h.dog.setTarget({ service: 'Serveo', url: 'https://1.serveousercontent.com' });
  h.dog.setTarget(null);
  h.dog.noteReason('dropped');
  h.dog.setTarget({ service: 'Serveo', url: 'https://2.serveousercontent.com' });
  assert.equal(h.dog.snapshot().reason, 'dropped');
  assert.match(h.dog.snapshot().friendsReason, /оборвал соединение/);
  h.dog.noteReason('expired');
  h.dog.setTarget({ service: 'Pinggy', url: 'https://3.free.pinggy.net' });
  // сменился ещё и сервис — называем прежний
  assert.equal(h.dog.snapshot().reason, 'expired');
  assert.match(h.dog.snapshot().friendsReason, /«Serveo»/);
  assert.equal(h.dog.snapshot().previousUrl, 'https://2.serveousercontent.com');
});

test('тот же адрес — не «смена»', () => {
  const h = harness({ script: [OK] });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  h.dog.setTarget({ service: 'Cloudflare', url: 'https://a.trycloudflare.com' });
  assert.equal(h.dog.snapshot().changedAt, 0);
  assert.equal(h.events.filter(event => event.type === 'url-changed').length, 0);
});

test('friendsReason: пустая причина — пустая строка', () => {
  assert.equal(friendsReason({}), '');
});

// ── Интеграция: поддельный «туннель» на локальных HTTP-серверах ──────────────
// Эфир (поток) живёт отдельно и не должен заметить, что туннель дважды падал.
function listen(handler) {
  return new Promise(resolve => {
    const server = http.createServer(handler);
    const sockets = new Set();
    server.on('connection', socket => { sockets.add(socket); socket.on('close', () => sockets.delete(socket)); });
    server.listen(0, '127.0.0.1', () => resolve({ server, port: server.address().port,
      close: () => new Promise(done => { for (const socket of sockets) socket.destroy(); server.close(done); }) }));
  });
}

test('интеграция: туннель начинает отвечать 530 → сторож переподключает; эфир не прерывается', async t => {
  const relay = { started: Date.now(), pings: 0 };
  const stream = await listen((req, res) => { relay.pings++; res.end('vrcast'); });
  t.after(() => stream.close());

  // «Туннель»: прокси к потоку с режимами ok / 530 / dead. Новый запуск = новый порт = новый адрес.
  const tunnels = [];
  const opened = [];
  async function openTunnel(name, mode = 'ok') {
    const tunnel = { name, mode, ready: null };
    tunnel.ready = await listen((req, res) => {
      if (tunnel.mode === '530') { res.writeHead(530, { 'content-type': 'text/plain' }); return res.end('error code: 1033'); }
      if (tunnel.mode === 'dead') return req.socket.destroy();
      http.get({ host: '127.0.0.1', port: stream.port, path: req.url }, upstream => upstream.pipe(res)).on('error', () => res.end());
    });
    tunnel.url = `http://127.0.0.1:${tunnel.ready.port}`;
    tunnels.push(tunnel); opened.push(tunnel);
    return tunnel;
  }
  t.after(async () => { for (const tunnel of tunnels) await tunnel.ready.close(); });

  const probe = async url => {
    try {
      const answer = await fetch(`${url}/stream/ping`, { signal: AbortSignal.timeout(300) });
      return classifyProbe({ status: answer.status, body: await answer.text() });
    } catch (error) { return classifyProbe({ error }); }
  };
  let active = await openTunnel('Cloudflare');
  const spare = await openTunnel('Serveo');
  const events = [];
  const dog = createTunnelWatchdog({
    probe,
    restart: async () => {                       // «сервис тот же» — но он снова поднялся с 530
      await active.ready.close();
      active = await openTunnel('Cloudflare', 'ok'); dog.setTarget({ service: 'Cloudflare', url: active.url }); return true;
    },
    switchService: async () => { active = spare; dog.setTarget({ service: 'Serveo', url: spare.url }); return { service: 'Serveo' }; },
    onEvent: event => events.push(event),
  }, { intervalMs: 40, graceMs: 120, definitiveThreshold: 2, failThreshold: 2, retryDelayMs: 10, slowIntervalMs: 80 });

  dog.setTarget({ service: 'Cloudflare', url: active.url });
  dog.start(); t.after(() => dog.stop());
  const until = async (condition, ms = 4000) => { const end = Date.now() + ms; while (Date.now() < end) { if (condition()) return true; await new Promise(r => setTimeout(r, 20)); } return false; };

  const relayStartedBefore = relay.started;
  await new Promise(r => setTimeout(r, 150));
  assert.equal(dog.state, 'ok');

  // 1) Cloudflare отвечает 530/1033 при живом процессе
  const first = active; first.mode = '530';
  assert.ok(await until(() => dog.snapshot().previousUrl === first.url && dog.state === 'ok'), `не восстановилось: ${JSON.stringify(dog.snapshot())}`);
  assert.equal(dog.snapshot().reason, 'restarted');
  assert.notEqual(dog.snapshot().url, first.url);
  assert.ok(events.some(event => event.type === 'url-changed'));

  // 2) Теперь сервис отваливается совсем, а перезапуск «не помогает» — идёт смена на Serveo
  const second = active; second.mode = 'dead';
  dog.stop(); // перезапуски дальше будут «битыми»
  const broken = createTunnelWatchdog({
    probe,
    restart: async () => true,
    switchService: async () => { active = spare; broken.setTarget({ service: 'Serveo', url: spare.url }); return { service: 'Serveo' }; },
    onEvent: event => events.push(event),
  }, { intervalMs: 40, graceMs: 80, failThreshold: 2, definitiveThreshold: 2, retryDelayMs: 10 });
  broken.setTarget({ service: 'Cloudflare', url: second.url });
  broken.start(); t.after(() => broken.stop());
  assert.ok(await until(() => broken.snapshot().service === 'Serveo' && broken.state === 'ok'), `смена не случилась: ${JSON.stringify(broken.snapshot())}`);
  assert.equal(broken.snapshot().reason, 'switched');

  // Эфир за всё это время: тот же поток, отвечал всё время, не перезапускался
  assert.equal(relay.started, relayStartedBefore);
  assert.ok(relay.pings >= 2, `запросов к потоку ${relay.pings}`);
  const direct = await fetch(`http://127.0.0.1:${stream.port}/stream/ping`);
  assert.equal(await direct.text(), 'vrcast');
});

// ── Обновление cloudflared (чистая логика) ───────────────────────────────────
test('cloudflared: разбор и сравнение версий', () => {
  assert.deepEqual(parseVersion('cloudflared version 2025.9.1 (built 2025-09-30)'), [2025, 9, 1]);
  assert.equal(isNewer('2025.10.0', '2025.9.1'), true);
  assert.equal(isNewer('2025.9.1', '2025.9.1'), false);
  assert.equal(isNewer('2024.12.2', '2025.1.0'), false);
  assert.equal(isNewer('мусор', '2025.1.0'), false);
});

function updaterFiles(initial) {
  const files = new Map(Object.entries(initial));
  const fs = {
    exists: p => files.has(p), size: p => files.get(p).size,
    rename: (a, b) => { files.set(b, files.get(a)); files.delete(a); }, remove: p => files.delete(p), chmod() {},
  };
  return { files, fs };
}
const redirect = tag => async () => ({ status: 302, headers: { get: () => `/cloudflare/cloudflared/releases/tag/${tag}` } });

test('cloudflared: новая версия скачивается, проверяется и подменяет старую', async () => {
  const { files, fs } = updaterFiles({ '/t/cf': { size: 40e6, version: '2024.1.0' } });
  const result = await updateCloudflared({
    path: '/t/cf', url: 'u', fs, fetchImpl: redirect('2025.9.1'),
    run: async path => ({ status: 0, stdout: `cloudflared version ${files.get(path).version}` }),
    download: async (url, file) => { files.set(file, { size: 41e6, version: '2025.9.1' }); },
  });
  assert.deepEqual([result.updated, result.from, result.to], [true, '2024.1.0', '2025.9.1']);
  assert.equal(files.get('/t/cf').version, '2025.9.1');
  assert.equal(files.has('/t/cf.new'), false);
});

test('cloudflared: уже свежий, усечённый или неисправный файл — старый остаётся', async () => {
  const run = files => async path => ({ status: 0, stdout: `cloudflared version ${files.get(path).version}` });
  let a = updaterFiles({ '/t/cf': { size: 40e6, version: '2025.9.1' } });
  let r = await updateCloudflared({ path: '/t/cf', url: 'u', fs: a.fs, fetchImpl: redirect('2025.9.1'), run: run(a.files), download: async () => { throw new Error('не должен качать'); } });
  assert.equal(r.updated, false);
  a = updaterFiles({ '/t/cf': { size: 40e6, version: '2024.1.0' } });
  await assert.rejects(updateCloudflared({ path: '/t/cf', url: 'u', fs: a.fs, fetchImpl: redirect('2025.9.1'), run: run(a.files),
    download: async (u, f) => a.files.set(f, { size: 1000, version: '2025.9.1' }) }), /слишком мал/);
  assert.equal(a.files.get('/t/cf').version, '2024.1.0'); assert.equal(a.files.has('/t/cf.new'), false);
  a = updaterFiles({ '/t/cf': { size: 40e6, version: '2024.1.0' } });
  await assert.rejects(updateCloudflared({ path: '/t/cf', url: 'u', fs: a.fs, fetchImpl: redirect('2025.9.1'),
    run: async path => path.endsWith('.new') ? { status: 1, stdout: '' } : { status: 0, stdout: 'cloudflared version 2024.1.0' },
    download: async (u, f) => a.files.set(f, { size: 41e6, version: '2025.9.1' }) }), /не запускается/);
  assert.equal(a.files.get('/t/cf').version, '2024.1.0');
  // GitHub не назвал версию
  await assert.rejects(updateCloudflared({ path: '/t/cf', url: 'u', fs: a.fs, run: run(a.files), download: async () => {},
    fetchImpl: async () => ({ status: 200, headers: { get: () => '' } }) }), /не назвал версию/);
});
