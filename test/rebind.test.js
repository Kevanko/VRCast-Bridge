import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// Раздел «Телефон» сам включает доступ по сети. Раньше это переоткрывало
// слушатель с принудительным обрывом всех соединений, и запросы, которые окно
// слало следом (lan-info, pair/pin, поток energy), падали с ERR_CONNECTION_*.
const port = Number(process.env.VRCAST_TEST_PORT || 38717) + 700;

const agent = new http.Agent({ keepAlive: true, maxSockets: 8 });
const request = (method, path, body) => new Promise((resolve, reject) => {
  const req = http.request({ host: '127.0.0.1', port, method, path, agent, headers: body ? { 'Content-Type': 'application/json' } : {} }, res => {
    let text = '';
    res.on('data', chunk => { text += chunk; });
    res.on('end', () => resolve({ status: res.statusCode, text }));
    res.on('error', reject);
  });
  req.on('error', reject);
  req.setTimeout(4000, () => req.destroy(new Error('таймаут запроса')));
  req.end(body ? JSON.stringify(body) : undefined);
});
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

test('включение доступа по сети не обрывает запросы и потоки, идущие в этот момент', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'vrcast-rebind-'));
  const server = spawn(process.execPath, ['src/server.js'], {
    cwd: new URL('..', import.meta.url), stdio: 'ignore', windowsHide: true,
    env: { ...process.env, VRCAST_PORT: String(port), LOCALAPPDATA: dir, XDG_DATA_HOME: dir },
  });
  let stream = null;
  try {
    for (let i = 0; i < 60; i++) { if (await request('GET', '/api/status?logs=0').then(r => r.status === 200, () => false)) break; await sleep(150); }

    // Долгоживущий поток, как /api/energy у открытого окна.
    let streamBroken = null;
    await new Promise((resolve, reject) => {
      stream = http.get({ host: '127.0.0.1', port, path: '/api/energy' }, res => {
        res.on('data', () => {}); res.on('aborted', () => { streamBroken = 'aborted'; }); res.on('close', () => { streamBroken ??= 'closed'; });
        resolve();
      }).on('error', error => { streamBroken = error.message; reject(error); });
    });

    const failures = []; const t0 = Date.now();
    for (let round = 0; round < 6; round++) {
      const enable = round % 2 === 0;
      assert.equal((await request('POST', '/api/config', { lanAccess: enable })).status, 200);
      // Запросы, которые окно шлёт сразу после ответа: пока сервер меняет адрес прослушивания.
      const burst = [];
      for (let delay = 0; delay <= 240; delay += 20) {
        burst.push(sleep(delay).then(() => Promise.all([request('GET', '/api/lan-info'), request('GET', '/api/pair/pin')]))
          .then(results => results.forEach(r => { if (r.status !== 200) failures.push(`HTTP ${r.status}`); }), error => failures.push(`раунд ${round} +${Date.now() - t0}мс: ${error.message}`)));
      }
      await Promise.all(burst);
    }
    assert.deepEqual(failures, [], 'запросы во время смены адреса не обрываются');
    assert.equal(streamBroken, null, `поток energy не должен закрываться (${streamBroken})`);
  } finally {
    stream?.destroy();
    agent.destroy();
    server.kill();
    await sleep(300);
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});
