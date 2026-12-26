// Переход со старой раскладки на новую — на собранном установщике и во
// временных папках (VRCAST_PROGRAM_DIR / VRCAST_DATA_DIR), живые данные в
// %LOCALAPPDATA% не затрагиваются. Видео не кодируется: PATH без ffmpeg, докачка
// утилит выключена. Продолжаем проверять восстановление файлов, запуск и откат.
// Установщик: dist\staging\VRCast Bridge.exe (tools/build-installer.ps1) или
// VRCAST_TEST_INSTALLER=<путь>. Нет файла — проверки пропускаются.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { randomInt } from 'node:crypto';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const INSTALLER = process.env.VRCAST_TEST_INSTALLER || join(ROOT, 'dist', 'staging', 'VRCast Bridge.exe');
const SKIP = process.platform !== 'win32' ? 'только Windows' : !existsSync(INSTALLER) && 'нет собранного установщика (tools/build-installer.ps1)';
const VERSION = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8')).version;
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

const write = (file, text = 'x') => { mkdirSync(join(file, '..'), { recursive: true }); writeFileSync(file, text); return file; };
async function freePort() {
  // Windows выдаёт соседние динамические порты. В конце диапазона все
  // повторные listen(0) могут оказаться выше допустимого для программы.
  for (let attempt = 0; attempt < 16; attempt++) {
    const port = await new Promise((resolve, reject) => {
      const s = createServer();
      s.once('error', error => {
        if (error.code === 'EADDRINUSE' || error.code === 'EACCES') resolve(null);
        else reject(error);
      }).listen(randomInt(20000, 32000), '127.0.0.1', () => {
        const { port } = s.address();
        s.close(() => resolve(port));
      });
    });
    if (port !== null) return port;
  }
  throw new Error('Нет свободного порта в диапазоне VRCast');
}

// Фальшивый «старый сервер»: отвечает на /api/status и пишет метку в stdout.
const FAKE_SERVER = `import { createServer } from 'node:http';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
const port = Number(process.env.VRCAST_PORT);
let probes = 0;
createServer((req, res) => {
  res.writeHead(200, { 'content-type': 'application/json' });
  if (req.url.startsWith('/api/status')) {
    // Проверяем, что пустой JSON и пустая версия не подтверждают готовность.
    if (++probes === 1) return res.end('{}');
    if (probes === 2) return res.end('{"appVersion":" "}');
    // Пути в launcher.log обезличены. Проверяем окружение самого сервера.
    writeFileSync(join(process.env.VRCAST_DATA_DIR, 'version-ready'), process.env.VRCAST_TOOLS_DIR || '');
  }
  res.end('{"appVersion":"0.0.1","running":false}');
})
  .listen(port, '127.0.0.1', () => console.log('FAKE-SERVER'));
`;

// Старая раскладка: инструменты и Node в данных, программа в runtime\<версия>.
function legacyLayout({ realNode = false, legacyServer = 'fake' } = {}) {
  const base = mkdtempSync(join(tmpdir(), 'vrcast-migr-'));
  const program = join(base, 'Programs', 'VRCast Bridge'), data = join(base, 'VRCastBridge');
  mkdirSync(program, { recursive: true });
  write(join(program, 'vrcast.installed'));
  write(join(data, 'config.json'), '{"port":4717,"marker":"keep-me"}');
  write(join(data, 'queue.json'), '[{"id":"a","sourceUrl":"https://example.invalid/video.mp4"}]');
  write(join(data, 'templates.json'), '[]');
  write(join(data, 'servers.json'), '[{"host":"example"}]');
  write(join(data, 'install.txt'), program);
  write(join(data, 'media-cache', 'a.mp4'), 'video');
  for (const n of [4718, 4740, 4767]) write(join(data, `mediamtx-${n}.yml`), 'cfg');
  write(join(data, 'hls', 'live.m3u8'), '#EXTM3U');
  // Текстовые заглушки нужны только для переноса. При обычном запуске
  // опрос версий попытался бы выполнить эти файлы как программы.
  if (!realNode || legacyServer === 'fake') {
    for (const name of ['yt-dlp.exe', 'cloudflared.exe']) write(join(data, 'tools', name), `legacy ${name}`);
  }
  write(join(data, 'tools', 'pinggy.exe'), 'legacy pinggy.exe');
  write(join(data, 'tools', 'ffmpeg.part'), 'half');
  if (realNode) { mkdirSync(join(data, 'node'), { recursive: true }); cpSync(process.execPath, join(data, 'node', 'node.exe')); }
  else write(join(data, 'node', 'node.exe'), 'fake-node');
  if (legacyServer === 'fake') {
    write(join(data, 'runtime', '0.0.1', 'src', 'server.js'), FAKE_SERVER);
    write(join(data, 'runtime', '0.0.1', 'public', 'index.html'), 'VRCast');
    write(join(data, 'runtime', '0.0.1', 'package.json'), '{"type":"module"}');
  }
  return { base, program, data, cleanup: () => rmSync(base, { recursive: true, force: true }) };
}

const environment = (layout, extra = {}) => ({
  SystemRoot: process.env.SystemRoot, TEMP: process.env.TEMP, TMP: process.env.TMP, USERPROFILE: process.env.USERPROFILE,
  PATH: `${process.env.SystemRoot}\\System32;${process.env.SystemRoot}`, // без ffmpeg: кодирование не запускается
  VRCAST_PROGRAM_DIR: layout.program, VRCAST_DATA_DIR: layout.data, VRCAST_NO_TOOL_DOWNLOAD: '1', VRCAST_NO_GPU: '1', VRCAST_NO_OPEN: '1', ...extra,
});

function prepare(layout, ...args) {
  const result = spawnSync(INSTALLER, ['--prepare', ...args], { env: environment(layout), windowsHide: true, timeout: 120000 });
  if (result.status !== 0) {
    const crash = join(layout.data, 'logs', 'crash.log');
    assert.fail(existsSync(crash) ? readFileSync(crash, 'utf8') : String(result.error || result.stderr || result.status));
  }
  return result;
}

// Полный запуск без окна: лаунчер поднимает сервер, ждёт готовности и выходит.
async function runHeadless(layout, extra = {}, afterUpdate = false) {
  const port = await freePort();
  const env = environment(layout, { VRCAST_PORT: String(port), ...extra });
  const args = ['--no-browser'];
  let exe = INSTALLER;
  if (afterUpdate) {
    exe = join(layout.program, 'VRCast Bridge.exe');
    cpSync(INSTALLER, exe);
    write(exe + '.old', 'старый exe');
    args.push('--after-update');
    delete env.VRCAST_PROGRAM_DIR;
  }
  const child = spawn(exe, args, { env, windowsHide: true, stdio: 'ignore' });
  const code = await new Promise(resolve => { const timer = setTimeout(() => { child.kill(); resolve('timeout'); }, 150000); child.once('exit', c => { clearTimeout(timer); resolve(c); }); });
  if (code !== 0) {
    const file = join(layout.data, 'logs', 'launcher.log');
    const events = existsSync(file) ? readFileSync(file, 'utf8').match(/SERVER_\w+|VRC-\w+-\d+/g) || [] : [];
    const report = `Порт ${port}, выход ${code}, события: ${events.slice(-8).join(', ') || 'нет'}`;
    if (code === 'timeout') assert.fail(report);
    console.log(report);
  }
  await sleep(1500);
  const alive = await fetch(`http://127.0.0.1:${port}/api/status`).then(() => true, () => false);
  return { code, port, alive };
}

test('переход: --prepare копирует скачанное, ничего не удаляет и не трогает данные', { skip: SKIP, timeout: 150000 }, () => {
  const layout = legacyLayout();
  try {
    const result = prepare(layout);
    assert.equal(result.status, 0, String(result.stderr));
    const app = join(layout.program, 'app', VERSION);
    for (const file of ['src/server.js', 'src/layout.js', 'public/index.html', 'package.json', 'server/install.sh', '.payload']) assert.ok(existsSync(join(app, file)), `app\\${VERSION}\\${file}`);
    for (const name of ['yt-dlp.exe', 'cloudflared.exe', 'pinggy.exe']) assert.equal(readFileSync(join(layout.program, 'tools', name), 'utf8'), `legacy ${name}`, `${name} скопирован в tools`);
    assert.ok(existsSync(join(layout.program, 'tools', 'plink.exe')), 'plink из установщика');
    assert.ok(existsSync(join(layout.program, 'tools', 'VRCast.AudioCapture.exe')), 'помощник звука из установщика');
    assert.ok(existsSync(join(layout.program, 'tools', 'VRCast.WindowCapture.exe')), 'помощник захвата из установщика');
    assert.ok(!existsSync(join(layout.program, 'tools', 'ffmpeg.part')), 'недокачанный .part не переносится');
    assert.equal(readFileSync(join(layout.program, 'runtime', 'node', 'node.exe'), 'utf8'), 'fake-node', 'Node скопирован');
    // Старое на месте — это путь отката.
    for (const file of ['tools/yt-dlp.exe', 'node/node.exe', 'runtime/0.0.1/src/server.js']) assert.ok(existsSync(join(layout.data, file)), `старое ${file} цело`);
    assert.ok(!existsSync(join(layout.program, 'current.txt')), 'current не переключён до первого успешного запуска');
    assert.equal(readFileSync(join(layout.data, 'config.json'), 'utf8'), '{"port":4717,"marker":"keep-me"}');
    assert.equal(readFileSync(join(layout.data, 'queue.json'), 'utf8'), '[{"id":"a","sourceUrl":"https://example.invalid/video.mp4"}]');
  } finally { layout.cleanup(); }
});

test('переход идемпотентен: повтор и оборванное посреди копирование не ломают', { skip: SKIP, timeout: 200000 }, () => {
  const layout = legacyLayout();
  try {
    assert.equal(prepare(layout).status, 0);
    // «Оборвали» копирование: половина файла под именем .part и один готовый файл пропал.
    write(join(layout.program, 'tools', 'cloudflared.exe.part'), 'broken');
    rmSync(join(layout.program, 'tools', 'cloudflared.exe'));
    rmSync(join(layout.program, 'app', VERSION, 'src', 'layout.js'));
    const again = prepare(layout);
    assert.equal(again.status, 0, String(again.stderr));
    assert.equal(readFileSync(join(layout.program, 'tools', 'cloudflared.exe'), 'utf8'), 'legacy cloudflared.exe');
    assert.ok(existsSync(join(layout.program, 'app', VERSION, 'src', 'layout.js')), 'недостающий файл программы восстановлен');
    const server = join(layout.program, 'app', VERSION, 'src', 'server.js');
    const expected = readFileSync(server);
    const broken = Buffer.from(expected);
    broken[0] ^= 0xff;
    writeFileSync(server, broken);
    assert.equal(prepare(layout).status, 0, 'третий запуск');
    assert.ok(readFileSync(server).equals(expected), 'восстановлен даже изменённый файл той же длины');
    assert.ok(existsSync(join(layout.data, 'tools', 'yt-dlp.exe')));
  } finally { layout.cleanup(); }
});

test('после успешного первого запуска: current переключён, старая раскладка убрана, данные целы', { skip: SKIP, timeout: 150000 }, () => {
  const layout = legacyLayout();
  try {
    assert.equal(prepare(layout).status, 0);
    assert.equal(prepare(layout, '--commit').status, 0);
    assert.equal(readFileSync(join(layout.program, 'current.txt'), 'utf8').trim(), VERSION);
    assert.ok(!existsSync(join(layout.data, 'runtime')), 'runtime\\ удалён');
    assert.ok(!existsSync(join(layout.data, 'node')), 'node\\ удалён');
    assert.ok(!existsSync(join(layout.data, 'tools')), 'tools\\ в данных удалён (всё скопировано)');
    assert.ok(existsSync(join(layout.program, 'tools', 'yt-dlp.exe')));
    for (const file of ['config.json', 'queue.json', 'templates.json', 'servers.json', 'install.txt', 'media-cache/a.mp4']) assert.ok(existsSync(join(layout.data, file)), `${file} на месте`);
    assert.equal(readFileSync(join(layout.data, 'config.json'), 'utf8'), '{"port":4717,"marker":"keep-me"}');
  } finally { layout.cleanup(); }
});

test('совпадение папок программы и данных не удаляет рабочие инструменты и Node', { skip: SKIP, timeout: 150000 }, () => {
  const layout = legacyLayout();
  try {
    layout.program = layout.data + '\\.';
    for (let run = 0; run < 2; run++) {
      prepare(layout, '--commit');
      for (const name of ['yt-dlp.exe', 'cloudflared.exe', 'pinggy.exe', 'plink.exe', 'VRCast.AudioCapture.exe', 'VRCast.WindowCapture.exe'])
        assert.ok(existsSync(join(layout.data, 'tools', name)), name);
      assert.equal(readFileSync(join(layout.data, 'runtime', 'node', 'node.exe'), 'utf8'), 'fake-node');
      assert.equal(readFileSync(join(layout.data, 'config.json'), 'utf8'), '{"port":4717,"marker":"keep-me"}');
    }
  } finally { layout.cleanup(); }
});

test('программа внутри старого runtime переживает очистку после обновления', { skip: SKIP, timeout: 150000 }, () => {
  const layout = legacyLayout();
  try {
    layout.program = join(layout.data, 'runtime', '0.0.1', 'VRCast Bridge');
    prepare(layout, '--commit');
    assert.ok(existsSync(join(layout.program, 'app', VERSION, 'src', 'server.js')));
    assert.ok(existsSync(join(layout.program, 'runtime', 'node', 'node.exe')));
    assert.ok(existsSync(join(layout.program, 'tools', 'yt-dlp.exe')));
  } finally { layout.cleanup(); }
});

test('очистка версий оставляет чужие каталоги и файлы рядом с программой', { skip: SKIP, timeout: 150000 }, () => {
  const layout = legacyLayout();
  try {
    const saved = [
      write(join(layout.program, 'tools', 'VRCast.AudioCapture.exe.part')),
      write(join(layout.program, 'runtime', 'node', 'node.exe.part')),
      write(join(layout.program, 'current.txt.tmp')),
      write(join(layout.program, 'app', 'documents', 'a.txt')),
      write(join(layout.program, 'app', '1.2.3', 'src', 'server.js')),
      write(join(layout.program, 'app', '1.2.4', '.payload'), '1.2.4:test'),
      write(join(layout.program, 'app', VERSION + '.tmp', 'notes.txt')),
      write(join(layout.data, 'runtime', 'notes.txt')),
      write(join(layout.data, 'runtime', '2.0.0', 'src', 'server.js')),
      write(join(layout.data, 'node', 'notes.txt')),
      write(join(layout.data, 'tools', 'notes.txt')),
      write(join(layout.data, 'tools', 'notes.part')),
      write(join(layout.data, 'tools', 'notes-unpack', 'readme.txt')),
    ];
    prepare(layout, '--commit');
    for (const file of saved) assert.equal(readFileSync(file, 'utf8'), file.endsWith('.payload') ? '1.2.4:test' : 'x');
    assert.ok(!existsSync(join(layout.data, 'runtime', '0.0.1')), 'старая версия убрана');
    assert.ok(!existsSync(join(layout.data, 'node', 'node.exe')), 'старый Node перенесён');
  } finally { layout.cleanup(); }
});

test('версии: новая ставится рядом, previous хранится одна, лишние удаляются', { skip: SKIP, timeout: 150000 }, () => {
  const layout = legacyLayout({ legacyServer: 'none' });
  try {
    for (const old of ['0.1.0', '0.2.0', '0.3.0']) {
      write(join(layout.program, 'app', old, 'src', 'server.js'));
      write(join(layout.program, 'app', old, '.payload'), `${old}:${'a'.repeat(64)}`);
    }
    write(join(layout.program, 'current.txt'), '0.3.0');
    write(join(layout.program, 'previous.txt'), '0.2.0');
    assert.equal(prepare(layout).status, 0);
    for (const old of ['0.1.0', '0.2.0', '0.3.0']) assert.ok(existsSync(join(layout.program, 'app', old)), `до первого запуска ${old} не трогаем`);
    assert.equal(readFileSync(join(layout.program, 'current.txt'), 'utf8').trim(), '0.3.0');
    assert.equal(prepare(layout, '--commit').status, 0);
    assert.equal(readFileSync(join(layout.program, 'current.txt'), 'utf8').trim(), VERSION);
    assert.equal(readFileSync(join(layout.program, 'previous.txt'), 'utf8').trim(), '0.3.0');
    assert.deepEqual(readdirSync(join(layout.program, 'app')).sort(), ['0.3.0', VERSION].sort());
  } finally { layout.cleanup(); }
});

test('полный запуск со старой раскладки: сервер поднимается из app\\, перенос завершается', { skip: SKIP, timeout: 200000 }, async () => {
  const layout = legacyLayout({ realNode: true, legacyServer: 'none' });
  try {
    const run = await runHeadless(layout);
    assert.equal(run.code, 0, 'лаунчер дождался готовности сервера и вышел сам');
    assert.equal(run.alive, false, 'сервер закрывается вместе с лаунчером');
    assert.equal(readFileSync(join(layout.program, 'current.txt'), 'utf8').trim(), VERSION, 'current переключён после успеха');
    assert.ok(existsSync(join(layout.program, 'runtime', 'node', 'node.exe')));
    assert.ok(!existsSync(join(layout.data, 'node')) && !existsSync(join(layout.data, 'tools')), 'старое убрано');
    assert.ok(!existsSync(join(layout.data, 'mediamtx-4718.yml')), 'мусор mediamtx-NNNN.yml убран из данных');
    assert.ok(!existsSync(join(layout.data, 'hls')), 'старый hls убран, теперь run\\hls');
    assert.ok(existsSync(join(layout.data, 'run', 'hls')) && existsSync(join(layout.data, 'tmp')));
    assert.equal(readFileSync(join(layout.data, 'config.json'), 'utf8').includes('keep-me'), true, 'настройки целы');
    assert.equal(readFileSync(join(layout.data, 'queue.json.migrated'), 'utf8'), '[{"id":"a","sourceUrl":"https://example.invalid/video.mp4"}]', 'исходная очередь сохранена');
    const folder = join(layout.data, 'collections');
    const index = JSON.parse(readFileSync(join(folder, 'index.json'), 'utf8'));
    const main = JSON.parse(readFileSync(join(folder, index.active + '.json'), 'utf8'));
    assert.deepEqual(main.items.map(item => item.id), ['a'], 'очередь перенесена в активную коллекцию');
    assert.match(readFileSync(join(layout.data, 'logs', 'launcher.log'), 'utf8'), /SERVER_READY/);
  } finally { layout.cleanup(); }
});

test('недопустимый VRCAST_PORT не приводит к запуску на другом порту', { skip: SKIP }, async () => {
  const layout = legacyLayout();
  try {
    const run = await runHeadless(layout, { VRCAST_PORT: '65535' });
    assert.equal(run.code, 1);
    assert.match(readFileSync(join(layout.data, 'logs', 'launcher.log'), 'utf8'), /VRC-PRT-001/);
  } finally { layout.cleanup(); }
});

test('повреждённая копия Node не мешает запуску с исправной прежней копией', { skip: SKIP, timeout: 200000 }, async () => {
  const layout = legacyLayout({ realNode: true, legacyServer: 'none' });
  try {
    const node = write(join(layout.program, 'runtime', 'node', 'node.exe'), '');
    const run = await runHeadless(layout);
    assert.equal(run.code, 0, 'повреждённый Node заменён рабочей копией без загрузки из сети');
    assert.equal(readFileSync(join(layout.program, 'current.txt'), 'utf8').trim(), VERSION);
    assert.equal(spawnSync(node, ['--version'], { windowsHide: true, encoding: 'utf8' }).stdout?.trim(), process.version);
  } finally { layout.cleanup(); }
});

test('запуск без окна и рабочего Node сообщает ошибку, не скачивает и не удаляет данные', { skip: SKIP, timeout: 200000 }, async () => {
  const layout = legacyLayout();
  try {
    const run = await runHeadless(layout);
    assert.equal(run.code, 1);
    assert.match(readFileSync(join(layout.data, 'logs', 'launcher.log'), 'utf8'), /VRC-LNC-002/);
    assert.equal(readFileSync(join(layout.data, 'node', 'node.exe'), 'utf8'), 'fake-node');
    assert.ok(!existsSync(join(layout.program, 'current.txt')));
    assert.ok(!existsSync(join(layout.program, 'runtime', 'node', 'node.zip')));
  } finally { layout.cleanup(); }
});

test('откат на старую раскладку после обновления сохраняет прежний EXE и runtime', { skip: SKIP, timeout: 200000 }, async () => {
  const layout = legacyLayout({ realNode: true });
  try {
    const run = await runHeadless(layout, { VRCAST_TEST_BREAK_NEW: '1' }, true);
    assert.equal(run.code, 0);
    assert.match(readFileSync(join(layout.data, 'logs', 'launcher.log'), 'utf8'), /FAKE-SERVER/, 'поднялся старый сервер');
    assert.match(readFileSync(join(layout.data, 'logs', 'layout.log'), 'utf8'), /не поднялась.*откат/);
    assert.ok(!existsSync(join(layout.program, 'current.txt')), 'current не переключён');
    assert.ok(existsSync(join(layout.program, 'VRCast Bridge.exe.old')), 'до успешного запуска новой версии сохраняется старый exe');
    for (const file of ['tools/yt-dlp.exe', 'node/node.exe', 'runtime/0.0.1/src/server.js']) assert.ok(existsSync(join(layout.data, file)), `${file} цел`);
  } finally { layout.cleanup(); }
});

test('откат на предыдущую версию новой раскладки', { skip: SKIP, timeout: 200000 }, async () => {
  const layout = legacyLayout({ realNode: true, legacyServer: 'none' });
  try {
    write(join(layout.program, 'app', '0.0.1', 'src', 'server.js'), FAKE_SERVER);
    write(join(layout.program, 'app', '0.0.1', 'package.json'), '{"type":"module"}');
    write(join(layout.program, 'current.txt'), '0.0.1');
    const run = await runHeadless(layout, { VRCAST_TEST_BREAK_NEW: '1' });
    assert.equal(run.code, 0);
    const log = readFileSync(join(layout.data, 'logs', 'launcher.log'), 'utf8');
    assert.match(log, /FAKE-SERVER/);
    assert.ok(existsSync(join(layout.data, 'version-ready')), 'готовность только после ответа с версией');
    const tools = readFileSync(join(layout.data, 'version-ready'), 'utf8');
    // .NET может развернуть короткое имя TEMP (8.3). Сверяем существующие
    // каталоги и проверяем файл именно по пути, переданному серверу.
    assert.ok(tools && existsSync(tools), 'сервер предыдущей версии получил доступную папку tools');
    assert.ok(realpathSync.native(tools) === realpathSync.native(join(layout.program, 'tools')),
      'сервер предыдущей версии получает папку tools рядом с программой');
    assert.equal(readFileSync(join(tools, 'pinggy.exe'), 'utf8'), 'legacy pinggy.exe');
    assert.equal(readFileSync(join(layout.program, 'current.txt'), 'utf8').trim(), '0.0.1', 'current остался на рабочей версии');
    assert.ok(existsSync(join(layout.program, 'app', '0.0.1')));
  } finally { layout.cleanup(); }
});

test('обновление со старой версии: exe подменён на месте (как это делает старый лаунчер), запуск --after-update', { skip: SKIP, timeout: 200000 }, async () => {
  const layout = legacyLayout({ realNode: true, legacyServer: 'none' });
  try {
    // Состояние после подмены старым лаунчером: старый файл переименован в .old, новый лежит на его месте,
    // рядом метка установки. Папка программы здесь НЕ задаётся переменной — берётся из места exe.
    write(join(layout.data, 'pinggy-runtime', 'a.bin'));
    write(join(layout.data, 'mediamtx.yml'), 'cfg');
    write(join(layout.data, 'runtime', '0.61.6', 'src', 'server.js'), FAKE_SERVER);
    write(join(layout.data, 'runtime', '0.61.6', 'public', 'index.html'), 'VRCast');
    const { code } = await runHeadless(layout, {}, true);
    assert.equal(code, 0);
    assert.equal(readFileSync(join(layout.program, 'current.txt'), 'utf8').trim(), VERSION);
    assert.ok(existsSync(join(layout.program, 'app', VERSION, 'src', 'server.js')), 'программа в app\\<версия> рядом с exe');
    assert.ok(existsSync(join(layout.program, 'tools', 'pinggy.exe')) && existsSync(join(layout.program, 'tools', 'plink.exe')));
    assert.ok(existsSync(join(layout.program, 'runtime', 'node', 'node.exe')));
    for (const gone of ['runtime', 'node', 'tools', 'hls', 'pinggy-runtime', 'mediamtx.yml', 'mediamtx-4718.yml']) assert.ok(!existsSync(join(layout.data, gone)), `${gone} убран из данных`);
    for (const kept of ['config.json', 'queue.json.migrated', 'templates.json.migrated', 'servers.json', 'install.txt', 'media-cache']) assert.ok(existsSync(join(layout.data, kept)), `${kept} цел`);
    assert.ok(!existsSync(join(layout.program, 'VRCast Bridge.exe.old')), 'старый exe удалён');
    assert.deepEqual(readdirSync(layout.program).sort(), ['VRCast Bridge.exe', 'app', 'current.txt', 'runtime', 'tools', 'vrcast.installed'].sort());
  } finally { layout.cleanup(); }
});
