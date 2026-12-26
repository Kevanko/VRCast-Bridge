// Коллекции: логика хранения (без сервера) и API на настоящем сервере во временной
// папке данных. Отказы записи индекса не должны подменять активную очередь
// или оставлять в списке результаты неудачных действий.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { CollectionError, MAX_COLLECTIONS, cleanName, createCollections } from '../src/collections.js';

const testDirs = [];
const temp = () => {
  const dir = mkdtempSync(join(tmpdir(), 'vrcast-coll-'));
  testDirs.push(dir);
  return dir;
};
test.after(() => {
  for (const dir of testDirs) rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
});
const item = (n, extra = {}) => ({ id: `id-${n}`, title: `Ролик ${n}`, sourceUrl: `https://example.com/v/${n}`, duration: 60, local: false, ...extra });
const items = (count, from = 0) => Array.from({ length: count }, (_, i) => item(from + i));
const open = (data, extra = {}) => { const store = createCollections(join(data, 'collections'), { legacyDir: data, ...extra }); store.init(() => { try { return JSON.parse(readFileSync(join(data, 'queue.json'), 'utf8')); } catch { return []; } }); return store; };

test('миграция: очередь становится «Основной», шаблоны — коллекциями, пустые и дубли пропущены', () => {
  const data = temp();
  writeFileSync(join(data, 'queue.json'), JSON.stringify(items(3)));
  const template = (id, name, list, loopMode = 'one') => ({ id, name, createdAt: '2026-01-02T03:04:05.000Z', updatedAt: '2026-02-02T03:04:05.000Z', items: list, settings: { loopMode, playbackSpeed: 1, mediaVolume: 1 } });
  writeFileSync(join(data, 'templates.json'), JSON.stringify([
    template('t1', 'Музыка', items(4, 10)), template('t2', 'Пустой', []), template('t1', 'Дубль по id', items(2, 30)),
    template('t3', 'Музыка', items(4, 10)), // тот же состав и то же имя
    template('t4', 'Музыка', items(2, 50)), // то же имя, другой состав — оставляем, имя уникализируется
    template('t5', 'Копия состава', items(4, 10)), // другое имя — оставляем
  ]));
  const store = open(data);
  const names = store.list().map(c => [c.name, c.count]);
  assert.deepEqual(names, [['Основная', 3], ['Музыка', 4], ['Музыка 2', 2], ['Копия состава', 4]]);
  assert.equal(store.list()[0].id, store.active);
  assert.equal(store.read(store.list()[1].id).loopMode, 'one');
  assert.equal(store.read(store.list()[1].id).createdAt, '2026-01-02T03:04:05.000Z');
  assert.ok(existsSync(join(data, 'queue.json.migrated')) && existsSync(join(data, 'templates.json.migrated')));
  assert.ok(!existsSync(join(data, 'queue.json')));
  // Повторный запуск ничего не дублирует.
  const again = open(data);
  assert.deepEqual(again.list().map(c => [c.id, c.name, c.count]), store.list().map(c => [c.id, c.name, c.count]));
  assert.equal(again.active, store.active);
});

test('потеря индекса после миграции с восстановленными исходниками сохраняет новые коллекции', () => {
  const data = temp();
  writeFileSync(join(data, 'queue.json'), JSON.stringify(items(2)));
  writeFileSync(join(data, 'templates.json'), JSON.stringify([{ id: 'a', name: 'Один', items: items(2, 5) }]));
  const first = open(data);
  const added = first.create('После миграции', items(1, 10));
  copyFileSync(join(data, 'queue.json.migrated'), join(data, 'queue.json'));
  copyFileSync(join(data, 'templates.json.migrated'), join(data, 'templates.json'));
  rmSync(join(data, 'collections', 'index.json'));
  const second = open(data);
  assert.deepEqual(new Set(second.list().map(c => c.id)), new Set(first.list().map(c => c.id)));
  assert.deepEqual(second.read(added.id).items, items(1, 10));
  assert.equal(readdirSync(join(data, 'collections')).filter(n => n.endsWith('.json')).length, 4);
});

test('миграция: повтор после обрыва сохраняет коллекции и посторонние файлы', () => {
  const data = temp();
  const store = open(data);
  store.save(items(2));
  const first = store.create('Кино', items(1, 10));
  const second = store.create('Кино', items(1, 20));
  const user = store.create('Своё', items(2, 30));
  const original = readFileSync(join(store.dir, user.id + '.json'), 'utf8');
  rmSync(join(store.dir, 'index.json'));
  writeFileSync(join(store.dir, 'export.json'), '[]');
  writeFileSync(join(store.dir, 'export.tmp'), '123');
  writeFileSync(join(data, 'queue.json'), JSON.stringify(items(2)));
  writeFileSync(join(data, 'templates.json'), JSON.stringify([
    { name: 'Кино', items: items(1, 10) }, { name: 'Кино', items: items(1, 20) },
    { name: 'Своё', items: items(1, 40) },
  ]));
  const restored = open(data);
  assert.equal(restored.active, store.active);
  assert.equal(restored.count, 5);
  assert.ok(restored.has(first.id) && restored.has(second.id) && restored.has(user.id));
  assert.deepEqual(restored.read(restored.list().find(c => c.name === 'Своё 2').id).items, items(1, 40));
  assert.equal(readFileSync(join(store.dir, user.id + '.json'), 'utf8'), original);
  assert.equal(readFileSync(join(store.dir, 'export.json'), 'utf8'), '[]');
  assert.equal(readFileSync(join(store.dir, 'export.tmp'), 'utf8'), '123');
  assert.deepEqual(open(data).brief(), restored.brief());
});

test('отказ записи индекса отменяет переключение, создание и копирование', async t => {
  const data = temp();
  const store = open(data);
  store.save(items(2));
  const other = store.create('Вторая', items(1, 10));
  const before = store.brief();
  const blocked = join(store.dir, 'index.json.tmp');
  mkdirSync(blocked);
  assert.deepEqual(open(data).brief(), before, 'готовый индекс можно читать без права его перезаписи');
  for (const [name, action] of [
    ['переключить', () => store.activate(other.id)],
    ['создать', () => store.create('Не сохранилась')],
    ['создать и открыть', () => store.create('Не открылась', items(1, 15), { activate: true })],
    ['копировать', () => store.duplicate(other.id)],
  ]) {
    await t.test(name, () => {
      assert.throws(action);
      assert.deepEqual(store.brief(), before);
      assert.equal(readdirSync(store.dir).filter(file => file.endsWith('.json')).length, 3);
    });
  }
  // После отказа сервер продолжает сохранять текущую очередь по умолчанию.
  store.save(items(3));
  rmSync(blocked, { recursive: true });
  const again = open(data);
  assert.equal(again.count, 2);
  assert.equal(again.active, before.active);
  assert.deepEqual(again.read(before.active).items, items(3));
  assert.deepEqual(again.read(other.id).items, items(1, 10));
});

test('создание с открытием сразу сохраняет выбор, а копирование его не меняет', () => {
  const data = temp();
  const store = open(data);
  const main = store.active;
  store.save(items(2));
  const other = store.create('Открыть сразу', items(1, 20), { loopMode: 'one', activate: true });
  assert.equal(store.active, other.id);
  assert.equal(open(data).active, other.id);
  store.duplicate(main);
  assert.equal(store.active, other.id);
  for (let i = 0; i < 10; i++) {
    store.activate(main);
    store.save(items(2, i));
    store.activate(other.id);
    store.save(items(3, 20 + i));
  }
  const again = open(data);
  assert.equal(again.active, other.id);
  assert.equal(again.read(other.id).loopMode, 'one');
  assert.deepEqual(again.read(other.id).items, items(3, 29));
  assert.deepEqual(again.read(main).items, items(2, 9));
});

test('отказ записи индекса при удалении сохраняет активную коллекцию и её файл', () => {
  const data = temp();
  try {
    const store = open(data);
    const active = store.active;
    store.save(items(1));
    const other = store.create('Другая', items(1, 10));
    const file = join(store.dir, `${active}.json`);
    const blocked = join(store.dir, 'index.json.tmp');
    mkdirSync(blocked);
    assert.throws(() => store.remove(active));
    assert.equal(store.active, active);
    assert.deepEqual(store.read(active).items, items(1));
    assert.deepEqual(store.read(other.id).items, items(1, 10));
    rmSync(blocked, { recursive: true });
    renameSync(file, `${file}.removed`);
    assert.deepEqual(open(data).read(active).items, items(1));
  } finally { rmSync(data, { recursive: true, force: true }); }
});

const REAL = join(process.env.TEMP || tmpdir(), 'vrcast-data-backup-1900');
test('миграция на копии настоящих данных (если копия есть)', { skip: !existsSync(join(REAL, 'templates.json')) && 'нет копии данных' }, () => {
  const data = temp();
  copyFileSync(join(REAL, 'templates.json'), join(data, 'templates.json'));
  if (existsSync(join(REAL, 'queue.json'))) copyFileSync(join(REAL, 'queue.json'), join(data, 'queue.json'));
  const source = JSON.parse(readFileSync(join(data, 'templates.json'), 'utf8')).filter(t => t.items?.length);
  const store = open(data);
  const list = store.list();
  assert.equal(list.length, 1 + source.length, 'каждый непустой шаблон стал коллекцией');
  for (const t of source) {
    const made = list.find(c => c.name === t.name);
    assert.ok(made, `название «${t.name}» сохранено`);
    assert.equal(made.count, t.items.length);
    assert.deepEqual(store.read(made.id).items.map(i => i.id), t.items.map(i => i.id), 'порядок и id роликов те же');
  }
  assert.ok(existsSync(join(data, 'templates.json.migrated')));
});

test('создание, переключение, переименование, дубликат, удаление', () => {
  const data = temp();
  const store = open(data);
  assert.deepEqual(store.list().map(c => c.name), ['Основная']);
  const main = store.active;
  store.save(items(2));
  const films = store.create('  Фильмы  ');
  assert.equal(films.name, 'Фильмы');
  assert.equal(store.create('Фильмы').name, 'Фильмы 2', 'имя уникализируется');
  assert.equal(store.create('фильмы').name, 'фильмы 3', 'без учёта регистра');
  assert.throws(() => store.create('   '), CollectionError);
  assert.throws(() => store.create('x'.repeat(61)), /60/);
  assert.equal(cleanName('а\u0000б\n\tв'), 'а б в', 'управляющие символы заменены');
  store.activate(films.id);
  assert.equal(store.active, films.id);
  store.save(items(5), { id: films.id });
  store.rename(films.id, 'Кино');
  assert.equal(store.list().find(c => c.id === films.id).name, 'Кино');
  assert.throws(() => store.rename('00000000-0000-4000-8000-000000000000', 'x'), e => e.status === 404);
  const copy = store.duplicate(films.id);
  assert.equal(copy.name, 'Кино копия');
  assert.equal(store.read(copy.id).items.length, 5);
  assert.equal(store.list().find(c => c.id === films.id).durationSec, 300);
  assert.equal(store.remove(films.id), store.list().find(c => c.id === copy.id).id === store.active ? copy.id : store.active, 'активной стала соседняя');
  assert.ok(store.has(store.active) && !store.has(films.id));
  assert.ok(!existsSync(join(data, 'collections', `${films.id}.json`)));
  for (const c of store.list().filter(c => c.id !== main)) store.remove(c.id);
  assert.equal(store.list().length, 1);
});

test('последнюю коллекцию можно удалить: появляется новая пустая «Основная» и становится активной', () => {
  const data = temp();
  const store = open(data);
  const only = store.active;
  store.save(items(4));
  const next = store.remove(only);
  assert.notEqual(next, only);
  assert.equal(store.active, next);
  assert.deepEqual(store.list().map(c => [c.name, c.count]), [['Основная', 0]]);
  assert.ok(!existsSync(join(data, 'collections', `${only}.json`)));
  // Перезапуск: пустая коллекция остаётся пустой, из *.migrated и старых файлов ничего не воскресает.
  writeFileSync(join(data, 'queue.json.migrated'), JSON.stringify(items(5)));
  const again = open(data);
  assert.equal(again.active, next);
  assert.deepEqual(again.list().map(c => [c.name, c.count]), [['Основная', 0]]);
  assert.deepEqual(again.read(next).items, []);
});

test('очистка любой коллекции: имя и режим на месте, соседи целы, после перезапуска пусто', () => {
  const data = temp();
  const store = open(data);
  store.save(items(3), { loopMode: 'all' });
  const other = store.create('Музыка', items(5, 10), { loopMode: 'one' });
  store.activate(other.id);
  const main = store.list()[0].id;
  store.clear(main); // неактивная
  assert.equal(store.list().find(c => c.id === main).count, 0);
  assert.equal(store.read(main).loopMode, 'all');
  assert.equal(store.read(other.id).items.length, 5, 'чужая не тронута');
  assert.equal(store.active, other.id, 'переключения нет');
  store.clear(other.id); // активная
  assert.equal(store.read(other.id).items.length, 0);
  assert.throws(() => store.clear('00000000-0000-4000-8000-000000000000'), e => e.status === 404);
  const again = open(data);
  assert.deepEqual(again.list().map(c => c.count), [0, 0]);
  assert.deepEqual(again.allItems(), []);
});

test('обложка: превью первого ролика, только ссылка или файл из /thumbs; пусто — без обложки', () => {
  const store = open(temp());
  store.save([item(1, { thumbnail: '/thumbs/a.jpg?v=1' }), item(2, { thumbnail: 'https://i.ytimg.com/x.jpg' })]);
  assert.deepEqual(store.list()[0].covers, ['/thumbs/a.jpg?v=1', 'https://i.ytimg.com/x.jpg']);
  store.save([item(1, { thumbnail: 'javascript:alert(1)' }), item(2, { thumbnail: '../x.jpg' }), item(3, { thumbnail: '' })]);
  assert.deepEqual(store.list()[0].covers, [], 'выдуманное и опасное не берём');
  store.save([]);
  assert.deepEqual(store.list()[0].covers, []);
});

test('переживает перезапуск: состав, порядок, активная и режим повтора', () => {
  const data = temp();
  const a = open(data);
  a.save(items(3), { loopMode: 'all' });
  const b = a.create('Аниме', items(2, 20), { loopMode: 'one' });
  a.activate(b.id);
  a.save(items(4, 20), { id: b.id });
  const c = open(data);
  assert.equal(c.active, b.id);
  assert.deepEqual(c.list().map(x => [x.name, x.count]), [['Основная', 3], ['Аниме', 4]]);
  assert.equal(c.read(b.id).loopMode, 'one');
  assert.equal(c.read(c.list()[0].id).loopMode, 'all');
});

test('повреждённый файл уходит в .bad, остальные живут; потерянный индекс собирается из файлов', () => {
  const data = temp();
  const a = open(data);
  const second = a.create('Вторая', items(2));
  const third = a.create('Третья', items(3), { createdAt: a.read(a.active).createdAt });
  writeFileSync(join(data, 'collections', `${second.id}.json`), '{"id": "обрыв');
  const b = open(data);
  assert.deepEqual(b.list().map(x => x.name), ['Основная', 'Третья']);
  assert.ok(existsSync(join(data, 'collections', `${second.id}.json.bad`)), 'карантин');
  // Индекс испорчен — коллекции собираются из файлов.
  writeFileSync(join(data, 'collections', 'index.json'), 'мусор');
  const c = open(data);
  assert.deepEqual(c.list().map(x => x.name).sort(), ['Основная', 'Третья']);
  assert.ok(c.has(third.id) && c.has(c.active));
  assert.equal(c.active, a.active, 'при совпадении времени создания восстановлена основная очередь');
  // Повреждение уже после запуска: чтение убирает коллекцию, остальные целы.
  writeFileSync(join(data, 'collections', `${third.id}.json`), 'x');
  assert.throws(() => c.read(third.id), e => e.status === 410);
  assert.ok(!c.has(third.id) && c.list().length === 1);
});

test('повреждённые записи не мешают загрузить уцелевшие ролики и собрать ссылки на кеш', () => {
  const data = temp();
  const store = open(data);
  const file = join(store.dir, store.active + '.json');
  const input = JSON.stringify({ ...store.read(store.active), items: [null, item(1), {}, item(2)] });
  writeFileSync(file, input);
  const restored = open(data);
  assert.equal(restored.list()[0].count, 2);
  assert.deepEqual(restored.read(store.active).items, items(2, 1));
  assert.deepEqual(restored.allItems(), items(2, 1));
  assert.equal(readFileSync(file, 'utf8'), input, 'загрузка не перезаписывает исходный файл');
});

test('повреждённая соседняя коллекция не подменяет очередь при удалении активной', () => {
  const data = temp();
  const store = open(data);
  const active = store.active;
  store.save(items(2));
  const broken = store.create('Вторая', items(1, 10));
  const spare = store.create('Третья', items(1, 20));
  writeFileSync(join(store.dir, broken.id + '.json'), '{');
  // Сервер меняет живую очередь лишь после успешного чтения соседней.
  assert.throws(() => store.read(store.remove(active)), error => error.status === 410);
  assert.equal(store.active, active);
  assert.ok(!store.has(broken.id));
  store.save(items(3));
  const restored = open(data);
  assert.deepEqual(restored.read(active).items, items(3));
  assert.deepEqual(restored.read(spare.id).items, items(1, 20));
});

test('повреждённый файл активной коллекции восстанавливается из живой очереди', () => {
  const store = open(temp());
  const active = store.active;
  store.save(items(2));
  const other = store.create('Соседняя', items(1, 10));
  writeFileSync(join(store.dir, active + '.json'), '{');
  assert.throws(() => store.read(active), error => error.status === 410);
  store.save(items(3));
  assert.equal(store.active, active);
  assert.deepEqual(store.read(active).items, items(3));
  assert.deepEqual(store.read(other.id).items, items(1, 10));
});

test('ошибка чтения файла не превращает его в повреждённый и не стирает состав', () => {
  const store = open(temp());
  const other = store.create('Вторая', items(1, 10));
  const file = join(store.dir, other.id + '.json');
  renameSync(file, file + '.hold');
  mkdirSync(file);
  assert.throws(() => store.rename(other.id, 'Новое имя'), { code: 'EISDIR' });
  assert.ok(!existsSync(file + '.bad'));
  assert.equal(store.list()[1].name, 'Вторая');
  rmSync(file, { recursive: true });
  renameSync(file + '.hold', file);
  assert.deepEqual(store.read(other.id).items, items(1, 10));
});

test('лимиты: коллекции и сохранение длинной очереди без обрезки', () => {
  const store = open(temp());
  for (let i = store.count; i < MAX_COLLECTIONS; i++) store.create(`К ${i}`);
  assert.equal(store.count, MAX_COLLECTIONS);
  assert.throws(() => store.create('лишняя'), /200/);
  assert.throws(() => store.duplicate(store.active), /200/);
  store.save(items(2000));
  assert.throws(() => store.save(items(2001)), /2000/);
  assert.deepEqual(store.read(store.active).items, items(2000));
});

test('запись атомарна: временных файлов не остаётся', () => {
  const data = temp();
  const store = open(data);
  for (let i = 0; i < 20; i++) store.save(items(i));
  assert.deepEqual(readdirSync(join(data, 'collections')).filter(n => n.endsWith('.tmp')), []);
});

// ---- API на настоящем сервере ----
const port = Number(process.env.VRCAST_TEST_PORT || 38717) + 700;
const call = (method, path, body) => fetch(`http://127.0.0.1:${port}${path}`, { method, headers: { 'Content-Type': 'application/json' }, body: body === undefined ? undefined : JSON.stringify(body) });
const getJson = async (method, path, body) => { const r = await call(method, path, body); return { status: r.status, body: await r.json() }; };
const startServer = async data => {
  const child = spawn(process.execPath, ['src/server.js'], { cwd: new URL('..', import.meta.url), windowsHide: true, stdio: 'ignore',
    env: { ...process.env, VRCAST_PORT: String(port), VRCAST_DATA_DIR: data, VRCAST_NO_OPEN: '1',
      VRCAST_NO_TOOL_DOWNLOAD: '1', VRCAST_NO_GPU: '1', VRCAST_TOOLS_DIR: join(data, 'no-tools') } });
  for (let i = 0; i < 100; i++) { if (await call('GET', '/api/status?logs=0').then(r => r.ok, () => false)) return child; await new Promise(r => setTimeout(r, 150)); }
  child.kill(); throw new Error('сервер не поднялся');
};
const stopServer = child => new Promise(resolve => { child.once('exit', resolve); child.kill(); setTimeout(resolve, 3000); });

test('API: миграция при старте, создание, переключение, гонка, переименование, удаление, перезапуск', { timeout: 120000 }, async () => {
  const data = temp();
  writeFileSync(join(data, 'queue.json'), JSON.stringify(items(3)));
  writeFileSync(join(data, 'templates.json'), JSON.stringify([{ id: 't', name: 'Музыка', items: items(2, 40), settings: { loopMode: 'one' } }]));
  let server = await startServer(data);
  try {
    let r = await getJson('GET', '/api/collections');
    assert.equal(r.status, 200);
    assert.deepEqual(Object.keys(r.body).sort(), ['active', 'collections']);
    assert.deepEqual(r.body.collections.map(c => [c.name, c.count]), [['Основная', 3], ['Музыка', 2]]);
    assert.deepEqual(Object.keys(r.body.collections[0]).sort(), ['count', 'cover', 'durationSec', 'id', 'name', 'updatedAt']);
    assert.equal(r.body.collections[0].durationSec, 180);
    const [main, music] = r.body.collections.map(c => c.id);
    assert.equal(r.body.active, main);

    let state = (await getJson('GET', '/api/status?logs=0')).body;
    assert.equal(state.queue.length, 3, 'очередь = активная коллекция');
    assert.deepEqual(Object.keys(state.collections).sort(), ['active', 'collections']);
    assert.deepEqual(Object.keys(state.collections.collections[0]).sort(), ['count', 'id', 'name']);

    // Добавление идёт в активную коллекцию.
    assert.equal((await getJson('POST', '/api/queue/import', { items: [item(90)] })).body.added, 1);
    assert.equal((await getJson('GET', '/api/collections')).body.collections[0].count, 4);
    assert.equal(JSON.parse(readFileSync(join(data, 'collections', `${main}.json`), 'utf8')).items.length, 4);

    r = await getJson('POST', '/api/collections', { name: '  Фильмы ' });
    assert.equal(r.status, 201);
    assert.equal(r.body.collections.at(-1).name, 'Фильмы');
    const films = r.body.active;
    assert.equal(r.body.collections.find(c => c.id === films).count, 0);
    assert.equal((await getJson('GET', '/api/status?logs=0')).body.queue.length, 0, 'новая коллекция пуста');
    assert.equal((await getJson('POST', '/api/collections', { name: 'Фильмы' })).body.collections.at(-1).name, 'Фильмы 2');
    assert.equal((await getJson('POST', '/api/collections', { name: '' })).status, 400);
    assert.equal((await getJson('POST', '/api/collections', { name: 'x'.repeat(61) })).status, 400);

    // Гонка: два переключения подряд без ожидания — выигрывает последнее, ничего не теряется.
    const [one, two] = await Promise.all([call('POST', `/api/collections/${music}/activate`), call('POST', `/api/collections/${main}/activate`)]);
    assert.equal(one.status, 200); assert.equal(two.status, 200);
    r = await getJson('GET', '/api/collections');
    state = (await getJson('GET', '/api/status?logs=0')).body;
    assert.equal(state.collections.active, r.body.active);
    assert.equal(state.queue.length, r.body.collections.find(c => c.id === r.body.active).count, 'очередь соответствует активной');
    assert.deepEqual(r.body.collections.map(c => c.count).slice(0, 2), [4, 2], 'содержимое целое');
    await getJson('POST', `/api/collections/${music}/activate`);
    assert.equal((await getJson('GET', '/api/status?logs=0')).body.queue.length, 2);
    assert.equal((await getJson('GET', '/api/status?logs=0')).body.config.loopMode, 'one', 'режим повтора коллекции применён');

    assert.equal((await getJson('PATCH', `/api/collections/${music}`, { name: 'Песни' })).body.collections[1].name, 'Песни');
    assert.equal((await getJson('PATCH', `/api/collections/${music}`, { name: ' ' })).status, 400);
    assert.equal((await getJson('PATCH', '/api/collections/нет', { name: 'a' })).status, 404);
    const dup = await getJson('POST', `/api/collections/${music}/duplicate`);
    assert.equal(dup.status, 201);
    assert.ok(dup.body.collections.some(c => c.name === 'Песни копия' && c.count === 2));

    const folder = (await getJson('GET', '/api/collections/folder')).body;
    assert.equal(folder.path, join(data, 'collections'));
    assert.equal((await getJson('POST', '/api/collections/open-folder')).status, 200);

    // Экспорт/импорт на месте; импорт как новая коллекция.
    const exported = (await getJson('GET', '/api/queue/export')).body;
    assert.equal(exported.items.length, 2);
    const imported = await getJson('POST', '/api/queue/import', { ...exported, asCollection: true, name: 'Из файла' });
    assert.equal(imported.body.added, 2);
    r = (await getJson('GET', '/api/collections')).body;
    assert.equal(r.collections.find(c => c.id === r.active).name, 'Из файла');
    assert.equal(r.collections.find(c => c.id === music).count, 2, 'старая коллекция не тронута');

    // Удаление активной: активной становится соседняя.
    const doomed = r.active;
    const del = await getJson('DELETE', `/api/collections/${doomed}`);
    assert.equal(del.status, 200);
    assert.ok(!del.body.collections.some(c => c.id === doomed));
    assert.ok(del.body.collections.some(c => c.id === del.body.active));
    assert.equal((await getJson('DELETE', '/api/collections/нет')).status, 404);
    await stopServer(server);

    // Перезапуск: всё на месте.
    server = await startServer(data);
    const after = (await getJson('GET', '/api/collections')).body;
    assert.deepEqual(after.collections.map(c => c.id), del.body.collections.map(c => c.id));
    assert.equal(after.active, del.body.active);
    assert.equal((await getJson('GET', '/api/status?logs=0')).body.queue.length, after.collections.find(c => c.id === after.active).count);
    assert.ok(existsSync(join(data, 'queue.json.migrated')));
  } finally { await stopServer(server); }
});

test('API: очистка неактивной и активной, обложка, удаление последней, пустая коллекция переживает перезапуск, превью не трогают чужие', { timeout: 120000 }, async () => {
  const data = temp();
  mkdirSync(join(data, 'thumbs'), { recursive: true });
  writeFileSync(join(data, 'thumbs', 'чужое.jpg'), 'jpg'); // превью ролика из неактивной коллекции
  writeFileSync(join(data, 'queue.json'), JSON.stringify([item(1, { thumbnail: 'https://i.ytimg.com/a.jpg' })]));
  writeFileSync(join(data, 'templates.json'), JSON.stringify([
    { id: 'b', name: 'Битая обложка', items: [item(2, { id: 'чужое', thumbnail: '/thumbs/нет.jpg' }), item(3, { thumbnail: 'https://i.ytimg.com/c.jpg' })] },
    { id: 'c', name: 'Свой файл', items: [item(4, { id: 'чужое', thumbnail: '/thumbs/чужое.jpg' })] },
    { id: 'd', name: 'Три', items: items(3, 20) },
  ]));
  let server = await startServer(data);
  try {
    let r = (await getJson('GET', '/api/collections')).body;
    const [main, broken, own, three] = r.collections;
    assert.equal(main.cover, 'https://i.ytimg.com/a.jpg', 'обложка из ссылки');
    assert.equal(broken.cover, 'https://i.ytimg.com/c.jpg', 'файла нет — берём следующий ролик');
    assert.equal(own.cover, '/thumbs/чужое.jpg', 'существующий файл');
    assert.equal(three.cover, null, 'без превью — без обложки, ничего не выдумывается');

    // Очистка неактивной: переключения нет, файл коллекции пуст, остальные целы.
    r = await getJson('POST', `/api/collections/${three.id}/clear`);
    assert.equal(r.status, 200);
    assert.equal(r.body.active, main.id);
    assert.equal(r.body.collections.find(c => c.id === three.id).count, 0);
    assert.equal(JSON.parse(readFileSync(join(data, 'collections', `${three.id}.json`), 'utf8')).items.length, 0);
    assert.equal(r.body.collections.find(c => c.id === broken.id).count, 2);
    assert.equal((await getJson('GET', '/api/status?logs=0')).body.queue.length, 1, 'экранная очередь та же');

    // Переключение на коллекцию с битым превью не трогает файлы чужих коллекций.
    await getJson('POST', `/api/collections/${broken.id}/activate`);
    await new Promise(resolve => setTimeout(resolve, 600));
    assert.ok(existsSync(join(data, 'thumbs', 'чужое.jpg')), 'превью неактивной коллекции осталось');
    const brokenState = (await getJson('GET', '/api/status?logs=0')).body.queue;
    assert.equal(brokenState[0].thumbnail, '', 'битая ссылка на /thumbs не висит');
    assert.equal(brokenState[1].thumbnail, 'https://i.ytimg.com/c.jpg', 'ссылка из данных осталась');

    // Очистка активной.
    r = await getJson('POST', `/api/collections/${broken.id}/clear`);
    assert.equal(r.body.collections.find(c => c.id === broken.id).count, 0);
    assert.equal((await getJson('GET', '/api/status?logs=0')).body.queue.length, 0);

    // Удаляем все подряд, включая последнюю: появляется пустая «Основная».
    let state = r.body;
    for (const c of state.collections) state = (await getJson('DELETE', `/api/collections/${c.id}`)).body;
    assert.deepEqual(state.collections.map(c => [c.name, c.count]), [['Основная', 0]]);
    assert.equal(state.active, state.collections[0].id);
    const emptyId = state.active;
    await stopServer(server);

    // Перезапуск: пустая остаётся пустой, из *.migrated ничего не воскресает.
    server = await startServer(data);
    r = (await getJson('GET', '/api/collections')).body;
    assert.deepEqual(r.collections.map(c => [c.id, c.count, c.cover]), [[emptyId, 0, null]]);
    assert.equal((await getJson('GET', '/api/status?logs=0')).body.queue.length, 0);
  } finally { await stopServer(server); }
});
