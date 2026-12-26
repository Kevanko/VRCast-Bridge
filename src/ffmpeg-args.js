// Сборка аргументов ffmpeg. Здесь только чистые функции: получили параметры —
// вернули массив, ничего не читаем из настроек и не запускаем. Поэтому их
// можно проверять таблицей тестов без видеокарты и без сервера.

export const SUB_STYLES = ['small', 'normal', 'large'];
export const TEXT_SUB_CODECS = new Set(['subrip', 'srt', 'ass', 'ssa', 'webvtt', 'mov_text', 'text', 'microdvd', 'subviewer', 'sami', 'jacosub', 'realtext', 'stl', 'vplayer', 'ttml']);
export const EXTERNAL_SUB_EXTENSIONS = ['.srt', '.ass', '.ssa', '.vtt'];

// 33-битные часы MPEG-TS идут по кругу через 26 ч 30 мин. Берём оборот,
// ближайший к уже выданной метке (или к старту блока для нового источника).
export const TS_WRAP = 2 ** 33;
export function unwrapPts(ticks, referenceTicks) {
  return ticks + Math.round((referenceTicks - ticks) / TS_WRAP) * TS_WRAP;
}

// Если при открытии ролика на короткое время встала готовая заставка, нельзя
// заставлять плеер второй раз ждать тот же интервал по меткам. Переносим
// начало отсчёта вместе с первым кадром, иначе на следующем стыке дыра вернётся.
export function relayHandoff(clock, lastPts, fps, fromStandby, queued) {
  const next = lastPts + 1 / (fps || 30);
  const lag = clock - next;
  const jitter = queued && lastPts > 0 ? 0.08 : 0;
  if (fromStandby && lastPts > 0 && lag > jitter && lag <= 1) {
    return { target: next, shiftMs: Math.round(lag * 1000) };
  }
  return { target: Math.max(clock - jitter, next), shiftMs: 0 };
}

export function setptsExpression(speed) {
  const value = Math.max(0.5, Math.min(2, Number(speed) || 1));
  return `if(isnan(PREV_OUTPTS),PTS/${value},PREV_OUTPTS+(PTS-PREV_INPTS)/${value})`;
}

export function profileHeight(profile) {
  if (profile.quality === '1080p') return 1080;
  if (profile.quality === '480p') return 480;
  return 720;
}

export function frameWidth(height) {
  return Math.round(height * 16 / 9 / 2) * 2;
}

// ---------- кодировщик ----------

export function amfIdrArgs(keyframes, amfIdr) {
  return amfIdr ? ['-forced_idr', '1', '-header_spacing', String(keyframes)] : [];
}

// Через интернет поток должен быть ровным (CBR). Локально даём кодировщику
// дышать: пик ограничен полуторакратно.
export function rateControlArgs(rate, remote) {
  if (remote) return ['-rc', 'cbr', '-b:v', rate, '-maxrate', rate, '-bufsize', rate];
  const число = parseInt(rate, 10) || 3200;
  return ['-rc', 'vbr', '-b:v', rate, '-maxrate', `${Math.round(число * 1.5)}k`, '-bufsize', `${Math.round(число * 2)}k`];
}

// family: nvenc | amf | qsv | x264. Остальное — параметры из настроек.
export function producerEncodeArgs({ family, profile, rate, remote = false, amfIdr = false, lightMode = false, threads = 2, still = false }) {
  const keyframes = Math.max(8, Math.round(profile.fps * 0.5));
  const gop = ['-g', String(keyframes), '-keyint_min', String(keyframes)];
  // 4.1 не тянет 1080p60: потолок — ровно 1080p30. Для 1080p60 берём 4.2.
  const level = profileHeight(profile) > 720 && profile.fps > 30 ? '4.2' : '4.1';
  const proff = ['-profile:v', 'main', '-level:v', level];
  if (family === 'nvenc') return ['-c:v', 'h264_nvenc', '-preset', 'p3', '-tune', 'll',
    ...proff, ...rateControlArgs(rate, remote), '-rc-lookahead', '0', ...gop, '-bf', '0', '-pix_fmt', 'yuv420p'];
  if (family === 'amf') return ['-c:v', 'h264_amf', '-usage', 'lowlatency', '-quality', 'speed',
    ...proff, '-rc', 'cbr', '-b:v', rate, '-maxrate', rate, '-bufsize', rate, ...gop, ...amfIdrArgs(keyframes, amfIdr), '-bf', '0', '-pix_fmt', 'yuv420p'];
  if (family === 'qsv') return ['-c:v', 'h264_qsv', '-preset', 'veryfast',
    ...proff, '-b:v', rate, '-maxrate', rate, '-bufsize', rate, ...gop, '-bf', '0', '-async_depth', '1', '-pix_fmt', 'nv12'];
  return ['-c:v', 'libx264', '-preset', lightMode ? 'ultrafast' : 'veryfast', '-tune', 'zerolatency',
    // У стоп-кадра движения нет. Сохраняем профиль, FPS и интервал ключевых кадров.
    ...(still ? ['-x264-params', 'subme=0:me=dia:analyse=none'] : []),
    '-threads', String(still ? Math.min(threads, 2) : threads), ...proff, '-b:v', rate, '-maxrate', rate, '-bufsize', rate,
    ...gop, '-sc_threshold', '0', '-bf', '0', '-pix_fmt', 'yuv420p'];
}

// ---------- субтитры ----------

// Значение внутри filtergraph проходит два разбора: сначала опции фильтра
// (':' и '\' и "'"), затем самого графа (',' ';' '[' ']' и снова '\' и "'").
// Обратные косые путей Windows заменяем на прямые заранее.
export function escapeFilterValue(value) {
  const шаг1 = String(value).replace(/\\/g, '/').replace(/[\\':]/g, '\\$&');
  return шаг1.replace(/[\\',;[\]]/g, '\\$&');
}

// Размеры заданы в единицах 288-строчного холста libass (так рисуется srt):
// на 720p это примерно 35 / 45 / 60 пикселей.
const SUB_SIZES = { small: 14, normal: 18, large: 24 };

export function subtitleFont(platform, exists = () => false, env = {}) {
  if (platform === 'win32') {
    const dir = `${(env.WINDIR || env.SystemRoot || 'C:\\Windows').replace(/\\/g, '/')}/Fonts`;
    return { fontName: 'Arial', fontsDir: dir };
  }
  const dejavu = ['/usr/share/fonts/truetype/dejavu', '/usr/share/fonts/dejavu', '/usr/share/fonts/TTF'].find(dir => exists(`${dir}/DejaVuSans.ttf`));
  return { fontName: 'DejaVu Sans', fontsDir: dejavu || null };
}

export function subtitleForceStyle(subStyle, fontName) {
  const size = SUB_SIZES[subStyle] || SUB_SIZES.normal;
  return `FontName=${fontName},FontSize=${size},PrimaryColour=&H00FFFFFF,OutlineColour=&H00000000,BorderStyle=1,Outline=2,Shadow=0,MarginV=14`;
}

export function isBitmapSubtitle(subtitle) {
  return subtitle?.kind === 'embedded' && subtitle.bitmap === true;
}

// Фильтр хардсаба для текстовых субтитров. null — субтитры не нужны/нельзя.
// sourcePath — файл, из которого берём встроенную дорожку.
export function subtitlesFilter({ subtitle, subStyle, sourcePath, platform, fontName, fontsDir }) {
  if (!subtitle || isBitmapSubtitle(subtitle)) return null;
  let file, si = '';
  if (subtitle.kind === 'external') file = subtitle.path;
  else if (subtitle.kind === 'embedded') {
    if (!sourcePath || /^[a-z][a-z0-9+.-]*:\/\//i.test(sourcePath)) return null;
    file = sourcePath;
    si = `:si=${Math.max(0, Math.floor(Number(subtitle.index) || 0))}`;
  } else return null;
  const style = subtitleForceStyle(subStyle, fontName);
  const dir = fontsDir ? `:fontsdir=${escapeFilterValue(fontsDir)}` : '';
  return `subtitles=filename=${escapeFilterValue(file)}${si}${dir}:force_style=${escapeFilterValue(style)}`;
}

// ---------- очередь ----------

// params: media, timestampOffset, seekPosition, control, profile, speed, volume,
// encodeArgs (готовые аргументы кодировщика), hwaccel, inputQueue(размер), netInput,
// subtitle, subStyle, audioTrack, platform, fontName, fontsDir.
export function queueProducerArgs(p) {
  const { media, timestampOffset = 0, seekPosition = 0, control = null, profile, encodeArgs,
    hwaccel = [], inputQueue = () => [], netInput = [], subtitle = null, subStyle = 'normal',
    audioTrack = 0, platform = 'linux', fontName = 'DejaVu Sans', fontsDir = null } = p;
  const height = profileHeight(profile);
  const width = frameWidth(height);
  const args = ['-hide_banner', '-loglevel', 'warning', '-fflags', '+genpts'];
  const speed = Math.max(0.5, Math.min(2, Number(p.speed) || 1));
  const mediaVolume = Math.max(0, Math.min(4, Number(p.volume ?? 1) || 0));
  let inputIndex = 0, videoIndex = null, audioIndex = null, combined = false, sourcePath = null;

  const headerArgs = [];
  if (media.headers && typeof media.headers === 'object') {
    const lines = Object.entries(media.headers)
      .filter(([name, value]) => /^(referer|user-agent|cookie|origin)$/i.test(name) &&
        typeof value === 'string' && !/[\x00-\x1f\x7f]/.test(value))
      .map(([name, value]) => `${name}: ${value}`);
    if (lines.length) headerArgs.push('-headers', `${lines.join('\r\n')}\r\n`);
  }
  if (media.videoUrl && media.audioUrl && media.videoUrl !== media.audioUrl) {
    if (seekPosition > 0) args.push('-ss', seekPosition.toFixed(3));
    args.push(...headerArgs, ...inputQueue(1024), ...netInput, ...hwaccel, '-i', media.videoUrl);
    videoIndex = inputIndex++;
    if (seekPosition > 0) args.push('-ss', seekPosition.toFixed(3));
    args.push(...headerArgs, ...inputQueue(1024), ...netInput, '-i', media.audioUrl);
    audioIndex = inputIndex++;
  } else {
    const source = media.combinedUrl || media.videoUrl || media.audioUrl;
    if (seekPosition > 0) args.push('-ss', seekPosition.toFixed(3));
    args.push(...inputQueue(1024));
    if (!media.cached && /^https?:/i.test(source)) args.push(...headerArgs, ...netInput);
    if (media.live) args.push('-live_start_index', '-1');
    args.push(...hwaccel, '-i', source);
    if (media.hasVideo) videoIndex = inputIndex;
    if (media.hasAudio) audioIndex = inputIndex;
    combined = true; sourcePath = source;
    inputIndex++;
  }
  const realVideo = videoIndex !== null;
  const realAudio = audioIndex !== null;

  if (videoIndex === null) {
    args.push('-f', 'lavfi', '-i', `color=c=0x080611:s=${width}x${height}:r=${profile.fps}`);
    videoIndex = inputIndex++;
  }
  if (audioIndex === null) {
    args.push('-f', 'lavfi', '-i', 'anullsrc=channel_layout=stereo:sample_rate=48000');
    audioIndex = inputIndex++;
  }

  const videoControl = control ? `,zmq=bind_address=${String.raw`tcp\\\://127.0.0.1\\\:${control.videoPort}`}` : '';
  const audioControl = control ? `,azmq=bind_address=${String.raw`tcp\\\://127.0.0.1\\\:${control.audioPort}`}` : '';
  const pts = `'${setptsExpression(speed)}'`;
  // Выбор дорожки возможен только у файла с единым входом и настоящим звуком.
  const track = Math.max(0, Math.floor(Number(audioTrack) || 0));
  const audioSpec = combined && realAudio ? `${audioIndex}:a:${track}` : `${audioIndex}:a:0`;

  const scalePad = `scale=${width}:${height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad=${width}:${height}:(ow-iw)/2:(oh-ih)/2,setsar=1`;
  // По умолчанию после задержки больше 2 с realtime меняет точку отсчёта.
  // До перезапуска зависшего потока (8 с) обе дорожки должны иметь шанс
  // вернуться к исходному времени, иначе каждый такой сбой добавляет задержку.
  const pace = 'realtime=limit=8';
  const tail = `setpts@media_pts=${pts},${pace}${videoControl}`;
  const useSub = combined && realVideo && subtitle;
  const bitmap = useSub && isBitmapSubtitle(subtitle);
  let videoArgs;
  if (bitmap) {
    // Картиночные субтитры (PGS, VobSub): накладываем поверх уже готового кадра.
    const n = Math.max(0, Math.floor(Number(subtitle.index) || 0));
    const subCanvas = `scale=${width}:${height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,format=yuva420p,pad=${width}:${height}:(ow-iw)/2:(oh-ih)/2:color=black@0,setsar=1`;
    const graph = `[${videoIndex}:V:0]${scalePad}[v0];[${videoIndex}:s:${n}]${subCanvas}[s0];[v0][s0]overlay=0:0:eof_action=pass:repeatlast=1:format=auto,${tail}[vout]`;
    videoArgs = ['-filter_complex', graph, '-map', '[vout]'];
  } else {
    let chain = scalePad;
    if (useSub) {
      const filter = subtitlesFilter({ subtitle, subStyle, sourcePath, platform, fontName, fontsDir });
      // После -ss время кадров начинается с нуля, а субтитры привязаны к
      // исходному времени: возвращаем смещение на время фильтра.
      if (filter) chain += seekPosition > 0
        ? `,setpts=PTS+${seekPosition.toFixed(3)}/TB,${filter},setpts=PTS-STARTPTS`
        : `,${filter}`;
    }
    videoArgs = ['-map', `${videoIndex}:V:0`, '-vf', `${chain},${tail}`];
  }
  args.push(...videoArgs, '-map', audioSpec,
    '-sn', '-dn', '-map_chapters', '-1', '-map_metadata', '-1', '-shortest',
    '-af', `atempo@media_tempo=${speed},volume@media_volume=${mediaVolume.toFixed(2)},alimiter=limit=0.97:level=disabled,aresample=async=1000:first_pts=0,a${pace}${audioControl}`,
    '-r', String(profile.fps), '-fps_mode', 'cfr', ...encodeArgs, '-c:a', 'aac', '-b:a', '128k', '-ar', '48000', '-ac', '2',
    // У AAC первый пакет служит прогреву кодировщика и начинается на 1024
    // отсчёта раньше видео. В MPEG-TS эта задержка вставлялась на каждом стыке.
    ...(p.dropPriming ? ['-bsf:a', "noise=drop='eq(n,0)'"] : []),
    '-max_muxing_queue_size', '4096',
    '-output_ts_offset', timestampOffset.toFixed(3), '-mpegts_flags', 'resend_headers', '-muxdelay', '0', '-muxpreload', '0', '-flush_packets', '1', '-f', 'mpegts', 'pipe:1');
  return args;
}

// ---------- дорожки ----------

// Разбор ответа ffprobe (-show_streams) в списки дорожек. index дорожки —
// порядковый номер среди дорожек своего вида (то, что ffmpeg понимает как a:N, s:N).
export function parseTracks(streams = []) {
  const audio = [], subtitles = [];
  for (const stream of streams) {
    const tags = stream.tags || {};
    const common = { streamIndex: stream.index, lang: String(tags.language || tags.LANGUAGE || '').toLowerCase(), title: String(tags.title || tags.TITLE || ''),
      codec: String(stream.codec_name || ''), default: Boolean(stream.disposition?.default) };
    if (stream.codec_type === 'audio') audio.push({ index: audio.length, ...common });
    else if (stream.codec_type === 'subtitle') {
      subtitles.push({ index: subtitles.length, ...common, bitmap: !TEXT_SUB_CODECS.has(common.codec) });
    }
  }
  return { audio, subtitles };
}

const RUSSIAN = new Set(['ru', 'rus', 'russian', 'ru-ru', 'рус', 'русский']);

// Ищет файлы субтитров рядом с видео по списку имён каталога. Подходят
// «имя.ext» и «имя.язык.ext» (в том числе «имя.ru.forced.ext»). Первым идёт
// русский, затем без указания языка, затем остальные.
export function findSidecarSubtitles(videoName, dirEntries) {
  const dot = videoName.lastIndexOf('.');
  const base = (dot > 0 ? videoName.slice(0, dot) : videoName).toLowerCase();
  const found = [];
  for (const name of dirEntries) {
    const lower = name.toLowerCase();
    const ext = EXTERNAL_SUB_EXTENSIONS.find(item => lower.endsWith(item));
    if (!ext || !lower.startsWith(base)) continue;
    const rest = lower.slice(base.length, lower.length - ext.length);
    if (rest !== '' && !rest.startsWith('.')) continue;
    const parts = rest.split('.').filter(Boolean);
    const lang = parts.find(part => /^[a-zа-я]{2,3}(-[a-z]{2})?$|^russian$|^english$/i.test(part)) || '';
    found.push({ name, ext, lang, rank: (RUSSIAN.has(lang) ? 0 : lang === '' ? 1 : 2) * 10 + EXTERNAL_SUB_EXTENSIONS.indexOf(ext) });
  }
  return found.sort((a, b) => a.rank - b.rank || a.name.localeCompare(b.name));
}
