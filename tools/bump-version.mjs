// Единый номер версии: источник правды — package.json.
//   node tools/bump-version.mjs 0.62.0   — проставить во всех файлах
//   node tools/bump-version.mjs --check  — проверить, что везде одинаково (код 1, если нет)
// Версия лаунчера берётся самой сборкой из csproj, в Program.cs её нет.
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { join } from 'node:path';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const path = name => join(ROOT, name);
const read = name => readFileSync(path(name), 'utf8');

// Каждое место: файл, регулярное выражение с группой-версией и как собрать замену.
// Для package-lock меняем только версию самого пакета (первые два вхождения), не зависимостей.
const JSON_VERSION = /("name": "vrcast-bridge",\s*"version": ")([0-9.]+)(")/;
const targets = [
  { file: 'package.json', re: /("version": ")([0-9.]+)(")/, count: 1 },
  { file: 'desktop/package.json', re: /("version": ")([0-9.]+)(")/, count: 1 },
  { file: 'package-lock.json', re: JSON_VERSION, all: true },
  { file: 'desktop/package-lock.json', re: JSON_VERSION, all: true },
  { file: 'src/server.js', re: /(APP_VERSION = process\.env\.VRCAST_TEST_VERSION \|\| ')([0-9.]+)(')/, count: 1 },
  { file: 'launcher/VRCastBridge.Launcher.csproj', re: /(<Version>)([0-9.]+)(<\/Version>)/, count: 1 },
  { file: 'launcher/VRCastBridge.Launcher.csproj', re: /(<FileVersion>)([0-9.]+?)(\.0<\/FileVersion>)/, count: 1 },
  { file: 'launcher/VRCastBridge.Launcher.csproj', re: /(<AssemblyVersion>)([0-9.]+?)(\.0<\/AssemblyVersion>)/, count: 1 },
];

const found = [];
const mode = process.argv[2];
const version = mode && mode !== '--check' ? mode : null;
if (version && !/^\d+\.\d+\.\d+$/.test(version)) {
  console.error('Версия должна быть вида X.Y.Z');
  process.exit(2);
}

const contents = new Map();
for (const target of targets) {
  let text = contents.get(target.file) ?? read(target.file);
  const first = text.match(target.re);
  if (!first) { console.error(`Не нашёл версию в ${target.file}: ${target.re}`); process.exit(2); }
  found.push([target.file, first[2]]);
  if (version) {
    text = text.replace(target.all ? new RegExp(target.re.source, "g") : target.re, (_, a, _v, c) => `${a}${version}${c}`);
    contents.set(target.file, text);
  }
}

if (version) {
  for (const [file, text] of contents) writeFileSync(path(file), text);
  console.log(`Версия ${version} проставлена: ${[...contents.keys()].join(', ')}`);
  console.log(`Не забудьте docs/releases/${version}.md — без него CI не выпустит релиз.`);
} else {
  const expected = JSON.parse(read('package.json')).version;
  const bad = found.filter(([, value]) => value !== expected);
  for (const [file, value] of found) console.log(`${value === expected ? 'ok ' : 'ОШИБКА'} ${file}: ${value}`);
  if (bad.length) { console.error(`Версии расходятся с package.json (${expected})`); process.exit(1); }
}
