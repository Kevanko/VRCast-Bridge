// Журнал программы: единый формат строки, редакция секретов, склейка повторов,
// ротация и запись, которая не блокирует event loop. Без зависимостей.
//
// Строка журнала:
//   2026-10-26 12:00:47.381 warn  туннель   TUN_DROPPED — Serveo: отключился (код 255) [VRC-TUN-003]
//   время (местное)         уровень компонент  событие   — детали                            код проблемы
// Повторы одной и той же строки склеиваются: «… (×23 за 540 с)».
import { appendFileSync, existsSync, mkdirSync, readdirSync, renameSync, rmSync } from 'node:fs';
import { appendFile, rename, rm, stat, mkdir } from 'node:fs/promises';
import { basename, join } from 'node:path';

export const LEVELS = ['debug', 'info', 'warn', 'error'];
export const levelRank = level => Math.max(0, LEVELS.indexOf(level));

// ---------- редакция секретов ----------
// Одно место на все журналы и отчёт. Пароли и ключи в адресах, токены и подписи
// в параметрах, заголовки авторизации, закрытые ключи, имя пользователя Windows
// в путях, почта. Адрес быстрой ссылки — это доступ к эфиру, поэтому от него
// остаётся начало имени узла.
const ИМЕНА_СЕКРЕТОВ = '(?:[\\w-]*(?:token|secret|passw(?:or)?d|signature|api[_-]?key|session|cookie|credential)[\\w-]*|key|sig|lsig|pwd|pin|auth|policy|sign|publishkey|pass)';
const ПРАВИЛА = [
  [/-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z ]*PRIVATE KEY-----|$)/g, '***закрытый ключ***'],
  [/\/\/[^\/@\s"']+@/g, '//***@'],
  [/\b(Bearer|Basic)\s+[A-Za-z0-9._~+\/=-]{8,}/gi, '$1 ***'],
  [/\b((?:Set-)?Cookie:)\s*[^\r\n]+/gi, '$1 ***'],
  [/(\s(?:-pw|-password|--password|--token|-token|--secret)(?:\s+|=))\S+/gi, '$1***'],
  [new RegExp(`((?:^|[?&;\\s,{(])${ИМЕНА_СЕКРЕТОВ}=)[^&\\s"',;)}]+`, 'gi'), '$1***'],
  [new RegExp(`("${ИМЕНА_СЕКРЕТОВ}"\\s*:\\s*")[^"]*"`, 'gi'), '$1***"'],
  [/(\bx-amz-(?:signature|credential|security-token)=)[^&\s"']+/gi, '$1***'],
  [/\bhttps?:\/\/([a-z0-9-]{4})[a-z0-9-]*((?:\.[a-z0-9-]+)*\.(?:trycloudflare\.com|serveousercontent\.com|serveo\.net|pinggy\.link|pinggy\.io|lhr\.life|localhost\.run))/gi, 'https://$1…$2'],
  [/([A-Za-z]:[\\\/]Users[\\\/])(?:[^\\\/"'|:*?<>\r\n]+(?=[\\\/])|[^\\\/\s"'|:*?<>]+)/gi, '$1%USER%'],
  [/(\/(?:home|Users)\/)[^\/\s"']+/g, '$1%USER%'],
  [/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g, '***@***'],
];

export function redact(value) {
  let text = String(value ?? '');
  for (const [pattern, replacement] of ПРАВИЛА) text = text.replace(pattern, replacement);
  return text;
}

// ---------- формат строки ----------
const pad = (n, w = 2) => String(n).padStart(w, '0');
export function stamp(ms) {
  const d = new Date(ms);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}.${pad(d.getMilliseconds(), 3)}`;
}

const одна = text => String(text).replace(/\r?\n+/g, ' ⏎ ').replace(/\s+$/, '');
export function formatLine(entry) {
  const tail = [entry.code ? ` [${entry.code}]` : '', entry.count > 1 ? ` (×${entry.count} за ${Math.max(1, Math.round((entry.span || 0) / 1000))} с)` : ''].join('');
  return `${stamp(entry.ts)} ${entry.level.padEnd(5)} ${entry.component.padEnd(9)} ${entry.event} — ${одна(entry.message)}${tail}`;
}

const LINE = /^(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{3}) (debug|info|warn|error) +(\S+) +([A-Z][A-Z0-9_]*) — (.*)$/;
export function parseLine(line) {
  const m = LINE.exec(String(line));
  if (!m) return null;
  let message = m[5], count = 1, code = '';
  const rep = /\s\(×(\d+) за (\d+) с\)$/.exec(message);
  if (rep) { count = Number(rep[1]); message = message.slice(0, rep.index); }
  const cd = /\s\[(VRC-[A-Z]+-\d{3})\]$/.exec(message);
  if (cd) { code = cd[1]; message = message.slice(0, cd.index); }
  return { time: m[1], level: m[2], component: m[3], event: m[4], message, code, count };
}

// ---------- запись: очередь, ротация ----------
// Файл → { очередь строк, размер }. Запись идёт цепочкой промисов: event loop
// не ждёт диск, а строки не перемешиваются. При выходе остаток пишется разом.
class Файл {
  constructor(path, maxBytes, keep) {
    this.path = path; this.maxBytes = maxBytes; this.keep = keep;
    this.queue = []; this.size = -1; this.chain = Promise.resolve(); this.scheduled = false;
  }
  push(line) {
    this.queue.push(line + '\n');
    if (!this.scheduled) { this.scheduled = true; setImmediate(() => { this.scheduled = false; this.drain(); }); }
  }
  drain() {
    if (!this.queue.length) return this.chain;
    const lines = this.queue; this.queue = [];
    this.chain = this.chain.then(() => this.write(lines)).catch(() => {});
    return this.chain;
  }
  // Пачка пишется кусками, чтобы файл не вылезал за предел даже при большой очереди.
  async write(lines) {
    try {
      if (this.size < 0) { this.size = await stat(this.path).then(s => s.size, () => 0); }
      let chunk = '';
      const flush = async () => { if (!chunk) return; await appendFile(this.path, chunk, 'utf8'); this.size += Buffer.byteLength(chunk); chunk = ''; };
      for (const line of lines) {
        if (this.size + Buffer.byteLength(chunk) + Buffer.byteLength(line) > this.maxBytes && this.size + Buffer.byteLength(chunk) > 0) {
          await flush();
          if (this.size > 0) { await this.rotate(); this.size = 0; }
        }
        chunk += line;
      }
      await flush();
    } catch {
      // Каталога нет (удалили на ходу) — создаём и пробуем один раз.
      try { await mkdir(join(this.path, '..'), { recursive: true }); await appendFile(this.path, lines.join(''), 'utf8'); } catch {}
    }
  }
  // keep=3: сам файл, .1 и .2. Самый старый уходит.
  async rotate() {
    for (let i = this.keep - 1; i >= 1; i--) {
      const from = i === 1 ? this.path : `${this.path}.${i - 1}`, to = `${this.path}.${i}`;
      if (i === this.keep - 1) await rm(to, { force: true }).catch(() => {});
      await rename(from, to).catch(() => {});
    }
  }
  // Только при выходе процесса: после него event loop уже не будет.
  flushSync() {
    if (!this.queue.length) return;
    const text = this.queue.join(''); this.queue = [];
    try { mkdirSync(join(this.path, '..'), { recursive: true }); appendFileSync(this.path, text, 'utf8'); } catch {}
  }
}

export function createLogger({
  dir, mainName = 'vrcast.log', debugName = 'vrcast-debug.log',
  mainMax = 2 * 1024 * 1024, debugMax = 4 * 1024 * 1024, keep = 3,
  dedupeMs = 120000, now = Date.now, echo = null, ring = 600,
} = {}) {
  if (dir) { try { mkdirSync(dir, { recursive: true }); } catch {} }
  const main = dir ? new Файл(join(dir, mainName), mainMax, keep) : null;
  const debug = dir ? new Файл(join(dir, debugName), debugMax, keep) : null;
  const recent = [], recentAll = [];
  const bursts = new Map(); // ключ → { entry, timer, written }
  let listeners = [];

  const toFiles = entry => {
    const line = redact(formatLine(entry));
    debug?.push(line);
    if (entry.level !== 'debug') main?.push(line);
  };

  // Серия повторов закончилась: если были скрытые строки — пишем итог.
  const closeBurst = (key) => {
    const burst = bursts.get(key);
    if (!burst) return;
    clearTimeout(burst.timer);
    bursts.delete(key);
    if (burst.entry.count > 1) toFiles({ ...burst.entry, span: burst.entry.lastTs - burst.entry.ts, ts: burst.entry.lastTs });
  };

  function write(level, component, event, message, { code = '', key = '' } = {}) {
    if (!LEVELS.includes(level)) level = 'info';
    const ts = now();
    const text = redact(String(message ?? ''));
    const ключ = key || `${level}|${component}|${event}|${text.replace(/\d+/g, '#').slice(0, 160)}`;
    const burst = bursts.get(ключ);
    if (burst && ts - burst.entry.lastTs < dedupeMs) {
      burst.entry.count++; burst.entry.lastTs = ts;
      clearTimeout(burst.timer);
      burst.timer = setTimeout(() => closeBurst(ключ), dedupeMs); burst.timer.unref?.();
      return burst.entry;
    }
    if (burst) closeBurst(ключ);
    const entry = { ts, lastTs: ts, level, component, event, message: text, code, count: 1 };
    // Первую строку серии пишем сразу, итог «×N» — когда серия закончилась.
    toFiles(entry);
    const state = { entry: { ...entry }, timer: null };
    // В кольцо идёт та же запись, что обновляется счётчиком: окно журнала видит ×N вживую.
    recentAll.push(state.entry); if (recentAll.length > ring) recentAll.shift();
    if (level !== 'debug') { recent.push(state.entry); if (recent.length > ring) recent.shift(); }
    state.timer = setTimeout(() => closeBurst(ключ), dedupeMs); state.timer.unref?.();
    bursts.set(ключ, state);
    if (echo && level !== 'debug') { try { echo(formatLine(entry), entry); } catch {} }
    for (const listener of listeners) { try { listener(entry); } catch {} }
    return state.entry;
  }

  return {
    write,
    debug: (c, e, m, o) => write('debug', c, e, m, o),
    info: (c, e, m, o) => write('info', c, e, m, o),
    warn: (c, e, m, o) => write('warn', c, e, m, o),
    error: (c, e, m, o) => write('error', c, e, m, o),
    // Свежие записи для окна журнала и отчёта.
    recent: ({ minLevel = 'info', limit = 200 } = {}) => (minLevel === 'debug' ? recentAll : recent).filter(e => levelRank(e.level) >= levelRank(minLevel)).slice(-limit),
    onEntry: fn => { listeners.push(fn); },
    files: { main: main?.path || '', debug: debug?.path || '' },
    // Закрыть все серии (итоги «×N») и дождаться записи.
    async flush() {
      for (const key of [...bursts.keys()]) closeBurst(key);
      await Promise.all([main?.drain(), debug?.drain()]);
    },
    flushSync() { for (const key of [...bursts.keys()]) closeBurst(key); main?.flushSync(); debug?.flushSync(); },
  };
}

// ---------- перенос журналов в logs\ ----------
// Старые версии писали журналы прямо в каталог данных. Новые лежат в logs\;
// старые файлы переносятся (переименованием, без копий), чтобы история не пропала.
export function migrateLegacyLogs(dataDir, logsDir) {
  const moved = [];
  try { mkdirSync(logsDir, { recursive: true }); } catch { return moved; }
  const names = { 'vrcast.log': 'vrcast.log.old', 'vrcast-errors.log': 'vrcast-debug.log.old', 'launcher.log': 'launcher.log', 'layout.log': 'layout.log', 'crash.log': 'crash.log', 'vrcast.log.stdout': 'vrcast.log.stdout', 'vrcast-report.txt': 'vrcast-report.txt' };
  for (const [from, to] of Object.entries(names)) {
    const source = join(dataDir, from), target = join(logsDir, to);
    try {
      if (!existsSync(source)) continue;
      if (existsSync(target)) { rmSync(source, { force: true }); continue; }
      renameSync(source, target); moved.push(from);
    } catch {}
  }
  return moved;
}

// ---------- старый стиль log(message) → компонент, уровень, событие ----------
// В коде около полутора сотен вызовов log('текст'). Чтобы не переписывать их все,
// уровень, компонент и событие выводятся из текста; ключевые места (эфир, туннели,
// процессы, обновление) вызывают logEvent с явными значениями.
const ТАБЛИЦА = [
  // [шаблон, уровень, компонент, событие]
  [/^Подготовка:|^Буферизация трека|^Трек буферизирован|^Источник звука переключён/, 'debug', 'источник', 'SRC_STEP'],
  [/^Сейчас играет/, 'info', 'источник', 'SRC_PLAY'],
  [/^Старт эфира|^Захват экрана ·|^Эфир переключён/, 'info', 'эфир', 'AIR_START'],
  [/^Эфир остановлен|^Очередь проиграна/, 'info', 'эфир', 'AIR_STOP'],
  [/^Программа закрывается/, 'info', 'сервер', 'SRV_SHUTDOWN'],
  [/^Пауза|^Продолжаю|^Перемотка|^Следующее видео|^Предыдущее видео/, 'info', 'эфир', 'AIR_CONTROL'],
  [/^Быстрая ссылка · .+ работает/, 'debug', 'туннель', 'TUN_UP'],
  [/^Публичная ссылка готова/, 'info', 'туннель', 'TUN_READY'],
  [/^Публичная ссылка · .+ проверяю/, 'debug', 'туннель', 'TUN_CHECK'],
  [/^Публичная ссылка не отдаёт/, 'warn', 'туннель', 'TUN_NO_DATA'],
  [/^Сторож:/, 'info', 'туннель', 'TUN_WATCHDOG'],
  [/^Скорость ссылки|^Проверка .+: ~/, 'info', 'туннель', 'TUN_SPEED'],
  [/^Быстрая ссылка|^Cloudflare не подключается|^Ссылка для друзей/, 'info', 'туннель', 'TUN_STATE'],
  [/^Проверка .+:/, 'warn', 'туннель', 'TUN_CHECK_FAIL'],
  [/^Меряю канал|^Канал до своего сервера|^Замер канала/, 'info', 'доставка', 'DLV_PROBE'],
  [/^Свой сервер|^Сервер |^Мост до своего|^Доставка/, 'info', 'доставка', 'DLV_STATE'],
  [/^Кодировщик:|переходу на процессор|декодирую и кодирую процессор|^Переход на процессор/, 'info', 'ffmpeg', 'ENC_CHANGE'],
  [/^Поток встал|^Поток не успевает|^Релей|^Канал HLS|^Локальный RTSP|^FFmpeg новой/, 'warn', 'эфир', 'AIR_STALL'],
  [/^RTSP-сервер|^Мгновенный канал/, 'info', 'ffmpeg', 'MTX_STATE'],
  [/^Захват |^Окно |^Компонент звука|^Wayland|^Список мониторов|^Наблюдение за окном/, 'info', 'захват', 'CAP_STATE'],
  [/^yt-dlp: (Latest version|Current version|Updating to|yt-dlp is up to date)/i, 'debug', 'обновление', 'TOOL_YTDLP_VERSION'],
  [/^yt-dlp|^Источник .*(устарел|готовится)|^Не удалось (заранее )?скачать|^Прогрев|^Трек |^Файл недоступен|^Не удалось открыть|^Подготовка трека|^Эфир прервался|^В очереди не осталось|^Треки не открываются/, 'warn', 'источник', 'SRC_PROBLEM'],
  [/^Добавлен|^Добавлено|^Пробую разобрать|^Очередь очищена|^Убрано из очереди|^Порядок:|^Импорт очереди|^Шаблон|^Дорожки изменены|^Выбрано из очереди/, 'info', 'источник', 'QUEUE'],
  [/[Оо]бновлени|^Доступна новая версия|^Устанавливаю версию|^cloudflared обновлён|^Установка обновления/, 'info', 'обновление', 'UPD_STATE'],
  [/^Догружаю|^Компонент готов|^Не удалось скачать «|^Взял /, 'info', 'обновление', 'TOOL_FETCH'],
  [/^Включён VPN|^Сетевая карта|^Поток на свой сервер — через/, 'info', 'сеть', 'NET_STATE'],
  [/[Аа]ниме|AnimeLib|Kodik/, 'warn', 'парсер', 'PARSER'],
  [/^Порт программы|^Не удалось занять|^Доступ с других|^Устройство привязано|^Все телефоны|^Файл с устройства/, 'info', 'сервер', 'SRV_STATE'],
  [/^Отчёт для помощи/, 'info', 'сервер', 'REPORT_SAVED'],
  [/^Внутренняя ошибка|^Сервер программы|^Ошибка:/, 'error', 'сервер', 'SRV_ERROR'],
  [/^VRCast Bridge открыт/, 'info', 'сервер', 'SRV_READY'],
];
const ТРЕВОГА = /не удалось|ошибка|не запускается|не поднялс|упал|падает|не успевает|не отвечает|перестал|неожиданно|недоступ|отклонил|не найден|сбой|отказ|разрыв|оборвал/i;

export function classifyLegacy(message) {
  const text = String(message);
  for (const [pattern, level, component, event] of ТАБЛИЦА) {
    if (!pattern.test(text)) continue;
    // Сообщения о проблемах внутри «информационных» строк поднимаем до warn.
    return { level: level === 'info' && ТРЕВОГА.test(text) ? 'warn' : level, component, event };
  }
  return { level: ТРЕВОГА.test(text) ? 'warn' : 'info', component: 'сервер', event: 'NOTE' };
}

// Имя файла журнала в отчёте — без пути (в нём бывает имя пользователя).
export const shortName = path => basename(String(path));

// Список файлов журнала с поколениями — для чтения хвостов.
export function logFiles(dir, name) {
  const out = [];
  try {
    for (const f of readdirSync(dir)) if (f === name || f.startsWith(`${name}.`)) out.push(join(dir, f));
  } catch {}
  return out;
}
