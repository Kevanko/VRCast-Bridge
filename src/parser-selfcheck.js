// Самопроверка парсеров аниме-сайтов: форма ответов AnimeLib API и Kodik /ftor.
// Сайты меняют ответы без предупреждения, и «не добавляется серия» тогда
// выглядит как поломка программы. Проверка заранее говорит, что сломалось у сайта.

export const PROBE_ANIME = '246--bleach-anime';

export function validateVideoServers(data) {
  const list = data?.videoServers;
  if (!Array.isArray(list) || !list.length) throw new Error('AnimeLib: нет списка видеосерверов (videoServers)');
  if (!list.some(s => typeof s?.url === 'string' && /^https?:\/\//.test(s.url))) throw new Error('AnimeLib: у видеосерверов нет адреса url');
}

export function validateEpisodes(list) {
  if (!Array.isArray(list) || !list.length) throw new Error('AnimeLib: список серий пуст или изменил форму');
  const first = list[0];
  if (first?.id == null || first?.number == null) throw new Error('AnimeLib: у серии нет полей id/number');
}

export function validateEpisode(ep) {
  if (!Array.isArray(ep?.players)) throw new Error('AnimeLib: у серии нет списка плееров (players)');
}

export const kodikSrc = ep => (ep?.players || []).find(p => p.player === 'Kodik' && p.src)?.src || '';

const stamp = (ok, error = '', now = Date.now) => ({ ok, checkedAt: now(), error });

// deps: { api(path), resolveKodik(pageUrl) -> {url}, now }
// Kodik проверяем через настоящий путь разбора, поэтому ему нужна серия с
// плеером Kodik — берём её из AnimeLib.
export async function runSelfCheck(deps, { slug = PROBE_ANIME } = {}) {
  const now = deps.now || Date.now;
  const result = { kodik: { ok: null, checkedAt: now(), error: '' }, animelib: { ok: null, checkedAt: now(), error: '' } };
  let episodes = null;
  try {
    validateVideoServers(await deps.api('/constants?fields[]=videoServers'));
    episodes = await deps.api(`/episodes?anime_id=${encodeURIComponent(slug)}`);
    validateEpisodes(episodes);
    validateEpisode(await deps.api(`/episodes/${encodeURIComponent(episodes[0].id)}`));
    result.animelib = stamp(true, '', now);
  } catch (error) { result.animelib = stamp(false, String(error.message || error), now); }
  if (!result.animelib.ok) {
    result.kodik = { ok: null, checkedAt: now(), error: 'Не проверялось: AnimeLib не отдал серию с плеером Kodik.' };
    return result;
  }
  try {
    let src = '';
    for (const ep of episodes.slice(0, 3)) {
      src = kodikSrc(await deps.api(`/episodes/${encodeURIComponent(ep.id)}`));
      if (src) break;
    }
    if (!src) result.kodik = { ok: null, checkedAt: now(), error: 'Не проверялось: в тестовых сериях нет плеера Kodik.' };
    else {
      const { url } = await deps.resolveKodik(src);
      // Расшифровка с изменённым шифром даёт мусор вместо адреса.
      if (!/^https?:\/\/[\w.-]+\//.test(url || '')) throw new Error('Kodik: шифр ссылок /ftor изменился — расшифровка не даёт адрес потока');
      result.kodik = stamp(true, '', now);
    }
  } catch (error) { result.kodik = stamp(false, String(error.message || error), now); }
  return result;
}

// Короткое сообщение для окна.
export function parsersMessage(parsers) {
  if (!parsers) return 'Проверка аниме-сайтов ещё не выполнялась.';
  const bad = Object.entries(parsers).filter(([, v]) => v?.ok === false);
  if (!bad.length) return Object.values(parsers).some(v => v?.ok === null)
    ? 'Аниме-сайты: часть проверок не выполнена, остальное в порядке.' : 'Аниме-сайты отвечают как ожидалось.';
  const name = { kodik: 'Kodik', animelib: 'AnimeLib' };
  return `${bad.map(([k]) => name[k] || k).join(' и ')}: сайт изменил ответы, добавление серий может не работать до обновления программы. ${bad[0][1].error}`;
}
