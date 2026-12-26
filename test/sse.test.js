import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { EventEmitter, once } from 'node:events';
import http from 'node:http';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { hashToken } from '../src/lan.js';
import { sendSse } from '../src/sse.js';

test('SSE coalesces updates while blocked and bounds the write buffer', () => {
  const writes = [];
  const res = Object.assign(new EventEmitter(), {
    writableLength: 0,
    write(text) {
      writes.push(text);
      return writes.length > 1;
    },
    destroy() {
      this.destroyed = true;
      this.emit('close');
    },
  });
  sendSse(res, 'initial');
  sendSse(res, 'outdated');
  sendSse(res, 'latest');
  sendSse(res, ': ping\n\n', { heartbeat: true });
  assert.deepEqual(writes, ['initial']);
  assert.equal(res.listenerCount('drain'), 1);
  res.emit('drain');
  assert.deepEqual(writes, ['initial', 'latest']);
  assert.equal(res.listenerCount('close'), 0);
  sendSse(res, 'a'.repeat(1024 * 1024 + 1));
  assert.equal(res.destroyed, true);
  assert.equal(writes.length, 2);
});

test('SSE revokes LAN access without a PIN and closes both endpoints at shutdown', { timeout: 15000 }, async t => {
  const dir = await mkdtemp(join(tmpdir(), 'vrcast-sse-'));
  let child;
  let stopped;
  t.after(async () => {
    child?.kill();
    await stopped;
    await rm(dir, { recursive: true, force: true, maxRetries: 5 });
  });
  const probe = http.createServer().listen(0, '127.0.0.1');
  await once(probe, 'listening');
  const port = probe.address().port;
  await new Promise(resolve => probe.close(resolve));
  const phones = Array.from({ length: 20 }, (_, index) => ({
    id: `phone-${index}`,
    name: `Phone ${index}`,
    hash: hashToken(`token-${index}`),
  }));
  await writeFile(join(dir, 'config.json'), JSON.stringify({ lanAccess: true, accessPin: '', pairedPhones: phones }));
  // Exercise the LAN request branch through loopback without exposing the test server.
  const preload = join(dir, 'lan.mjs');
  await writeFile(preload, `
    import http from 'node:http';
    const createServer = http.createServer;
    http.createServer = handler => {
      const server = createServer((req, res) => {
        if (req.headers['x-vrcast-token']) {
          Object.defineProperty(req.socket, 'remoteAddress', { value: '192.168.17.2' });
        }
        handler(req, res);
      });
      const listen = server.listen;
      server.listen = (port, host, ...args) => listen.call(server, port, '127.0.0.1', ...args);
      return server;
    };
  `);
  child = spawn(process.execPath, ['--import', pathToFileURL(preload).href, 'src/server.js'], {
    cwd: new URL('..', import.meta.url),
    env: { ...process.env, VRCAST_DATA_DIR: dir, VRCAST_PORT: String(port),
      VRCAST_NO_GPU: '1', VRCAST_NO_OPEN: '1', VRCAST_NO_TOOL_DOWNLOAD: '1' },
    stdio: ['ignore', 'ignore', 'inherit'],
    windowsHide: true,
  });
  stopped = once(child, 'exit');

  const base = `http://127.0.0.1:${port}`;
  const call = async (path, body) => {
    const response = await fetch(base + path, {
      signal: AbortSignal.timeout(2000),
      ...(body && { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) }),
    });
    assert.equal(response.status, 200);
    return response.json();
  };
  const watch = (path, token) => new Promise((resolve, reject) => {
    const request = http.get(base + path, { headers: token ? { 'X-VRCast-Token': token } : {} }, response => {
      const closed = new Promise(resolve => response.on('close', resolve));
      response.on('error', () => {});
      response.resume();
      if (response.statusCode !== 200) return reject(new Error(`HTTP ${response.statusCode} for ${path}`));
      resolve({ response, closed });
    });
    request.on('error', reject);
    request.setTimeout(6000, () => request.destroy(new Error(`SSE timeout for ${path}`)));
  });
  const waitForClose = stream => Promise.race([
    stream.closed,
    sleep(1500, null, { ref: false }).then(() => assert.fail('SSE should have closed')),
  ]);
  for (let attempts = 0; ; attempts++) {
    try { await call('/api/status?logs=0'); break; }
    catch (error) {
      if (attempts >= 50 || child.exitCode !== null) throw error;
      await sleep(100);
    }
  }

  const localEvents = await watch('/api/events');
  const energy = await watch('/api/energy');
  const evicted = await watch('/api/events', 'token-19');
  const removed = await watch('/api/events', 'token-0');
  const cleared = await watch('/api/events', 'token-1');
  const { pin } = await call('/api/pair/pin');
  await call('/api/pair', { code: pin });
  await waitForClose(evicted);
  assert.equal(removed.response.destroyed, false);
  await call('/api/pair/remove', { id: 'phone-0' });
  await waitForClose(removed);
  assert.equal(cleared.response.destroyed, false);
  await call('/api/pair/clear', {});
  await waitForClose(cleared);
  assert.equal(localEvents.response.destroyed, false);
  assert.equal(energy.response.destroyed, false);

  await call('/api/shutdown', {});
  assert.deepEqual(await Promise.race([
    stopped,
    sleep(3500, null, { ref: false }).then(() => assert.fail('Server should exit with both SSE clients connected')),
  ]), [0, null]);
  await Promise.all([waitForClose(localEvents), waitForClose(energy)]);
});
