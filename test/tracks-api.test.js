import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const port = Number(process.env.VRCAST_TEST_PORT || 38717) + 600;
const hasFfmpeg = spawnSync('ffmpeg', ['-version']).status === 0;
const api = (path, body) => fetch(`http://127.0.0.1:${port}${path}`, body === undefined ? undefined
  : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });

test('дорожки элемента очереди: чтение, выбор, автопоиск субтитров', { skip: !hasFfmpeg && 'нет ffmpeg', timeout: 90000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'vrcast-tracks-'));
  const media = join(dir, 'Фильм.mkv');
  await writeFile(join(dir, 'Фильм.en.srt'), '1\n00:00:00,000 --> 00:00:01,000\nHi\n');
  await writeFile(join(dir, 'Фильм.ru.srt'), '1\n00:00:00,000 --> 00:00:01,000\nПривет\n');
  const made = spawnSync('ffmpeg', ['-v', 'error', '-y', '-f', 'lavfi', '-i', 'color=c=black:s=160x90:r=10:d=2', '-f', 'lavfi', '-i', 'sine=frequency=440:duration=2',
    '-f', 'lavfi', '-i', 'sine=frequency=880:duration=2', '-i', join(dir, 'Фильм.en.srt'), '-map', '0:v', '-map', '1:a', '-map', '2:a', '-map', '3',
    '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac', '-c:s', 'srt', '-metadata:s:a:1', 'language=rus', media]);
  assert.equal(made.status, 0, String(made.stderr));
  const server = spawn(process.execPath, ['src/server.js'], { cwd: new URL('..', import.meta.url), windowsHide: true, stdio: 'ignore',
    env: { ...process.env, VRCAST_PORT: String(port), LOCALAPPDATA: dir, XDG_DATA_HOME: dir } });
  try {
    for (let i = 0; i < 80; i++) { if (await api('/api/status?logs=0').then(r => r.ok, () => false)) break; await new Promise(r => setTimeout(r, 150)); }
    const added = await (await api('/api/queue/local', { paths: [media] })).json();
    const item = added.added[0];
    assert.deepEqual(item.subtitle, { kind: 'external', path: join(dir, 'Фильм.ru.srt') }, 'русский файл выбран автоматически');

    const info = await (await api(`/api/queue/${item.id}/tracks`)).json();
    assert.equal(info.audio.length, 2);
    assert.equal(info.audio[1].lang, 'rus');
    assert.equal(info.subtitles.length, 1);
    assert.equal(info.subtitles[0].bitmap, false);
    assert.deepEqual(info.external.map(e => e.name), ['Фильм.ru.srt', 'Фильм.en.srt']);

    const set = await api(`/api/queue/${item.id}/tracks`, { audioTrack: 1, subtitle: { kind: 'embedded', index: 0 }, subStyle: 'large' });
    assert.equal(set.status, 200);
    const after = await set.json();
    assert.equal(after.audioTrack, 1);
    assert.deepEqual(after.subtitle, { kind: 'embedded', index: 0 });
    assert.equal(after.subStyle, 'large');
    const state = await (await api('/api/status?logs=0')).json();
    assert.equal(state.queue[0].audioTrack, 1, 'выбор виден в состоянии очереди');

    assert.equal((await api(`/api/queue/${item.id}/tracks`, { audioTrack: 5 })).status, 400, 'несуществующая дорожка отклоняется');
    assert.equal((await api(`/api/queue/${item.id}/tracks`, { subtitle: { kind: 'external', path: media } })).status, 400, 'не субтитры — отказ');
    const off = await (await api(`/api/queue/${item.id}/tracks`, { subtitle: null, audioTrack: 0 })).json();
    assert.equal(off.subtitle, null);
    assert.equal(off.audioTrack, 0);
    assert.equal((await api('/api/queue/нет-такого/tracks')).status, 404);
  } finally {
    server.kill();
    await new Promise(r => setTimeout(r, 400));
    await rm(dir, { recursive: true, force: true }).catch(() => {});
  }
});
