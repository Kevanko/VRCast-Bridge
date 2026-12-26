// Разметка и логика управления качеством без запуска приложения и кодирования.
// Ловит самое неприятное при переделках разметки — код ищет элемент, которого уже нет, и окно замирает.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../public/${name}`, import.meta.url), 'utf8');
const html = read('index.html'), app = read('app.js'), css = read('styles.css');

test('просмотр списка телефонов сам по себе не открывает сетевой доступ', () => {
  assert.match(html, /<select id="phoneAccess">/);
  assert.match(html, /id="phoneCard" hidden/);
  const paint = app.slice(app.indexOf('async function paintPhone('), app.indexOf("$('#phoneAccess').addEventListener('change'"));
  assert.ok(paint.includes('paintPairedList()'));
  assert.doesNotMatch(paint, /api\/config|saveConfig\(/);
});
const ids = new Set([...html.matchAll(/\bid="([^"]+)"/g)].map(m => m[1]));

test('app.js обращается только к тем #id, что есть в index.html или создаются кодом', () => {
  // Элементы, которые app.js создаёт сам (окно выбора серий, строки очереди, плашки).
  const created = new Set(['animeEpisode', 'animeScope', 'animeQuality', 'animeSize', 'animeTeam']);
  const used = new Set([...app.matchAll(/\$\('#([A-Za-z][\w-]*)'\)/g)].map(m => m[1]));
  for (const m of app.matchAll(/\$\$?\('#([A-Za-z][\w-]*)[ ,)\]]/g)) used.add(m[1]);
  const missing = [...used].filter(id => !ids.has(id) && !created.has(id));
  assert.deepEqual(missing, [], `в index.html нет: ${missing.join(', ')}`);
});

test('главная кнопка одна: «Показать в VRChat» запускает показ, на вкладке «Экран» второго старта нет', () => {
  assert.match(html, /id="goLiveLabel">Показать в VRChat</);
  assert.match(html, /id="stopLive"[^>]*>[\s\S]*?Остановить показ/);
  assert.ok(!/Показать в эфире|Начать эфир/.test(html), 'старые подписи кнопок старта убраны');
  // кнопка на панели «Экран» только применяет изменения к идущему показу и по умолчанию скрыта
  assert.match(html, /id="panelApply" hidden>[\s\S]*?id="applyCapture"[^>]*>Применить в показе</);
});

test('вместо меню аудитории — статус доставки, ручной выбор спрятан в «Дополнительно»', () => {
  assert.match(html, /id="deliveryButton"/);
  assert.ok(!/id="audienceButton"/.test(html));
  const advanced = html.slice(html.indexOf('id="deliveryAdvanced"'), html.indexOf('id="deliveryAdvanced"') + 2500);
  for (const mode of ['local', 'tunnel', 'remote']) assert.ok(advanced.includes(`data-output="${mode}"`), `способ ${mode} доступен`);
  assert.match(html, /id="deliveryFix"[^>]*>Включить для друзей</);
  assert.match(app, /\/api\/delivery\/auto/);
  assert.match(app, /\/api\/link\/check/);
});

test('смена маршрута блокирует запуск до ответа, другие настройки не перезаписывают адрес', async () => {
  const payload = app.slice(app.indexOf('function configPayload('), app.indexOf('async function saveConfig('));
  assert.doesNotMatch(payload, /outputMode|activeServerId|tunnelProvider/);
  const ui = { status: { running: false } }, start = {};
  const requests = [];
  let release;
  const ctx = { ui, $: () => start, $$: () => [], chooseOutput() {},
    render(state) { ui.status = state; },
    api(url, opts) { requests.push([url, JSON.parse(opts.body)]); return new Promise(resolve => { release = resolve; }); } };
  vm.runInNewContext(app.slice(app.indexOf('async function saveDelivery('), app.indexOf("$$('#audienceMenu [data-output]').forEach(button=>button.addEventListener")) +
    app.slice(app.indexOf('async function начатьЭфир('), app.indexOf('async function показатьВVRChat(')), ctx);
  const wait = ctx.saveDelivery('tunnel');
  assert.equal(start.disabled, true);
  assert.equal(await ctx.начатьЭфир(), false);
  await ctx.saveDelivery('local');
  assert.deepEqual(requests, [['/api/config', { outputMode: 'tunnel', deliveryAuto: false }]]);
  release({ config: { outputMode: 'tunnel' } });
  await wait;
  assert.equal(ui.status.config.outputMode, 'tunnel');
  assert.equal(ui.savingDelivery, false);
});

test('пресеты качества раскладываются на существующие параметры', () => {
  for (const preset of ['auto', 'eco', 'max']) assert.ok(html.includes(`data-preset="${preset}"`), preset);
  const table = app.slice(app.indexOf('const ПРЕСЕТЫ='), app.indexOf('function presetOf'));
  assert.match(table, /auto:\{[^}]*q:'720p'[^}]*fps:30[^}]*b:0/);
  assert.match(table, /eco:\{[^}]*q:'480p'[^}]*b:1500/);
  assert.match(table, /max:\{[^}]*q:'1080p'[^}]*b:8000/);
  // тонкие настройки остались внутри того же окошка
  const menu = html.slice(html.indexOf('id="playerMenu"'), html.indexOf('</details>', html.indexOf('id="qualityAdvanced"')));
  const phone = read('m/index.html');
  for (const page of [html, phone]) assert.ok(page.includes('src="/m/quality.js'));
  for (const section of [menu, phone]) {
    for (const id of ['quality', 'fps', 'videoBitrate', 'qualityStatus', 'qualityNotice']) assert.ok(section.includes(`id="${id}"`), id);
    assert.doesNotMatch(section, /id="media(Quality|Fps)"/);
  }
  const payload = app.slice(app.indexOf('function configPayload('), app.indexOf('async function saveConfig('));
  assert.doesNotMatch(payload, /videoBitrate|mediaQuality|mediaFps/, 'постороннее сохранение не обходит применение битрейта');
  const saved = app.slice(app.indexOf('const qualitySaver='), app.indexOf('function chooseQuality('));
  assert.ok(saved.indexOf("!$('#playerMenu').hidden") >= 0 && saved.indexOf("!$('#playerMenu').hidden") < saved.indexOf('toast('),
    'в открытом меню результат не дублируется тостом поверх настроек');
});

const sandbox = { window: {}, setTimeout, clearTimeout };
vm.runInNewContext(read('m/quality.js'), sandbox);
const quality = sandbox.window.vrcastQuality;

test('задержка туннеля не показывает ложный ноль при отсутствии меток в плейлисте', () => {
  assert.equal(quality.tunnelDelay({ audienceLatencySec: null, audienceLatencyMaxSec: null }), '');
  assert.equal(quality.tunnelDelay(), '');
  assert.equal(quality.tunnelDelay({ audienceLatencySec: 2, audienceLatencyMaxSec: 2 }), 'Задержка через туннель ≈ 2 с');
  assert.equal(quality.tunnelDelay({ audienceLatencySec: 0.5, audienceLatencyMaxSec: 3 }), 'Задержка через туннель ≈ 0,5–3 с');
});

test('старые настройки остаются раздельными до выбора общего значения', async () => {
  const config = { quality: '480p', fps: 60, mediaQuality: '1080p', mediaFps: 30, videoBitrate: 8000 };
  assert.deepEqual({ ...quality.settings(config) }, { quality: '1080p', fps: 60, videoBitrate: 8000 });
  const sent = [];
  const saver = quality.createSaver(async patch => sent.push({ ...patch }), () => {}, assert.fail);
  saver.edit({ videoBitrate: '1500' });
  await saver.flush();
  saver.edit({ quality: '720p' });
  saver.edit({ fps: '30' });
  await saver.flush();
  assert.deepEqual(sent, [
    { videoBitrate: 1500, applyLive: true },
    { quality: '720p', mediaQuality: '720p', fps: 30, mediaFps: 30, applyLive: true },
  ]);
});

test('опоздавшее сохранение не сбрасывает следующий выбор, отказ сбрасывает черновик', async () => {
  const sent = [], saved = [];
  let release;
  const slow = new Promise(resolve => { release = resolve; });
  const saver = quality.createSaver(async patch => {
    sent.push(patch.videoBitrate);
    if (sent.length === 1) await slow;
  }, (_, patch, last) => saved.push([patch.videoBitrate, last, saver.draft?.videoBitrate]), assert.fail);
  saver.edit({ videoBitrate: 1500 });
  const done = saver.flush();
  saver.edit({ videoBitrate: 4500 });
  assert.equal(saver.flush(), done);
  release();
  assert.equal(await done, true);
  assert.deepEqual(sent, [1500, 4500]);
  assert.deepEqual(saved, [[1500, false, 4500], [4500, true, undefined]]);
  const errors = [];
  const failed = quality.createSaver(async () => { throw new Error('409'); }, assert.fail, e => errors.push(e.message));
  failed.edit({ fps: 60 });
  assert.equal(await failed.flush(), false);
  assert.equal(failed.draft, null);
  assert.deepEqual(errors, ['409']);
});

test('выбор частоты кадров во время сохранения не возвращает битрейт, уже изменённый с другого устройства', async () => {
  const config = {}, sent = [];
  let release;
  const slow = new Promise(resolve => { release = resolve; });
  const saver = quality.createSaver(async patch => {
    sent.push({ ...patch });
    Object.assign(config, patch);
    if (sent.length === 1) await slow;
  }, () => {}, assert.fail);
  saver.edit({ videoBitrate: 1500 });
  const done = saver.flush();
  assert.equal(saver.flush(), done, 'запуск должен дождаться ответа');
  saver.edit({ fps: 30 });
  assert.equal(saver.draft.videoBitrate, 1500);
  config.videoBitrate = 8000;
  release();
  assert.equal(await done, true);
  assert.deepEqual(sent[1], { fps: 30, mediaFps: 30, applyLive: true });
  assert.equal(config.videoBitrate, 8000);
});

// Настоящие обработчики пульта с подменой DOM и HTTP, без запуска трансляции.
function phoneControls() {
  const page = read('m/index.html'), requests = [];
  const element = () => ({
    dataset: {}, style: { setProperty() {} }, classList: { toggle() {} }, setAttribute() {}, append() {},
    addEventListener(event, handler) { this[event] = handler; },
  });
  const fields = Object.fromEntries([...page.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => [id, element()]));
  const document = { documentElement: element(), getElementById: id => fields[id], createElement: element,
    querySelector: element, querySelectorAll: () => [] };
  const context = vm.createContext({
    document, location: { hash: '' }, window: {}, AbortController, setInterval() {}, setTimeout() {}, clearTimeout() {},
    async fetch(path, options) {
      if (path === '/api/lan-info') return new Promise(() => {});
      requests.push([path, JSON.parse(options.body)]);
      return { ok: true, json: async () => context.snapshot };
    },
  });
  for (const script of ['m/quality.js', 'm/m.js']) vm.runInContext(read(script), context);
  const show = snapshot => {
    context.snapshot = snapshot;
    vm.runInContext('state = snapshot; render()', context);
  };
  return { fields, show, document, page, requests, context };
}

test('пульт обновляет выбранный битрейт при изменении с ПК, даже если на списке остался фокус', () => {
  const { fields, show, document } = phoneControls();
  show({ config: { outputMode: 'local', videoBitrate: 1500 } });
  document.activeElement = fields.videoBitrate;
  show({ config: { outputMode: 'local', videoBitrate: 8000 } });
  assert.equal(fields.videoBitrate.value, '8000');
});

test('пульт отправляет выбор канала и частоты вместе до запуска', async () => {
  const { fields, show, requests } = phoneControls();
  show({ config: { outputMode: 'local' } });
  fields.output.value = 'tunnel';
  fields.output.change();
  fields.fps.value = '60';
  fields.fps.change();
  await fields.bStart.click();
  assert.deepEqual(requests, [
    ['/api/config', { outputMode: 'tunnel', fps: 60, mediaFps: 60, applyLive: true }],
    ['/api/start/queue', {}],
  ]);
});

test('забытый пульт отключает поток событий и не выполняет ожидающие команды после ответа', async () => {
  const { fields, show, requests, context } = phoneControls();
  show({ config: { videoBitrate: 8000 } });
  const signal = vm.runInContext('abort.signal', context);
  fields.videoBitrate.value = '1500';
  fields.videoBitrate.change();
  const start = fields.bStart.click();
  fields.fps.value = '60';
  fields.fps.change();
  fields.bForget.click();
  await start;
  assert.deepEqual(requests.map(([path]) => path), ['/api/config']);
  assert.equal(signal.aborted, true);
  assert.equal(vm.runInContext('state', context), null);
});

test('пульт передаёт 400% громкости очереди и скрывает её управление при показе экрана', async () => {
  const { fields, show, requests, page } = phoneControls();
  show({ running: true, activeKind: 'queue', config: { mediaVolume: 4 } });
  assert.equal(page.match(/id="vol"[^>]*max="(\d+)"/)?.[1], '400');
  assert.equal(fields.volText.textContent, '400%');
  await fields.vol.change();
  assert.deepEqual(requests, [['/api/playback', { action: 'volume', volume: 4 }]]);
  for (const [kind, screen] of [['screen', true], ['queue', false]]) {
    show({ running: true, activeKind: kind });
    for (const id of ['transport', 'queueSound', 'screenStart']) assert.equal(fields[id].hidden, screen, id);
    assert.equal(fields.bStop.hidden, false);
  }
});

test('пульт подтверждает загрузку только после успеха всех файлов', async () => {
  const { fields, context } = phoneControls();
  context.XMLHttpRequest = class {
    upload = {};
    open() {}
    send(file) { this.status = file.status; this.responseText = '{"error":"413"}'; this.onload(); }
  };
  const valid = { name: 'ok.mp4', status: 200 };
  fields.addFiles.files = [{ name: 'large.mp4', status: 413 }, valid];
  await fields.addFiles.change();
  assert.equal(fields.toast.className, 'bad');
  assert.match(fields.toast.textContent, /large\.mp4.*413/);
  fields.addFiles.files = [valid];
  await fields.addFiles.change();
  assert.equal(fields.toast.textContent, 'Файлы добавлены');
});

test('в эфире видны действующие параметры и ограничение, в простое параметры следующего запуска', () => {
  const config = { quality: '1080p', fps: 60, videoBitrate: 8000 };
  const performance = {
    outputProfile: { quality: '720p', fps: 30, bitrateKbps: 4500 },
    desiredProfile: { quality: '1080p', fps: 60, bitrateKbps: 8000 },
    targetBitrateKbps: 1500, pendingProfile: true, bitrateLimited: true,
  };
  const live = quality.status({ running: true, performance, config });
  assert.equal(live.label, '720p · 30');
  assert.match(live.caption, /4,5 → 1,5 Мбит\/с/);
  const updated = quality.status({ running: true, config,
    performance: { ...performance, outputProfile: { ...performance.outputProfile, bitrateKbps: 1500 } } });
  assert.match(updated.caption, /битрейт 1,5 Мбит\/с/);
  assert.match(live.notice, /следующем запуске/);
  assert.match(live.notice, /снижен/);
  const idle = quality.status({ running: false, performance: { ...performance, pendingProfile: false, bitrateLimited: false }, config });
  assert.equal(idle.label, '1080p · 60');
  assert.match(idle.caption, /8 Мбит\/с/);
  assert.equal(idle.notice, '');
});

test('карточка очереди: звук, субтитры, размер; файлы субтитров привязываются к ролику', () => {
  assert.match(app, /\/api\/queue\/\$\{encodeURIComponent\(id\)\}\/tracks/);
  for (const part of ['data-trk="audio"', 'data-trk="sub"', 'data-substyle']) assert.ok(app.includes(part), part);
  for (const size of ["'small','Мелкие'", "'normal','Обычные'", "'large','Крупные'"]) assert.ok(app.includes(size), size);
  assert.match(app, /ЭТО_СУБТИТРЫ=\/\\\.\(srt\|ass\|ssa\|vtt\)\$\/i/);
  assert.match(app, /Русские|ЯЗЫКИ/);
});

test('сохранённые темы остаются рабочими: все девять id есть в выборе и в словаре цветов', () => {
  const choices = [...html.matchAll(/data-theme-choice="([\w-]+)"/g)].map(m => m[1]);
  const known = ['midnight', 'minimal', 'minimal-light', 'stage', 'terminal', 'matrix', 'night', 'broadcast', 'projector'];
  assert.deepEqual([...choices].sort(), [...known].sort());
  const table = app.slice(app.indexOf('const ТЕМЫ='), app.indexOf('function применитьТему'));
  for (const id of known) assert.ok(new RegExp(`['"]?${id}['"]?:'#`).test(table), id);
  // три основные видны сразу, остальные — под «Ещё оформление»
  const more = html.slice(html.indexOf('id="moreLook"'));
  for (const id of ['stage', 'terminal', 'matrix', 'night', 'broadcast', 'projector']) assert.ok(more.indexOf(`data-theme-choice="${id}"`) > 0, id);
  for (const id of ['midnight', 'minimal', 'minimal-light']) assert.ok(html.indexOf(`data-theme-choice="${id}"`) < html.indexOf('id="moreLook"'), id);
});

test('осиротевший CSS от «Моих списков» и «Трёх шагов» удалён', () => {
  for (const dead of ['.template-', '.current-list', '.templates-anchor', '#templatesButton', '.new-template', '.wordmark']) {
    assert.ok(!css.includes(dead), `в styles.css остался ${dead}`);
  }
  assert.ok(!/\.steps[ {,.:]/.test(css));
});

test('у кнопок-значков есть подпись для экранного диктора', () => {
  for (const id of ['previewMute', 'previewToggle', 'stopLive', 'untrustedClose', 'openSettings', 'closeSettings', 'closeLogs']) {
    assert.match(html, new RegExp(`id="${id}"[^>]*aria-label="[^"]+"`), id);
  }
  assert.match(css, /prefers-reduced-motion:reduce/);
});

test('коллекции: один переключатель и окошко с действиями, экспорт и импорт перенесены внутрь', () => {
  for (const id of ['collectionButton', 'collectionMenu', 'collectionList', 'collectionNew', 'collectionNewName', 'collectionFolder', 'exportQueue', 'importQueue']) assert.ok(ids.has(id), id);
  assert.ok(!ids.has('clearQueue'), 'очистка — действие строки, а не отдельная кнопка (без дубля)');
  const menu = html.slice(html.indexOf('id="collectionMenu"'), html.indexOf('id="pickLocal"'));
  for (const id of ['exportQueue', 'importQueue', 'collectionFolder']) assert.ok(menu.includes(`id="${id}"`), `${id} в окошке коллекций`);
  for (const route of ['/activate', '/duplicate', '/clear', "method:'PATCH'", "method:'DELETE'", '/api/collections/open-folder']) assert.ok(app.includes(route), route);
});

test('коллекции: у строки обложка и действия «очистить» и «удалить» для любой, пустая — «пусто» без нуля', () => {
  assert.match(app, /class="coll-art"/);
  assert.match(app, /data-act="clear"/);
  assert.match(app, /число\?штук\(число,РОЛИКИ\):'пусто'/, 'для пустой — тихое «пусто», не «0 роликов»');
  assert.ok(!app.includes('Последнюю коллекцию удалить нельзя'), 'последнюю удалить можно');
  assert.match(html, /id="i-clear"/);
  assert.match(css, /\.coll-list\{[^}]*overflow-y:auto/, 'длинный список прокручивается');
  assert.match(css, /\.coll-list\{[^}]*max-height/);
});

test('шапка без лишнего: нет версии, часов эфира и дублей статуса «Готово»', () => {
  for (const dead of ['appVersion', 'liveClock', 'streamHealth', 'encoderLabel', 'linkState', 'monitorBadge', 'queueSummary']) assert.ok(!html.includes(`id="${dead}"`), dead);
});
