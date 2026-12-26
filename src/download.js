import { createHash } from 'node:crypto';
import { createReadStream, createWriteStream } from 'node:fs';
import { readFile, rm, stat, writeFile } from 'node:fs/promises';
import { pipeline } from 'node:stream/promises';
import { setTimeout as wait } from 'node:timers/promises';

// Не запускаем скачанный инструмент, пока он не совпадает с опубликованным
// SHA-256 именно этого файла. latest в пути FFmpeg — имя тега, а не указатель.
export async function githubToolAsset(url, request = fetch) {
  const parsed = new URL(url);
  const parts = parsed.pathname.match(/^\/([\w.-]+\/[\w.-]+)\/releases\/(latest\/download|download\/[\w.-]+)\/([\w.-]+)$/);
  if (parsed.origin !== 'https://github.com' || !parts) throw new Error('Неизвестный адрес компонента');
  const [, repo, path, name] = parts;
  const release = path === 'latest/download' ? 'latest' : 'tags/' + path.slice(9);
  const response = await request('https://api.github.com/repos/' + repo + '/releases/' + release, {
    headers: { 'User-Agent': 'VRCast-Bridge' }, signal: AbortSignal.timeout(20000),
  });
  if (!response.ok) throw new Error('GitHub не отдал контрольную сумму (' + response.status + ')');
  const asset = (await response.json()).assets?.find(item => item.name === name);
  if (!/^sha256:[0-9a-f]{64}$/i.test(asset?.digest || '') ||
      !asset.browser_download_url?.startsWith('https://github.com/' + repo + '/releases/download/')) {
    throw new Error('Не удалось проверить источник и контрольную сумму ' + name);
  }
  return { url: asset.browser_download_url, digest: asset.digest };
}

export async function verifyDigest(path, digest) {
  if (!digest) return;
  if (!/^sha256:[0-9a-f]{64}$/i.test(digest)) throw new Error('Неизвестный формат контрольной суммы');
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  if (hash.digest('hex') !== digest.slice(7).toLowerCase()) throw new Error('Контрольная сумма файла не совпадает');
}

// Для плавающего URL продолжать можно только ту же версию файла. В метаданных
// храним хеш исходной ссылки, а не адрес перенаправления с временной подписью.
export async function downloadWithResume(url, target, progress, { attempts = 4, delay = 1500, digest, onRetry } = {}) {
  const key = createHash('sha256').update(url).digest('hex');
  const meta = target + '.meta';
  for (let attempt = 1; ; attempt++) {
    let offset = 0, total = 0, tag = '';
    try {
      const saved = JSON.parse(await readFile(meta, 'utf8'));
      const { size } = await stat(target);
      if (saved.key === key && /^"[^"\r\n]+"$/.test(saved.tag) && size > 0 && size < saved.total) {
        offset = size; total = saved.total; tag = saved.tag;
      }
    } catch { /* первая попытка или устаревшие метаданные */ }
    const headers = { 'User-Agent': 'VRCast-Bridge', 'Accept-Encoding': 'identity' };
    if (offset) {
      headers.Range = 'bytes=' + offset + '-';
      headers['If-Range'] = tag;
    }
    let response;
    try {
      response = await fetch(url, { headers, signal: AbortSignal.timeout(600000) });
      const length = Number(response.headers.get('content-length')) || 0;
      const etag = response.headers.get('etag');
      if (response.status === 206) {
        const range = response.headers.get('content-range');
        if (!offset || etag !== tag || range !== 'bytes ' + offset + '-' + (total - 1) + '/' + total ||
            (length && length !== total - offset)) {
          await rm(meta, { force: true });
          throw new Error('Сервер вернул другую версию файла или неверный диапазон');
        }
      } else if (response.status === 200) {
        offset = 0;
        total = length;
        // Обнулить старый файл до записи новой метки, в том числе при аварийном выходе.
        await rm(meta, { force: true });
        await writeFile(target, '');
        if (total && /^"[^"\r\n]+"$/.test(etag)) await writeFile(meta, JSON.stringify({ key, total, tag: etag }));
      } else {
        if (response.status === 416) await rm(meta, { force: true });
        throw new Error('Сервер ответил ' + response.status);
      }
      if (!response.body || !/^identity$/i.test(response.headers.get('content-encoding') || 'identity')) {
        await rm(meta, { force: true });
        throw new Error('Неподдерживаемый ответ при скачивании');
      }
      let received = offset, previous = -1;
      await pipeline(response.body, async function* (chunks) {
        for await (const chunk of chunks) {
          received += chunk.length;
          if (total && received > total) throw new Error('Размер файла больше ожидаемого');
          yield chunk;
          const percent = total ? Math.round(received / total * 100) : 0;
          if (percent !== previous) { previous = percent; progress?.(received, total); }
        }
      }, createWriteStream(target, { flags: offset ? 'a' : 'w' }));
      if (!received || (total && received !== total)) throw new Error('Файл скачался не полностью');
      await rm(meta, { force: true });
      await verifyDigest(target, digest);
      return;
    } catch (error) {
      await response?.body?.cancel().catch(() => {});
      if (attempt >= attempts) throw error;
      onRetry?.(attempt, error);
      await wait(delay * attempt);
    }
  }
}
