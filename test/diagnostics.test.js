// Каталог диагностики: у каждой записи есть русский и английский текст, коды
// уникальны, каждый код, на который ссылается программа, есть в каталоге, а
// типичные сообщения ffmpeg, yt-dlp и туннелей узнаются по образцам из test/fixtures/stderr.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { CATALOG, describe, diagnose, diagnoseFfmpeg, trackEncoderError, entryFor, exitCodeName, hasCode } from '../src/diagnostics.js';

test('ошибка NVENC запоминается при разрыве строки и длинном хвосте FFmpeg', () => {
  const child = {};
  trackEncoderError(child, 'Invalid data found when processing input\n' + 'x'.repeat(4096));
  assert.ok(!child.encoderFailed && child.encoderPartial.length <= 512);
  trackEncoderError(child, '\nOpenEncodeSes');
  trackEncoderError(child, 'sionEx failed: unsupported device\n');
  trackEncoderError(child, 'cleanup\n'.repeat(24));
  assert.equal(child.encoderFailed, true);
  assert.equal(child.encoderPartial, '');
});

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const walk = (dir, ext, out = []) => {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (['node_modules', '.git', 'bin', 'obj', 'fixtures'].includes(entry.name)) continue;
    const path = join(dir, entry.name);
    if (entry.isDirectory()) walk(path, ext, out); else if (ext.some(e => entry.name.endsWith(e))) out.push(path);
  }
  return out;
};

test('подсказки о сетевой карте ведут в существующий раздел настроек', () => {
  const html = readFileSync(new URL('../public/index.html', import.meta.url), 'utf8');
  const section = html.slice(html.indexOf('<h3>Ссылки и серверы</h3>'), html.indexOf('id="remoteAdapter"'));
  assert.match(section, /id="serverAdvanced">\s*<summary>Дополнительно<\/summary>[\s\S]*<b>Сетевая карта<\/b>/);
  const tips = CATALOG.filter(e => e.fix.en.includes('Network adapter'));
  assert.ok(tips.length >= 3);
  for (const { fix } of tips) {
    assert.ok(fix.ru.includes('«Ссылки и серверы» → «Дополнительно» → «Сетевая карта»'));
    assert.ok(fix.en.includes('Links and servers → Advanced → Network adapter'));
  }
});

test('каждая запись каталога: код нужного вида, русский и английский текст, шаблоны', () => {
  assert.ok(CATALOG.length >= 40, `в каталоге ${CATALOG.length} записей`);
  for (const e of CATALOG) {
    assert.match(e.code, /^VRC-[A-Z]{3}-\d{3}$/, e.code);
    for (const field of ['title', 'cause', 'fix']) {
      for (const lang of ['ru', 'en']) assert.ok(String(e[field][lang]).trim().length >= 10, `${e.code}.${field}.${lang} пуст`);
    }
    assert.ok(/[а-яё]/i.test(e.title.ru + e.fix.ru), `${e.code}: русский текст без кириллицы`);
    assert.ok(!/[а-яё]/i.test(e.title.en + e.cause.en + e.fix.en), `${e.code}: в английском тексте кириллица`);
    assert.ok(Array.isArray(e.match), `${e.code}: match`);
  }
});

test('коды в каталоге уникальны', () => {
  const codes = CATALOG.map(e => e.code);
  assert.equal(new Set(codes).size, codes.length, 'повторяющиеся коды: ' + codes.filter((c, i) => codes.indexOf(c) !== i).join(', '));
});

test('каждый код, который встречается в коде программы, есть в каталоге (статический поиск)', () => {
  const files = [...walk(join(ROOT, 'src'), ['.js']), ...walk(join(ROOT, 'public'), ['.js', '.html']), ...walk(join(ROOT, 'launcher'), ['.cs']), join(ROOT, 'desktop', 'main.js')]
    .filter(f => !f.endsWith('diagnostics.js'));
  const found = new Map();
  for (const file of files) {
    for (const m of readFileSync(file, 'utf8').matchAll(/VRC-[A-Z]{3}-\d{3}/g)) found.set(m[0], file.replace(ROOT, ''));
  }
  assert.ok(found.size >= 15, `в коде найдено кодов: ${found.size}`);
  for (const [code, file] of found) assert.ok(hasCode(code), `${code} (${file}) нет в каталоге`);
});

test('образцы stderr и ответов сервисов: тип сбоя узнаётся по тексту', () => {
  const dir = join(ROOT, 'test', 'fixtures', 'stderr');
  const files = readdirSync(dir).filter(f => f.endsWith('.txt'));
  assert.ok(files.length >= 18, `образцов: ${files.length}`);
  for (const file of files) {
    const [expected] = file.split('__');
    const text = readFileSync(join(dir, file), 'utf8');
    const area = expected.split('-')[1];
    const found = area === 'FFM' || area === 'MTX' ? diagnoseFfmpeg(text) : diagnose(text, area);
    assert.equal(found?.code, expected, `${file}: ожидали ${expected}, получили ${found?.code}`);
  }
});

test('аварийный код выхода Windows узнаётся как сбой ffmpeg', () => {
  assert.equal(diagnoseFfmpeg('код 3221225477')?.code, 'VRC-FFM-009');
  assert.equal(diagnoseFfmpeg('код -1073741819')?.code, 'VRC-FFM-009');
  assert.match(exitCodeName(-1073741819), /C0000005/);
  assert.equal(exitCodeName(1), '');
});

test('штатные сообщения не считаются проблемой', () => {
  for (const text of ['Сейчас играет: Трек — в эфире через 1.0 с', 'frame=  120 fps= 30 q=28.0 size=N/A', '', '   ']) {
    assert.equal(diagnose(text), null, text);
  }
  // Общие шаблоны сетевых областей не срабатывают без подсказки области.
  assert.equal(diagnose('AnimeLib ответил 200'), null);
  assert.equal(diagnose('AnimeLib ответил 200', 'ANI')?.code, 'VRC-ANI-001');
});

test('describe: язык и неизвестный код', () => {
  assert.match(describe('VRC-TUN-003', 'ru').fix, /сторож/i);
  assert.match(describe('VRC-TUN-003', 'en').fix, /watchdog/i);
  assert.equal(describe('VRC-XXX-999'), null);
  assert.ok(entryFor('VRC-GPU-001'));
});

test('каждая область каталога из задачи покрыта', () => {
  const need = ['FFM', 'MTX', 'TUN', 'SRC', 'ANI', 'DSK', 'NET', 'UPD', 'LAY', 'PWR', 'GPU', 'PRT', 'CAP', 'SRV', 'LNC', 'SYS'];
  const have = new Set(CATALOG.map(e => e.code.split('-')[1]));
  for (const area of need) assert.ok(have.has(area), `нет записей области ${area}`);
});
