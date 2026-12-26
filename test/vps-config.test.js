import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

// Конфиг сервера на VPS (server/install.sh) проверяем настоящим MediaMTX на локальных портах.
// Ниже 49152: выше — динамический диапазон Windows, Hyper-V резервирует там блоки портов.
const PORT = 39600, KEY = 'test-key-123', IP = '203.0.113.5';
const candidates = [process.env.VRCAST_TEST_MEDIAMTX, join(homedir(), '.local/share/VRCastBridge/tools/mediamtx'), '/usr/local/bin/mediamtx', '/usr/bin/mediamtx'].filter(Boolean);
const mediamtx = candidates.find(path => existsSync(path));

// В Windows системный bash.exe может быть заглушкой WSL без дистрибутива.
const gitBash = join(process.env.ProgramFiles || 'C:/Program Files', 'Git', 'bin', 'bash.exe');
const bash = process.platform === 'win32' && existsSync(gitBash) ? gitBash : 'bash';
const printed = spawnSync(bash, ['server/install.sh'], { encoding: 'utf8', env: { ...process.env, VRCAST_PRINT_CONFIG: '1', VRCAST_PORT: String(PORT), VRCAST_KEY: KEY, VRCAST_IP: IP } });

test('Установщик проверяет SHA-256 до остановки сервиса, а удаление закрывает оба порта', () => {
  const script = readFileSync('server/install.sh', 'utf8');
  for (const arch of ['amd64', 'arm64', 'armv7']) assert.match(script, new RegExp('ARCH=linux_' + arch + '; SHA256=[a-f0-9]{64} '));
  assert.doesNotMatch(script, /\/tmp\/vrcast-mtx/);
  const verify = script.split('\n').find(line => line.includes('sha256sum -c'));
  assert.ok(verify && script.indexOf(verify) < script.indexOf('  systemctl stop vrcast-relay'));
  // Запускаем только строку проверки с поддельным архивом, без сети, root и служб.
  const directory = mkdtempSync(join(tmpdir(), 'vrcast-mtx-check-'));
  writeFileSync(join(directory, 'mtx.tar.gz'), 'broken');
  const rejected = spawnSync(bash, ['-c', `
    set -eu
    fail() { echo "$*"; exit 1; }
    WORK=.
    SHA256=${'0'.repeat(64)}
    ${verify}
  `], { cwd: directory, windowsHide: true, timeout: 10000, encoding: 'utf8' });
  assert.equal(rejected.status, 1, rejected.stderr);
  assert.match(rejected.stdout, /Контрольная сумма/);
  const uninstall = script.slice(script.indexOf('  uninstall)'), script.indexOf('    rm -rf "$DIR"'));
  assert.match(uninstall, /firewall-cmd --permanent --remove-port="\$PORT\/tcp"/);
  assert.match(uninstall, /firewall-cmd --permanent --remove-port="\$\(\(PORT \+ 10\)\)\/tcp"/);
  assert.match(uninstall, /firewall-cmd --reload/);
});

test('установщик печатает конфиг: порты рядом с RTSP, без WebRTC и пути phone, заставка на live', () => {
  assert.equal(printed.status, 0, printed.stderr);
  const yml = printed.stdout;
  assert.match(yml, new RegExp(`rtspAddress: :${PORT}\\b`));
  assert.match(yml, new RegExp(`hlsAddress: :${PORT + 10}\\b`));
  assert.match(yml, /^webrtc: no$/m, 'WebRTC выключен явно: по умолчанию в MediaMTX он включён');
  assert.doesNotMatch(yml, /webrtcAddress|webrtcLocalUDPAddress|webrtcAdditionalHosts|\n  phone:/);
  assert.match(yml, /alwaysAvailable: yes/, 'заставка на live для ПК сохранена');
  assert.match(yml, new RegExp(`pass: ${KEY}`));
  assert.equal(spawnSync(bash, ['-n', 'server/install.sh']).status, 0, 'скрипт без синтаксических ошибок');
});

test('сервер с этим конфигом: публикация по ключу, чтение без ключа, порт WebRTC закрыт', { skip: !mediamtx && 'нет бинарника MediaMTX (VRCAST_TEST_MEDIAMTX)', timeout: 60000 }, async () => {
  const directory = mkdtempSync(join(tmpdir(), 'vrcast-vps-'));
  const config = join(directory, 'mediamtx.yml');
  writeFileSync(config, printed.stdout.replace(/^(\w+Address: ):/gm, (_, key) => key + '127.0.0.1:'));
  const server = spawn(resolve(mediamtx), [config], { cwd: directory, windowsHide: true, stdio: 'ignore' });
  const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
  const publish = (auth, path = 'live', seconds = 6) => spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-re', '-f', 'lavfi', '-i', 'testsrc2=size=320x240:rate=15',
    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000', '-c:a', 'aac', '-ac', '2',
    '-c:v', 'libx264', '-preset', 'ultrafast', '-tune', 'zerolatency', '-pix_fmt', 'yuv420p', '-t', String(seconds), '-f', 'rtsp', '-rtsp_transport', 'tcp',
    `rtsp://${auth}127.0.0.1:${PORT}/${path}`], { stdio: 'ignore' });
  try {
    await sleep(1500);
    const bad = publish('vrcast:wrong@');
    assert.notEqual((await new Promise(resolve => bad.on('exit', resolve))), 0, 'с чужим ключом публиковать нельзя');

    const good = publish(`vrcast:${KEY}@`);
    await sleep(2500);
    const probe = spawnSync('ffprobe', ['-v', 'error', '-rtsp_transport', 'tcp', '-show_entries', 'stream=codec_name', '-of', 'csv=p=0', `rtsp://127.0.0.1:${PORT}/live`], { encoding: 'utf8', timeout: 15000 });
    assert.match(probe.stdout, /h264/, 'смотреть можно без ключа');
    good.kill('SIGKILL');

    // WebRTC серверу больше не нужен: порт рядом с RTSP (+11) никто не слушает.
    const webrtcOpen = await fetch(`http://127.0.0.1:${PORT + 11}/live/whip`, { method: 'POST', body: 'x' }).then(() => true, () => false);
    assert.equal(webrtcOpen, false, 'порт WebRTC закрыт');
  } finally { server.kill('SIGKILL'); }
});
