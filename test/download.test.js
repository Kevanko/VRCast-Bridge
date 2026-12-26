import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { downloadWithResume, githubToolAsset } from '../src/download.js';

const sha = data => createHash('sha256').update(data).digest('hex');
const digest = 'sha256:' + sha('abcdef');
const url = 'https://github.com/org/tool/releases/download/latest/tool.exe';

test('скачивание берёт SHA-256 конкретного файла, различая последний релиз и тег latest', async () => {
  const request = expected => async api => {
    assert.equal(api, 'https://api.github.com/repos/org/tool/releases/' + expected);
    return Response.json({ assets: [{ name: 'tool.exe', digest, browser_download_url: url }] });
  };
  assert.deepEqual(await githubToolAsset(url, request('tags/latest')), { url, digest });
  assert.deepEqual(await githubToolAsset(url.replace('download/latest', 'latest/download'), request('latest')), { url, digest });
  for (const bad of [undefined, 'sha256:wrong']) {
    await assert.rejects(githubToolAsset(url, async () => Response.json({
      assets: [{ name: 'tool.exe', digest: bad, browser_download_url: url }],
    })), /контрольную сумму/);
  }
  await assert.rejects(githubToolAsset(url.replace('github.com', 'invalid.example'), request('latest')), /адрес/);
});

async function fixture(t) {
  const dir = await mkdtemp(join(tmpdir(), 'vrcast-download-'));
  t.after(() => rm(dir, { force: true, recursive: true }));
  const file = join(dir, 'tool.part');
  await writeFile(file, 'abc');
  await writeFile(file + '.meta', JSON.stringify({ key: sha(url), total: 6, tag: '"v1"' }));
  return file;
}

test('докачка проверяет ETag, диапазон и хеш собранного файла', async t => {
  const file = await fixture(t);
  t.mock.method(globalThis, 'fetch', async (_, { headers }) => {
    assert.equal(headers.Range, 'bytes=3-');
    assert.equal(headers['If-Range'], '"v1"');
    return new Response('def', { status: 206, headers: { 'Content-Range': 'bytes 3-5/6', ETag: '"v1"' } });
  });
  const progress = [];
  await downloadWithResume(url, file, (...row) => progress.push(row), { digest, attempts: 1 });
  assert.equal(await readFile(file, 'utf8'), 'abcdef');
  assert.deepEqual(progress.at(-1), [6, 6]);
  await assert.rejects(readFile(file + '.meta'), { code: 'ENOENT' });
});

test('чужой диапазон сбрасывает докачку, новый ответ 200 заменяет файл целиком', async t => {
  const file = await fixture(t);
  let calls = 0;
  t.mock.method(globalThis, 'fetch', async (_, { headers }) => {
    if (++calls === 1) return new Response('xyz', { status: 206, headers: { 'Content-Range': 'bytes 3-5/6', ETag: '"v2"' } });
    assert.equal(headers.Range, undefined);
    return new Response('abcdef', { headers: { 'Content-Length': '6', ETag: '"v2"' } });
  });
  await downloadWithResume(url, file, null, { digest, attempts: 2, delay: 0 });
  assert.equal(calls, 2);
  assert.equal(await readFile(file, 'utf8'), 'abcdef');
});

test('ответ с неверным хешем не принимается даже при совпадении длины', async t => {
  const file = await fixture(t);
  t.mock.method(globalThis, 'fetch', async () => new Response('abcdeg', { headers: { 'Content-Length': '6', ETag: '"v3"' } }));
  await assert.rejects(downloadWithResume(url, file, null, { digest, attempts: 1 }), /не совпадает/);
  assert.equal(await readFile(file, 'utf8'), 'abcdeg');
});
