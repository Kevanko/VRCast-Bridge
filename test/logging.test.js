// Журнал: формат строки, редакция секретов, склейка повторов, ротация, перенос
// старых файлов, отчёт для помощи.
import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { classifyLegacy, createLogger, formatLine, migrateLegacyLogs, parseLine, redact } from '../src/logging.js';
import { buildReport, parseLines, summarizeProblems } from '../src/report.js';

const temp = () => mkdtempSync(join(tmpdir(), 'vrcast-log-'));

test('формат строки: разбирается обратно, код и повторы сохраняются', () => {
  const entry = { ts: Date.UTC(2026, 9, 26, 12, 0, 0), level: 'warn', component: 'туннель', event: 'TUN_DROPPED', message: 'Serveo: отключился (код 255)', code: 'VRC-TUN-003', count: 1 };
  const line = formatLine(entry);
  assert.match(line, /^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{3} warn  туннель   TUN_DROPPED — Serveo: отключился \(код 255\) \[VRC-TUN-003\]$/);
  const parsed = parseLine(line);
  assert.deepEqual({ level: parsed.level, component: parsed.component, event: parsed.event, code: parsed.code, count: parsed.count }, { level: 'warn', component: 'туннель', event: 'TUN_DROPPED', code: 'VRC-TUN-003', count: 1 });
  assert.equal(parsed.message, 'Serveo: отключился (код 255)');
  const repeated = parseLine(formatLine({ ...entry, count: 23, span: 540000 }));
  assert.equal(repeated.count, 23);
  assert.equal(repeated.code, 'VRC-TUN-003');
  assert.equal(parseLine('мусор без формата'), null);
  // Многострочное сообщение остаётся одной строкой журнала.
  assert.ok(!formatLine({ ...entry, message: 'а\nб\r\nв' }).includes('\n'));
});

test('редакция: пароли и ключи в адресах', () => {
  assert.equal(redact('rtspt://vrcast:тайный-ключ-123@203.0.113.5:8554/live'), 'rtspt://***@203.0.113.5:8554/live');
  assert.equal(redact('ssh://root:hunter2@host'), 'ssh://***@host');
  assert.equal(redact('publish key=abc123def&x=1'), 'publish key=***&x=1');
});

test('редакция: токены, подписи и заголовки', () => {
  const out = redact('https://rr1.googlevideo.com/videoplayback?expire=1&sig=AOq0QJ8w&lsig=XYZ&token=s3cr3t&itag=18');
  assert.ok(!/AOq0QJ8w|XYZ|s3cr3t/.test(out), out);
  assert.ok(out.includes('itag=18') && out.includes('expire=1'), 'безобидные параметры остаются');
  assert.equal(redact('Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc.def'), 'Authorization: Bearer ***');
  assert.equal(redact('Cookie: SID=abc; HSID=def'), 'Cookie: ***');
  assert.equal(redact('{"password":"qwerty","name":"x"}'), '{"password":"***","name":"x"}');
  assert.equal(redact('plink -pw hunter2 -ssh root@h'), 'plink -pw *** -ssh ***@h'.replace('***@h', 'root@h'));
  assert.equal(redact('cloudflared tunnel --token eyJhIjoiYWJj'), 'cloudflared tunnel --token ***');
  assert.ok(!redact('-----BEGIN OPENSSH PRIVATE KEY-----\nAAAAB3NzaC1\n-----END OPENSSH PRIVATE KEY-----').includes('AAAAB3'));
});

test('редакция: имя пользователя Windows в путях, почта, адрес быстрой ссылки', () => {
  assert.equal(redact('C:\\Users\\Иван Петров\\AppData\\Local\\VRCastBridge\\logs'), 'C:\\Users\\%USER%\\AppData\\Local\\VRCastBridge\\logs');
  assert.equal(redact('c:/users/SampleUser/x'), 'c:/users/%USER%/x');
  assert.equal(redact('/home/user/.local/share/VRCastBridge'), '/home/%USER%/.local/share/VRCastBridge');
  assert.equal(redact('пишите на vidalifete@gmail.com'), 'пишите на ***@***');
  const link = redact('https://quick-lemon-fox.trycloudflare.com/stream/live.m3u8');
  assert.ok(link.startsWith('https://quic…') && link.includes('trycloudflare.com') && !link.includes('lemon'), link);
  // Обычный текст не портится.
  const plain = 'Быстрая ссылка · Pinggy: ссылка живёт час, ключ шифрования не нужен';
  assert.equal(redact(plain), plain);
});

test('логгер: секреты не попадают ни в файлы, ни в кольцо окна журнала', async () => {
  const dir = temp();
  try {
    const logger = createLogger({ dir });
    logger.info('сервер', 'TEST', 'Добавлено по ссылке rtsp://vrcast:СЕКРЕТ@h/live путь C:\\Users\\SampleUser\\x token=ABCDEFG');
    await logger.flush();
    const all = readdirSync(dir).map(f => readFileSync(join(dir, f), 'utf8')).join('\n');
    assert.ok(!/СЕКРЕТ|ABCDEFG|\\SampleUser\\/.test(all), all);
    assert.ok(!/СЕКРЕТ|ABCDEFG/.test(JSON.stringify(logger.recent())));
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('дедупликация: одинаковая строка подряд пишется один раз и потом «×N за M с»', async () => {
  const dir = temp();
  let clock = 1_000_000;
  try {
    const logger = createLogger({ dir, now: () => clock, dedupeMs: 60000 });
    for (let i = 0; i < 23; i++) { logger.warn('туннель', 'TUN_DROPPED', `Serveo: отключился (код 255), работал ${10 + i}.0 с`); clock += 10000; }
    logger.info('туннель', 'TUN_READY', 'Другая запись');
    await logger.flush();
    const lines = readFileSync(join(dir, 'vrcast.log'), 'utf8').trim().split('\n');
    const drops = lines.filter(l => l.includes('TUN_DROPPED'));
    assert.equal(drops.length, 2, 'первая строка и итог серии, а не 23 строки:\n' + lines.join('\n'));
    assert.match(drops[1], /\(×23 за 220 с\)$/);
    assert.equal(lines.length, 3);
    // Окно журнала видит одну запись со счётчиком.
    assert.equal(logger.recent({ minLevel: 'warn' })[0].count, 23);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('разные сообщения и разные уровни не склеиваются; старая серия закрывается через окно', async () => {
  const dir = temp();
  let clock = 5_000_000;
  try {
    const logger = createLogger({ dir, now: () => clock, dedupeMs: 30000 });
    logger.info('источник', 'SRC_PLAY', 'Сейчас играет: A');
    logger.info('источник', 'SRC_PLAY', 'Сейчас играет: B');
    logger.warn('источник', 'SRC_PLAY', 'Сейчас играет: B');
    clock += 31000;
    logger.info('источник', 'SRC_PLAY', 'Сейчас играет: B');
    await logger.flush();
    assert.equal(readFileSync(join(dir, 'vrcast.log'), 'utf8').trim().split('\n').length, 4);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('уровни: debug только в подробном файле, остальное и в основном', async () => {
  const dir = temp();
  try {
    const logger = createLogger({ dir });
    logger.debug('ffmpeg', 'PROC_START', 'ffmpeg -i x');
    logger.info('эфир', 'AIR_START', 'Старт');
    logger.error('эфир', 'AIR_FAIL', 'Сбой');
    await logger.flush();
    const main = readFileSync(join(dir, 'vrcast.log'), 'utf8'), debug = readFileSync(join(dir, 'vrcast-debug.log'), 'utf8');
    assert.ok(!main.includes('PROC_START') && main.includes('AIR_START') && main.includes('AIR_FAIL'));
    assert.ok(debug.includes('PROC_START') && debug.includes('AIR_START'));
    assert.equal(logger.recent({ minLevel: 'info' }).length, 2);
    assert.equal(logger.recent({ minLevel: 'debug' }).length, 3);
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('ротация: размер ограничен, остаётся три поколения, запись асинхронная', async () => {
  const dir = temp();
  try {
    const logger = createLogger({ dir, mainMax: 4000, debugMax: 4000, keep: 3, dedupeMs: 0 });
    for (let i = 0; i < 300; i++) logger.info('сервер', 'FILL', `строка номер ${i} ${'x'.repeat(40)}`);
    // Запись не выполнена синхронно: сразу после вызовов файла ещё нет или он короче.
    const files = () => readdirSync(dir).filter(f => f.startsWith('vrcast.log')).sort();
    await logger.flush();
    assert.deepEqual(files(), ['vrcast.log', 'vrcast.log.1', 'vrcast.log.2']);
    for (const f of files()) assert.ok(readFileSync(join(dir, f)).length <= 4000 + 200, `${f} раздулся`);
    assert.ok(readFileSync(join(dir, 'vrcast.log'), 'utf8').includes('строка номер 299'), 'новое — в основном файле');
  } finally { rmSync(dir, { recursive: true, force: true }); }
});

test('перенос журналов старой раскладки в logs\\', () => {
  const data = temp();
  try {
    writeFileSync(join(data, 'vrcast.log'), 'старый основной');
    writeFileSync(join(data, 'vrcast-errors.log'), 'старый подробный');
    writeFileSync(join(data, 'launcher.log'), 'лаунчер');
    writeFileSync(join(data, 'crash.log'), 'сбой');
    writeFileSync(join(data, 'config.json'), '{}');
    const moved = migrateLegacyLogs(data, join(data, 'logs'));
    assert.deepEqual(moved.sort(), ['crash.log', 'launcher.log', 'vrcast-errors.log', 'vrcast.log']);
    assert.equal(readFileSync(join(data, 'logs', 'vrcast.log.old'), 'utf8'), 'старый основной');
    assert.equal(readFileSync(join(data, 'logs', 'vrcast-debug.log.old'), 'utf8'), 'старый подробный');
    assert.equal(readFileSync(join(data, 'logs', 'crash.log'), 'utf8'), 'сбой');
    assert.ok(existsSync(join(data, 'config.json')) && !existsSync(join(data, 'vrcast.log')), 'настройки не тронуты, старый файл переехал');
    // Повторный запуск ничего не ломает.
    assert.deepEqual(migrateLegacyLogs(data, join(data, 'logs')), []);
  } finally { rmSync(data, { recursive: true, force: true }); }
});

test('прежний log(текст): уровень, компонент и событие выводятся из текста', () => {
  assert.deepEqual(classifyLegacy('Сейчас играет: X — в эфире через 1.0 с'), { level: 'info', component: 'источник', event: 'SRC_PLAY' });
  assert.equal(classifyLegacy('Подготовка: X').level, 'debug');
  assert.equal(classifyLegacy('Быстрая ссылка · Serveo работает').level, 'debug');
  assert.equal(classifyLegacy('Не удалось заранее скачать «X»: HTTP Error 403').level, 'warn');
  assert.equal(classifyLegacy('Программа закрывается').event, 'SRV_SHUTDOWN');
  assert.equal(classifyLegacy('Что-то совсем новое').event, 'NOTE');
});

test('отчёт для помощи: разделы, разбор проблем, секреты скрыты, размер ограничен', () => {
  const dir = temp();
  let clock = Date.parse('2026-10-26T12:00:00');
  try {
    const logger = createLogger({ dir, now: () => clock, dedupeMs: 0 });
    logger.info('система', 'SESSION_START', '=== запуск VRCast Bridge 0.62.0 ===');
    logger.info('система', 'SESSION_ENV', 'Система: Windows 10');
    logger.info('эфир', 'AIR_START', 'Старт эфира очереди');
    clock += 1000; logger.warn('туннель', 'TUN_DROPPED', 'Serveo: отключился (код 255) · stderr: «FATAL ERROR: Network error: Connection timed out»', { code: 'VRC-TUN-003' });
    clock += 1000; logger.warn('ffmpeg', 'PROC_CRASH', 'ffmpeg упал: код 1 · stderr: «OpenEncodeSessionEx failed: out of memory» C:\\Users\\SampleUser\\x');
    clock += 1000; logger.error('сервер', 'API_ERROR', 'POST /api/start: пароль rtspt://vrcast:ТАЙНА@h/live');
    const lines = [];
    for (const e of logger.recent({ minLevel: 'debug' })) lines.push(formatLine(e));
    const report = buildReport({
      version: '0.62.0', session: ['Система: Windows 10 (C:\\Users\\SampleUser\\x)'], state: ['эфир: нет'], entries: parseLines([...lines, 'непонятная строка старого формата']),
      tails: { launcher: ['19:00:47 запуск'], layout: [], crash: ['2026-10-26 NullReferenceException'] },
    });
    for (const section of ['== Что не так (по журналу)', '== Сессия', '== Сейчас', '== Последние важные события', '== Последние предупреждения и ошибки', '== launcher.log', '== layout.log (пусто', '== crash.log']) {
      assert.ok(report.includes(section), `нет раздела ${section}\n${report}`);
    }
    assert.match(report, /VRC-TUN-003 ×1.*Соединение с сервисом ссылки оборвалось/);
    assert.match(report, /Что делать: .*сторож/i);
    assert.match(report, /VRC-FFM-003/, 'ошибка ffmpeg разобрана без явного кода');
    assert.ok(!/ТАЙНА|\\SampleUser\\/.test(report), 'секреты скрыты');
    assert.ok(report.includes('NullReferenceException'));
    // Большой журнал не раздувает отчёт.
    const many = parseLines(Array.from({ length: 5000 }, (_, i) => formatLine({ ts: clock, lastTs: clock, level: 'warn', component: 'сервер', event: 'SPAM', message: `запись ${i} ${'я'.repeat(100)}`, count: 1 })));
    assert.ok(Buffer.byteLength(buildReport({ entries: many })) <= 165 * 1024);
    const problems = summarizeProblems(parseLines(lines));
    assert.ok(problems.some(p => p.code === 'VRC-TUN-003') && problems.some(p => p.code === 'VRC-FFM-003'));
  } finally { rmSync(dir, { recursive: true, force: true }); }
});
