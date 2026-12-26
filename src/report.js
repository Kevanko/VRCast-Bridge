// «Отчёт для помощи»: один текст, удобный для вставки в чат. Чистая функция:
// всё нужное приходит снаружи (строки журнала, состояние, хвосты файлов).
import { describe, CODE_RE, diagnose } from './diagnostics.js';
import { redact, parseLine, levelRank } from './logging.js';

const MAX_BYTES = 160 * 1024;

// Разобрать строки журнала в записи; непонятные строки (трассировки, старый
// формат) остаются как есть в поле raw.
export function parseLines(lines) {
  return lines.map(line => parseLine(line) || { raw: line, level: 'info' });
}

// Сводка проблем: код → сколько раз, когда в последний раз, пример строки.
export function summarizeProblems(entries) {
  const byCode = new Map();
  for (const e of entries) {
    if (e.raw || levelRank(e.level) < 2) continue;
    const text = `${e.message}`;
    const code = e.code || diagnose(text)?.code || '';
    if (!code) continue;
    const item = byCode.get(code) || { code, count: 0, last: '', sample: '' };
    item.count += e.count || 1; item.last = e.time; item.sample = text.slice(0, 220);
    byCode.set(code, item);
  }
  return [...byCode.values()].sort((a, b) => b.count - a.count || (a.last < b.last ? 1 : -1));
}

const line = e => e.raw ? e.raw : `${e.time} ${e.level.padEnd(5)} ${e.component.padEnd(9)} ${e.event} — ${e.message}${e.code ? ` [${e.code}]` : ''}${e.count > 1 ? ` (×${e.count})` : ''}`;

export function buildReport({ version = '', generatedAt = new Date(), session = [], state = [], entries = [], tails = {}, lang = 'ru', importantLimit = 80, problemLimit = 40 } = {}) {
  const out = [];
  const zone = -generatedAt.getTimezoneOffset() / 60;
  out.push(`ОТЧЁТ ДЛЯ ПОМОЩИ · VRCast Bridge ${version} · ${generatedAt.toISOString()} · часовой пояс UTC${zone >= 0 ? '+' : ''}${zone}`);
  out.push('Формат строк: время уровень компонент СОБЫТИЕ — детали [код проблемы]. Пароли, ключи и имя пользователя скрыты.');

  const parsed = entries.filter(e => !e.raw || e.raw.trim());
  const problems = summarizeProblems(parsed);
  out.push('', '== Что не так (по журналу)');
  if (!problems.length) out.push('Известных проблем в журнале нет.');
  for (const p of problems.slice(0, 12)) {
    const info = describe(p.code, lang);
    out.push(`${p.code} ×${p.count}, последний раз ${p.last}${info ? ` — ${info.title}` : ''}`);
    if (info) { out.push(`  Причина: ${info.cause}`); out.push(`  Что делать: ${info.fix}`); }
    out.push(`  Пример: ${p.sample}`);
  }

  out.push('', '== Сессия', ...session);
  out.push('', '== Сейчас', ...state);

  const important = parsed.filter(e => (e.raw || levelRank(e.level) >= 1) && e.event !== 'SESSION_ENV').slice(-importantLimit);
  out.push('', `== Последние важные события (${important.length})`, ...important.map(line));

  const bad = parsed.filter(e => !e.raw && levelRank(e.level) >= 2).slice(-problemLimit);
  out.push('', `== Последние предупреждения и ошибки (${bad.length})`);
  for (const e of bad) {
    out.push(line(e));
    const code = e.code || diagnose(e.message)?.code;
    const info = code && describe(code, lang);
    if (info && !e.code) out.push(`    → [${code}] ${info.title}. Что делать: ${info.fix}`);
    else if (info) out.push(`    → ${info.title}. Что делать: ${info.fix}`);
  }

  for (const [name, title] of [['launcher', 'launcher.log'], ['layout', 'layout.log'], ['crash', 'crash.log']]) {
    const tail = tails[name];
    out.push('', `== ${title}${tail?.length ? '' : ' (пусто или нет файла)'}`);
    if (tail?.length) out.push(...tail);
  }

  let text = redact(out.join('\n'));
  // Слишком большой отчёт в чат не вставить: отрезаем середину событий.
  if (Buffer.byteLength(text) > MAX_BYTES) {
    const marker = '\n… (середина отчёта вырезана из-за размера) …\n';
    const bytes = Buffer.from(text);
    const half = Math.floor((MAX_BYTES - Buffer.byteLength(marker)) / 2);
    let left = half, right = bytes.length - half;
    while ((bytes[left] & 0xc0) === 0x80) left--;
    while ((bytes[right] & 0xc0) === 0x80) right++;
    text = bytes.toString('utf8', 0, left) + marker + bytes.toString('utf8', right);
  }
  return text;
}

export { CODE_RE };
