// Обновление cloudflared наравне с yt-dlp. Скачанный один раз бинарь стареет:
// Cloudflare перестаёт принимать подключения от старых версий, и «быстрая ссылка»
// тихо ломается. Версию узнаём без API GitHub (у него лимит 60 запросов в час):
// адрес /releases/latest отвечает редиректом на /releases/tag/<версия>.
// Всё внешнее приходит параметрами — модуль проверяется без сети.

const VERSION = /(\d{4})\.(\d{1,2})\.(\d+)/;

export const parseVersion = text => {
  const match = VERSION.exec(String(text || ''));
  return match ? match.slice(1).map(Number) : null;
};

// true, если latest строго новее current. Не поняли версию — не обновляем.
export function isNewer(latest, current) {
  const a = parseVersion(latest), b = parseVersion(current);
  if (!a || !b) return false;
  for (let i = 0; i < 3; i++) if (a[i] !== b[i]) return a[i] > b[i];
  return false;
}

export async function latestTag(fetchImpl = fetch) {
  const response = await fetchImpl('https://github.com/cloudflare/cloudflared/releases/latest',
    { redirect: 'manual', headers: { 'User-Agent': 'VRCast-Bridge' }, signal: AbortSignal.timeout(15000) });
  const tag = /\/releases\/tag\/([^/?#]+)/.exec(response.headers.get('location') || '')?.[1] || '';
  if (!parseVersion(tag)) throw new Error(`GitHub не назвал версию (ответ ${response.status})`);
  return tag;
}

// deps: { path, url, run(cmd, args) -> {status, stdout, stderr}, download(url, file), fs: { exists, size, rename, remove, chmod },
//         fetchImpl?, log? }
// Возвращает { updated, from, to } или { updated:false, reason }.
export async function updateCloudflared(deps) {
  const { path, url, run, download, fs, log = () => {}, minBytes = 5 * 1024 * 1024 } = deps;
  if (!fs.exists(path)) return { updated: false, reason: 'бинаря нет — его докачает ensureTools' };
  const current = parseVersion((await run(path, ['--version'])).stdout);
  const tag = await latestTag(deps.fetchImpl);
  if (!current) return { updated: false, reason: 'не удалось узнать текущую версию' };
  const from = current.join('.');
  if (!isNewer(tag, from)) return { updated: false, reason: 'уже последняя', from, to: tag };
  const fresh = `${path}.new`, old = `${path}.old`;
  fs.remove(fresh);
  try {
    await download(url, fresh);
    // Не усечённый ли файл и запускается ли он: сломанный бинарь хуже старого.
    if (fs.size(fresh) < minBytes) throw new Error('файл слишком мал');
    fs.chmod?.(fresh);
    const check = await run(fresh, ['--version']);
    if (check.status !== 0 || !isNewer(check.stdout, from)) throw new Error('скачанный файл не запускается или не новее');
    // Запущенный exe в Windows нельзя перезаписать, но можно переименовать;
    // в Linux подмена файла запущенному процессу не мешает.
    fs.remove(old);
    fs.rename(path, old);
    try { fs.rename(fresh, path); }
    catch (error) { fs.rename(old, path); throw error; }
    fs.remove(old);
    log(`cloudflared обновлён: ${from} → ${tag}`);
    return { updated: true, from, to: tag };
  } catch (error) {
    fs.remove(fresh);
    throw error;
  }
}
