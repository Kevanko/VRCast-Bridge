import { test } from 'node:test';
import assert from 'node:assert/strict';
import { routeCandidates, nextRoute, probeRoutes, edgeArgs, retryCloudflareRoute } from '../src/routes.js';

// Выбор пути при отказах и восстановлении без изменения маршрутов Windows.
test('Доставка по системному маршруту и через адаптер', async t => {
  const slow = '192.0.2.1', fast = '192.0.2.2';
  const options = { auto: true, adapters: [{ address: slow }, { address: '198.18.0.1', vpn: true }, { address: fast }],
    health: new Map([[slow, { online: true, at: 5, rttMs: 100 }], [fast, { online: true, at: 5, rttMs: 20 }]]), now: 10 };
  const routes = routeCandidates(options);
  await t.test('TUN остаётся в системе, физические карты упорядочены по свежему отклику', () => {
    assert.deepEqual(routes, ['', fast, slow]);
    assert.deepEqual(routeCandidates({ ...options, now: 90000 }), ['', slow, fast]);
    assert.deepEqual(routeCandidates({ ...options, adapters: [] }), ['']);
    assert.equal(nextRoute(routes, 'gone'), '');
  });
  await t.test('явный выбор системы или карты не допускает переключения', async () => {
    for (const pinned of ['', slow]) {
      const manual = routeCandidates({ ...options, auto: false, pinned });
      assert.deepEqual(manual, [pinned]);
      let calls = 0;
      assert.deepEqual(await probeRoutes(manual, undefined, () => { calls++; return false; }), { ok: false, address: pinned });
      assert.equal(calls, 1);
    }
  });
  await t.test('после отказа пробуем один запасной путь и удерживаем рабочий', async () => {
    const calls = [];
    const probe = address => { calls.push(address); return address === fast; };
    const chosen = await probeRoutes(routes, undefined, probe);
    assert.deepEqual(chosen, { ok: true, address: fast });
    assert.deepEqual(await probeRoutes(routes, chosen.address, probe), chosen);
    assert.deepEqual(calls, ['', fast, fast]);
    assert.deepEqual(await probeRoutes(routes, '', () => false), { ok: false, address: slow });
    assert.equal(nextRoute(routes, slow), '');
  });
  await t.test('Cloudflare при отказе узла меняет путь один раз и только до готовности в авто', () => {
    const eof = 'ERR Unable to establish connection with Cloudflare edge error="TLS handshake with edge error: EOF"';
    const initial = { state: 'starting', bind: '' };
    const routes = ['', fast];
    assert.ok(retryCloudflareRoute(routes, initial, eof));
    assert.ok(retryCloudflareRoute(routes, initial, '', true));
    assert.equal(retryCloudflareRoute([''], initial, '', true), false);
    for (const reason of ['dial tcp: i/o timeout', 'TLS handshake timeout', 'read: connection reset by peer',
      'connectex: A connection attempt failed', 'wsarecv: An existing connection was forcibly closed by the remote host',
      'network is unreachable']) {
      assert.ok(retryCloudflareRoute(routes, initial, 'ERR Unable to establish connection with Cloudflare edge error="' + reason + '"'), reason);
    }
    for (const unrelated of ['ERR request quick tunnel: EOF', 'ERR Unable to establish connection with Cloudflare edge: x509: invalid certificate',
      'ERR Unable to establish connection with Cloudflare edge: denied\nERR request quick tunnel: i/o timeout']) {
      assert.equal(retryCloudflareRoute(routes, initial, unrelated), false);
    }
    assert.equal(retryCloudflareRoute([''], initial, eof), false);
    assert.equal(retryCloudflareRoute(routes, initial, 'ERR registration timed out'), false);
    const pending = { ...initial, state: 'verifying' };
    assert.equal(retryCloudflareRoute(routes, pending, eof), false);
    assert.equal(retryCloudflareRoute(routes, pending, '', true), true);
    assert.equal(retryCloudflareRoute(routes, { ...pending, проверена: true }, '', true), false);
    for (const change of [{ bind: fast }, { state: 'ready' }, { retriedRoute: true }]) {
      assert.equal(retryCloudflareRoute(routes, { ...initial, ...change }, eof), false);
      assert.equal(retryCloudflareRoute(routes, { ...initial, ...change }, '', true), false);
    }
  });
  await t.test('ошибка DNS не снимает привязку Cloudflare', () => {
    assert.deepEqual(edgeArgs(fast, []), ['--edge-bind-address', fast]);
    assert.deepEqual(edgeArgs('', []), []);
    assert.deepEqual(edgeArgs(fast, ['192.0.2.4:7844']), ['--edge-bind-address', fast, '--edge', '192.0.2.4:7844']);
  });
});
