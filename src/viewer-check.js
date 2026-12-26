// Проверка ссылки «глазами зрителя»: открывается ли плейлист, что внутри потока
// (кодек, профиль, звук) и подходит ли ссылка для Quest/ExoPlayer и VRChat.
// Всё сетевое и процессное внедряется снаружи, поэтому модуль проверяется на моках.
import { execFile } from 'node:child_process';

// Домены из списка доверенных ссылок VRChat (видеоплееры, без «Allow Untrusted URLs»).
// Список VRChat меняется, поэтому ниже подсказка в любом случае, а не запрет.
export const VRCHAT_TRUSTED_HOSTS = ['youtube.com', 'youtu.be', 'twitch.tv', 'vimeo.com', 'soundcloud.com',
  'vrcdn.live', 'vrcdn.video', 'vrcdn.cloud', 'bilibili.com', 'nicovideo.jp', 'tiktok.com', 'twitter.com', 'x.com'];

export function isTrustedHost(host) {
  const h = String(host || '').toLowerCase();
  return VRCHAT_TRUSTED_HOSTS.some(t => h === t || h.endsWith(`.${t}`));
}

const check = (id, ok, message, fix = '', level = 'error') => ({ id, ok, level, message, fix });

// Разбор ответа ffprobe (-show_streams -of json) в проверки для Quest/ExoPlayer.
export function judgeStreams(probe) {
  const streams = Array.isArray(probe?.streams) ? probe.streams : [];
  const video = streams.find(s => s.codec_type === 'video');
  const audio = streams.find(s => s.codec_type === 'audio');
  const out = [];
  if (!video) out.push(check('video-codec', false, 'В потоке нет видео.', 'Нажмите «Показать в VRChat» и проверьте снова.'));
  else {
    const profile = String(video.profile || '');
    const okCodec = video.codec_name === 'h264' && /^(High|Main|Constrained Baseline|Baseline)$/i.test(profile || 'Main');
    out.push(check('video-codec', okCodec,
      okCodec ? `Видео: H.264 ${profile}`.trim() : `Видео: ${video.codec_name}${profile ? ` ${profile}` : ''} — Quest такое может не играть.`,
      okCodec ? '' : 'Нужен H.264 профиля High или Main. В настройках кодировщика выберите H.264.'));
    const bits = Number(video.bits_per_raw_sample) || (/10|12/.test(String(video.pix_fmt || '')) ? 10 : 8);
    const okPix = video.pix_fmt === 'yuv420p' && bits === 8;
    out.push(check('pix-fmt', okPix, okPix ? 'Формат кадра yuv420p, 8 бит' : `Формат кадра ${video.pix_fmt || '?'} (${bits} бит) — ExoPlayer на Quest его не потянет.`,
      okPix ? '' : 'Нужен yuv420p, 8 бит (не 10-бит и не 4:4:4).'));
  }
  if (!audio) out.push(check('audio', false, 'В потоке нет звука.', 'Включите источник звука в разделе «Что показывать».', 'warn'));
  else {
    const ch = Number(audio.channels) || 2;
    const ok = audio.codec_name === 'aac' && ch <= 6;
    out.push(check('audio', ok, ok ? `Звук: AAC, каналов ${ch}` : `Звук: ${audio.codec_name}, каналов ${ch} — нужен AAC не больше 5.1.`,
      ok ? '' : 'Перекодируйте звук в AAC, 2 канала (или не больше 5.1).'));
  }
  return out;
}

// Реальный ffprobe потока. run внедряется для тестов.
export function probeStream(url, { ffprobe = 'ffprobe', timeoutMs = 20000, run = execFile } = {}) {
  return new Promise((resolve, reject) => {
    run(ffprobe, ['-v', 'error', '-rw_timeout', '15000000', '-show_streams', '-of', 'json', url],
      { timeout: timeoutMs, windowsHide: true, maxBuffer: 4 * 1024 * 1024 }, (error, stdout) => {
        if (error) return reject(error);
        try { resolve(JSON.parse(String(stdout))); } catch (e) { reject(e); }
      });
  });
}

// opts: { hlsUrl, publicBase, external(base,path), fetchImpl, probe(url), mainUrl, questUrl }
export async function checkLink(opts = {}) {
  const { hlsUrl, publicBase = '', external, fetchImpl = fetch, probe = probeStream, mainUrl = '', questUrl = '' } = opts;
  const checks = [];
  let playlistOk = false;
  if (!hlsUrl) {
    checks.push(check('reachable', false, 'Нет ссылки на поток.', 'Нажмите «Показать в VRChat» и дождитесь статуса «Готово».'));
  } else {
    try {
      const r = await fetchImpl(hlsUrl, { redirect: 'follow', signal: AbortSignal.timeout(9000), headers: { 'User-Agent': 'LibVLC/3.0 VRCast' } });
      const text = await r.text();
      playlistOk = r.ok && /#EXTM3U/.test(text);
      checks.push(check('reachable', playlistOk,
        playlistOk ? 'Плейлист отдаётся.' : r.ok ? 'По ссылке не плейлист, а другая страница.' : `Плейлист не отдаётся (ответ ${r.status}). Показ идёт?`,
        playlistOk ? '' : 'Нажмите «Показать в VRChat» и подождите несколько секунд после старта.'));
    } catch (error) {
      checks.push(check('reachable', false, `Ссылка не открывается: ${String(error.message || error).slice(0, 100)}`, 'Проверьте, что программа запущена и показ идёт.'));
    }
    if (publicBase && external) {
      let ext = false;
      try { ext = await external(publicBase, '/stream/live.m3u8'); } catch {}
      checks.push(check('external', Boolean(ext), ext ? 'Ссылка открывается снаружи (из других сетей).' : 'Снаружи ссылка не открылась.',
        ext ? '' : 'Подождите минуту и проверьте ещё раз; если не помогло — выберите другой сервис ссылки или свой сервер.'));
    }
    if (playlistOk) {
      try { checks.push(...judgeStreams(await probe(hlsUrl))); }
      catch (error) { checks.push(check('video-codec', false, `Не удалось разобрать поток: ${String(error.message || error).slice(0, 100)}`, 'Проверьте, что в плейлисте уже есть сегменты.')); }
    }
  }
  const https = /^https:\/\//i.test(questUrl || hlsUrl || '');
  checks.push(check('https', https, https ? 'Ссылка HTTPS — Quest её примет.' : 'Ссылка без HTTPS — Quest обычно не играет такое.',
    https ? '' : 'Для Quest нужна публичная ссылка (быстрая ссылка или свой сервер с HTTPS).', 'warn'));
  const hasQuest = /^https:\/\/.+\.m3u8/i.test(questUrl || '');
  const rtsp = /^rtsp/i.test(mainUrl);
  checks.push(check('quest-hls', hasQuest, hasQuest ? 'Есть HTTPS HLS-ссылка для Quest.'
    : rtsp ? 'Основная ссылка rtspt:// — Quest (ExoPlayer) её не понимает, HLS-ссылки для Quest сейчас нет.' : 'Отдельной HLS-ссылки для Quest нет.',
    hasQuest ? '' : 'Включите быструю ссылку (туннель): она даёт https://…/live.m3u8, подходящий для Quest.', 'warn'));
  let host = '';
  try { host = new URL(questUrl || publicBase || mainUrl || hlsUrl).hostname; } catch {}
  const trusted = Boolean(host) && isTrustedHost(host);
  checks.push(check('allowlist', trusted,
    trusted ? `Домен ${host} в списке доверенных VRChat.` : `Домен ${host || '—'} не в списке доверенных ссылок VRChat.`,
    trusted ? '' : 'В VRChat включите «Allow Untrusted URLs» (Настройки → Безопасность) — у зрителей тоже.', 'warn'));
  const ok = checks.every(c => c.ok || c.level !== 'error');
  return { ok, checks };
}
