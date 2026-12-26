// Коллекции: именованные списки роликов на диске. Каталог <данные>/collections:
// <id>.json на каждую коллекцию и index.json ({active, order}). Очередь на экране —
// это активная коллекция. Всё синхронно: обработчик целиком выполняется без пауз,
// поэтому два переключения подряд не перемешиваются.
import { existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import crypto from 'node:crypto';

export const MAX_COLLECTIONS = 200;
export const MAX_NAME = 60;
export const MAX_ITEMS = 2000;
export const DEFAULT_NAME = 'Основная';

const ID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
export const validId = id => typeof id === 'string' && ID_RE.test(id);

export class CollectionError extends Error {
  constructor(message, status = 400) { super(message); this.status = status; }
}

// Имя: без управляющих символов, пробелы по краям и подряд сжаты, не длиннее 60.
const CONTROL = new RegExp('[\\u0000-\\u001f\\u007f-\\u009f\\u2028\\u2029]', 'g');
export function cleanName(raw) {
  const name = String(raw ?? '').replace(CONTROL, ' ').replace(/\s+/g, ' ').trim();
  if (!name) throw new CollectionError('Введите название коллекции.');
  if (name.length > MAX_NAME) throw new CollectionError(`Название длиннее ${MAX_NAME} символов.`);
  return name;
}

const LOOPS = ['once', 'one', 'all'];
// Уже существующие и импортированные из прежних версий очереди сохраняем целиком.
const validItems = items => (Array.isArray(items) ? items : []).filter(item => item && typeof item === 'object' && typeof item.sourceUrl === 'string' && item.sourceUrl.trim());
const total = items => { const sum = items.reduce((acc, item) => acc + (Number(item.duration) > 0 ? Number(item.duration) : 0), 0); return sum > 0 ? Math.round(sum) : null; };
// Обложка списка — превью первого ролика: только то, что можно показать (ссылка или файл из /thumbs).
const usableCover = value => typeof value === 'string' && (/^https?:\/\//i.test(value) || /^\/thumbs\/[^/]+$/.test(value));
const coversOf = items => items.slice(0, 12).map(item => item.thumbnail).filter(usableCover).slice(0, 3);
const signature = items => items.map(item => item.sourceUrl).join('\n');

function writeAtomic(file, value) {
  const temporary = `${file}.tmp`;
  try {
    writeFileSync(temporary, JSON.stringify(value, null, 2), 'utf8');
    renameSync(temporary, file);
  } catch (error) {
    try { rmSync(temporary, { force: true }); } catch {}
    throw error;
  }
}

export function createCollections(dir, { log = () => {}, legacyDir = null, defaultLoop = 'once' } = {}) {
  const indexFile = join(dir, 'index.json');
  const fileOf = id => join(dir, `${id}.json`);
  const meta = new Map(); // id -> {id, name, createdAt, updatedAt, count, durationSec}
  let order = [], active = '';

  const quarantine = file => {
    try { rmSync(`${file}.bad`, { force: true }); renameSync(file, `${file}.bad`); log(`Коллекции: повреждённый файл убран в ${file}.bad`); } catch {}
  };

  function readCollection(id, loading = false) {
    const file = fileOf(id);
    let raw;
    try { raw = readFileSync(file, 'utf8'); }
    catch (error) {
      if (error.code === 'ENOENT') return null;
      // Временная ошибка диска не означает битый JSON. При изменении коллекции
      // прерываем запись, при запуске оставляем файл до следующего чтения.
      if (!loading) throw error;
      log(`Коллекции: файл ${id} недоступен для чтения (${error.code}).`);
      return null;
    }
    try {
      const data = JSON.parse(raw);
      if (!data || typeof data !== 'object' || Array.isArray(data) || data.id !== id || typeof data.name !== 'string') throw new Error('не коллекция');
      data.items = validItems(data.items);
      return data;
    } catch { quarantine(file); return null; }
  }

  function remember(data) {
    const items = Array.isArray(data.items) ? data.items : [];
    meta.set(data.id, { id: data.id, name: data.name, createdAt: data.createdAt, updatedAt: data.updatedAt, count: items.length, durationSec: total(items), covers: coversOf(items) });
  }

  function writeIndex(nextActive = active, nextOrder = order) {
    mkdirSync(dir, { recursive: true });
    writeAtomic(indexFile, { active: nextActive, order: nextOrder });
    active = nextActive;
    order = nextOrder;
  }

  function writeCollection(data) {
    mkdirSync(dir, { recursive: true });
    writeAtomic(fileOf(data.id), data);
    remember(data);
  }

  // Пока индекс не записан, список и активная очередь должны остаться прежними.
  // Лишний файл при перезапуске был бы принят за восстановленную коллекцию.
  function insertCollection(data, at, activate = false) {
    const nextOrder = order.slice();
    nextOrder.splice(at, 0, data.id);
    const file = fileOf(data.id);
    mkdirSync(dir, { recursive: true });
    writeAtomic(file, data);
    try { writeIndex(activate ? data.id : active, nextOrder); }
    catch (error) { rmSync(file, { force: true }); throw error; }
    remember(data);
    return data;
  }

  function build({ id = crypto.randomUUID(), name, items = [], loopMode, createdAt, updatedAt }) {
    const now = new Date().toISOString();
    return { id, name, createdAt: createdAt || now, updatedAt: updatedAt || now, items: validItems(items), ...(LOOPS.includes(loopMode) ? { loopMode } : {}) };
  }

  const uniqueName = (base, ignoreId = '', reuse = null) => {
    const taken = new Set([...meta.values()].filter(entry => entry.id !== ignoreId && !reuse?.(entry.id)).map(entry => entry.name.toLowerCase()));
    if (!taken.has(base.toLowerCase())) return base;
    for (let n = 2; ; n++) {
      const suffix = ` ${n}`;
      const candidate = `${base.slice(0, MAX_NAME - suffix.length).trimEnd()}${suffix}`;
      if (!taken.has(candidate.toLowerCase())) return candidate;
    }
  };

  // Первый запуск: очередь и сохранённые списки старых версий становятся коллекциями.
  function migrate(queueItems, loaded) {
    // Утерянный индекс и прерванный перенос выглядят одинаково. Забираем
    // готовые совпадения по имени и составу, прочие файлы не трогаем.
    const remaining = new Map(loaded.map(data => [data.id, signature(data.items)]));
    order = [];
    function importOne(options) {
      const data = build(options);
      const key = signature(data.items);
      data.name = uniqueName(data.name, '', id => remaining.get(id) === key);
      const previous = loaded.find(entry => remaining.get(entry.id) === key && entry.name.toLowerCase() === data.name.toLowerCase());
      if (previous) { remaining.delete(previous.id); order.push(previous.id); return previous; }
      writeCollection(data); order.push(data.id); return data;
    }
    const main = importOne({ name: DEFAULT_NAME, items: queueItems, loopMode: defaultLoop });
    active = main.id;
    let templates = [];
    try { const raw = JSON.parse(readFileSync(join(legacyDir, 'templates.json'), 'utf8')); templates = Array.isArray(raw) ? raw : []; } catch {}
    const seen = new Set();
    let made = 0;
    for (const entry of templates) {
      if (meta.size >= MAX_COLLECTIONS) break;
      if (!entry || typeof entry !== 'object') continue;
      const items = validItems(entry.items);
      let name;
      try { name = cleanName(entry.name); } catch { name = 'Без названия'; }
      if (!items.length) continue;
      const key = `${name.toLowerCase()}\u0000${signature(items)}`;
      if (seen.has(key) || (entry.id && seen.has(`id:${entry.id}`))) continue;
      seen.add(key); if (entry.id) seen.add(`id:${entry.id}`);
      const loop = entry.settings?.loopMode;
      const created = Date.parse(entry.createdAt) ? new Date(entry.createdAt).toISOString() : undefined;
      const updated = Date.parse(entry.updatedAt) ? new Date(entry.updatedAt).toISOString() : undefined;
      importOne({ name, items, loopMode: loop, createdAt: created, updatedAt: updated });
      made++;
    }
    order.push(...remaining.keys());
    writeIndex();
    // Исходные файлы переименовываем только теперь, когда коллекции и индекс записаны.
    for (const file of ['queue.json', 'templates.json']) {
      try { if (existsSync(join(legacyDir, file))) renameSync(join(legacyDir, file), join(legacyDir, `${file}.migrated`)); } catch {}
    }
    log(`Коллекции: перенесено — очередь (${main.items.length}) и сохранённых списков ${made}`);
  }

  function init(readLegacyQueue) {
    mkdirSync(dir, { recursive: true });
    let index = null;
    try { index = JSON.parse(readFileSync(indexFile, 'utf8')); if (!index || !Array.isArray(index.order)) throw new Error('index'); }
    catch (error) {
      if (error.code && error.code !== 'ENOENT') throw error;
      if (existsSync(indexFile)) quarantine(indexFile);
      index = null;
    }
    if (!index) {
      const legacy = legacyDir && (existsSync(join(legacyDir, 'queue.json')) || existsSync(join(legacyDir, 'templates.json')));
      const found = readdirSync(dir).filter(name => /\.json$/.test(name) && name !== 'index.json' && validId(name.slice(0, -5)));
      const migrated = legacyDir && ['queue.json', 'templates.json'].some(file => existsSync(join(legacyDir, `${file}.migrated`)));
      // Индекс потерян, а коллекции целы: собираем его из файлов.
      // Несколько списков могут появиться в одну миллисекунду. При равной
      // дате выбираем основную очередь, а не случайный порядок UUID на диске.
      const loaded = found.map(name => readCollection(name.slice(0, -5), true)).filter(Boolean).sort((a, b) =>
        String(a.createdAt).localeCompare(String(b.createdAt)) ||
        Number(b.name === DEFAULT_NAME) - Number(a.name === DEFAULT_NAME) || a.id.localeCompare(b.id));
      meta.clear(); loaded.forEach(remember);
      if (legacy && !(migrated && found.length) && loaded.length < MAX_COLLECTIONS) {
        migrate(readLegacyQueue ? readLegacyQueue() : [], loaded); return;
      }
      order = loaded.map(entry => entry.id); active = order[0] || '';
      if (!order.length) { const main = build({ name: DEFAULT_NAME }); writeCollection(main); order = [main.id]; active = main.id; }
      writeIndex(); return;
    }
    meta.clear(); order = [];
    for (const id of index.order) {
      if (!validId(id) || order.includes(id)) continue;
      const file = fileOf(id);
      if (!existsSync(file) && existsSync(`${file}.removed`)) renameSync(`${file}.removed`, file);
      const data = readCollection(id, true);
      if (data) { remember(data); order.push(id); }
    }
    // Файлы, которых нет в индексе (оборванное создание), подхватываем в конец.
    for (const name of readdirSync(dir)) {
      const id = name.slice(0, -5);
      if (name.endsWith('.json') && validId(id) && !order.includes(id) && order.length < MAX_COLLECTIONS) { const data = readCollection(id, true); if (data) { remember(data); order.push(id); } }
    }
    if (!order.length) { const main = build({ name: DEFAULT_NAME }); writeCollection(main); order = [main.id]; }
    active = order.includes(index.active) ? index.active : order[0];
    if (active !== index.active || order.length !== index.order.length || order.some((id, i) => id !== index.order[i])) writeIndex();
  }

  const need = id => { if (!meta.has(id)) throw new CollectionError('Коллекция не найдена.', 404); return meta.get(id); };

  return {
    init,
    get active() { return active; },
    get count() { return order.length; },
    list() { return order.map(id => { const { name, count, durationSec, updatedAt, covers } = meta.get(id); return { id, name, count, durationSec, updatedAt, covers }; }); },
    brief() { return { active, collections: order.map(id => ({ id, name: meta.get(id).name, count: meta.get(id).count })) }; },
    has: id => meta.has(id),
    read(id) { need(id); const data = readCollection(id); if (!data) { this.dropMissing(id); throw new CollectionError('Файл коллекции повреждён и убран в .bad.', 410); } return data; },
    // Активную можно восстановить из живой очереди при следующем сохранении.
    // Переключение здесь записало бы эту очередь в чужую коллекцию.
    dropMissing(id) {
      if (active === id) return;
      writeIndex(active, order.filter(entry => entry !== id));
      meta.delete(id);
    },
    // Сохраняет содержимое (по умолчанию — активной коллекции).
    save(items, { id = active, loopMode } = {}) {
      const previous = meta.get(id);
      if (!previous) return;
      const old = readCollection(id) || build({ id, name: previous.name, createdAt: previous.createdAt });
      const next = { ...old, items: validItems(items), updatedAt: new Date().toISOString() };
      if (next.items.length > Math.max(MAX_ITEMS, old.items.length)) throw new CollectionError('Лимит коллекции — ' + MAX_ITEMS + ' роликов.');
      if (LOOPS.includes(loopMode)) next.loopMode = loopMode;
      writeCollection(next);
    },
    // Опустошает коллекцию, не переключая на неё. Имя и режим повтора остаются.
    clear(id) { need(id); this.save([], { id }); },
    create(rawName, items = [], { loopMode, activate = false, createdAt, updatedAt } = {}) {
      if (items.length > MAX_ITEMS) throw new CollectionError('Лимит коллекции — ' + MAX_ITEMS + ' роликов.');
      if (order.length >= MAX_COLLECTIONS) throw new CollectionError(`Коллекций не больше ${MAX_COLLECTIONS}.`);
      const data = build({ name: uniqueName(cleanName(rawName)), items, loopMode, createdAt, updatedAt });
      return insertCollection(data, order.length, activate);
    },
    activate(id) { need(id); if (id !== active) writeIndex(id); },
    rename(id, rawName) {
      const entry = need(id); const name = cleanName(rawName);
      const data = readCollection(id) || build({ id, name: entry.name, createdAt: entry.createdAt });
      writeCollection({ ...data, name: uniqueName(name, id), updatedAt: new Date().toISOString() });
    },
    // Возвращает id новой активной, если удалили активную. Удалили последнюю —
    // появляется новая пустая «Основная» и становится активной.
    remove(id) {
      need(id);
      const at = order.indexOf(id);
      const file = fileOf(id);
      const removed = `${file}.removed`;
      const fileExists = existsSync(file);
      if (fileExists && !statSync(file).isFile()) throw new CollectionError('Не удалось удалить файл коллекции.', 500);
      const nextOrder = order.filter(entry => entry !== id);
      const main = nextOrder.length ? null : build({ name: DEFAULT_NAME });
      if (main) nextOrder.push(main.id);
      const nextActive = active === id ? nextOrder[Math.min(at, nextOrder.length - 1)] : active;
      // Если сосед повреждён, прерываем удаление до изменения активной очереди.
      if (active === id && !main) this.read(nextActive);
      if (fileExists) renameSync(file, removed);
      try {
        if (main) writeAtomic(fileOf(main.id), main);
        writeIndex(nextActive, nextOrder);
      } catch (error) {
        if (fileExists) renameSync(removed, file);
        if (main) rmSync(fileOf(main.id), { force: true });
        throw error;
      }
      meta.delete(id);
      if (main) remember(main);
      if (fileExists) {
        try { rmSync(removed, { force: true }); }
        catch { log('Коллекции: не удалось убрать временный файл удалённой коллекции.'); }
      }
      return active;
    },
    duplicate(id) {
      const entry = need(id);
      if (order.length >= MAX_COLLECTIONS) throw new CollectionError(`Коллекций не больше ${MAX_COLLECTIONS}.`);
      const source = this.read(id);
      const data = build({ name: uniqueName(`${entry.name.slice(0, MAX_NAME - 7)} копия`), items: source.items.map(item => ({ ...item })), loopMode: source.loopMode });
      return insertCollection(data, order.indexOf(id) + 1);
    },
    // Элементы всех коллекций: чтобы уборка не удалила кеш и превью неактивных.
    allItems() {
      const result = [];
      for (const id of order) { try { const data = JSON.parse(readFileSync(fileOf(id), 'utf8')); result.push(...validItems(data?.items)); } catch {} }
      return result;
    },
    dir,
  };
}
