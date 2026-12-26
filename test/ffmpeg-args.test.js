import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  escapeFilterValue, findSidecarSubtitles, parseTracks, producerEncodeArgs, queueProducerArgs, relayHandoff, setptsExpression, subtitleFont, subtitlesFilter, TS_WRAP, unwrapPts,
} from '../src/ffmpeg-args.js';

const rate = '3200k';
test('стык с задержанной заставкой не повторяет паузу в PTS и не переносит её на следующий трек', () => {
  for (const fps of [30, 60]) {
    const last = 9 - 1 / fps;
    const start = relayHandoff(9.6, last, fps, true, true);
    assert.deepEqual(start, { target: 9, shiftMs: 600 });
    const next = relayHandoff(19.6 - start.shiftMs / 1000, last + 10, fps, false, true);
    assert.equal(next.shiftMs, 0);
    assert.equal(Math.round(next.target * 90000), 19 * 90000);
    assert.equal(relayHandoff(9.6, last, fps, false, true).shiftMs, 0);
    assert.equal(relayHandoff(12, last, fps, true, true).shiftMs, 0);
    assert.equal(relayHandoff(8, last, fps, true, true).target, 9);
    assert.equal(relayHandoff(0.7, 0, fps, true, true).target, 0.7);
  }
});
const prof = (quality, fps) => ({ quality, fps });
const enc = (family, profile, extra = {}) => producerEncodeArgs({ family, profile, rate, ...extra });
const local = { combinedUrl: '/v/film.mkv', videoUrl: null, audioUrl: null, hasVideo: true, hasAudio: true };
const base = (over = {}) => {
  const profile = over.profile || prof('720p', 30);
  return { media: local, timestampOffset: 1.5, seekPosition: 0, profile, speed: 1, volume: 1, encodeArgs: enc('x264', profile), ...over };
};
const vf = args => args[args.indexOf('-vf') + 1];
const maps = args => args.flatMap((a, i) => (a === '-map' ? [args[i + 1]] : []));

test('метки аудио и видео не перескакивают назад при переполнении часов MPEG-TS', () => {
  assert.equal(unwrapPts(450, TS_WRAP - 1050), TS_WRAP + 450);
  assert.equal(unwrapPts(TS_WRAP - 1050, 450), -1050, 'ранний пакет по другую сторону границы');
  assert.equal(unwrapPts(630000, 2 * TS_WRAP + 628500), 2 * TS_WRAP + 630000);
  assert.equal(unwrapPts(4000, 4100), 4000, 'обычный разброс меток остаётся без изменений');
});

test('форматы кадра и частота: размеры в scale/pad и -r', () => {
  const cases = [['480p', 30, 854, 480], ['720p', 30, 1280, 720], ['720p', 60, 1280, 720], ['1080p', 30, 1920, 1080], ['1080p', 60, 1920, 1080]];
  for (const [q, fps, w, h] of cases) {
    const args = queueProducerArgs(base({ profile: prof(q, fps), encodeArgs: enc('x264', prof(q, fps)) }));
    assert.ok(vf(args).startsWith(`scale=${w}:${h}:`), `${q}: ${vf(args)}`);
    assert.ok(vf(args).includes(`pad=${w}:${h}:`));
    assert.equal(args[args.indexOf('-r') + 1], String(fps));
    assert.ok(args.includes('-fps_mode'));
  }
});

test('заголовки без управляющих символов, громкость по умолчанию и ограничение AMD', () => {
  const args = queueProducerArgs(base({ volume: undefined, media: { ...local, combinedUrl: 'https://example.test/a.mp4',
    headers: { Referer: 'https://example.test/', Origin: 'a\r\nb', Cookie: 'a\x00b', 'User-Agent': ['ignored'] } } }));
  assert.equal(args[args.indexOf('-headers') + 1], 'Referer: https://example.test/\r\n');
  assert.match(args[args.indexOf('-af') + 1], /media_volume=1\.00/);
  const amd = enc('amf', prof('1080p', 60), { remote: true });
  assert.equal(amd[amd.indexOf('-bufsize') + 1], rate);
});

test('без субтитров: прежняя схема, -sn, дорожка a:0, realtime в конце цепочки', () => {
  const args = queueProducerArgs(base());
  assert.deepEqual(maps(args), ['0:V:0', '0:a:0']);
  assert.ok(args.includes('-sn'));
  assert.ok(vf(args).endsWith(`setsar=1,setpts@media_pts='${setptsExpression(1)}',realtime=limit=8`));
  assert.ok(!vf(args).includes('subtitles'));
  assert.equal(args.at(-1), 'pipe:1');
  assert.equal(args[args.indexOf('-output_ts_offset') + 1], '1.500');
  assert.ok(args.join(' ').includes('arealtime=limit=8'));
});

test('пропускается только первый пакет AAC и только при поддержке фильтра', () => {
  const args = queueProducerArgs(base({ dropPriming: true }));
  assert.equal(args[args.indexOf('-bsf:a') + 1], "noise=drop='eq(n,0)'");
  assert.ok(!queueProducerArgs(base()).includes('-bsf:a'));
});

test('ZMQ-управление добавляется после realtime/arealtime', () => {
  const args = queueProducerArgs(base({ control: { videoPort: 5001, audioPort: 5002 } }));
  assert.ok(vf(args).endsWith(String.raw`realtime=limit=8,zmq=bind_address=tcp\\\://127.0.0.1\\\:5001`));
  assert.ok(args[args.indexOf('-af') + 1].endsWith(String.raw`arealtime=limit=8,azmq=bind_address=tcp\\\://127.0.0.1\\\:5002`));
});

test('перемотка, раздельные видео/звук, заголовки, живой поток, только звук', () => {
  let args = queueProducerArgs(base({ seekPosition: 12.3456 }));
  assert.deepEqual(args.slice(args.indexOf('-ss'), args.indexOf('-ss') + 2), ['-ss', '12.346']);
  args = queueProducerArgs(base({ media: { videoUrl: 'https://a/v', audioUrl: 'https://a/a', hasVideo: true, hasAudio: true, headers: { Referer: 'https://x', Foo: 'bar' } }, seekPosition: 5, netInput: ['-rw_timeout', '1'], audioTrack: 2 }));
  assert.equal(args.filter(a => a === '-ss').length, 2);
  assert.equal(args.filter(a => a === '-headers').length, 2);
  assert.ok(!args.join('\n').includes('Foo'));
  assert.deepEqual(maps(args), ['0:V:0', '1:a:0'], 'раздельные потоки: выбор дорожки не применяется');
  args = queueProducerArgs(base({ media: { combinedUrl: 'https://h/live.m3u8', live: true, hasVideo: true, hasAudio: true } }));
  assert.ok(args.includes('-live_start_index'));
  args = queueProducerArgs(base({ media: { combinedUrl: '/m/song.mp3', hasVideo: false, hasAudio: true } }));
  assert.ok(args.some(a => a.startsWith('color=c=0x080611:s=1280x720:r=30')));
  assert.deepEqual(maps(args), ['1:V:0', '0:a:0']);
  args = queueProducerArgs(base({ media: { combinedUrl: '/m/mute.mp4', hasVideo: true, hasAudio: false }, audioTrack: 3 }));
  assert.deepEqual(maps(args), ['0:V:0', '1:a:0']);
});

test('выбор аудиодорожки', () => {
  assert.deepEqual(maps(queueProducerArgs(base({ audioTrack: 0 }))), ['0:V:0', '0:a:0']);
  assert.deepEqual(maps(queueProducerArgs(base({ audioTrack: 2 }))), ['0:V:0', '0:a:2']);
  assert.deepEqual(maps(queueProducerArgs(base({ audioTrack: -4 }))), ['0:V:0', '0:a:0']);
});

test('кодировщики: NVENC / x264 / AMD / QSV, IDR и GOP', () => {
  const p30 = prof('720p', 30), p60 = prof('1080p', 60);
  const nv = enc('nvenc', p30);
  assert.ok(nv.includes('h264_nvenc') && nv.includes('-tune') && nv.includes('vbr') && !nv.includes('cbr'));
  assert.ok(enc('nvenc', p30, { remote: true }).includes('cbr'));
  assert.equal(nv[nv.indexOf('-g') + 1], '15');
  assert.equal(enc('nvenc', prof('720p', 60))[enc('nvenc', prof('720p', 60)).indexOf('-g') + 1], '30');
  assert.equal(nv[nv.indexOf('-level:v') + 1], '4.1');
  const hi = enc('nvenc', p60);
  assert.equal(hi[hi.indexOf('-level:v') + 1], '4.2');
  const amf = enc('amf', p30);
  assert.ok(amf.includes('h264_amf') && !amf.includes('-forced_idr'));
  const amfIdr = enc('amf', p30, { amfIdr: true });
  assert.deepEqual(amfIdr.slice(amfIdr.indexOf('-forced_idr'), amfIdr.indexOf('-forced_idr') + 4), ['-forced_idr', '1', '-header_spacing', '15']);
  const x = enc('x264', p30, { threads: 3 });
  assert.ok(x.includes('libx264') && x.includes('veryfast') && x.includes('-sc_threshold') && x.includes('-bf'));
  assert.equal(x[x.indexOf('-threads') + 1], '3');
  assert.ok(enc('x264', p30, { lightMode: true }).includes('ultrafast'));
  assert.ok(enc('qsv', p30).includes('h264_qsv'));
  assert.equal(x[x.indexOf('-keyint_min') + 1], x[x.indexOf('-g') + 1], 'GOP фиксирован');
  assert.equal(enc('x264', prof('480p', 30))[enc('x264', prof('480p', 30)).indexOf('-g') + 1], '15');
});

test('экранирование путей в фильтре', () => {
  // Один '\' на уровень опции плюс один на уровень графа.
  assert.equal(escapeFilterValue('C:\\Users\\Иван\\a b.srt'), 'C\\\\:/Users/Иван/a b.srt');
  assert.equal(escapeFilterValue("it's.srt"), "it\\\\\\'s.srt");
  assert.equal(escapeFilterValue('a,b;c[1].srt'), 'a\\,b\\;c\\[1\\].srt');
});

test('субтитры: внешний файл, встроенный (si), bitmap, пути', () => {
  const font = { platform: 'linux', fontName: 'DejaVu Sans', fontsDir: '/usr/share/fonts/truetype/dejavu' };
  let args = queueProducerArgs(base({ ...font, subtitle: { kind: 'external', path: '/s/Фильм 1: часть.ru.srt' }, subStyle: 'large' }));
  let f = vf(args);
  assert.ok(f.includes('subtitles=filename=/s/Фильм 1\\\\: часть.ru.srt'), f);
  assert.ok(f.includes('FontName=DejaVu Sans'));
  assert.ok(f.includes('FontSize=24') && f.includes('MarginV=14'));
  assert.ok(f.indexOf('pad=') < f.indexOf('subtitles=') && f.indexOf('subtitles=') < f.indexOf('setpts@media_pts') && f.indexOf('setpts@media_pts') < f.indexOf('realtime'));
  assert.ok(!f.includes('setpts=PTS+'), 'без перемотки сдвига времени нет');
  assert.ok(args.includes('-sn'), '-sn остаётся: субтитры вшиваются в кадр');

  args = queueProducerArgs(base({ ...font, platform: 'win32', fontName: 'Arial', fontsDir: 'C:/Windows/Fonts', subtitle: { kind: 'external', path: "C:\\Видео\\it's: фильм.srt" }, subStyle: 'small' }));
  f = vf(args);
  assert.ok(f.includes("subtitles=filename=C\\\\:/Видео/it\\\\\\'s\\\\: фильм.srt"), f);
  assert.ok(f.includes('fontsdir=C\\\\:/Windows/Fonts') && f.includes('FontName=Arial') && f.includes('FontSize=14'));

  args = queueProducerArgs(base({ ...font, subtitle: { kind: 'embedded', index: 2 }, seekPosition: 90 }));
  f = vf(args);
  assert.ok(f.includes(':si=2') && f.includes('filename=/v/film.mkv'));
  assert.ok(f.includes('setpts=PTS+90.000/TB,subtitles=') && f.includes(',setpts=PTS-STARTPTS,setpts@media_pts'), 'после перемотки время субтитров возвращается');

  args = queueProducerArgs(base({ ...font, subtitle: { kind: 'embedded', index: 1, bitmap: true }, subStyle: 'normal' }));
  const fc = args[args.indexOf('-filter_complex') + 1];
  assert.ok(!args.includes('-vf'));
  assert.ok(fc.includes('[0:s:1]scale=1280:720') && fc.includes('overlay=0:0') && fc.endsWith('[vout]'));
  assert.match(fc, /\[0:s:1\]scale=.*?force_original_aspect_ratio=decrease.*?format=yuva420p,pad=.*?color=black@0/);
  assert.ok(fc.indexOf('overlay') < fc.indexOf('setpts@media_pts') && fc.indexOf('setpts@media_pts') < fc.indexOf('realtime'));
  assert.deepEqual(maps(args), ['[vout]', '0:a:0']);

  // встроенные субтитры сетевого ролика не вшиваются (нет файла для фильтра)
  args = queueProducerArgs(base({ ...font, media: { combinedUrl: 'https://h/v.mp4', hasVideo: true, hasAudio: true }, subtitle: { kind: 'embedded', index: 0 } }));
  assert.ok(!vf(args).includes('subtitles'));
  // субтитры не применяются к раздельным потокам и аудио без видео
  args = queueProducerArgs(base({ ...font, media: { combinedUrl: '/m/a.mp3', hasVideo: false, hasAudio: true }, subtitle: { kind: 'external', path: '/s/a.srt' } }));
  assert.ok(!vf(args).includes('subtitles'));
  assert.equal(subtitlesFilter({ subtitle: null }), null);
});

test('шрифт для субтитров с кириллицей', () => {
  assert.deepEqual(subtitleFont('win32', () => false, { WINDIR: 'C:\\Windows' }), { fontName: 'Arial', fontsDir: 'C:/Windows/Fonts' });
  assert.deepEqual(subtitleFont('linux', p => p === '/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf'), { fontName: 'DejaVu Sans', fontsDir: '/usr/share/fonts/truetype/dejavu' });
  assert.equal(subtitleFont('linux', () => false).fontsDir, null);
});

test('разбор дорожек ffprobe', () => {
  const t = parseTracks([
    { index: 0, codec_type: 'video', codec_name: 'h264' },
    { index: 1, codec_type: 'audio', codec_name: 'aac', tags: { language: 'RUS', title: 'Дубляж' }, disposition: { default: 1 } },
    { index: 2, codec_type: 'audio', codec_name: 'ac3', tags: { language: 'eng' } },
    { index: 3, codec_type: 'subtitle', codec_name: 'subrip', tags: { language: 'rus' } },
    { index: 4, codec_type: 'subtitle', codec_name: 'hdmv_pgs_subtitle', tags: { language: 'eng' } },
  ]);
  assert.deepEqual(t.audio.map(a => [a.index, a.lang, a.title, a.codec, a.default]), [[0, 'rus', 'Дубляж', 'aac', true], [1, 'eng', '', 'ac3', false]]);
  assert.deepEqual(t.subtitles.map(s => [s.index, s.lang, s.bitmap]), [[0, 'rus', false], [1, 'eng', true]]);
});

test('поиск одноимённых субтитров: русский первым', () => {
  const dir = ['Film.mkv', 'Film.en.srt', 'Film.ru.srt', 'Film.ass', 'Film 2.srt', 'Other.srt', 'film.rus.forced.vtt', 'Film.txt'];
  assert.deepEqual(findSidecarSubtitles('Film.mkv', dir).map(x => x.name), ['Film.ru.srt', 'film.rus.forced.vtt', 'Film.ass', 'Film.en.srt']);
  assert.deepEqual(findSidecarSubtitles('Film.mkv', ['Film.en.srt', 'Film.srt']).map(x => x.name), ['Film.srt', 'Film.en.srt']);
  assert.deepEqual(findSidecarSubtitles('Film.mkv', ['x.srt']), []);
});

// ---------- настоящий ffmpeg, только CPU (libx264) ----------

const hasTools = spawnSync('ffmpeg', ['-version']).status === 0 && spawnSync('ffprobe', ['-version']).status === 0;
const hasSubtitlesFilter = hasTools && /\bsubtitles\b/.test(String(spawnSync('ffmpeg', ['-hide_banner', '-filters']).stdout));
const run = (cmd, args) => new Promise((resolve, reject) => {
  const child = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'] });
  const out = [], err = [];
  child.stdout.on('data', c => out.push(c)); child.stderr.on('data', c => err.push(c));
  child.on('error', reject);
  child.on('close', code => (code === 0 ? resolve(Buffer.concat(out)) : reject(new Error(`${cmd} ${code}: ${Buffer.concat(err).toString().slice(-600)}`))));
});
const produce = async (opts) => {
  const profile = prof('480p', 30);
  const args = queueProducerArgs({ media: opts.media, timestampOffset: 0, profile, speed: 1, volume: 1,
    encodeArgs: producerEncodeArgs({ family: 'x264', profile, rate: '800k', threads: 2 }), ...opts.extra });
  args[args.length - 1] = opts.out; // pipe:1 -> файл
  args.splice(args.indexOf('-hide_banner'), 0, '-y');
  await run('ffmpeg', args);
};
// кадр в серых байтах
const frame = (file, t) => run('ffmpeg', ['-v', 'error', '-i', file, '-ss', String(t), '-frames:v', '1', '-vf', 'scale=214:120', '-pix_fmt', 'gray', '-f', 'rawvideo', 'pipe:1']);
const diff = (a, b) => { let n = 0; for (let i = 0; i < Math.min(a.length, b.length); i++) if (Math.abs(a[i] - b[i]) > 40) n++; return n; };
// частота тона по переходам через ноль
const tone = async (file) => {
  const pcm = await run('ffmpeg', ['-v', 'error', '-i', file, '-map', '0:a:0', '-t', '1.5', '-ac', '1', '-ar', '16000', '-f', 's16le', 'pipe:1']);
  const s = new Int16Array(pcm.buffer, pcm.byteOffset, Math.floor(pcm.length / 2));
  let crossings = 0;
  for (let i = 1; i < s.length; i++) if ((s[i - 1] < 0) !== (s[i] < 0)) crossings++;
  return crossings / 2 / (s.length / 16000);
};

test('настоящий ffmpeg: субтитры вшиваются, нужная аудиодорожка выбирается', { skip: !hasSubtitlesFilter && 'нет ffmpeg с фильтром subtitles', timeout: 180000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'vrcast-args-'));
  try {
    const src = join(dir, 'исходник: тест, 1.mkv');
    const srt = join(dir, "суб титры: 'тест', а.srt");
    await writeFile(srt, '1\n00:00:00,500 --> 00:00:03,500\nПривет, мир! Hello\n\n2\n00:00:04,000 --> 00:00:05,500\nВторая строка\n');
    await run('ffmpeg', ['-v', 'error', '-y', '-f', 'lavfi', '-i', 'color=c=0x202020:s=640x360:r=30:d=6', '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000:duration=6',
      '-f', 'lavfi', '-i', 'sine=frequency=1000:sample_rate=48000:duration=6',
      '-map', '0:v', '-map', '1:a', '-map', '2:a', '-c:v', 'libx264', '-preset', 'ultrafast', '-c:a', 'aac',
      '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=rus', '-metadata:s:a:1', 'title=Дубляж', src]);
    const media = { combinedUrl: src, hasVideo: true, hasAudio: true };
    const font = subtitleFont(process.platform, p => { try { return spawnSync('ls', [p]).status === 0; } catch { return false; } }, process.env);

    // 1) без субтитров и со внешними: кадр на 1.5 с отличается
    const plain = join(dir, 'plain.ts'), withSub = join(dir, 'sub.ts');
    await produce({ media, out: plain, extra: {} });
    await produce({ media, out: withSub, extra: { subtitle: { kind: 'external', path: srt }, subStyle: 'large', platform: process.platform, fontName: font.fontName, fontsDir: font.fontsDir } });
    const d1 = diff(await frame(plain, 1.5), await frame(withSub, 1.5));
    assert.ok(d1 > 150, `субтитры видны на кадре: отличий ${d1}`);
    const d2 = diff(await frame(plain, 4.6), await frame(withSub, 4.6));
    assert.ok(d2 > 60, `вторая реплика видна: ${d2}`);
    const gap = diff(await frame(plain, 3.7), await frame(withSub, 3.7));
    assert.ok(gap < 20, `между репликами чисто: ${gap}`);

    // 2) встроенная дорожка не нужна: проверим si= по mkv с субтитрами
    const withTrack = join(dir, 'embedded.mkv');
    await run('ffmpeg', ['-v', 'error', '-y', '-i', src, '-i', srt, '-map', '0', '-map', '1', '-c', 'copy', '-c:s', 'srt', withTrack]);
    const emb = join(dir, 'emb.ts');
    await produce({ media: { combinedUrl: withTrack, hasVideo: true, hasAudio: true }, out: emb, extra: { subtitle: { kind: 'embedded', index: 0 }, platform: process.platform, fontName: font.fontName, fontsDir: font.fontsDir } });
    assert.ok(diff(await frame(plain, 1.5), await frame(emb, 1.5)) > 100, 'встроенные субтитры вшиты');

    // 3) перемотка на 3 с: реплика 2 (4.0-5.5) должна попасть на 1.0-2.5 с вывода
    const seeked = join(dir, 'seek.ts'), seekedPlain = join(dir, 'seekp.ts');
    await produce({ media, out: seekedPlain, extra: { seekPosition: 3 } });
    await produce({ media, out: seeked, extra: { seekPosition: 3, subtitle: { kind: 'external', path: srt }, platform: process.platform, fontName: font.fontName, fontsDir: font.fontsDir } });
    // вывод 0.2 с = источник 3.2 с (реплика 1 ещё идёт), 0.7 = 3.7 (пауза), 1.5 = 4.5 (реплика 2)
    assert.ok(diff(await frame(seekedPlain, 0.2), await frame(seeked, 0.2)) > 60, 'после перемотки видна реплика 1');
    assert.ok(diff(await frame(seekedPlain, 0.7), await frame(seeked, 0.7)) < 20, 'после перемотки пауза между репликами чистая');
    assert.ok(diff(await frame(seekedPlain, 1.5), await frame(seeked, 1.5)) > 60, 'после перемотки реплика 2 в своё время');

    // 4) дорожки
    const info = JSON.parse(String(await run('ffprobe', ['-v', 'error', '-show_entries', 'stream=index,codec_type,codec_name:stream_tags=language,title', '-of', 'json', withTrack])));
    const tracks = parseTracks(info.streams);
    assert.deepEqual(tracks.audio.map(a => a.lang), ['eng', 'rus']);
    assert.equal(tracks.audio[1].title, 'Дубляж');
    assert.equal(tracks.subtitles.length, 1);
    assert.equal(tracks.subtitles[0].bitmap, false);

    const a0 = join(dir, 'a0.ts'), a1 = join(dir, 'a1.ts');
    await produce({ media, out: a0, extra: { audioTrack: 0 } });
    await produce({ media, out: a1, extra: { audioTrack: 1 } });
    const f0 = await tone(a0), f1 = await tone(a1);
    assert.ok(Math.abs(f0 - 440) < 25, `дорожка 0: ${f0} Гц`);
    assert.ok(Math.abs(f1 - 1000) < 40, `дорожка 1: ${f1} Гц`);
  } finally { await rm(dir, { recursive: true, force: true }); }
});
