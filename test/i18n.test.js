import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const sandbox = { window: {} };
vm.runInNewContext(readFileSync(new URL('../public/m/en.js', import.meta.url), 'utf8'), sandbox);
const { exact, patterns } = sandbox.window.VRCAST_EN;
const holes = s => (s.match(/\{\}/g) || []).length;

test('английский словарь: перевод без кириллицы, подстановки совпадают, длинные шаблоны первыми', () => {
  assert.ok(Object.keys(exact).length > 700, 'словарь не пустой');
  for (const [ru, en] of Object.entries(exact)) {
    // Названия тем в кавычках («Минимализм») остаются как в программе.
    assert.ok(!/[А-Яа-яЁё]/.test(en.replace(/«[^»]*»/g, '')), `без кириллицы: ${ru} → ${en}`);
  }
  for (const [ru, en] of patterns) assert.equal(holes(ru), holes(en), `подстановки: ${ru} → ${en}`);
  const len = p => p[0].replace(/\{\}/g, '').length;
  for (let i = 1; i < patterns.length; i++) assert.ok(len(patterns[i - 1]) >= len(patterns[i]), `порядок: ${patterns[i][0]}`);
  assert.equal(exact['В эфире'], 'Live');
});

test('меню качества переводит метки текущего эфира и ограничения битрейта на английский', () => {
  const ctx = { window: { VRCAST_EN: sandbox.window.VRCAST_EN, alert() {}, confirm() {} },
    navigator: { language: 'en-US' }, document: { readyState: 'loading', addEventListener() {} }, MutationObserver: class {} };
  for (const name of ['i18n.js', 'quality.js']) vm.runInNewContext(readFileSync(new URL(`../public/m/${name}`, import.meta.url), 'utf8'), ctx);
  const { caption, notice } = ctx.window.vrcastQuality.status({ running: true, config: {},
    performance: { outputProfile: { quality: '720p', fps: 30 }, targetBitrateKbps: 1500, pendingProfile: true, bitrateLimited: true } });
  assert.equal(caption, 'Live · 720p · 30 fps · bitrate 1.5 Mbit/s');
  assert.doesNotMatch(notice, /[А-Яа-яЁё]/);
  assert.match(notice, /next stream/);
  assert.match(notice, /Bitrate/);
});

test('выбор языка ждёт ответа и обновляет подсветку даже без перезагрузки', async () => {
  const app = readFileSync(new URL('../public/app.js', import.meta.url), 'utf8');
  const buttons = ['auto', 'ru', 'en'].map(lang => ({
    dataset: { lang }, closest() { return this; },
    setAttribute(key, value) { this[key] = value; }, getAttribute(key) { return this[key]; },
  }));
  const group = { children: buttons, addEventListener(_, handler) { this.click = handler; } };
  const lang = { choice: 'auto', set(value) { this.choice = value; } };
  let accept, error;
  const ctx = { window: { vrcastLang: lang }, $: () => group, $$: () => buttons,
    setTimeout: fn => fn(), qualitySaver: { flush: () => true },
    api: () => new Promise(resolve => { accept = resolve; }), toast: message => { error = message; } };
  const helper = app.slice(app.indexOf('function paintRadios('), app.indexOf('function paintSegments('));
  const save = app.slice(app.indexOf('async function сохранитьВид('), app.indexOf('const сохранитьТему='));
  const code = app.slice(app.indexOf('function рисоватьЯзык('), app.indexOf("$('.font-picker').addEventListener"));
  vm.runInNewContext(helper + save + code, ctx);
  const pending = group.click({ target: buttons[1] });
  await Promise.resolve();
  assert.equal(lang.choice, 'auto');
  accept({});
  await pending;
  assert.equal(lang.choice, 'ru');
  assert.equal(buttons[1]['aria-checked'], 'true');
  assert.equal(buttons[0]['aria-checked'], 'false');
  ctx.api = async () => { throw new Error('offline'); };
  await group.click({ target: buttons[2] });
  assert.equal(error, 'offline');
  assert.equal(lang.choice, 'ru');
  assert.equal(buttons[1]['aria-checked'], 'true');
});
