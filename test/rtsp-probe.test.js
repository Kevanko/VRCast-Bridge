import test from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:net';
import { probeRtspResponse } from '../src/rtsp-probe.js';

// Регрессии RTSP: оборванный ответ не должен останавливать следующие проверки.
test('RTSP: доступность сервера и готовность канала', async t => {
  const host = '127.0.0.1';
  let reply;
  const server = createServer(socket => {
    socket.on('error', () => {});
    socket.once('data', data => reply(socket, data.toString()));
  });
  await new Promise((resolve, reject) => server.once('error', reject).listen(0, host, resolve));
  t.after(() => server.close());
  const probe = options => probeRtspResponse({ host, port: server.address().port, ...options });
  await t.test('EOF до конца заголовка сразу освобождает оба опроса', { timeout: 1500 }, async () => {
    reply = socket => socket.end('RTSP/1.0 200 OK\r\n');
    assert.deepEqual(await Promise.all([probe(), probe({ channel: 'live' })]), [false, false]);
  });
  await t.test('OPTIONS проходит, DESCRIBE 404 не обещает готовый эфир', async () => {
    reply = (socket, request) => socket.end(request.startsWith('OPTIONS ')
      ? 'RTSP/1.0 200 OK\r\n\r\n' : 'RTSP/1.0 404 Not Found\r\n\r\n');
    assert.equal(await probe(), true);
    assert.equal(await probe({ channel: 'live' }), false);
  });
  await t.test('выбранная карта использует разрешённый адрес и исходное имя в запросе', async () => {
    let received;
    reply = (socket, request) => {
      received = request;
      socket.write('RTSP/1.0 200 OK\r\n\r');
      setImmediate(() => socket.end('\n'));
    };
    assert.equal(await probe({ host: 'relay.invalid', localAddress: host, channel: 'cast', resolveAddress: async () => host }), true);
    assert.match(received, /^DESCRIBE rtsp:\/\/relay\.invalid:\d+\/cast RTSP\/1\.0\r\n/);
  });
  await t.test('ограничены ожидание DNS и размер неполного заголовка', { timeout: 1500 }, async () => {
    assert.equal(await probe({ localAddress: host, resolveAddress: () => new Promise(() => {}), timeoutMs: 50 }), false);
    reply = socket => socket.write('x'.repeat(17000));
    assert.equal(await probe(), false);
  });
});
