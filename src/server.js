import { routeCandidates, nextRoute, probeRoutes, edgeArgs, retryCloudflareRoute } from './routes.js';
import http from 'node:http';
import { spawn, spawnSync } from 'node:child_process';
import { appendFileSync, chmodSync, copyFileSync, createReadStream, createWriteStream, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, statSync, utimesSync, writeFileSync } from 'node:fs';
import { arch as osArch, availableParallelism, constants as osConstants, cpus, freemem, hostname, networkInterfaces, release as osRelease, setPriority, totalmem, uptime, version as osVersion } from 'node:os';
import { basename, delimiter, dirname, extname, join, normalize, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import crypto from 'node:crypto';
import { Resolver, lookup as lookupAddress } from 'node:dns/promises';
import { connect as netConnect, createServer as netCreateServer } from 'node:net';
import { Readable, Transform } from 'node:stream';
import { access, open, readFile, rm, stat, statfs, writeFile } from 'node:fs/promises';
import { downloadWithResume, githubToolAsset } from './download.js';
import { pipeline } from 'node:stream/promises';
import { findKodikOnPage, inspectAnime, isAnimeUrl, listAnime, resolveAnime, selfCheck as animeSelfCheck, parsersMessage } from './anime.js';
import { checkLink } from './viewer-check.js';
import { chooseDelivery, describeDelivery, isAutoDelivery } from './delivery.js';
import { probeRtspResponse } from './rtsp-probe.js';
import { allowedPhoneUrl, hashToken, isLoopbackAddress, isPrivateAddress, lanHostAllowed, lanRouteOpenWithPin, lanRoutePaired, lanRouteAllowed, pickNetworkConfig, sameSecret } from './lan.js';
import { findSidecarSubtitles, parseTracks, producerEncodeArgs as buildProducerEncodeArgs, queueProducerArgs as buildQueueProducerArgs, relayHandoff, setptsExpression, subtitleFont, EXTERNAL_SUB_EXTENSIONS, TS_WRAP, unwrapPts } from './ffmpeg-args.js';
import { downloadShare } from './download-share.js';
import { closeSse, sendSse } from './sse.js';
import { classifyProbe, createTunnelWatchdog, fetchTransportStream, InvalidSegment, playlistTiming,
  segmentWindow, tunnelVideoBudget, initialTunnelBudget, adjustTunnelBudget, tunnelFallingBehind, nearPlaylistExpiry, measureTunnelSpeed } from './tunnel-watchdog.js';
import { updateCloudflared } from './cloudflared-update.js';
import { closestByDuration, spotifyCover, spotifyLinks, spotifyTracks } from './spotify.js';
import { CollectionError, createCollections, MAX_ITEMS } from './collections.js';
import { cleanLegacyData, cleanStaleRun, findTool, toolDirs } from './layout.js';
import { createLogger, migrateLegacyLogs, redact, classifyLegacy, levelRank, stamp } from './logging.js';
import { diagnose, diagnoseFfmpeg, trackEncoderError, describe as describeProblem, ОБЛАСТЬ_КОМПОНЕНТА, exitCodeName } from './diagnostics.js';
import { buildReport, parseLines } from './report.js';
import { IS_LINUX, IS_WIN, dataDir, exe, listAudioLinux, listMonitorsX11, listWindowsX11, pulseSource, screenInput, toolSources, which } from './platform.js';

// VRCAST_TEST_VERSION — только для тестов обновления: программа «старой» версии.
const APP_VERSION = process.env.VRCAST_TEST_VERSION || '0.62.6';

// Свободное место проверяем редко и в фоне: на полном диске ffmpeg не может
// дописывать сегменты, эфир встаёт рывками, а причина ниоткуда не видна.
let freeDiskMb = null;
let totalDiskMb = null;
function watchFreeSpace() {
  const measure = () => statfs(mediaCacheDir())
    .then(info => {
      freeDiskMb = Math.round(info.bsize * info.bavail / 1048576);
      totalDiskMb = Math.round(info.bsize * info.blocks / 1048576);
    })
    .catch(() => {});
  measure();
  setInterval(measure, 30000).unref();
}

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const PUBLIC_DIR = join(ROOT, 'public');
const assetVersion = APP_VERSION + '-' + Date.now().toString(36);
const STANDBY_IMAGE = join(PUBLIC_DIR, 'standby.png');
const DATA_DIR = dataDir();
// Служебные файлы эфира и временные кадры — в своих подпапках, а не вперемешку
// с настройками: run\ (hls, конфиги mediamtx) и tmp\ (кадры предпросмотра).
const RUN_DIR = join(DATA_DIR, 'run');
const TMP_DIR = join(DATA_DIR, 'tmp');
const HLS_DIR = join(RUN_DIR, 'hls');
let livePlaylist = join(HLS_DIR, 'live.m3u8');
let previousPlaylist = null;
const THUMB_DIR = join(DATA_DIR, 'thumbs');
// Файлы, присланные с телефона: лежат здесь, пока трек в очереди.
const UPLOAD_DIR = join(DATA_DIR, 'uploads');
const DEFAULT_CACHE_DIR = join(DATA_DIR, 'media-cache');
const CONFIG_FILE = join(DATA_DIR, 'config.json');
const QUEUE_FILE = join(DATA_DIR, 'queue.json');
const CAPTURE_PREVIEW = join(TMP_DIR, 'capture-preview.jpg');
// Все журналы — в одном каталоге <данные>\logs: vrcast.log (важное),
// vrcast-debug.log (всё с подробностями), launcher.log, layout.log, crash.log,
// vrcast-report.txt. Файлы старых версий лежали в корне данных — переносим сюда.
const LOG_DIR = join(DATA_DIR, 'logs');
const LOG_FILE = join(LOG_DIR, 'vrcast.log');
const DETAIL_LOG_FILE = join(LOG_DIR, 'vrcast-debug.log');
migrateLegacyLogs(DATA_DIR, LOG_DIR);
// Короткие строки для старого вида окна и консоль (её читает лаунчер).
let logLines = [];
const logger = createLogger({ dir: LOG_DIR, echo: (line, entry) => {
  console.log(line);
  logLines = [...logLines.slice(-99), `${line.slice(11, 19)}  ${entry.message}`];
} });
// Порт: переменная окружения главнее, затем выбранный в настройках, затем 4717.
// RTSP и WebRTC считаются от него, поэтому потолок ниже 65535.
const PORT_MIN = 1024, PORT_MAX = 65400;
const validPort = value => Number.isInteger(Number(value)) && Number(value) >= PORT_MIN && Number(value) <= PORT_MAX;
const savedPort = () => { try { const value = JSON.parse(readFileSync(join(DATA_DIR, 'config.json'), 'utf8')).port; return validPort(value) ? Number(value) : 0; } catch { return 0; } };
// Порт можно сменить на ходу (applyPortChange), поэтому let.
let PORT = Number(process.env.VRCAST_PORT) || savedPort() || 4717;
let RTSP_PORT = Number(process.env.VRCAST_RTSP_PORT || PORT + 1);
// Порт WebRTC для предпросмотра: рядом с RTSP, чтобы два экземпляра не спорили.
let WEBRTC_PORT = RTSP_PORT + 100;
const HOST = '127.0.0.1';
// Прямая ссылка на файл или плейлист: разбирать её через yt-dlp незачем.
const DIRECT_LIVE = /[.](m3u8|mpd)([?#]|$)/i;
// Один список на оба случая: раньше по ссылке .ts принимался, а тот же файл
// с диска — нет.
const MEDIA_EXTENSIONS = new Set(['.mp4', '.mkv', '.webm', '.mov', '.avi', '.m4v', '.ts',
  '.mp3', '.m4a', '.aac', '.flac', '.wav', '.ogg', '.opus']);
const DIRECT_FILE = new RegExp(`[.](${[...MEDIA_EXTENSIONS].map(e => e.slice(1)).join('|')})([?#]|$)`, 'i');

mkdirSync(HLS_DIR, { recursive: true });
mkdirSync(TMP_DIR, { recursive: true });
mkdirSync(THUMB_DIR, { recursive: true });
mkdirSync(DEFAULT_CACHE_DIR, { recursive: true });
// Остатки удалённого режима Unity (подготовленные MP4) больше никому не нужны.
try { rmSync(join(DATA_DIR, 'unity'), { recursive: true, force: true }); } catch {}
// Мусор прежних версий (mediamtx-<порт>.yml, hls, кадры) лежал в корне данных.
{
  const removed = cleanLegacyData(DATA_DIR);
  if (removed.length) console.log(`Убрал служебные файлы старых версий: ${removed.length}`);
}
// Файлы с паролем root для SSH (.ssh-<uuid>) живут секунды, но если программа
// упала посреди установки сервера, пароль так и оставался лежать на диске.
try {
  for (const name of readdirSync(DATA_DIR)) {
    if (name.startsWith('.ssh-')) rmSync(join(DATA_DIR, name), { force: true });
  }
} catch {}

const defaults = {
  outputMode: 'local', servers: [], activeServerId: '', quality: '720p', fps: 60,
  captureMode: 'monitor', captureMonitorId: '', captureWindowHandle: '', regionX: 0, regionY: 0,
  regionWidth: 1280, regionHeight: 720, audioMode: 'system', captureAudioDevice: '',
  audioOutputId: '', audioProcessId: '', loopMode: 'once', playbackSpeed: 1,
  captureVolume: 1.5, mediaVolume: 1, mediaQuality: '720p', mediaFps: 60, localAppVolume: 1,
  muteLocalApp: false,
  // Новые установки пробуют запасной путь. Старые сохраняют системный маршрут.
  routeAuto: true, remoteBindAddress: '',
  remoteBindName: '',
  // Какой сохранённый список сейчас открыт в очереди: «Сохранить» обновляет
  // его, а при выходе с изменениями программа спрашивает, сохранить ли их.
  // Куда «Не слышать у себя» уводит звук приложения. Пусто — рекомендованный
  // беззвучный выход (Steam Streaming, VB-CABLE, Voicemeeter).
  muteDevice: '',
  cacheRoot: '',
  videoBitrate: 0,
  autoQuality: true,
  cacheLimitGb: 0,
  encoderMode: 'auto',
  whiteIp: '',
  tunnelProvider: 'auto',
  // Крестик окна прячет программу в трей, эфир продолжает идти. Оболочка
  // читает это поле из /api/status в момент закрытия окна.
  closeToTray: true,
  // Пульт для телефона: пускать в программу с устройств своей сети.
  lanAccess: false,
  // Как ПК называется в сети (по умолчанию имя компьютера) и необязательный PIN для подключения устройств.
  deviceName: '',
  // Постоянный номер этого устройства: по нему группа отличает ПК друг от друга.
  deviceId: '',
  // Подключение этого ПК к другому устройству (его адрес и ключ), если оно есть.
  accessPin: '',
  // Привязанные телефоны: хранится только хеш ключа.
  pairedPhones: [],
  // Порт программы; новое значение вступает в силу после перезапуска.
  port: 4717,
};

// Битрейт — только из готовых уровней; старые значения (1000, 1800…) — к ближайшему.
const BITRATE_LEVELS = [0, 1500, 2500, 4500, 8000];
function ближайшийБитрейт(value) {
  const n = Number(value) || 0;
  return n ? BITRATE_LEVELS.slice(1).reduce((a, b) => Math.abs(b - n) < Math.abs(a - n) ? b : a) : 0;
}

function loadConfig() {
  try {
    const saved = { ...defaults, routeAuto: false, ...JSON.parse(readFileSync(CONFIG_FILE, 'utf8')) };
    return { ...saved, videoBitrate: ближайшийБитрейт(saved.videoBitrate) };
  }
  catch { return { ...defaults }; }
}

let config = loadConfig();
// Разовый перенос старой настройки: раньше по умолчанию стояли 5 секунд
// задержки предпросмотра под HLS, сейчас канал мгновенный и ждать нечего.
// Очередь на экране — это активная коллекция (<данные>/collections).
const COLLECTIONS_DIR = join(DATA_DIR, 'collections');
const collections = createCollections(COLLECTIONS_DIR, { log: message => { try { log(message); } catch { console.log(message); } }, legacyDir: DATA_DIR, defaultLoop: config.loopMode });
collections.init(() => { try { const saved = JSON.parse(readFileSync(QUEUE_FILE, 'utf8')); return Array.isArray(saved) ? saved : []; } catch { return []; } });
let queue = loadQueue();
let activeProcess = null;
let activeAuxProcess = null;
let activeWindowProcess = null;
let activeFilterControl = null;
let ffmpegHasZmq = false;
let ffmpegCanDropPriming = false;
let relayProcess = null;
let standbyProcess = null;
let pauseFrameProcess = null;
let pauseFrameRevision = 0;
let relayStartedAt = 0;
let relayProfile = null;
let mediaMtxProcess = null;
let mediaMtxFailures = 0;
let mediaMtxLastError = '';
const rtspPushProcesses = new Map();
let lastRemotePushError = '';
const rtspPushTimers = new Map();
const rtspPublishPass = crypto.randomBytes(12).toString('hex');
let tunnelProcess = null;
let tunnelCandidates = new Set();
let tunnelUrl = '';
let tunnelState = 'idle';
let tunnelError = '';
let tunnelProvider = '';
// Реально ли публичная ссылка отдаёт поток. null — ещё проверяем, false —
// отдаёт заглушку/ошибку (сеть блокирует туннель), true — играет. Раньше
// «готово» ставилось по факту получения адреса, а в VRChat бывало пусто.
let tunnelServes = null;
let tunnelVerifyTimer = null;
let tunnelVerification = null;
function cancelTunnelVerification() {
  lastTunnelRequest = null;
  earlyTunnelCheckAt = 0;
  nextTunnelSampleAt = 0;
  clearTimeout(tunnelVerifyTimer);
  tunnelVerifyTimer = null;
  tunnelVerification?.abort();
  tunnelVerification = null;
}
let tunnelMetrics = null;
// Сколько видео реально пролезает через бесплатный туннель (кбит/с). Меряется
// один раз, пока эфира нет: бесплатные каналы режут скорость до 0,5–1 Мбит/с,
// и поток на 2–5 Мбит/с через них не смотрится вообще — сегмент в 1 с грузился
// 3 с. Под замер подбираем битрейт и разрешение: картинка проще, зато без пауз.
let tunnelBudgetKbps = 0;
// Проверяется раз в 30 с: VPN включают и выключают на ходу.
let vpnInterface = '';
// Как РЕАЛЬНО идёт поток при включённом VPN: 'direct' — правило пускает его
// мимо (DIRECT), 'vpn' — через прокси, '' — не узнать. Спрашиваем у самого
// mihomo/Clash (только чтение списка соединений): адаптер VPN есть в системе
// всегда, и по нему одному программа писала «через VPN» даже при DIRECT.
let vpnRoute = '';
let tunnelSpeedMbps = 0;
// 384 КиБ укладываются в 6 секунд и на линии ~600 кбит/с.
const SPEEDTEST = crypto.randomBytes(384 * 1024);
const SHORT_SPEEDTEST = SPEEDTEST.subarray(0, 64 * 1024);
const pendingSamples = new Set();
let activeKind = null;
let currentId = null;
let currentStartedAt = null;
let currentDuration = null;
let stopping = false;
// stopping означает «сейчас разбираем конвейер», и после остановки эфира он
// так и остаётся поднятым. Фоновой подготовке роликов это мешать не должно —
// её останавливает только выход из программы.
let shuttingDown = false;
let playGeneration = 0;
let preparingNext = false;
let queueIndex = -1;
let sourcePosition = 0;
let pausedPosition = 0;
let queuePaused = false;
let manualTransition = null;
let queueStartTimer = null;
let naturalEndTimer = null;
let playbackRevision = 0;
let playbackBusy = false;
let hlsHealth = { ready: false, realtimeRatio: 0, segmentAge: null, segmentCount: 0, latest: '', updatedAt: 0 };
let hlsHealthTimer = null;
// Телеметрия качества эфира. liveLatency — насколько живой край потока убежал
// вперёд от настенных часов: это и есть та задержка, что накапливалась до 22с.
// streamEvents — журнал фризов и просадок с местом (какой трек, секунда).
let liveLatency = 0;
let maxLiveLatency = 0;
let streamEvents = [];
let freezeState = null;      // текущий фриз: { startedAt, itemId, position, latency }
let driftCorrectedAt = 0;
let streamWasReady = false;  // канал хоть раз вышел на режим — только тогда ловим фризы
const qualityStats = { freezes: 0, freezeSeconds: 0, driftCorrections: 0, slowSpells: 0, worstRatio: 1 };
let windowWatchTimer = null;
let windowCaptureState = null;
let audioLevelDb = -96;
let audioSamples = 0;
let audioSquares = 0;
let activeAudioStartedAt = 0;
const resolvedMedia = new Map();
const mediaCacheJobs = new Map();
const mediaCacheProcesses = new Map();
let updateState = { checked: false, available: false, version: '', ready: false, notes: '', error: '',
  percent: 0, doneMb: 0, totalMb: 0, assetUrl: '', assetSize: 0, installing: false };
let installingUpdate = false;
// YouTube регулярно ломает старые версии yt-dlp: ошибка выглядит как
// «HTTP Error 403: Forbidden» на каждом треке. Поэтому носим свою копию и
// обновляем её сами, а системную используем только как запасной вариант.

function ytdlpPath() {
  return findTool(TOOL_DIRS, exe('yt-dlp')) || 'yt-dlp';
}

function refreshYtdlp() {
  const found = findTool(TOOL_DIRS, exe('yt-dlp'));
  if (!found) return;
  try {
    mkdirSync(TOOL_DIR, { recursive: true });
    // Копия из старого места (данные, runtime) переезжает в папку инструментов.
    if (!existsSync(YTDLP_UPDATED)) copyFileSync(found, YTDLP_UPDATED);
  } catch (error) { return log(`Обновление yt-dlp: ${error.message}`); }
  // Обновление фоновое и необязательное: не работает — играем текущей версией.
  spawnCollect(YTDLP_UPDATED, ['-U'], 120000).then(result => {
    const line = String(result.stdout || '').split(/\r?\n/).find(text => /updat|already|latest/i.test(text));
    if (line) log(`yt-dlp: ${line.trim().slice(0, 160)}`);
  });
}

// cloudflared обновляем так же, как yt-dlp: при запуске (без блокировки старта) и раз
// в сутки. Старый бинарь Cloudflare со временем перестаёт принимать. Путь — тот же,
// что отдаёт toolPath() (папка инструментов), новых путей нет.
let cloudflaredObnovlen = 0;
async function обновитьCloudflared() {
  const путь = CLOUDFLARED();
  const источник = TOOL_SOURCES[exe('cloudflared')];
  // Копия рядом с программой (ROOT/tools) только для чтения: обновляем свою, в TOOL_DIR.
  if (!путь || !источник) return;
  const свой = join(TOOL_DIR, exe('cloudflared'));
  if (путь !== свой) { try { mkdirSync(TOOL_DIR, { recursive: true }); copyFileSync(путь, свой); } catch { return; } }
  const тихо = действие => { try { return действие(); } catch {} };
  const результат = await updateCloudflared({
    path: свой, url: источник.url, log,
    run: (команда, args) => spawnCollect(команда, args, 20000),
    download: async (url, файл) => {
      const asset = await githubToolAsset(url);
      await downloadWithResume(asset.url, файл, null, { digest: asset.digest });
    },
    fs: { exists: existsSync, size: файл => statSync(файл).size, rename: renameSync, remove: файл => тихо(() => rmSync(файл, { force: true })),
      chmod: файл => { if (!IS_WIN) chmodSync(файл, 0o755); } },
  });
  if (результат.updated) { cloudflaredObnovlen = Date.now(); tools.cloudflared = true; }
  else logDetail(`cloudflared: ${результат.reason}`);
}

function планОбновленияCloudflared(задержка = 25000) {
  const запуск = setTimeout(async () => {
    // Скачивание (~35 МБ) отняло бы канал у зрителей — во время эфира откладываем.
    if (activeKind || !tools.cloudflared) return планОбновленияCloudflared(30 * 60000);
    await обновитьCloudflared().catch(error => logDetail(`Обновление cloudflared: ${error.message}`));
    планОбновленияCloudflared(24 * 3600000);
  }, задержка);
  запуск.unref?.();
}

function toolAvailable(name, versionArgs = ['--version']) {
  const probe = spawnSync(name, versionArgs, { windowsHide: true, encoding: 'utf8' });
  return !probe.error && probe.status === 0;
}

// ── Приоритеты процессов ────────────────────────────────────────────────────
// Эфир идёт на той же машине, что и VRChat, браузер и антивирус. Стоит кому-то
// из них занять все ядра — продюсер не успевает к реальному времени, и зритель
// видит фриз. Поэтому всё, через что проходит поток (сам сервер: он
// прокачивает поток через свой event loop; продюсеры, релей, RTSP-пушеры,
// MediaMTX, туннель, помощники звука и окна), идёт с HIGH. Работа эфира
// ограничена темпом реального времени, лишнего он не берёт, поэтому HIGH не
// отнимает у игры больше, чем эфиру нужно, — но под нагрузкой эфир всегда
// получает процессор первым. Исключение — кодирование на процессоре (ниже).
// Фон (загрузки yt-dlp, превью, ffprobe, опросы PowerShell,
// распаковка компонентов) — ступенью ниже обычного: он не срочный и не должен
// отнимать процессор у эфира и игры. Не LOW: под полной нагрузкой игры он бы
// почти не получал времени, и следующий трек не успевал бы скачаться.
// Windows не наследует HIGH дочерним процессам, поэтому приоритет ставится
// каждому процессу сразу после запуска (BELOW_NORMAL наследуется — ffmpeg,
// которого yt-dlp зовёт для склейки, тоже окажется в фоне).
// Не HIGHEST: libuv превращает его в REALTIME_PRIORITY_CLASS, а тот под
// админом замораживает мышь, звук и драйверы.
const ПРИОРИТЕТ_ЭФИРА = osConstants.priority.PRIORITY_HIGH;
const ПРИОРИТЕТ_ФОНА = osConstants.priority.PRIORITY_BELOW_NORMAL;

function setChildPriority(child, priority) {
  // pid нет, если процесс не запустился (ENOENT) — об этом скажет его 'error'.
  if (child?.pid) { try { setPriority(child.pid, priority); } catch {} }
  return child;
}
// Каждый процесс эфира (продюсер, релей, пушеры, туннели) — в журнал: чем запущен
// и чем кончился. Запуск — подробность (debug). Конец — только если процесс упал
// сам: код выхода, хвост stderr и причина из каталога диагностики. Остановку нами
// (сигнал) и нормальный выход пишем как debug. Хвост stderr лежит на child и
// доступен тем, кто разбирает отказ (туннели).
const КОМПОНЕНТ_ПРОЦЕССА = [[/^(ffmpeg|ffprobe|mediamtx)/i, 'ffmpeg'], [/^(cloudflared|plink|ssh)/i, 'туннель'], [/^VRCast\./i, 'захват']];
function хвостStderr(child, строк = 6, символов = 700) {
  const хвост = (child.хвостСтрок || []).slice(-строк).join(' ⏎ ');
  return хвост.length > символов ? '…' + хвост.slice(-символов) : хвост;
}
function следитьЗаПроцессом(child) {
  if (!child?.pid || child.следим) return child;
  child.следим = true;
  child.хвостСтрок = [];
  const hardwareVideo = child.spawnargs?.some(arg => /^h264_(nvenc|amf|qsv)$/.test(arg));
  child.stderr?.on('data', chunk => {
    if (hardwareVideo) trackEncoderError(child, chunk);
    for (const строка of String(chunk).split(/\r?\n/)) {
      const текст = строка.trim();
      if (!текст || /^(frame|size)=\s*\d/i.test(текст)) continue;
      child.хвостСтрок.push(текст.slice(0, 300));
      if (child.хвостСтрок.length > 14) child.хвостСтрок.shift();
    }
  });
  const начало = Date.now(), имя = basename(String(child.spawnfile || '?')).replace(/\.exe$/i, '');
  const компонент = (КОМПОНЕНТ_ПРОЦЕССА.find(([шаблон]) => шаблон.test(имя)) || [0, 'эфир'])[1];
  logger.write('debug', компонент, 'PROC_START', `${имя} (pid ${child.pid}): ${(child.spawnargs || []).slice(1).join(' ').slice(0, 1200)}`);
  child.once('exit', (code, signal) => {
    const секунд = (Date.now() - начало) / 1000;
    const когда = `работал ${секунд.toFixed(1)} с`;
    // Нормальный конец: код 0, наш сигнал, выход ffmpeg по закрытию входа (255).
    // Наши остановки идут сигналом SIGTERM/SIGINT; любой другой сигнал (SIGKILL, SIGSEGV) — падение снаружи.
    // Туннели и mediamtx сообщают о своём падении сами (TUN_DROPPED, MTX_RESTART) — с причиной и хвостом; здесь не дублируем.
    if (shuttingDown || компонент === 'туннель' || /^mediamtx/i.test(имя) || code === 0 || signal === 'SIGTERM' || signal === 'SIGINT' || (code === 255 && компонент === 'ffmpeg') || (code == null && !signal)) {
      logger.write('debug', компонент, 'PROC_EXIT', `${имя} (pid ${child.pid}) завершился: код ${code ?? '—'}${signal ? `, сигнал ${signal}` : ''}, ${когда}`);
      return;
    }
    const имяКода = exitCodeName(code), хвост = хвостStderr(child);
    const текст = `${имя} упал: ${signal ? `сигнал ${signal} (снят снаружи или упал)` : `код ${code}`}${имяКода ? ` (${имяКода})` : ''}, ${когда}${хвост ? ` · stderr: «${хвост}»` : ' · stderr пуст'}`;
    const найдено = (компонент === 'ffmpeg' ? diagnoseFfmpeg(`${хвост} код ${code ?? signal}`) : null) || diagnose(`${хвост} код ${code ?? signal}`, ОБЛАСТЬ_КОМПОНЕНТА[компонент] || '');
    logEvent('warn', компонент, секунд < 3 ? 'PROC_START_FAILED' : 'PROC_CRASH', текст, найдено?.code || '');
  });
  return child;
}
const onAir = child => setChildPriority(следитьЗаПроцессом(child), ПРИОРИТЕТ_ЭФИРА);
const inBackground = child => setChildPriority(child, ПРИОРИТЕТ_ФОНА);
// Продюсеры кодируют видео. На видеокарте процессор им почти не нужен, и
// ступень выше обычного лишь страхует темп. А libx264 занимает ядра целиком:
// с приоритетом выше обычного он вытеснял бы саму игру. Поэтому кодирование
// на процессоре идёт с обычным приоритетом и на половине ядер (см. X264_THREADS).
const onAirProducer = child => setChildPriority(следитьЗаПроцессом(child),
  encoder.hardware ? ПРИОРИТЕТ_ЭФИРА : osConstants.priority.PRIORITY_NORMAL);

try { setPriority(process.pid, ПРИОРИТЕТ_ЭФИРА); } catch {}

// Пока идёт эфир, медиапоток прокачивается через event loop Node, поэтому
// в рабочих путях запрещены spawnSync/долгие синхронные вызовы: каждая
// блокировка = заикание звука. Всё, что запускается во время стрима,
// использует этот асинхронный сборщик вывода.
function spawnCollect(command, args, timeout = 10000, options = {}) {
  return new Promise(resolvePromise => {
    let child;
    // Все, кто идёт через сборщик, — разовые пробы и опросы (ffprobe, списки
    // окон и устройств, PowerShell, распаковка): это фон, а не эфир.
    try { child = inBackground(spawn(command, args, { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'], ...options })); }
    catch (error) { return resolvePromise({ status: -1, stdout: '', stderr: String(error.message || error) }); }
    let stdout = '', stderr = '';
    const timer = setTimeout(() => child.kill('SIGTERM'), timeout);
    child.stdout.setEncoding('utf8'); child.stderr.setEncoding('utf8');
    child.stdout.on('data', chunk => { stdout += chunk; });
    child.stderr.on('data', chunk => { stderr += chunk; });
    child.on('error', error => { clearTimeout(timer); resolvePromise({ status: -1, stdout, stderr: stderr || error.message }); });
    child.on('close', code => { clearTimeout(timer); resolvePromise({ status: code ?? -1, stdout, stderr }); });
  });
}

// AMD: без -forced_idr кодировщик выдаёт обычные I-кадры, а IDR — только в
// самом начале потока. HLS режет сегменты по ключевым кадрам и вставал («поток
// встал» каждые 45 с), а картинка после любой потери оставалась зелёной до
// конца эфира — фото и журнал друга, 14.10.2026. -header_spacing повторяет
// SPS/PPS у каждого ключевого кадра: без них не начнёт и зритель, зашедший позже.
// Параметры есть с FFmpeg 7.0; на старой сборке без них (проба ниже).
let amfIdr = false;

function encoderWorks(name, extra = []) {
  // Наличие ffmpeg уже известно из tools: раньше на каждый вариант кодировщика
  // запускался ещё и «ffmpeg -version» — три лишних синхронных запуска на старте.
  if (!tools.ffmpeg) return false;
  // format=nv12 обязателен для Intel QuickSync и не мешает остальным: без
  // него проба QSV падает даже там, где кодировщик есть.
  const result = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'color=s=640x360:d=0.1', '-frames:v', '1', '-vf', 'format=nv12', '-c:v', name, ...extra, '-f', 'null', '-'], {
    windowsHide: true, encoding: 'utf8', timeout: 10000,
  });
  return !result.error && result.status === 0;
}

// Тяжёлые сторонние утилиты больше не лежат внутри программы: EXE весил из-за
// них 200 МБ. Теперь они докачиваются при первом запуске в папку данных, и
// туда же кладётся ffmpeg, если его нет в системе.
// Папка инструментов — рядом с программой (tools\), старые места читаются тоже.
const TOOL_DIRS = toolDirs({ root: ROOT, dataDir: DATA_DIR });
const TOOL_DIR = TOOL_DIRS.primary;
const TOOL_SOURCES = toolSources();
let toolDownloads = {};

// Своя папка с ffmpeg должна попасть в PATH до первых проверок ниже. Раньше
// её добавлял ensureTools уже после старта: проверка видеокарты на старте не
// находила ffmpeg, запоминала «видеокарты нет», и у всех, у кого ffmpeg не
// стоит в системе, кодировал процессор. Заставка на старте тоже не поднималась.
function addToolDirToPath() {
  const found = findTool(TOOL_DIRS, exe('ffmpeg'));
  const directory = found ? dirname(found) : '';
  if (directory && !String(process.env.PATH || '').split(delimiter).includes(directory)) {
    process.env.PATH = `${directory}${delimiter}${process.env.PATH || ''}`;
  }
}
addToolDirToPath();

function toolPath(name) {
  return findTool(TOOL_DIRS, name) || (IS_LINUX ? which(name) : '');
}
// Помощники звука и захвата окон: в tools\ (в старой раскладке — runtime\<версия>\tools).
const helperPath = name => findTool(TOOL_DIRS, name) || join(TOOL_DIR, name);

const CLOUDFLARED = () => toolPath(exe('cloudflared'));
const MEDIAMTX = () => toolPath(exe('mediamtx'));
const PLINK = () => toolPath(exe('plink'));
// Обновлённая копия живёт в данных приложения: она переживает обновление
// программы и не затирается распаковкой встроенных компонентов.
const YTDLP_UPDATED = join(TOOL_DIR, exe('yt-dlp'));
const SERVER_RTSP_PORT = 8554;
// Версии на старте не спрашиваем запуском самих утилит: yt-dlp (PyInstaller)
// распаковывается ~1 с на каждый запуск, cloudflared добавляет ещё
// столько же — это секунды простоя при каждом открытии программы. Достаточно,
// что файл на месте; действительно ли он рабочий, без спешки уточнит фоновая
// проверка. ffmpeg оставляем — его запуск дёшев (~30 мс) и точность тут важна.
let tools = {
  ffmpeg: toolAvailable('ffmpeg', ['-version']),
  ytdlp: Boolean(toolPath(exe('yt-dlp'))),
  cloudflared: Boolean(CLOUDFLARED()),
  mediamtx: Boolean(MEDIAMTX()),
  plink: Boolean(PLINK()),
};
// Пробуем аппаратные кодировщики по очереди: NVIDIA, потом AMD, потом
// встроенная графика Intel. Что первым отзовётся на пробном кадре — тем и
// кодируем. Проба тяжёлая (запуск ffmpeg), поэтому результат кешируем.
const CPU_ENCODER = { name: 'libx264', label: 'Процессор', family: 'x264', hardware: false };
const NO_GPU = process.env.VRCAST_NO_GPU === '1';
const gpuAllowed = (mode = config.encoderMode) => !NO_GPU && mode !== 'cpu';
let hardwareEncoder; // undefined — ещё не проверяли; объект или null — проверили
function detectHardwareEncoder() {
  if (hardwareEncoder !== undefined) return hardwareEncoder;
  // Без ffmpeg проверять нечем — ответ «нет» не запоминаем, иначе после
  // докачки ffmpeg видеокарта так и не нашлась бы до перезапуска.
  if (!tools.ffmpeg) return null;
  const варианты = [
    { name: 'h264_nvenc', label: 'Видеокарта NVIDIA', family: 'nvenc' },
    { name: 'h264_amf', label: 'Видеокарта AMD', family: 'amf' },
    { name: 'h264_qsv', label: 'Видеокарта Intel', family: 'qsv' },
  ];
  hardwareEncoder = null;
  for (const вариант of варианты) {
    if (вариант.family === 'amf' && encoderWorks(вариант.name, ['-forced_idr', '1', '-header_spacing', '15'])) amfIdr = true;
    if (amfIdr || encoderWorks(вариант.name)) { hardwareEncoder = { ...вариант, hardware: true }; break; }
  }
  return hardwareEncoder;
}
// Шапка сессии — в начало журнала каждого запуска и в отчёт для помощи. Без неё
// по журналу друга не понять, на чём он: Windows, видеокарта и драйвер, версии
// ffmpeg/yt-dlp/mediamtx/cloudflared, VPN и обход блокировок, режим доставки.
// Пароли, ключи и адреса своих серверов сюда не попадают.
async function версияИнструмента(команда, аргументы = ['--version'], строка = 0) {
  try {
    const { stdout, stderr } = await spawnCollect(команда, аргументы, 5000);
    return String(stdout || stderr || '').split(/\r?\n/).map(x => x.trim()).filter(Boolean)[строка]?.slice(0, 120) || 'версия неизвестна';
  } catch { return 'не запускается'; }
}
async function сведенияОСистеме() {
  const гб = байты => (байты / 1024 ** 3).toFixed(1);
  const ядра = cpus();
  const зона = -new Date().getTimezoneOffset() / 60;
  const строки = [
    `Программа: VRCast Bridge ${APP_VERSION} · папка ${ROOT} · данные ${DATA_DIR} · инструменты ${TOOL_DIR} · журналы ${LOG_DIR}`,
    `Система: ${osVersion()} (${osRelease()}, ${osArch()}) · Node ${process.version} · язык ${Intl.DateTimeFormat().resolvedOptions().locale} · UTC${зона >= 0 ? '+' : ''}${зона} · работает ПК ${(uptime() / 3600).toFixed(1)} ч`,
    `Процессор: ${ядра[0]?.model?.trim() || '?'} · ${ядра.length} потоков · память ${гб(totalmem())} ГБ, свободно ${гб(freemem())} ГБ${freeDiskMb !== null ? ` · диск кэша свободно ${(freeDiskMb / 1024).toFixed(1)} ГБ` : ''}`,
  ];
  const [видео, питание] = IS_WIN
    ? await Promise.all([
      spawnCollect('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
        // Только латиница: кириллицу консоль PowerShell портит, подписи — на нашей стороне.
        'Get-CimInstance Win32_VideoController | ForEach-Object { "$($_.Name)|$($_.DriverVersion)|$($_.CurrentHorizontalResolution)x$($_.CurrentVerticalResolution)|$($_.CurrentRefreshRate)" }'], 10000),
      // Батарея и схема питания: на экономии и без розетки поток не успевает.
      spawnCollect('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
        '$b = Get-CimInstance Win32_Battery; if ($b) { "battery|$($b.BatteryStatus)|$($b.EstimatedChargeRemaining)" } else { "battery|none" }; powercfg /getactivescheme'], 8000)])
    : [await spawnCollect('sh', ['-c', 'lspci 2>/dev/null | grep -iE "vga|3d|display"'], 5000), { stdout: '' }];
  for (const строка of String(видео.stdout || '').split(/\r?\n/).map(x => x.trim()).filter(Boolean)) {
    const [имя, драйвер, экран, гц] = строка.split('|');
    строки.push(`Видеокарта: ${имя}${драйвер ? ` · драйвер ${драйвер}` : ''}${экран && экран !== 'x' ? ` · ${экран}${гц ? ` ${гц} Гц` : ''}` : ''}`);
  }
  const питаниеСтроки = String(питание.stdout || '').split(/\r?\n/).map(x => x.trim()).filter(Boolean);
  if (питаниеСтроки.length) {
    const [, статус, заряд] = (питаниеСтроки.find(x => x.startsWith('battery|')) || '').split('|');
    // Название схемы консоль отдаёт в кодировке OEM, поэтому узнаём её по GUID.
    const guid = (питаниеСтроки.join(' ').match(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i) || [''])[0].toLowerCase();
    const схема = { '381b4222-f694-41f0-9685-ff5bb260df2e': 'сбалансированная', '8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c': 'высокая производительность',
      'a1841308-3541-4fab-bc81-f71556f20b4a': 'экономия энергии', 'e9a42b02-d5df-448d-aa00-03f14749eb61': 'максимальная производительность' }[guid] || guid;
    // BatteryStatus 1 — разряжается (от батареи), 2 — подключено питание.
    строки.push(`Питание: ${статус === 'none' || !статус ? 'нет батареи (настольный ПК)' : `${статус === '1' ? 'от батареи' : 'от сети'}, заряд ${заряд}%`}${схема ? ` · схема «${схема}»` : ''}`);
  }
  const [ffmpeg, ytdlp, mediamtx, cloudflared] = await Promise.all([
    tools.ffmpeg ? версияИнструмента('ffmpeg', ['-hide_banner', '-version']) : 'нет',
    tools.ytdlp ? версияИнструмента(ytdlpPath()) : 'нет',
    tools.mediamtx ? версияИнструмента(MEDIAMTX(), ['--version']) : 'нет',
    CLOUDFLARED() && existsSync(CLOUDFLARED()) ? версияИнструмента(CLOUDFLARED(), ['--version']) : 'нет',
  ]);
  строки.push(`Кодировщик: ${encoder.label} (режим ${config.encoderMode || 'auto'}, видеокарта ${hardwareEncoder?.label || 'не найдена'})`);
  строки.push(`Инструменты: ffmpeg ${ffmpeg} · yt-dlp ${ytdlp} · mediamtx ${mediamtx} · cloudflared ${cloudflared}`);
  // «Запрет» и другие обходы блокировок меняют сеть под программой — их видно по процессам.
  const процессы = IS_WIN ? await spawnCollect('tasklist', ['/FO', 'CSV', '/NH'], 8000) : await spawnCollect('ps', ['-eo', 'comm'], 5000);
  const обход = [...new Set(String(процессы.stdout || '').match(/\b(winws|goodbyedpi|zapret|nfqws|tpws|ciadpi|byedpi|spoofdpi)\b/gi) || [])].join(', ');
  // fake-ip: VPN подменяет ответы DNS адресами из 198.18.0.0/15.
  const днс = await lookupAddress('github.com', { all: false }).catch(() => null);
  const fakeIp = днс && /^198\.1[89]\./.test(днс.address);
  строки.push(`Сеть: VPN ${vpnInterface || 'нет'} · карта для потока ${выбраннаяКарта() || 'как в системе'} · обход блокировок: ${обход || 'не найден'} · DNS github.com ${днс ? (fakeIp ? `${днс.address} (fake-ip, DNS подменяется VPN)` : 'отвечает') : 'не отвечает'}`);
  строки.push(`Карты: ${сетевыеКарты().map(карта => `${карта.name}${карта.vpn ? ' (VPN)' : ''}`).join(', ') || 'нет'}`);
  строки.push(`Доставка: вывод ${config.outputMode}${config.deliveryAuto === false ? ' (вручную)' : ' (авто)'} · ссылка ${config.tunnelProvider || 'auto'} · своих серверов ${allServers().length}`);
  строки.push(`Настройки: видео ${config.mediaQuality || '720p'}/${config.mediaFps || 30} · экран ${config.quality}/${config.fps} · битрейт ${config.videoBitrate || 'авто'}`);
  return строки;
}
let сессияСтроки = [];
async function записатьСистему() {
  if (shuttingDown) return;
  // Не запускаем CIM и сразу несколько --version поверх начавшегося эфира.
  // Явная команда «Отчёт» по-прежнему может собрать данные сразу.
  if (!сессияСтроки.length && activeKind) {
    setTimeout(запланироватьСведения, 30000).unref?.();
    return;
  }
  if (!сессияСтроки.length) сессияСтроки = await сведенияОСистеме();
  for (const строка of сессияСтроки) logger.write('info', 'система', 'SESSION_ENV', строка);
}

function запланироватьСведения() {
  записатьСистему().catch(error => logEvent('warn', 'система', 'SESSION_ENV_FAILED', `Сведения о системе не собраны: ${error.message}`));
}

// Хвост файла журнала: последние строки, без чтения всего файла.
async function хвостФайла(файл, строк) {
  let fd;
  try {
    fd = await open(файл, 'r');
    const { size } = await fd.stat();
    const от = Math.max(0, size - 256 * 1024);
    const буфер = Buffer.alloc(size - от);
    const { bytesRead } = await fd.read(буфер, 0, буфер.length, от);
    return buffer2lines(буфер.subarray(0, bytesRead), строк);
  } catch { return []; }
  finally { await fd?.close().catch(() => {}); }
}
const buffer2lines = (буфер, строк) => буфер.toString('utf8').split(/\r?\n/).filter(Boolean).slice(-строк);

// Состояние «сейчас» для отчёта: эфир, доставка, ссылки, парсеры, обновление.
function состояниеДляОтчёта() {
  const s = status();
  const ссылки = ссылкиПула().map(x => `${x.name}: ${x.state}${x.error ? ` (${x.error})` : ''}${x.kbps ? `, ${(x.kbps / 1000).toFixed(1)} Мбит/с` : ''}${x.active ? ' [активная]' : ''}`).join(' · ') || 'нет';
  return [
    `эфир: ${activeKind || 'нет'}${queuePaused ? ' (пауза)' : ''} · в очереди ${queue.length} · вывод ${config.outputMode} · кодировщик ${encoder.label}${безВидеокарты ? ' (откат на процессор до конца эфира)' : ''} · ссылка готова: ${s.linkReady ? 'да' : 'нет'}`,
    `ссылка: ${tunnelState}${tunnelProvider ? ` (${tunnelProvider})` : ''}${tunnelError ? `, ошибка: ${tunnelError}` : ''} · отдаёт поток: ${tunnelServes} · сервисы: ${ссылки}`,
    `сторож: ${волчок.snapshot ? JSON.stringify(волчок.snapshot()).slice(0, 300) : '—'}`,
    `свой сервер: принимает ${remoteChannelLive} · достижим ${remoteReachable} · хвост ${remoteBacklogSec.toFixed(1)} с · канал ${remoteCapacityKbps || '—'} кбит/с`,
    `HLS: ${JSON.stringify(hlsHealth)}`,
    `парсеры: ${parsersMessage(parsersState.kodik ? parsersState : null) || 'не проверялись'}`,
    `обновление: доступно ${updateState.available ? updateState.version : 'нет'}${updateState.error ? `, ошибка: ${updateState.error}` : ''}`,
    ...streamEvents.slice(-10).map(событие => `событие эфира: ${JSON.stringify(событие)}`),
  ];
}

// «Отчёт для помощи»: один текст для вставки в чат и файл logs\vrcast-report.txt.
async function собратьОтчётТекст(lang = 'ru') {
  await logger.flush();
  const записи = parseLines([...(await хвостФайла(`${LOG_FILE}.1`, 300)), ...(await хвостФайла(LOG_FILE, 900))]);
  if (!сессияСтроки.length) сессияСтроки = await сведенияОСистеме();
  return buildReport({
    version: APP_VERSION, session: сессияСтроки, state: состояниеДляОтчёта(), entries: записи, lang,
    tails: {
      launcher: await хвостФайла(join(LOG_DIR, 'launcher.log'), 40),
      layout: await хвостФайла(join(LOG_DIR, 'layout.log'), 30),
      crash: await хвостФайла(join(LOG_DIR, 'crash.log'), 60),
    },
  });
}

// Режим выбора: auto — видеокарта, если есть, иначе процессор; gpu — только
// видеокарта (нет — откат на процессор); cpu — всегда процессор.
function pickEncoder(mode) {
  if (!gpuAllowed(mode)) return CPU_ENCODER;
  return detectHardwareEncoder() || CPU_ENCODER;
}
let encoder = pickEncoder(config.encoderMode);
// Кодировщик на старте эфира; смена (видеокарта ↔ процессор, откат) — в журнал.
let прошлыйКодировщик = encoder.label;
function выбратьКодировщикЭфира() {
  encoder = pickEncoder(config.encoderMode); безВидеокарты = false;
  if (encoder.label === прошлыйКодировщик) return;
  logEvent('info', 'ffmpeg', 'ENC_CHANGE', `Кодировщик: ${прошлыйКодировщик} → ${encoder.label} (режим ${config.encoderMode || 'auto'}, видеокарта ${hardwareEncoder?.label || 'не найдена'})`,
    !encoder.hardware && config.encoderMode !== 'cpu' ? 'VRC-GPU-002' : '');
  прошлыйКодировщик = encoder.label;
}

// Сбой при открытии или работе GPU может завершить FFmpeg раньше, чем
// сработает наблюдение за зависшим потоком. Повторяем на CPU только при
// явной ошибке драйвера. Битый файл или сетевой тайм-аут не повод менять кодер.
function recoverEncoder(child) {
  if (!encoder.hardware || stopping || shuttingDown) return false;
  const failure = child.encoderFailed || (child.хвостСтрок || []).some(line =>
    ['VRC-FFM-003', 'VRC-GPU-003'].includes(diagnoseFfmpeg(line)?.code));
  if (!failure) return false;
  logEvent('warn', 'ffmpeg', 'ENC_FALLBACK_CPU', `${encoder.label} сообщила об ошибке — перехожу на процессор до следующего эфира`, 'VRC-GPU-001');
  encoder = CPU_ENCODER;
  безВидеокарты = true;
  прошлыйКодировщик = encoder.label;
  return true;
}

// Кеш можно унести на другой диск: на системном место кончается быстрее всего.
// Пустое значение — папка по умолчанию рядом с настройками.
function mediaCacheDir() {
  if (!config.cacheRoot) return DEFAULT_CACHE_DIR;
  return join(config.cacheRoot, 'VRCastBridge-cache');
}

function ensureCacheDir() {
  const directory = mediaCacheDir();
  mkdirSync(directory, { recursive: true });
  return directory;
}

// Буквы дисков перебираем проверкой существования: ни одного процесса. Но не
// синхронно: уборка зовёт это раз в 10 минут посреди эфира, а отключённый
// сетевой диск отвечает на проверку секундами — всё это время event loop, а
// с ним и поток, стоял бы. Асинхронные проверки идут параллельно в фоне.
async function listDrives() {
  const буквы = [];
  for (let code = 67; code <= 90; code++) буквы.push(String.fromCharCode(code));
  const есть = await Promise.all(буквы.map(letter => access(`${letter}:\\`).then(() => `${letter}:`, () => null)));
  return есть.filter(Boolean);
}

// Настройки и очередь пишем через временный файл и переименование:
// сбой питания или полный диск посреди записи оставляют старый целый файл,
// а не обрезанный JSON, который при следующем старте молча стал бы пустым.
function writeJsonAtomic(file, value) {
  mkdirSync(DATA_DIR, { recursive: true });
  const temporary = `${file}.tmp`;
  const text = JSON.stringify(value, null, 2);
  writeFileSync(temporary, text, 'utf8');
  // Антивирус или индексатор иногда держит файл, и Windows отказывает в
  // замене (EPERM/EBUSY). Тогда пишем по-старому, прямо в файл, — лучше так,
  // чем потерять изменение.
  try { renameSync(temporary, file); }
  catch { writeFileSync(file, text, 'utf8'); rmSync(temporary, { force: true }); }
}

function saveConfig(next) {
  const updated = { ...config, ...next };
  writeJsonAtomic(CONFIG_FILE, updated);
  const deliveryChanged = updated.outputMode !== config.outputMode || updated.activeServerId !== config.activeServerId
    || updated.remoteBindAddress !== config.remoteBindAddress || updated.routeAuto !== config.routeAuto;
  const bitrateChanged = updated.videoBitrate !== config.videoBitrate;
  const previousServer = config.servers?.find?.(item => item.id === config.activeServerId);
  const nextServer = updated.servers?.find?.(item => item.id === updated.activeServerId);
  if (previousServer?.host !== nextServer?.host || previousServer?.rtspPort !== nextServer?.rtspPort
      || previousServer?.channel !== nextServer?.channel || updated.outputMode !== config.outputMode || updated.activeServerId !== config.activeServerId
      || updated.remoteBindAddress !== config.remoteBindAddress || updated.routeAuto !== config.routeAuto
      || updated.tunnelProvider !== config.tunnelProvider) отменитьЗамеры();
  config = updated;
  if (deliveryChanged || bitrateChanged) {
    remoteBudgetKbps = 0;
    if (deliveryChanged) remoteCapacityKbps = 0;
    scheduleBitrateUpdate();
  }
}

// Дочитывает то, чего не хватает, не блокируя работу: длительность, кодеки,
// кодеки. Идёт по одному файлу за раз, чтобы не устраивать
// толпу ffprobe на большом списке.
// Превью хранится как /thumbs/<id>.jpg. Файл мог пропасть: сборщик мусора
// удаляет картинки, чей id больше не совпадает ни с одним треком (так бывало
// после смены id при загрузке шаблона). Тогда в списке висел битый значок.
function thumbFileMissing(item) {
  const m = /^\/thumbs\/([^/?]+)/.exec(item.thumbnail || '');
  return m ? !existsSync(join(THUMB_DIR, decodeURIComponent(m[1]))) : false;
}

// После перезапуска приводим библиотеку в порядок: пропавшие превью создаём
// заново, а битые локальные файлы перепроверяем — fillMissingInfo пометит их
// недоступными. Здоровые треки (есть длительность и превью) не трогаем.
async function repairLibrary() {
  let changed = false;
  for (const item of queue) {
    if (item.local && thumbFileMissing(item)) { item.thumbnail = ''; changed = true; }
  }
  const надоПроверить = queue.filter(item =>
    item.local && (item.unavailable || !item.duration || !item.thumbnail));
  for (const item of надоПроверить) item.probed = false;
  if (changed) saveQueue();
  if (надоПроверить.length) await fillMissingInfo(надоПроверить);
}

async function fillMissingInfo(items) {
  for (const item of items) {
    if (!item.local || item.probed) continue;
    try {
      const сведения = await mediaInfoAsync(item.sourceUrl);
      Object.assign(item, {
        duration: item.duration || сведения.duration || null,
        hasVideo: сведения.hasVideo, hasAudio: сведения.hasAudio,
        videoCodec: сведения.videoCodec, audioCodec: сведения.audioCodec,
        probed: true, unavailable: false, missing: false,
      });
      if ((сведения.hasVideo || сведения.hasAudio) && !item.thumbnail) generateThumbnail(item);
    } catch {
      // ffprobe не прочитал файл — он битый или в неподдерживаемом формате.
      // Помечаем недоступным, чтобы трек краснел в списке и пропускался, а не
      // срывал эфир, когда очередь до него дойдёт.
      item.probed = true; item.unavailable = true;
    }
  }
  saveQueue();
}

// Выбор звуковой дорожки и субтитров: сохраняется вместе с элементом очереди.
function normalizeTrackChoice(raw) {
  const out = {};
  const track = Math.floor(Number(raw.audioTrack));
  if (track > 0 && track < 64) out.audioTrack = track;
  const sub = raw.subtitle;
  if (sub?.kind === 'external' && typeof sub.path === 'string' && sub.path) out.subtitle = { kind: 'external', path: sub.path };
  else if (sub?.kind === 'embedded' && Number.isInteger(sub.index) && sub.index >= 0 && sub.index < 64) out.subtitle = { kind: 'embedded', index: sub.index, ...(sub.bitmap ? { bitmap: true } : {}) };
  if (['small', 'normal', 'large'].includes(raw.subStyle)) out.subStyle = raw.subStyle;
  for (const key of ['audioTracks', 'subTracks']) if (Array.isArray(raw[key])) out[key] = raw[key].slice(0, 64).map(t => ({ ...t })).filter(t => t && typeof t === 'object');
  return out;
}

function normalizeQueueItem(raw, freshId = false) {
  if (!raw || typeof raw !== 'object' || typeof raw.sourceUrl !== 'string' || !raw.sourceUrl.trim()) return null;
  const local = Boolean(raw.local);
  const sourceUrl = local ? resolve(raw.sourceUrl) : raw.sourceUrl.trim();
  // Пропавший файл не выбрасываем: внешний диск или сетевая папка могли быть
  // просто не подключены, и следующее сохранение навсегда стёрло бы трек из
  // очереди. Оставляем его недоступным — он краснеет в списке,
  // эфир его пропускает, а вернётся диск — трек снова заиграет.
  let пропал = false;
  if (local) {
    try { if (!statSync(sourceUrl).isFile()) return null; }
    catch { пропал = true; }
  }
  if (!local && !validWebUrl(sourceUrl)) return null;
  // Разбор файла тут больше не делается. Условие «нет кодека» истинно для
  // любого mp3, и шаблон из шестидесяти песен превращался в шестьдесят
  // блокирующих запусков ffprobe подряд — процесс замирал на минуты. Файлы
  // разбираются отдельно и без блокировки, сразу после добавления.
  const technical = {};
  return {
    id: freshId ? crypto.randomUUID() : String(raw.id || crypto.randomUUID()),
    title: String(raw.title || (local ? basename(sourceUrl) : sourceUrl)).slice(0, 500), sourceUrl,
    duration: Number(raw.duration) > 0 ? Number(raw.duration) : null,
    thumbnail: String(raw.thumbnail || '').slice(0, 2000), local,
    hasVideo: technical.hasVideo ?? raw.hasVideo !== false, hasAudio: technical.hasAudio ?? raw.hasAudio !== false,
    videoCodec: String(technical.videoCodec || raw.videoCodec || ''), audioCodec: String(technical.audioCodec || raw.audioCodec || ''),
    // missing — отдельная пометка «файла нет на месте»: её эфир перепроверяет
    // перед запуском. Файл, который не прочитал ffprobe, остаётся недоступным,
    // а вот вернувшийся с диска трек снимает старую пометку сам.
    unavailable: пропал || (Boolean(raw.unavailable) && !raw.missing), probed: Boolean(raw.probed),
    missing: пропал,
    direct: Boolean(raw.direct), live: Boolean(raw.live),
    ...normalizeTrackChoice(raw),
    // Пометку «аниме» раньше теряли при сохранении в список: серии из списка
    // шли через yt-dlp («Unsupported URL») и прогревались все подряд. Берём её
    // и по самой ссылке — так чинятся и уже сохранённые списки.
    anime: Boolean(raw.anime) || (!local && isAnimeUrl(sourceUrl)),
    ...(raw.search ? { search: String(raw.search).slice(0, 300) } : {}),
    ...(raw.foundUrl && validWebUrl(String(raw.foundUrl)) ? { foundUrl: String(raw.foundUrl) } : {}),
  };
}

function normalizeList(raw) { return (Array.isArray(raw) ? raw : []).map(item => normalizeQueueItem(item)).filter(Boolean); }

function appendItems(items) {
  if (queue.length + items.length > MAX_ITEMS) throw new CollectionError('В коллекции помещается до ' + MAX_ITEMS + ' роликов. Создайте другую коллекцию.');
  queue.push(...items);
}

function loadQueue() {
  try { return normalizeList(collections.read(collections.active).items); } catch { return []; }
}

function saveQueue() {
  try { collections.save(queue, { loopMode: config.loopMode }); }
  catch (error) { log(`Коллекции: не удалось сохранить очередь — ${error.message}`); }
  warmQueueSoon();
}

// Вид списка коллекций для интерфейса. У активной счёт и обложку берём с живой очереди.
// Обложка — превью первого ролика, но только то, что реально открывается: ссылка или существующий файл.
const coverUsable = url => /^https?:\/\//i.test(url) || (/^\/thumbs\//.test(url) && !thumbFileMissing({ thumbnail: url }));
function collectionsView(withCovers = false) {
  const active = collections.active;
  const total = queue.reduce((sum, item) => sum + (Number(item.duration) > 0 ? Number(item.duration) : 0), 0);
  const list = collections.list().map(({ covers, ...entry }) => {
    const own = entry.id === active ? { ...entry, count: queue.length, durationSec: total > 0 ? Math.round(total) : null } : entry;
    if (!withCovers) return own;
    const candidates = entry.id === active ? queue.slice(0, 12).map(item => item.thumbnail) : covers;
    return { ...own, cover: candidates.find(url => url && coverUsable(url)) || null };
  });
  return { active, collections: list };
}
function collectionsBrief() {
  const brief = collections.brief();
  const active = brief.collections.find(item => item.id === brief.active);
  if (active) active.count = queue.length;
  return brief;
}

// Подмена очереди на экране. Играющий ролик не трогаем: он доигрывает, а если его
// нет в новой очереди, следующим пойдёт первый из неё.
function replaceQueue(items) {
  const keep = new Set(items.map(item => item.id));
  for (const item of queue) if (!keep.has(item.id) && item.id !== currentId) forgetItemState(item.id);
  queue = items;
  queueIndex = currentId && activeKind === 'queue' ? queue.findIndex(entry => entry.id === currentId) : -1;
  warmQueueSoon();
  восстановитьПревью(queue);
}

function activateCollection(id) {
  if (!collections.has(id)) throw new CollectionError('Коллекция не найдена.', 404);
  if (id === collections.active) return;
  collections.save(queue, { loopMode: config.loopMode });
  const data = collections.read(id);
  collections.activate(id);
  replaceQueue(normalizeList(data.items));
  if (['once', 'one', 'all'].includes(data.loopMode) && data.loopMode !== config.loopMode) saveConfig({ loopMode: data.loopMode });
  log(`Коллекция «${data.name}»: в очереди роликов — ${queue.length}`);
}

function createCollection(name, items = []) {
  collections.save(queue, { loopMode: config.loopMode });
  const data = collections.create(name, items, { loopMode: config.loopMode, activate: true });
  replaceQueue(normalizeList(data.items));
  log(`Новая коллекция «${data.name}»`);
  return data;
}

function openFolder(dir) {
  if (process.env.VRCAST_NO_OPEN) return;
  spawn(IS_WIN ? 'explorer.exe' : 'xdg-open', [dir], { windowsHide: true, detached: true, stdio: 'ignore' }).on('error', () => {}).unref();
}

// Ближайшие ролики готовим заранее, не дожидаясь запуска эфира: тогда переход
// с экрана на видео и первый запуск списка идут из готового файла и происходят
// сразу, а не через ожидание yt-dlp. Пауза нужна, чтобы добавление десятка
// ссылок подряд не запускало прогрев на каждой.
let warmTimer = null;
function warmQueueSoon() {
  clearTimeout(warmTimer);
  warmTimer = setTimeout(() => {
    prefetchQueue(Math.max(0, queueIndex)).catch(() => {});
  }, 1500);
}

function очиститьОчередь() {
  // Сначала фиксируем очистку. При ошибке диска оставляем эфир и файлы на месте.
  collections.save([], { loopMode: config.loopMode });
  if (queue.length) log(`Очередь очищена: убрано видео — ${queue.length}`);
  if (activeKind === 'queue') stopActive();
  queue = []; resolvedMedia.clear(); mediaFailures.clear(); cacheDeclined.clear(); warmQueueSoon();
}

// Экспорт и импорт очереди: обычный JSON-файл, который можно сохранить, передать
// или вернуть позже. Импорт добавляет ролики в конец очереди, ничего не заменяя.
function exportQueue() {
  return { app: 'VRCast Bridge', kind: 'queue', version: 1, exportedAt: new Date().toISOString(),
    items: queue.map(item => ({ title: item.title, sourceUrl: item.sourceUrl, duration: item.duration, thumbnail: item.thumbnail,
      local: item.local, hasVideo: item.hasVideo, hasAudio: item.hasAudio, direct: item.direct, live: item.live, anime: item.anime,
      ...(item.search ? { search: item.search } : {}), ...(item.foundUrl ? { foundUrl: item.foundUrl } : {}) })) };
}

function importQueue(body) {
  const raw = Array.isArray(body) ? body : body?.items;
  if (!Array.isArray(raw)) throw new Error('В файле нет списка роликов. Нужен файл, сохранённый кнопкой «Экспорт».');
  const separate = body && !Array.isArray(body) && body.asCollection === true;
  const restored = raw.map(item => normalizeQueueItem(item, true)).filter(Boolean);
  if (!restored.length) throw new Error('В файле не нашлось подходящих роликов.');
  if (restored.length > MAX_ITEMS) throw new CollectionError('Слишком много роликов в файле. Максимум ' + MAX_ITEMS + '.');
  if (separate) createCollection(body.name || 'Импорт');
  // Добавление не должно менять уже играющий трек и его настройки.
  appendItems(restored);
  fillMissingInfo(restored).catch(() => {});
  saveQueue();
  восстановитьПревью(restored, false); // чужие /thumbs из файла с другого компьютера тоже заменяются
  log(`Импорт очереди: добавлено роликов — ${restored.length}`);
  return restored.length;
}

// ---------- журнал ----------
// Формат строки, редакция секретов, склейка повторов и ротация — в src/logging.js;
// каталог «код → что делать» — в src/diagnostics.js. Здесь только входы для кода сервера:
//   logEvent(уровень, компонент, СОБЫТИЕ, текст[, код]) — явное событие;
//   log(текст) / logDetail(текст) — прежний вид, уровень и компонент выводятся из текста.
// Ошибка и предупреждение без кода получают его по тексту, если случай известен.
function logEvent(level, component, event, message, code = '') {
  if (!code && levelRank(level) >= 2) code = diagnose(message, ОБЛАСТЬ_КОМПОНЕНТА[component] || '')?.code || '';
  return logger.write(level, component, event, message, { code });
}

function log(message) {
  const c = classifyLegacy(message);
  return logEvent(c.level, c.component, c.event, message);
}

// Подробности (всё, что не нужно в окне «Журнал»): только в vrcast-debug.log.
const МЕТКИ_ПОДРОБНОСТЕЙ = { 'процесс': ['процесс', 'PROC'], 'настройки': ['настройки', 'CFG'], 'эфир': ['эфир', 'AIR_DETAIL'],
  'состояние': ['эфир', 'AIR_STATE'], 'аниме': ['парсер', 'PARSER_CHECK'], 'зависание': ['эфир', 'AIR_STALL_DETAIL'] };
function logDetail(message) {
  const text = String(message);
  const tag = /^\[([^\]\s0-9]+)[^\]]*\]\s*/.exec(text);
  const [component, event] = (tag && МЕТКИ_ПОДРОБНОСТЕЙ[tag[1]]) || ['сервер', 'DETAIL'];
  return logger.write('debug', component, event, text);
}

// Окно «Журнал», отчёт и проверки читают записи отсюда: уровень «важное» —
// это info и выше без шума (подробности остаются в debug-файле).
const ВАЖНЫЕ_СОБЫТИЯ = /^(SESSION_START|AIR_START|AIR_STOP|SRC_PLAY|TUN_READY|TUN_URL_CHANGED|TUN_RECOVERED|TUN_WATCHDOG_ACTION|ENC_|UPD_|CFG_CHANGE|DLV_STATE|REPORT_)/;
const stampTime = ms => stamp(ms).slice(11, 19);
function logEntries({ minLevel = 'info', limit = 300 } = {}) {
  return logger.recent({ minLevel, limit });
}


// Что сейчас в эфире и на какой секунде — чтобы у фриза было «место».
function streamContext() {
  const item = queue.find(entry => entry.id === currentId);
  return {
    kind: activeKind || 'idle',
    itemId: currentId || '',
    title: item ? item.title : (activeKind === 'screen' ? 'Захват экрана' : ''),
    position: activeKind === 'queue' ? Number(currentSourcePosition().toFixed(1)) : null,
  };
}

// Событие качества эфира (фриз, просадка, коррекция задержки): кладём в
// кольцевой журнал для интерфейса и подробно пишем в файл ошибок с местом.
function recordStreamEvent(kind, detail, extra = {}, contextOverride = null) {
  const context = contextOverride || streamContext();
  const event = { at: Date.now(), kind, detail, ...context, ...extra };
  streamEvents = [...streamEvents.slice(-59), event];
  const место = context.position !== null ? ` · ${context.title || 'трек'} на ${context.position}с` : context.title ? ` · ${context.title}` : '';
  const хвост = Object.entries(extra).map(([k, v]) => `${k}=${v}`).join(' ');
  logEvent('warn', 'эфир', { freeze: 'AIR_FREEZE', drift: 'AIR_DRIFT', 'remote-congestion': 'AIR_CONGESTION' }[kind] || 'AIR_QUALITY',
    `${detail}${место}${хвост ? ` · ${хвост}` : ''}`, kind === 'freeze' ? 'VRC-FFM-011' : '');
}

let tunnelGeneration = 0;

// Пул быстрых ссылок. Все сервисы поднимаются разом (Pinggy — только если его
// выбрали: ссылка живёт час), и каждый проверяется так, как его увидит зритель.
// Активной становится выбранная или самая быстрая из рабочих, остальные ждут в
// запасе: перестала активная отдавать поток — переключаемся на запасную сразу.
// Раньше «Авто» брал того, кто первым выдал адрес, а если поток по нему не шёл —
// показывал ошибку и стоял.
const пул = new Map(); // ключ → { key, name, child, url, state, kbps, ttfbMs, error, снаружи, timer }
let выборТаймер = null;
// Сторож перезапускает сервис «на месте»: пока он поднимается, запасные ссылки
// не подхватывают адрес (иначе вышла бы смена сервиса, а не переподключение).
let удержан = { key: '', до: 0 };
const активнаяЗапись = () => [...пул.values()].find(запись => запись.child && запись.child === tunnelProcess && tunnelUrl);

function stopPublicTunnel() {
  tunnelGeneration++;
  clearTimeout(выборТаймер); выборТаймер = null;
  cancelTunnelVerification();
  for (const запись of пул.values()) { clearTimeout(запись.timer); запись.child?.kill('SIGTERM'); }
  пул.clear();
  провалыПула.clear();
  tunnelServes = null; tunnelMetrics = null; tunnelBudgetKbps = 0;
  tunnelProcess = null; tunnelCandidates = new Set(); tunnelUrl = ''; tunnelState = 'idle'; tunnelError = ''; tunnelProvider = '';
  удержан = { key: '', до: 0 };
  волчок.reset();
}

// Наш ли ответ идёт через ссылку: /stream/ping отдаёт «vrcast». Заглушка сервиса
// или его ошибка так не ответит.
async function пингСсылки(url) {
  try {
    const ответ = await fetch(`${url}/stream/ping`, { signal: AbortSignal.timeout(8000), headers: { 'User-Agent': 'LibVLC/3.0 VRCast' } });
    return ответ.ok && (await ответ.text()).trim() === 'vrcast';
  } catch { return false; }
}

// Открывается ли ссылка снаружи. Свой ПК иногда не достаёт до своей же ссылки
// (провайдер режет сервис), а зрители из других стран смотрят: замер 13.10.2026 —
// с ноутбука Cloudflare «не отдаёт данные», с другого ПК та же ссылка 76–106 Мбит/с.
// Спрашиваем check-host.net: три случайных проверочных узла (страны выбирает
// сервис, бывает и Россия), ответ за 5–15 с. Сервису уходит адрес ссылки.
const внешниеПроверки = new Map(); // адрес → { at, ok }
async function снаружиОткрывается(url, путь = '/stream/ping', signal) {
  const ключ = url + путь, было = внешниеПроверки.get(ключ);
  if (было && Date.now() - было.at < 120000) return было.ok;
  const ok = await внешняяПроверка(url, путь, signal);
  if (signal?.aborted) return false;
  for (const [key, value] of внешниеПроверки) if (Date.now() - value.at >= 120000) внешниеПроверки.delete(key);
  внешниеПроверки.set(ключ, { at: Date.now(), ok });
  return ok;
}
async function внешняяПроверка(url, путь, signal) {
  const deadline = () => signal ? AbortSignal.any([signal, AbortSignal.timeout(10000)]) : AbortSignal.timeout(10000);
  try {
    const заявка = await (await fetch(`https://check-host.net/check-http?host=${encodeURIComponent(`${url}${путь}`)}&max_nodes=3`,
      { headers: { accept: 'application/json' }, signal: deadline() })).json();
    for (let попытка = 0; попытка < 6 && заявка.request_id; попытка++) {
      await new Promise(resolve => setTimeout(resolve, 3000));
      if (signal?.aborted) return false;
      const итог = await (await fetch(`https://check-host.net/check-result/${заявка.request_id}`,
        { headers: { accept: 'application/json' }, signal: deadline() })).json();
      const ответы = Object.values(итог).filter(Boolean).flat();
      if (ответы.some(ответ => ответ?.[3] === '200')) return true;
      if (ответы.length >= Object.keys(итог).length) return false;
    }
  } catch {}
  return false;
}

// Для туннеля оставляем запас на одновременную загрузку двух сегментов.
function применитьСкорость(запись) {
  if (!запись.kbps) return;
  tunnelBudgetKbps = initialTunnelBudget(запись.kbps, запись.ttfbMs);
  scheduleBitrateUpdate();
  tunnelSpeedMbps = Number((запись.kbps / 1000).toFixed(2));
  if (tunnelMetrics) tunnelMetrics.throughputMbps = tunnelSpeedMbps;
  const p = профильКанала();
  log(`Скорость ссылки ${запись.name} ~${(запись.kbps / 1000).toFixed(1)} Мбит/с, ответ ${запись.ttfbMs} мс — эфир через неё пойдёт в ${p.quality}/${p.fps}, ${p.bitrateKbps} кбит/с`);
}

// Скорость каждой рабочей ссылки, по очереди: параллельные замеры делили бы
// канал и врали. Во время эфира не меряем — замер отнял бы канал у зрителей.
let очередьЗамеров = Promise.resolve();
let замеры = new AbortController();
const процессыЗамеров = new Set();

function отменитьЗамеры() {
  замеры.abort();
  замеры = new AbortController();
  for (const child of процессыЗамеров) {
    try { child.kill('SIGTERM'); } catch {}
  }
}

function процессЗамера(child) {
  процессыЗамеров.add(child);
  child.once('close', () => процессыЗамеров.delete(child));
  return child;
}
function замеритьЗапись(запись) {
  const { signal } = замеры;
  очередьЗамеров = очередьЗамеров.then(async () => {
    if (signal.aborted || пул.get(запись.key) !== запись || запись.снаружи || activeKind || проверкаТуннелей.running) return;
    const { rawKbps, ttfbMs } = await measureTunnelKbps(запись.url, signal);
    if (signal.aborted || пул.get(запись.key) !== запись || !(rawKbps > 50)) return;
    запись.kbps = Math.round(rawKbps); запись.ttfbMs = ttfbMs;
    запомнитьСкоростьТуннеля(запись.key, rawKbps);
    if (tunnelProcess === запись.child) применитьСкорость(запись);
  }).catch(() => {});
}

// Новая ссылка: сервис мог выдать адрес раньше, чем она заработала (у Cloudflare
// бывает и 15 с), поэтому стучимся до 40 с. Отсюда не открылась — спрашиваем
// снаружи и только потом называем нерабочей.
async function проверитьНовую(запись) {
  for (const до = Date.now() + 40000; Date.now() < до;) {
    if (пул.get(запись.key) !== запись || запись.state !== 'verifying') return;
    if (await пингСсылки(запись.url)) return готоваЗапись(запись, false);
    await new Promise(resolve => setTimeout(resolve, 2000));
  }
  if (пул.get(запись.key) !== запись || запись.state !== 'verifying') return;
  if (await снаружиОткрывается(запись.url)) return готоваЗапись(запись, true);
  if (пул.get(запись.key) === запись && запись.state === 'verifying') {
    if (запись.key === 'cloudflare' && retryCloudflareRoute(путиПотока(), запись, '', true)) запись.retryRoute = true;
    отказЗаписи(запись, 'ссылка не открывается ни отсюда, ни снаружи');
  }
}

function готоваЗапись(запись, снаружи) {
  if (пул.get(запись.key) !== запись) return;
  if (запись.state !== 'verifying') return;
  запись.проверена = true;
  запись.state = 'ready'; запись.снаружи = снаружи; запись.error = '';
  провалыПула.delete(запись.key);
  if (запись.key === 'cloudflare') cfНеСтартовал = 0;
  if (удержан.key === запись.key) удержан = { key: '', до: 0 };
  log(`Быстрая ссылка · ${запись.name} работает${снаружи ? ' — с этого ПК не открывается (провайдер режет сервис), но снаружи открывается' : ''}`);
  if (!снаружи) замеритьЗапись(запись);
  if (!tunnelUrl) запланироватьВыбор();
}

// Отказ ссылки: причина, хвост stderr процесса и код из каталога диагностики.
// Повторные отказы того же сервиса уходят в подробный журнал: первый — warn.
function журналОтказаТуннеля(запись, причина, событие = 'TUN_FAILED') {
  const хвост = запись.child ? хвостStderr(запись.child, 4, 400) : '';
  const найдено = diagnose(`${причина} ${хвост}`, 'TUN');
  logEvent(провалыПула.get(запись.key) ? 'debug' : 'warn', 'туннель', событие,
    `Быстрая ссылка · ${запись.name}: ${причина}${хвост ? ` · stderr: «${хвост}»` : ''}`, найдено?.code || '');
}

function отказЗаписи(запись, причина) {
  запись.state = 'failed'; запись.error = причина;
  журналОтказаТуннеля(запись, причина);
  // Остальное (снять с активной, перезапуск позже) сделает обработчик закрытия.
  if (запись.child && запись.child.exitCode === null && запись.child.signalCode === null) return void запись.child.kill('SIGTERM');
  закрытаЗапись(запись);
}

function закрытаЗапись(запись) {
  // Пока пользователь ждёт выбранный сервис, один раз сразу пробуем вторую
  // карту. Не выдаём временную ссылку, которую через несколько секунд заменим.
  if (запись.retryRoute && пул.get(запись.key) === запись) {
    clearTimeout(запись.timer);
    запуститьЗапись(запись.key).catch(() => {});
    return;
  }
  if (запись.child && tunnelProcess === запись.child) {
    if (!запись.удержать) волчок.noteReason(запись.key === 'pinggy' && Date.now() - запись.startedAt > 55 * 60000 ? 'expired' : 'dropped');
    снятьАктивную(запись);
  }
  перезапуститьПозже(запись);
  проверитьВсеОтказали();
}

// Упавший сервис пробуем снова: первые два раза через 10 с (с «запретом» первый
// запрос cloudflared иногда срывается, а повтор проходит — замер 13.10.2026),
// дальше раз в минуту: сеть могла поменяться (VPN, карта, провайдер отпустил).
const провалыПула = new Map();
function перезапуститьПозже(запись) {
  clearTimeout(запись.timer);
  const провалы = (провалыПула.get(запись.key) || 0) + 1;
  провалыПула.set(запись.key, провалы);
  запись.timer = setTimeout(() => {
    if (пул.get(запись.key) === запись && config.outputMode === 'tunnel' && !stopping && !shuttingDown) запуститьЗапись(запись.key);
  }, запись.быстро ? 500 : запись.key === 'pinggy' && провалы <= 2 ? 3000 : провалы <= 2 ? 10000 : 60000); // Pinggy сам закрывается через час — сразу новый
  запись.timer.unref?.();
}

// Какую ссылку отдать зрителям: выбранную вручную, как только она заработала
// (пока она ещё поднимается — ждём её), иначе самую быструю из рабочих.
// Открывающиеся только снаружи — в конце: их скорость отсюда не измерить.
function лучшаяЗапись() {
  if (удержан.key && Date.now() < удержан.до) return null;
  const выбран = пул.get(config.tunnelProvider);
  if (выбран?.state === 'ready') return выбран;
  if (выбран && выбран.state !== 'failed') return null;
  const скорость = запись => запись.kbps || Number(config.tunnelSpeeds?.[запись.key]) || 0;
  return [...пул.values()].filter(запись => запись.state === 'ready')
    .sort((a, b) => (a.снаружи - b.снаружи) || скорость(b) - скорость(a))[0] || null;
}

// «Авто»: первая рабочая ссылка ждёт остальных до 10 с — Cloudflare регистрируется
// дольше SSH-сервисов, а обычно он самый быстрый. Все уже решились — выбираем сразу.
function запланироватьВыбор() {
  if (tunnelUrl) return;
  const ждём = [...пул.values()].some(запись => запись.state === 'starting' || запись.state === 'verifying');
  if (!ждём || пул.get(config.tunnelProvider)?.state === 'ready') return выбратьАктивную();
  выборТаймер ||= setTimeout(выбратьАктивную, 10000);
}

function выбратьАктивную() {
  clearTimeout(выборТаймер); выборТаймер = null;
  if (tunnelUrl) return;
  const запись = лучшаяЗапись();
  if (запись) сделатьАктивной(запись);
}

function сделатьАктивной(запись, прежняя = '') {
  tunnelSegmentStreak = 0;
  tunnelProcess = запись.child; tunnelProvider = запись.name; tunnelUrl = запись.url;
  tunnelServes = null; tunnelState = 'verifying'; tunnelError = ''; tunnelMetrics = null; tunnelVerifyFails = 0;
  tunnelBudgetKbps = 0; tunnelSpeedMbps = 0;
  удержан = { key: '', до: 0 };
  волчок.setTarget({ service: запись.name, url: запись.url });
  log(прежняя
    ? `Быстрая ссылка: «${прежняя}» перестала работать — переключил на ${запись.name}. Новый адрес: ${запись.url}/stream/live.m3u8`
    : `Публичная ссылка · ${запись.name} — проверяю, что она реально отдаёт поток…`);
  применитьСкорость(запись);
  scheduleBitrateUpdate();
  cancelTunnelVerification();
  tunnelVerification = new AbortController();
  tunnelVerifyTimer = setTimeout(verifyTunnelServes, 800, tunnelVerification.signal);
  tunnelVerifyTimer.unref?.();
}

function снятьАктивную(запись) {
  cancelTunnelVerification();
  tunnelProcess = null; tunnelUrl = ''; tunnelProvider = '';
  tunnelServes = null; tunnelMetrics = null; tunnelBudgetKbps = 0;
  волчок.setTarget(null);
  const следующая = запись.удержать ? null : лучшаяЗапись();
  if (следующая) return сделатьАктивной(следующая, запись.name);
  tunnelState = 'starting'; tunnelError = '';
  log(`Быстрая ссылка: «${запись.name}» перестала работать — жду, пока заработает другая`);
}

function проверитьВсеОтказали() {
  if (tunnelUrl || !пул.size) return;
  if ([...пул.values()].every(запись => запись.state === 'failed')) {
    // Все отказали — последний запасной Pinggy: ссылка на час лучше, чем никакой.
    if (!пул.has('pinggy') && туннельДоступен('pinggy')) {
      log('Быстрая ссылка: остальные сервисы не работают — поднимаю запасной Pinggy (его ссылка живёт час)');
      return void запуститьЗапись('pinggy').catch(() => {});
    }
    if (tunnelState !== 'error') { tunnelState = 'error'; tunnelError = tunnelFailMessage(); log(tunnelError); }
  } else запланироватьВыбор();
}

// Активная ссылка перестала отдавать поток отсюда. Сначала спрашиваем снаружи:
// плейлист у зрителей открывается — оставляем (отсюда путь медленный или
// режется провайдером). Снаружи не открывается, а туннель жив (наш ping через
// него отвечает) — дело в потоке, а не в ссылке, менять сервис бесполезно.
// Иначе ссылка мертва: переключаемся на запасную.
async function провалАктивной(signal, причина) {
  const запись = активнаяЗапись();
  if (!запись || signal.aborted) return;
  // Эфира нет — потока в ссылке и не должно быть (плейлист 404). Туннель жив —
  // ссылка готова, её можно вставлять. Раньше это писалось «не отдаёт поток»
  // сотни раз подряд (журнал друга) и каждый раз дёргало внешнюю проверку.
  if (!activeKind && await пингСсылки(запись.url)) {
    if (signal.aborted || activeKind) return;
    tunnelServes = true; tunnelState = 'ready'; tunnelError = '';
    return;
  }
  if (signal.aborted) return;
  if (await снаружиОткрывается(запись.url, '/stream/live.m3u8', signal)) {
    if (signal.aborted || активнаяЗапись() !== запись) return;
    запись.снаружи = true; tunnelServes = true; tunnelState = 'ready'; tunnelError = '';
    log(`Быстрая ссылка · ${запись.name}: отсюда поток идёт плохо, но снаружи открывается — зрителям видно, оставляю`);
    return;
  }
  if (signal.aborted) return;
  if (await пингСсылки(запись.url)) {
    if (signal.aborted) return;
    tunnelServes = false; tunnelState = 'error'; tunnelMetrics = null; tunnelError = причина;
    log(`Публичная ссылка не отдаёт поток · ${причина}`);
    return;
  }
  if (!signal.aborted && активнаяЗапись() === запись) отказЗаписи(запись, причина);
}

// ── Сторож публичной ссылки ──────────────────────────────────────────────────
// Раз в 15 с стучится в публичный адрес /stream/ping и при нескольких промахах
// подряд поднимается по лестнице: повторить → переподключить сервис → сменить
// сервис → предложить свой сервер (логика — src/tunnel-watchdog.js). Трогает
// только процесс туннеля: локальный RTSP/HLS и эфир идут как шли.
const событияСторожа = [];
async function пробаСсылки(url) {
  const запись = активнаяЗапись();
  try {
    // cloudflared сам знает, есть ли у него соединения с краем (503 — нет ни одного).
    if (запись?.metricsPort) {
      const готов = await fetch(`http://127.0.0.1:${запись.metricsPort}/ready`, { signal: AbortSignal.timeout(2000) }).catch(() => null);
      if (готов?.status === 503) return { ok: false, kind: 'edge-down', status: 503, detail: 'cloudflared: нет соединений с краем', definitive: true };
    }
    const ответ = await fetch(`${url}/stream/ping`, { signal: AbortSignal.timeout(6000), redirect: 'manual',
      headers: { 'User-Agent': 'LibVLC/3.0 VRCast', 'Cache-Control': 'no-cache' } });
    return classifyProbe({ status: ответ.status, body: await ответ.text() });
  } catch (error) { return classifyProbe({ error }); }
}

// Зависший процесс туннеля на SIGTERM не отзывается (SIGSTOP, залипший SSH): через 3 с — SIGKILL.
function добить(запись) {
  const child = запись.child;
  setTimeout(() => { try { if (child && child.exitCode === null && child.signalCode === null) child.kill('SIGKILL'); } catch {} }, 3000).unref?.();
}

async function сторожПерезапуск() {
  const запись = активнаяЗапись();
  if (!запись) return false;
  log(`Сторож: ссылка ${запись.name} не отвечает — переподключаю (эфир не затрагивается)`);
  запись.удержать = true; запись.быстро = true;
  удержан = { key: запись.key, до: Date.now() + 45000 };
  setTimeout(выбратьАктивную, 45500).unref?.();
  отказЗаписи(запись, 'сторож: ссылка не отвечает снаружи'); добить(запись);
  return true;
}

async function сторожСмена({ exclude = [] } = {}) {
  const активная = активнаяЗапись();
  const скорость = запись => запись.kbps || Number(config.tunnelSpeeds?.[запись.key]) || 0;
  const другая = [...пул.values()].filter(запись => запись.state === 'ready' && запись !== активная && !exclude.includes(запись.name))
    .sort((a, b) => (a.снаружи - b.снаружи) || скорость(b) - скорость(a))[0];
  if (другая) {
    log(`Сторож: ссылка ${активная?.name || ''} не отвечает — переключаю на ${другая.name}`);
    сделатьАктивной(другая, активная?.name || '');
    if (активная) { отказЗаписи(активная, 'сторож: ссылка не отвечает снаружи'); добить(активная); }
    return { service: другая.name, url: другая.url };
  }
  if (!exclude.includes('Pinggy') && !пул.has('pinggy') && туннельДоступен('pinggy')) {
    log('Сторож: запасных ссылок нет — поднимаю Pinggy (его ссылка живёт час)');
    запуститьЗапись('pinggy').catch(() => {});
    if (активная) { отказЗаписи(активная, 'сторож: ссылка не отвечает снаружи'); добить(активная); }
    return { service: 'Pinggy', pending: true };
  }
  return null;
}

const волчок = createTunnelWatchdog({
  probe: пробаСсылки,
  confirmOutside: url => снаружиОткрывается(url, '/stream/ping'),
  restart: сторожПерезапуск,
  switchService: сторожСмена,
  offerOwnServer: async () => { const сервер = allServers().find(item => serverReach[item.id] === true); return сервер ? { name: сервер.name } : null; },
  onEvent: событие => {
    событияСторожа.push({ at: Date.now(), ...событие }); if (событияСторожа.length > 12) событияСторожа.shift();
    if (событие.type === 'url-changed') logEvent('info', 'туннель', 'TUN_URL_CHANGED', `Ссылка для друзей изменилась (${событие.service}, причина ${событие.reason || '—'}): ${событие.url}/stream/live.m3u8 — скопируйте её снова`);
    else if (событие.type === 'recovered') logEvent('info', 'туннель', 'TUN_RECOVERED', `Сторож: ссылка снова открывается (${событие.service})${событие.by ? `, после ${событие.by}` : ''}`);
    else if (событие.type === 'failed') logEvent('warn', 'туннель', 'TUN_WATCHDOG_FAILED', `Сторож: ссылка не открывается — ${событие.reason || 'причина не определена'}`, 'VRC-TUN-004');
    else if (событие.type === 'own-server-offer') logEvent('warn', 'туннель', 'TUN_OWN_SERVER_OFFER', `Туннели не работают. Выберите свой сервер «${событие.name}» в разделе «Ссылки и серверы».`, 'VRC-TUN-006');
    else if (событие.type === 'false-alarm') logEvent('debug', 'туннель', 'TUN_FALSE_ALARM', 'Сторож: отсюда ссылка не открылась, а снаружи открывается — оставляю');
    else if (событие.type === 'action') logEvent('info', 'туннель', 'TUN_WATCHDOG_ACTION', `Сторож: шаг «${событие.kind}» (${событие.service || '—'}), ступень ${событие.rung ?? '—'}`);
    else if (событие.type === 'state') logEvent(событие.state === 'ok' ? 'info' : 'warn', 'туннель', 'TUN_WATCHDOG_STATE', `Сторож: состояние ссылки ${событие.was} → ${событие.state} (${событие.service || '—'})`);
    else if (событие.type === 'action-error' || событие.type === 'error') logEvent('warn', 'туннель', 'TUN_WATCHDOG_ERROR', `Сторож: сбой шага «${событие.kind || ''}» — ${событие.message}`);
  },
});

// Запасные ссылки тоже проверяем: готовая «про запас», но давно мёртвая ссылка —
// худшее, на что можно переключиться в беде.
function проверитьЗапасные() {
  const активная = активнаяЗапись();
  for (const запись of пул.values()) {
    if (запись.state !== 'ready' || запись === активная || запись.снаружи) continue;
    пингСсылки(запись.url).then(ok => {
      if (пул.get(запись.key) !== запись || запись.state !== 'ready' || запись === активнаяЗапись()) return;
      запись.промахи = ok ? 0 : (запись.промахи || 0) + 1;
      if (запись.промахи >= 2) отказЗаписи(запись, 'запасная ссылка перестала отвечать');
    });
  }
}

// Проверяем публичную ссылку так же, как её увидит плеер: тянем плейлист через
// сам туннель. Настоящий поток начинается с #EXTM3U; страница-предупреждение
// Заглушка или ошибка сети — это HTML или не-200, и тогда честно говорим, что
// ссылка для VRChat не годится, вместо ложного «готово».
let tunnelVerifyFails = 0;
let tunnelSegmentStreak = 0;
let lastTunnelRequest = null;
let earlyTunnelCheckAt = 0;
let nextTunnelSampleAt = 0;
function observeTunnelSegment(elapsedMs, durationSec, bytes, timeout = false) {
  if (!activeProcess || queuePaused || config.outputMode !== 'tunnel') {
    tunnelSegmentStreak = 0;
    return;
  }
  const entry = активнаяЗапись();
  const rate = bitrateKbps(sessionProfile());
  const next = adjustTunnelBudget({ streak: tunnelSegmentStreak, elapsedMs, durationSec, rate, bytes, timeout,
    budget: tunnelBudgetKbps, ceiling: tunnelVideoBudget(entry?.kbps, entry?.ttfbMs) });
  tunnelSegmentStreak = next.streak;
  applyTunnelBudget(next.budget, rate);
}

function applyTunnelBudget(budget, rate) {
  if (budget === tunnelBudgetKbps) return;
  tunnelBudgetKbps = budget;
  const target = bitrateKbps(sessionProfile());
  if (target === rate) return;
  nextTunnelSampleAt = Date.now() + 10000;
  if (target < rate) qualityStats.slowSpells++;
  log(target < rate ? `Ссылка не успевает передавать видео — снижаю поток до ${target} кбит/с`
    : `Ссылка снова передаёт видео с запасом — повышаю поток до ${target} кбит/с`);
  scheduleBitrateUpdate();
}

// Не собираем адреса зрителей и не снижаем качество по их запросам.
// При признаках отставания проверяем 64 КиБ через ту же ссылку, вместо
// повторной загрузки целого мегабайтного сегмента поверх занятой линии.
async function checkTunnelDemand(path, userAgent) {
  const signal = tunnelVerification?.signal;
  if (!signal || signal.aborted || !tunnelServes || !activeProcess || queuePaused ||
      config.outputMode !== 'tunnel' || userAgent === 'LibVLC/3.0 VRCast') return;
  const index = Number(path.match(/^\/stream\/segment-(\d+)\.ts$/)?.[1]);
  if (!Number.isSafeInteger(index)) return;
  const now = Date.now(), previous = lastTunnelRequest;
  if (!tunnelVerifyTimer || tunnelVerifyFails || !hlsHealth.ready || активнаяЗапись()?.снаружи) return;
  const latest = Number(hlsHealth.latest.match(/segment-(\d+)\.ts/)?.[1]);
  if (!Number.isSafeInteger(latest) || index > latest || latest - index >= segmentWindow().limit) return;
  const producer = activeProcess, rate = producer.videoKbps;
  if (!(rate > 600) || rate !== bitrateKbps(sessionProfile())) return;
  lastTunnelRequest = { index, at: now };
  if (rate >= 4500 && (!previous || now - previous.at > 30000)) {
    earlyTunnelCheckAt = now + 6000;
    scheduleTunnelVerification(signal);
  }
  if (now < nextTunnelSampleAt) return;
  const expiring = nearPlaylistExpiry(index, latest);
  if (!expiring && !tunnelFallingBehind(previous, index, now, latest, hlsHealth.updatedAt)) return;
  nextTunnelSampleAt = now + 10000;
  clearTimeout(tunnelVerifyTimer);
  tunnelVerifyTimer = null;
  const { rawKbps, buffered } = await measureTunnelBlock(tunnelUrl, signal, SHORT_SPEEDTEST);
  if (signal.aborted) return;
  if (producer === activeProcess && !queuePaused && config.outputMode === 'tunnel' &&
      rate === bitrateKbps(sessionProfile()) && !buffered && rawKbps > 0 && rawKbps < (rate + 128) * 1.1) {
    tunnelSegmentStreak = 0;
    applyTunnelBudget(Math.max(600, Math.round(rawKbps * 0.75 - 128)), rate);
  } else if (expiring && producer === activeProcess && !queuePaused && rate === bitrateKbps(sessionProfile())) {
    // Быстрые 64 КиБ из буфера не подтверждают скорость видео. Не ждём
    // обычные 30 секунд, если плеер уже у края доступной истории.
    earlyTunnelCheckAt = now + 1500;
  }
  // Запросы зрителей не должны откладывать проверку настоящего видео.
  scheduleTunnelVerification(signal);
}

function scheduleTunnelVerification(signal) {
  clearTimeout(tunnelVerifyTimer);
  const age = Math.max(0, Date.now() - (tunnelMetrics?.checkedAt ?? Date.now()));
  const interval = tunnelSegmentStreak > 0 ? 4000 : 30000;
  const delay = tunnelServes === true && !tunnelVerifyFails
    ? Math.max(1000, Math.min(interval - age, earlyTunnelCheckAt > 0 ? earlyTunnelCheckAt - Date.now() : Infinity))
    : Math.min(30000, 1500 * 2 ** Math.min(5, tunnelVerifyFails - 1));
  tunnelVerifyTimer = setTimeout(verifyTunnelServes, delay, signal);
  tunnelVerifyTimer.unref?.();
}

async function verifyTunnelServes(signal) {
  const url = tunnelUrl, провайдер = tunnelProvider;
  if (!url || config.outputMode !== 'tunnel' || signal.aborted) return;
  tunnelVerifyTimer = null;
  earlyTunnelCheckAt = 0;
  const producer = activeProcess;
  // Ссылка, которая с этого ПК не открывается, но снаружи открывается: отсюда её
  // не проверить, держим, пока жив процесс сервиса.
  if (активнаяЗапись()?.снаружи) { tunnelServes = true; tunnelState = 'ready'; return; }
  const deadline = () => AbortSignal.any([signal, AbortSignal.timeout(9000)]);
  // Один сбой у уже проверенной ссылки — чаще джиттер туннеля, чем смерть:
  // не прячем адрес и не пугаем «не отдаёт поток» до второго сбоя подряд.
  const сбой = () => ++tunnelVerifyFails < 2 && tunnelServes === true;
  try {
    const ответ = await fetch(`${url}/stream/live.m3u8`, { redirect: 'follow',
      signal: deadline(), headers: { 'User-Agent': 'LibVLC/3.0 VRCast' } });
    const текст = await ответ.text();
    if (signal.aborted || tunnelUrl !== url) return;
    if (ответ.ok && /^#EXTM3U\s/.test(текст.trimStart())) {
      // Одного плейлиста мало: бесплатный туннель может вернуть m3u8, а сегменты
      // душить или отдавать настолько медленно, что смотреть физически нельзя.
      // Забираем последний сегмент и показываем фактическую скорость/возраст.
      const строки = текст.split(/\r?\n/).map(line => line.trim()).filter(Boolean);
      const media = [...строки].reverse().find(line => !line.startsWith('#') && /\.ts(?:\?|$)/i.test(line));
      if (!media) throw new InvalidSegment('в плейлисте пока нет сегмента');
      const segmentUrl = new URL(media, `${url}/stream/live.m3u8`).toString();
      const started = Date.now();
      const segmentSignal = deadline();
      let bytes;
      try {
        bytes = await fetchTransportStream(segmentUrl, segmentSignal);
      } catch (error) {
        if (segmentSignal.aborted && !signal.aborted && tunnelUrl === url && producer && producer === activeProcess) {
          observeTunnelSegment(Date.now() - started, playlistTiming(строки, Date.now()).durationSec, 0, true);
        }
        throw error;
      }
      if (signal.aborted || tunnelUrl !== url) return;
      const elapsedMs = Math.max(1, Date.now() - started);
      const timing = playlistTiming(строки, Date.now());
      nextTunnelSampleAt = Math.max(nextTunnelSampleAt, Date.now() + 2500);
      tunnelMetrics = { checkedAt: Date.now(), segmentMs: elapsedMs, throughputMbps: tunnelSpeedMbps || null, ...timing };
      if (producer === activeProcess) observeTunnelSegment(elapsedMs, timing.durationSec, bytes);
      // «Готово» говорим сразу — скорость меряем следом, в фоне. Раньше ссылка
      // ждала замер (до 6 с), прежде чем её показать.
      if (tunnelServes !== true) log(`Публичная ссылка готова · ${провайдер} — реально отдаёт поток, можно отправлять друзьям`);
      tunnelServes = true; tunnelState = 'ready'; tunnelError = ''; tunnelVerifyFails = 0;
      if (tunnelMetrics && tunnelSpeedMbps) tunnelMetrics.throughputMbps = tunnelSpeedMbps;
      return;
    }
    const html = /<!doctype|<html/i.test(текст);
    if (html || ответ.ok) throw new InvalidSegment('вместо плейлиста пришла страница или заглушка');
    if (сбой()) return;
    await провалАктивной(signal, `${провайдер}: ссылка не отдаёт поток (ответ ${ответ.status}).`);
  } catch (error) {
    if (signal.aborted || tunnelUrl !== url || сбой()) return;
    // Успешный ping и внешний HTTP 200 не доказывают, что сегмент можно проиграть.
    if (error instanceof InvalidSegment) {
      tunnelServes = false; tunnelState = 'error'; tunnelMetrics = null;
      tunnelError = `${провайдер}: ${error.message}`;
      const current = активнаяЗапись();
      if (current && tunnelVerifyFails >= 3 && hlsHealth.ready) {
        current.проверена = false;
        отказЗаписи(current, tunnelError);
      }
      return;
    }
    await провалАктивной(signal, `${провайдер}: ссылка не отдаёт поток (${String(error.message || error).slice(0, 80)}).`);
  } finally {
    // Пока ссылка не подтверждена, проверяем часто: адрес Cloudflare нередко
    // начинает резолвиться через несколько секунд, и ждать 30 с незачем.
    if (!signal.aborted && tunnelUrl === url) {
      scheduleTunnelVerification(signal);
    }
  }
}

// Качаем тестовый блок через сам туннель столько, сколько успеем за 6 с.
// Неполный ответ не сохраняем как успешный замер.
// Отдельно меряем задержку ответа и чистую скорость: плеер качает много
// маленьких сегментов, и на каждом теряется время до первого байта.
function measureTunnelKbps(url, signal) {
  return measureTunnelSpeed(short => measureTunnelBlock(url, signal, short ? SHORT_SPEEDTEST : SPEEDTEST), signal);
}

async function measureTunnelBlock(url, signal, expected) {
  const short = expected === SHORT_SPEEDTEST;
  const started = Date.now(); let bytes = 0, first = 0;
  const query = (short ? '?sample=1&' : '?') + crypto.randomBytes(16).toString('hex');
  pendingSamples.add(query);
  try {
    const ответ = await fetch(`${url}/stream/speedtest.bin${query}`, { signal: AbortSignal.any([signal, AbortSignal.timeout(short ? 2000 : 6000)]),
      headers: { 'User-Agent': 'LibVLC/3.0 VRCast' } });
    if (!ответ.ok || !ответ.headers.get('content-type')?.includes('application/octet-stream')) {
      await ответ.body?.cancel();
      return { ttfbMs: Date.now() - started, rawKbps: 0 };
    }
    for await (const chunk of ответ.body) {
      first ||= Date.now();
      if (!expected.subarray(bytes, bytes + chunk.length).equals(chunk)) { bytes = 0; break; }
      bytes += chunk.length;
    }
    if (bytes !== expected.length) bytes = 0;
  } catch { bytes = 0; }
  finally { pendingSamples.delete(query); }
  const ttfbMs = (first || Date.now()) - started;
  // Если прокси буферизовал весь ответ, скорость чтения из локального
  // буфера не отражает пропускную способность канала.
  const elapsed = Date.now() - (first || started);
  const buffered = elapsed < 20;
  return { ttfbMs, buffered, rawKbps: bytes * 8 / Math.max(1, buffered ? Date.now() - started : elapsed) };
}

// Сообщение о неудаче с учётом выбора: если человек сам указал провайдера,
// честно называем его — «в вашей сети он недоступен», а не общая фраза.
function tunnelFailMessage() {
  const имя = ТУННЕЛИ[config.tunnelProvider]?.name;
  // Самая частая причина — VPN: Cloudflare через него не подключается (узлы
  // на порту 7844 рвутся). Лечится выбором своей сетевой карты — говорим прямо.
  if (vpnInterface && !выбраннаяКарта() && (!имя || config.tunnelProvider === 'cloudflare')) {
    const выбор = config.routeAuto ? 'Выберите Wi-Fi или Ethernet вручную' : 'Выберите «Авто», чтобы при сбое попробовать подключение напрямую';
    return `Ссылка не открылась. Обнаружен VPN (${vpnInterface}). ${выбор} в настройках «Ссылки и серверы» → «Дополнительно» → «Сетевая карта».`;
  }
  return имя
    ? `«${имя}» не отвечает — в вашей сети он, похоже, недоступен. Выберите «Авто» или другой туннель.`
    : 'Не удалось подключить ни один публичный канал. Проверьте интернет; если он есть, отключите VPN/фильтр или выберите другой туннель.';
}

// ── Сервисы быстрой ссылки ───────────────────────────────────────────────────
// Все бесплатные и без регистрации. SSH-сервисы (Serveo, Pinggy) не
// требуют своего бинарника — хватает plink, который у нас уже есть.
// Замер 29.09.2026 за VPN: Cloudflare рвётся на узлах 7844 (ECONNRESET), а с
// физической карты подключается за 130 мс — поэтому, если в настройках выбрана
// сетевая карта, все сервисы идут через неё мимо TUN.
const ТУННЕЛИ = {
  cloudflare: { name: 'Cloudflare', url: /https:\/\/[a-z0-9-]+\.trycloudflare\.com/i },
  serveo: { name: 'Serveo', url: /https:\/\/[a-z0-9.-]+\.serveousercontent\.com/i, ssh: 'serveo.net' },
  // Замер 13.10.2026: 45–55 Мбит/с (localhost.run — 0,4, его убрали). Заглушку
  // показывает только браузерам («Mozilla» в User-Agent): плееры Unity, AVPro,
  // Quest и VLC получают поток. Вход — пользователь free с пустым паролем.
  // Ссылка живёт 60 минут, поэтому в «Авто» он последний.
  pinggy: { name: 'Pinggy', url: /https:\/\/[a-z0-9-]+\.free\.pinggy\.net/i, ssh: 'a.pinggy.io', port: 443, user: 'free', пароль: true },
};
const ключТуннеля = имя => Object.keys(ТУННЕЛИ).find(ключ => ТУННЕЛИ[ключ].name === имя) || '';
// Serveo и Pinggy — по SSH: в Windows через свой plink, в Linux — через системный ssh.
const sshДляТуннеля = () => (IS_LINUX && !PLINK() ? which('ssh') : '');
const туннельДоступен = ключ => ключ === 'cloudflare' ? Boolean(tools.cloudflared) : Boolean(PLINK() || sshДляТуннеля());

// Ключ SSH-сервера узнаём первым подключением и держим до перезапуска.
const sshКлючи = new Map();
async function sshКлюч(host, port, цель) {
  if (sshКлючи.has(host)) return sshКлючи.get(host);
  const проба = await spawnCollect(PLINK(), ['-ssh', '-batch', '-P', String(port), цель, 'exit'], 20000);
  const ключ = `${проба.stdout || ''}${проба.stderr || ''}`.match(/SHA256:[A-Za-z0-9+/=]+/)?.[0] || '';
  if (ключ) sshКлючи.set(host, ключ);
  return ключ;
}

// Узлы Cloudflare по настоящему DNS: с выбранной карты cloudflared не должен
// идти на подставные адреса mihomo. DoH не прошёл — спрашиваем обычный DNS с
// самой карты: «запрет» (zapret) ломает DoH и через VPN, и мимо, а без адресов
// cloudflared уходил в VPN и «отключался» (замер 13.10.2026).
async function узлыCloudflare(карта) {
  const днс = new Resolver({ timeout: 3000, tries: 1 });
  днс.setServers(['1.1.1.1', '8.8.8.8']);
  днс.setLocalAddress(карта);
  const адреса = [];
  for (const цель of ['region1.v2.argotunnel.com', 'region2.v2.argotunnel.com']) {
    let ip = (await dohA(цель).catch(() => [])).filter(адрес => /^\d+\.\d+\.\d+\.\d+$/.test(адрес));
    if (!ip.length) ip = await днс.resolve4(цель).catch(() => []);
    for (const адрес of ip.slice(0, 2)) адреса.push(`${адрес}:7844`);
  }
  return адреса;
}

let cfProtocol = 'http2', cfНеСтартовал = 0;
// Cloudflare не поднялся без адреса уже дважды подряд — протокол, скорее всего, режут.
function неСтартовалCloudflare(запись) {
  if (запись.key !== 'cloudflare' || запись.url || запись.протоколУчтён) return;
  запись.протоколУчтён = true;
  if (++cfНеСтартовал < 2) return;
  cfНеСтартовал = 0;
  cfProtocol = cfProtocol === 'http2' ? 'quic' : 'http2';
  log(`Cloudflare не подключается — пробую другой протокол (${cfProtocol})`);
}

// Как запустить сервис: команда, аргументы и когда ссылка готова.
async function командаТуннеля(ключ, карта = выбраннаяКарта()) {
  if (ключ === 'cloudflare') {
    const мимо = карта ? await узлыCloudflare(карта) : [];
    // QUIC (UDP 7844) режут zapret и многие VPN — по умолчанию http2 (TCP). Если и он
    // дважды не поднялся, пробуем другой протокол (см. cfНеСтартовал). /ready на
    // своём порту — быстрый ответ, есть ли у туннеля соединения с краем.
    const metricsPort = await freePort().catch(() => 0);
    return { cmd: CLOUDFLARED(), args: ['tunnel', '--no-autoupdate', '--protocol', cfProtocol,
      ...(metricsPort ? ['--metrics', `127.0.0.1:${metricsPort}`] : []),
      ...edgeArgs(карта, мимо),
      '--url', `http://127.0.0.1:${PORT}`], metricsPort, ready: текст => /Registered tunnel connection/i.test(текст) };
  }
  const { ssh: host, port: sshPort = 22, user = 'nokey', пароль } = ТУННЕЛИ[ключ];
  // С выбранной картой ssh/plink идёт через местный мост, иначе — напрямую.
  const мост = карта ? await мостДо(host, sshPort, карта) : 0;
  const port = мост || sshPort, цель = `${user}@${мост ? '127.0.0.1' : host}`;
  const ssh = sshДляТуннеля();
  if (ssh) {
    // Без своих ключей пользователя (не светим их чужому серверу); вход пустой,
    // интерактивный — так пускает Serveo; ввод закрыт, поэтому ничего не ждёт.
    // Pinggy просит пароль: пустой отдаёт SSH_ASKPASS=true.
    return { cmd: ssh, args: ['-o', 'StrictHostKeyChecking=accept-new', '-o', 'UserKnownHostsFile="' + join(DATA_DIR, 'tunnel_known_hosts').replaceAll('%', '%%') + '"', '-o', 'PubkeyAuthentication=no',
      '-o', `PasswordAuthentication=${пароль ? 'yes' : 'no'}`, '-o', 'NumberOfPasswordPrompts=1', '-o', 'ServerAliveInterval=30',
      '-o', 'ExitOnForwardFailure=yes', '-o', 'ConnectTimeout=15', '-T', '-p', String(port), '-R', `80:127.0.0.1:${PORT}`, цель],
    ...(пароль ? { env: { ...process.env, SSH_ASKPASS: which('true') || '/bin/true', SSH_ASKPASS_REQUIRE: 'force' } } : {}), ready: () => true };
  }
  const hostkey = await sshКлюч(host, port, цель);
  if (!hostkey) throw new Error(`${ТУННЕЛИ[ключ].name}: сервер не отдал ключ`);
  // -T: без псевдотерминала Pinggy пишет адрес обычным текстом, а не рисует экран.
  return { cmd: PLINK(), args: ['-ssh', '-batch', '-T', '-no-antispoof', '-hostkey', hostkey, ...(пароль ? ['-pw', ''] : []), '-P', String(port),
    '-R', `80:127.0.0.1:${PORT}`, цель], ready: () => true };
}

// Запуск сервиса: сообщает адрес, когда он реально готов принимать зрителей.
function поднятьТуннель(команда, ключ, готово) {
  const child = spawn(команда.cmd, команда.args, { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'], ...(команда.env ? { env: команда.env } : {}) });
  let текст = '', адрес = '', сообщили = false;
  const смотреть = chunk => {
    текст = (текст + String(chunk)).slice(-16000);
    адрес ||= текст.match(ТУННЕЛИ[ключ].url)?.[0] || '';
    if (адрес && !сообщили && команда.ready(текст)) { сообщили = true; готово(адрес); }
  };
  child.stdout.setEncoding('utf8'); child.stderr.setEncoding('utf8');
  child.stdout.on('data', смотреть); child.stderr.on('data', смотреть);
  child.on('error', () => {});
  return child;
}

// Средняя скорость каждого сервиса — по всем замерам (свежие весят больше).
// Показывается в списке выбора, чтобы было видно, кто у вас быстрее.
function запомнитьСкоростьТуннеля(ключ, kbps) {
  if (!ключ || !(kbps > 0)) return;
  const было = Number(config.tunnelSpeeds?.[ключ]) || 0;
  saveConfig({ tunnelSpeeds: { ...(config.tunnelSpeeds || {}), [ключ]: Math.round(было ? было * 0.5 + kbps * 0.5 : kbps) } });
}

// «Проверить»: все сервисы поднимаются разом (адрес — самое долгое, до 20 с),
// а скорость меряется по очереди, чтобы замеры не делили канал. Раньше всё
// шло строго по одному, и проверка тянулась полторы минуты.
let проверкаТуннелей = { running: false, current: '', results: {} };
async function проверитьТуннели() {
  if (проверкаТуннелей.running || замерСервера.running || activeKind || shuttingDown) return;
  отменитьЗамеры();
  const { signal } = замеры;
  проверкаТуннелей = { running: true, current: 'all', results: {} };
  const дети = [];
  const ошибка = (ключ, error) => {
    проверкаТуннелей.results[ключ] = { error: error.message };
    const подсказка = ключ === 'cloudflare' && vpnInterface && !config.routeAuto && !выбраннаяКарта()
      ? ' — попробуйте «Авто» в настройках «Ссылки и серверы» → «Дополнительно» → «Сетевая карта»' : '';
    log(`Проверка ${ТУННЕЛИ[ключ].name}: ${error.message}${подсказка}`);
  };
  try {
    const ключи = Object.keys(ТУННЕЛИ).filter(туннельДоступен);
    const routes = путиПотока();
    const открыть = async (ключ, bind) => {
      const команда = await командаТуннеля(ключ, bind);
      if (signal.aborted) return null;
      return new Promise((resolve, reject) => {
        let diagnostic = '', done = false;
        const попытка = { state: 'starting', bind };
        const сбой = (reason, timedOut = false) => {
          if (done) return;
          done = true;
          clearTimeout(таймер);
          if (!signal.aborted && ключ === 'cloudflare' && retryCloudflareRoute(routes, попытка, diagnostic, timedOut)) {
            child.kill('SIGTERM');
            resolve(открыть(ключ, nextRoute(routes, bind)));
          } else reject(new Error(reason));
        };
        const таймер = setTimeout(() => сбой('не ответил за 20 с', true), 20000);
        const child = поднятьТуннель(команда, ключ, url => {
          if (done) return;
          done = true;
          clearTimeout(таймер);
          resolve({ url, bind, child });
        });
        дети.push(процессЗамера(child));
        child.once('close', () => сбой('отключился'));
        if (ключ === 'cloudflare') child.stderr.on('data', chunk => {
          if (done) return;
          diagnostic = (diagnostic + chunk).slice(-4096);
          if (retryCloudflareRoute(routes, попытка, diagnostic)) сбой('нет связи с узлом Cloudflare');
        });
      });
    };
    const адреса = await Promise.all(ключи.map(async ключ => {
      try { return await открыть(ключ, routes[0]); }
      catch (error) { if (!signal.aborted) ошибка(ключ, error); return null; }
    }));
    const измерить = async (ключ, { url, bind, child }) => {
      // Новый адрес (особенно у Cloudflare) начинает открываться не сразу:
      // замер на ноутбуке — бывает и дольше 12 с, проверка ложно писала «не отдаёт».
      let rawKbps = 0, ttfbMs = 0;
      for (const до = Date.now() + 30000; Date.now() < до && !(rawKbps > 50);) {
        await new Promise(resolve => setTimeout(resolve, 2000));
        if (signal.aborted) return;
        ({ rawKbps, ttfbMs } = await measureTunnelKbps(url, signal));
        if (signal.aborted) return;
      }
      if (!(rawKbps > 50)) {
        // Регистрация ещё не доказывает, что зритель получит данные.
        // Если системный путь не сработал, проверяем ровно одну другую карту.
        if (ключ === 'cloudflare' && retryCloudflareRoute(routes, { state: 'verifying', bind }, '', true)) {
          child.kill('SIGTERM');
          const другая = await открыть(ключ, nextRoute(routes, bind));
          if (другая && !signal.aborted) return измерить(ключ, другая);
          return;
        }
        throw new Error('ссылка не отдаёт данные');
      }
      запомнитьСкоростьТуннеля(ключ, rawKbps);
      проверкаТуннелей.results[ключ] = { kbps: Math.round(rawKbps), ttfbMs };
      log(`Проверка ${ТУННЕЛИ[ключ].name}: ~${(rawKbps / 1000).toFixed(1)} Мбит/с, ответ ${ttfbMs} мс`);
    };
    for (const [номер, ключ] of ключи.entries()) {
      if (!адреса[номер] || shuttingDown || signal.aborted) continue;
      проверкаТуннелей.current = ключ;
      try { await измерить(ключ, адреса[номер]); }
      catch (error) { if (!signal.aborted) ошибка(ключ, error); }
    }
  } finally {
    for (const child of дети) { try { child.kill('SIGTERM'); } catch {} }
    проверкаТуннелей = { ...проверкаТуннелей, running: false, current: '' };
  }
}

async function запуститьЗапись(ключ) {
  const поколение = tunnelGeneration;
  const запись = { key: ключ, name: ТУННЕЛИ[ключ].name, child: null, url: '', state: 'starting', kbps: 0, ttfbMs: 0, error: '', снаружи: false, timer: null, startedAt: Date.now(), метрики: 0 };
  const previous = пул.get(ключ);
  const routes = путиПотока();
  запись.retriedRoute = Boolean(previous?.retryRoute || провалыПула.get(ключ));
  запись.bind = previous && !previous.проверена ? nextRoute(routes, previous.bind)
    : routes.includes(previous?.bind) ? previous.bind : routes[0];
  пул.set(ключ, запись);
  let команда;
  try { команда = await командаТуннеля(ключ, запись.bind); }
  catch (error) { if (пул.get(ключ) === запись) отказЗаписи(запись, error.message); return; }
  // Пока узнавали ключ и узлы, ссылку могли выключить или перезапустить.
  if (поколение !== tunnelGeneration || пул.get(ключ) !== запись || config.outputMode !== 'tunnel' || stopping) return;
  const child = поднятьТуннель(команда, ключ, адрес => {
    if (пул.get(ключ) !== запись) return;
    clearTimeout(запись.timer);
    запись.url = адрес.replace(/\/$/, ''); запись.state = 'verifying';
    проверитьНовую(запись).catch(() => {});
  });
  запись.child = child; запись.metricsPort = команда.metricsPort || 0;
  onAir(child); tunnelCandidates.add(child);
  if (ключ === 'cloudflare') {
    let diagnostic = '';
    child.stderr.on('data', chunk => {
      const строка = String(chunk).split(/\r?\n/).find(line => /\bERR\b/.test(line));
      if (строка) logDetail(`Cloudflare: ${строка.trim().slice(0, 300)}`);
      if (запись.state !== 'starting' || пул.get(ключ) !== запись) return;
      diagnostic = (diagnostic + chunk).slice(-4096);
      if (retryCloudflareRoute(routes, запись, diagnostic)) {
        запись.retryRoute = true;
        отказЗаписи(запись, 'Соединение с узлом Cloudflare не установлено, пробую другую карту');
        добить(запись);
      }
    });
  }
  // Адреса за 25 с нет — в этой сети сервис сейчас недоступен.
  запись.timer = setTimeout(() => {
    if (пул.get(ключ) !== запись || запись.state !== 'starting') return;
    if (ключ === 'cloudflare' && retryCloudflareRoute(routes, запись, '', true)) запись.retryRoute = true;
    неСтартовалCloudflare(запись);
    отказЗаписи(запись, 'не выдал адрес за 25 с');
  }, 25000);
  const закрылся = code => {
    tunnelCandidates.delete(child);
    if (пул.get(ключ) !== запись || запись.закрыта) return;
    запись.закрыта = true;
    неСтартовалCloudflare(запись);
    if (запись.state !== 'failed') {
      запись.state = 'failed'; запись.error = `отключился${code == null ? '' : ` (код ${code})`}`;
      журналОтказаТуннеля(запись, запись.error, 'TUN_DROPPED');
    }
    if (stopping || shuttingDown || config.outputMode !== 'tunnel') return;
    закрытаЗапись(запись);
  };
  child.on('close', закрылся);
  child.on('error', error => { запись.error = error.message; закрылся(null); });
}

function startPublicTunnel() {
  if (config.outputMode !== 'tunnel' || пул.size || shuttingDown) return;
  // Pinggy — только если его выбрали: его ссылка живёт час.
  const ключи = Object.keys(ТУННЕЛИ).filter(ключ => туннельДоступен(ключ) && (ключ !== 'pinggy' || config.tunnelProvider === 'pinggy'));
  if (!ключи.length) { tunnelState = 'error'; tunnelError = 'Компоненты публичной ссылки не найдены.'; return; }
  tunnelUrl = ''; tunnelProvider = ''; tunnelState = 'starting'; tunnelError = '';
  for (const ключ of ключи) запуститьЗапись(ключ).catch(error => logDetail(`Туннель ${ТУННЕЛИ[ключ].name}: ${error.message}`));
}

// Сменили сервис в настройках: остальные ссылки уже подняты, поэтому просто
// берём выбранную, если она работает. Pinggy поднимаем или гасим по выбору.
function сменаСервиса() {
  if (config.outputMode !== 'tunnel') return;
  if (!пул.size) return startPublicTunnel();
  const pinggy = пул.get('pinggy');
  if (config.tunnelProvider === 'pinggy' && !pinggy && туннельДоступен('pinggy')) запуститьЗапись('pinggy').catch(() => {});
  const естьДругие = [...пул.values()].some(запись => запись.key !== 'pinggy' && запись.state === 'ready');
  if (config.tunnelProvider !== 'pinggy' && pinggy && естьДругие) {
    пул.delete('pinggy'); clearTimeout(pinggy.timer);
    const былаАктивной = pinggy.child === tunnelProcess && tunnelUrl;
    pinggy.child?.kill('SIGTERM');
    if (былаАктивной) снятьАктивную(pinggy);
  }
  const выбран = пул.get(config.tunnelProvider);
  if (выбран?.state === 'ready' && выбран !== активнаяЗапись()) {
    const прежняя = tunnelProvider;
    tunnelUrl = '';
    сделатьАктивной(выбран);
    if (прежняя) log(`Быстрая ссылка: по выбору переключил с ${прежняя} на ${выбран.name}`);
  } else if (!tunnelUrl) запланироватьВыбор();
}

// Для настроек: какие ссылки сейчас подняты и как работают.
const ссылкиПула = () => [...пул.values()].map(запись => ({ key: запись.key, name: запись.name, state: запись.state,
  kbps: запись.kbps, error: запись.error, outside: запись.снаружи, active: Boolean(tunnelUrl) && запись.child === tunnelProcess }));

// Транспорт выбирается по адресу назначения, а не настройкой.
// Своя машина (127.0.0.1) — rtsp:// (UDP): на петле пакеты не теряются, а по TCP
// плеер упирается в backpressure и видео ползёт при живом звуке.
// Свой сервер и адреса в локальной сети — rtspt:// (TCP): UDP там режут
// фаерволы и Wi-Fi, а на Quest он не проходит вовсе.
function rtspAddress() {
  return mediaMtxProcess ? `rtsp://127.0.0.1:${RTSP_PORT}/live` : '';
}

// «Свой сервер»: тот же мгновенный RTSP, но на машине с белым IP — ссылка
// работает у друзей через интернет и не протухает, в отличие от туннеля.
// ─── Свои серверы трансляции ───────────────────────────────────────────────
// Разворачиваются по SSH (root + пароль). Пароль нужен только на время
// установки и никогда не сохраняется: для эфира достаточно адреса и ключа
// публикации. Отпечаток ключа хоста запоминается при первом подключении и
// проверяется дальше — подменённый сервер наш пароль уже не получит.

// Скрипт трогает ровно три вещи: каталог /opt/vrcast-relay, юнит
// vrcast-relay.service и правила ufw/firewalld для двух портов. Удаление
// снимает ровно их же.
// Сервер ставится тем же server/install.sh, что и командой из README, —
// одна настройка на оба пути (раньше шаблон в программе отставал и при
// переустановке откатывал усиление сервера). VRCAST_MACHINE=1 — итог строкой VRCAST_OK.
const DEPLOY_SCRIPT = (() => { try { return readFileSync(join(ROOT, 'server', 'install.sh'), 'utf8').replace(/\r\n/g, '\n'); } catch { return 'echo "VRCAST_ERR в программе нет server/install.sh — переустановите VRCast Bridge"'; } })();

const REMOVE_SCRIPT = `
set -u
PORT="\${VRCAST_PORT_ARG:-8554}"
systemctl stop vrcast-relay 2>/dev/null || true
systemctl disable vrcast-relay 2>/dev/null || true
rm -f /etc/systemd/system/vrcast-relay.service
systemctl daemon-reload 2>/dev/null || true
rm -rf /opt/vrcast-relay /usr/local/bin/vrcast
if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q "Status: active"; then
  ufw delete allow "$PORT/tcp" >/dev/null 2>&1 || true
  ufw delete allow "$(( PORT + 10 ))/tcp" >/dev/null 2>&1 || true
fi
if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
  firewall-cmd --permanent --remove-port="$PORT/tcp" >/dev/null 2>&1 || true
  firewall-cmd --permanent --remove-port="$(( PORT + 10 ))/tcp" >/dev/null 2>&1 || true
  firewall-cmd --reload >/dev/null 2>&1 || true
fi
echo "VRCAST_OK removed"
`;

// Адрес уходит в plink отдельным аргументом: начнись он с «-», plink принял бы
// его за свой ключ. Поэтому первым символом — только буква или цифра.
const АДРЕС_СЕРВЕРА = /^[a-z0-9][a-z0-9.-]*$/i;

// Порт подставляется в скрипт установки и в адрес публикации — только целое
// 1..65535, иначе в скрипт попала бы любая строка из запроса.
function портСервера(value, запасной) {
  if (value === undefined || value === null || String(value).trim() === '' || Number(value) === 0) return запасной;
  const порт = Number(value);
  if (!Number.isInteger(порт) || порт < 1 || порт > 65535) throw new Error('Порт сервера: целое число от 1 до 65535.');
  return порт;
}

function sshArgs(server, passwordFile) {
  return ['-batch', '-ssh', '-P', String(server.sshPort || 22), '-l', String(server.user || 'root'),
    '-pwfile', passwordFile,
    ...(server.hostKey ? ['-hostkey', server.hostKey] : []),
    server.host, 'bash -s'];
}

// Первое подключение: узнаём отпечаток ключа хоста, ничего не выполняя.
function sshDiscoverHostKey(server) {
  return new Promise((resolvePromise, reject) => {
    const child = inBackground(spawn(PLINK(), ['-ssh', '-batch', '-P', String(server.sshPort || 22), '-l', String(server.user || 'root'),
      server.host, 'exit'], { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] }));
    let out = '';
    const timer = setTimeout(() => { child.kill(); reject(new Error('Сервер не отвечает по SSH.')); }, 25000);
    child.stdout.setEncoding('utf8'); child.stderr.setEncoding('utf8');
    const collect = chunk => {
      out += chunk;
      const match = out.match(/SHA256:[A-Za-z0-9+/=]+/);
      if (match) { clearTimeout(timer); child.kill(); resolvePromise(match[0]); }
    };
    child.stdout.on('data', collect); child.stderr.on('data', collect);
    child.stdin.on('error', () => {});
    child.stdin.write('n\n');
    child.on('error', error => { clearTimeout(timer); reject(new Error(`Не удалось запустить SSH: ${error.message}`)); });
    child.on('close', () => { clearTimeout(timer); reject(new Error(out.trim().split(/\r?\n/).pop() || 'Не удалось получить ключ сервера.')); });
  });
}

async function sshRun(server, password, script, timeout = 180000) {
  // В Windows plink читает -pwfile из одноразового именованного канала.
  // Стандартный ввод остаётся свободен для скрипта, пароль не попадает на диск.
  if (/[\r\n\0]/.test(password)) throw new Error('В пароле есть недопустимые символы.');
  const name = '.ssh-' + crypto.randomUUID();
  const passwordFile = IS_WIN ? '\\\\.\\pipe\\' + name : join(DATA_DIR, name);
  let pipe, reader;
  if (IS_WIN) {
    pipe = netCreateServer(socket => {
      if (reader) return socket.destroy();
      reader = socket;
      pipe.close();
      socket.on('error', () => {});
      socket.end(password + '\n');
    });
    await new Promise((resolve, reject) => {
      pipe.once('error', reject);
      pipe.listen(passwordFile, resolve);
    });
  } else {
    await writeFile(passwordFile, password + '\n', { mode: 0o600, flag: 'wx' });
  }
  return new Promise((resolvePromise, reject) => {
    const child = inBackground(spawn(PLINK(), sshArgs(server, passwordFile), { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] }));
    let stdout = '', stderr = '';
    const timer = setTimeout(() => child.kill(), timeout);
    child.stdout.setEncoding('utf8'); child.stderr.setEncoding('utf8');
    child.stdout.on('data', chunk => { stdout += chunk; });
    child.stderr.on('data', chunk => { stderr += chunk; });
    child.stdin.on('error', () => {});
    child.stdin.end(script);
    child.on('error', error => { clearTimeout(timer); reject(new Error(`Не удалось запустить SSH: ${error.message}`)); });
    child.on('close', () => {
      clearTimeout(timer);
      const failure = /VRCAST_ERR ([^\n]*)/.exec(stdout);
      if (failure) return reject(new Error(failure[1].trim()));
      if (!/VRCAST_OK/.test(stdout)) {
        const reason = (stderr || stdout).trim().split(/\r?\n/).filter(Boolean).pop() || 'сервер не ответил';
        return reject(new Error(/access denied|authentication|password/i.test(reason) ? 'Неверный пароль root.' : reason.slice(0, 300)));
      }
      resolvePromise(stdout);
    });
  }).finally(() => {
    if (pipe?.listening) pipe.close();
    reader?.destroy();
    if (!IS_WIN) return rm(passwordFile, { force: true });
  });
}

let remoteReachable = null;
let serverRoutes = new Map();
let routeRevision = 0;
function путиПотока() {
  const adapters = сетевыеКарты();
  return routeCandidates({ auto: config.routeAuto && !config.remoteBindName, pinned: выбраннаяКарта(adapters), adapters, health: интернетКарт });
}
function адресСервера(host, port) {
  if (config.remoteBindAddress || config.remoteBindName) return выбраннаяКарта();
  return config.routeAuto ? serverRoutes.get(`${host}:${port}`)?.address || '' : '';
}
let remoteChannelRejected = false;
let outputSwitchTimer = null;
let tunnelSwitchTimer = null;
// Доступность каждого сохранённого сервера: {id: true|false}. Проверяем все, а
// не только активный — тогда в списке недоступный сервер сразу краснеет, а не
// висит с вечным «подключаюсь».
let serverReach = {};
let serverProbeBusy = false, serverProbePending = false;
async function probeAllServers() {
  if (serverProbeBusy) { serverProbePending = true; return; }
  serverProbeBusy = true;
  try {
    const servers = savedServers();
    const результат = {};
    const revision = routeRevision;
    const routes = servers.length ? путиПотока() : [];
    const updated = new Map();
    await Promise.all(servers.map(async s => {
      const порт = Number(s.rtspPort) || SERVER_RTSP_PORT;
      // Спрашиваем именно RTSP (OPTIONS), а не голый TCP: за VPN коннект
      // проходит даже к выключенному серверу, и тот ложно горел зелёным.
      const key = `${s.host}:${порт}`;
      const old = serverRoutes.get(key);
      const result = await probeRoutes(routes, old?.next, address => probeRtspServer(s.host, порт, address));
      результат[s.id] = result.ok;
      updated.set(key, { next: result.address, address: result.ok ? result.address : old?.address || '' });
    }));
    if (revision !== routeRevision || shuttingDown) return;
    const target = remoteRtspTarget();
    const before = target && адресСервера(target.host, target.port);
    serverRoutes = updated;
    if (target && before !== адресСервера(target.host, target.port)) {
      отменитьЗамеры();
      remoteCapacityKbps = remoteBudgetKbps = 0;
      remoteChannelLive = false;
      log('Свой сервер отвечает через другой маршрут, переподключаю поток');
      if (relayProcess) syncRtspPush();
    }
    // Свой сервер стал недоступен или снова доступен — одной записью на смену.
    for (const s of servers) {
      if (serverReach[s.id] === результат[s.id] || (serverReach[s.id] === undefined && результат[s.id])) continue;
      logEvent(результат[s.id] ? 'info' : 'warn', 'доставка', результат[s.id] ? 'DLV_SERVER_UP' : 'DLV_SERVER_DOWN',
        `Свой сервер «${s.name}» ${результат[s.id] ? 'снова отвечает' : 'не отвечает на RTSP (проверьте сервер, порт и VPN)'}`, результат[s.id] ? '' : 'VRC-SRV-001');
    }
    serverReach = результат; // пересборка заодно выкидывает удалённые
    remoteReachable = config.outputMode === 'remote' ? (результат[config.activeServerId] ?? null) : null;
  } finally {
    serverProbeBusy = false;
    if (serverProbePending && !shuttingDown) {
      serverProbePending = false;
      setImmediate(probeAllServers);
    }
  }
}
function watchRemoteServer() {
  probeAllServers();
  setInterval(probeAllServers, 15000).unref();
}

// ─── Авто-выбор доставки (src/delivery.js) ───
// По умолчанию эфир «для друзей»: свой сервер, если жив, иначе публичная ссылка,
// иначе только этот ПК. Явный выбор в настройках отключает авто (deliveryAuto=false).
function autoDecision() {
  if (!isAutoDelivery(config)) return null;
  return chooseDelivery({ servers: savedServers().map(s => ({ id: s.id, reachable: serverReach[s.id] ?? null })),
    activeServerId: config.activeServerId, tunnelAvailable: Object.keys(ТУННЕЛИ).some(туннельДоступен), tunnelServes, tunnelState });
}
function applyAutoDelivery() {
  if (!isAutoDelivery(config) || activeKind || stopping || shuttingDown) return;
  const d = autoDecision();
  if (!d || d.pending || !d.mode) return;
  if (d.mode === config.outputMode && (d.mode !== 'remote' || d.serverId === config.activeServerId)) return;
  log(`Доставка (авто): ${config.outputMode} → ${d.mode}. ${d.reason}`);
  saveConfig({ outputMode: d.mode, ...(d.mode === 'remote' ? { activeServerId: d.serverId } : {}) });
  remoteBudgetKbps = 0; remoteCapacityKbps = 0; remoteReachable = null;
  probeAllServers();
  clearTimeout(tunnelSwitchTimer);
  tunnelSwitchTimer = setTimeout(() => {
    stopPublicTunnel();
    if (config.outputMode === 'tunnel') startPublicTunnel(); else { tunnelError = ''; tunnelState = 'idle'; }
  }, 600);
  clearTimeout(outputSwitchTimer);
  outputSwitchTimer = setTimeout(syncRtspPush, 250);
}

// Проверка ссылки глазами зрителя (src/viewer-check.js): публичная ссылка, если
// она есть, иначе локальный плейлист.
async function checkViewerLink() {
  const publicBase = config.outputMode === 'tunnel' && tunnelUrl && tunnelServes !== false ? tunnelUrl : '';
  const hlsUrl = publicBase ? `${publicBase}/stream/live.m3u8` : `http://127.0.0.1:${PORT}/stream/live.m3u8`;
  const quest = describeDelivery({ config, tunnelUrl, tunnelServes }).quest;
  const result = await checkLink({ hlsUrl, publicBase, external: снаружиОткрывается, mainUrl: publicAddress(), questUrl: quest.url });
  return { ...result, url: hlsUrl, scope: publicBase ? 'public' : 'local', checkedAt: Date.now() };
}

// Самопроверка парсеров аниме-сайтов (src/parser-selfcheck.js), в фоне.
let parsersState = {};
async function runParsersCheck() {
  parsersState = await animeSelfCheck();
  const bad = Object.entries(parsersState).filter(([, v]) => v.ok === false);
  // По одной записи на парсер: что именно проверено и чем кончилось.
  const имена = { kodik: ['Kodik', 'VRC-ANI-002'], animelib: ['AnimeLib', 'VRC-ANI-001'] };
  for (const [ключ, состояние] of Object.entries(parsersState)) {
    const [имя, код] = имена[ключ] || [ключ, 'VRC-ANI-003'];
    if (состояние?.ok === false) logEvent('warn', 'парсер', 'PARSER_CHANGED', `${имя}: самопроверка не прошла — ${состояние.error || 'ответ изменился'}; добавление серий может не работать до обновления программы`, код);
    else if (состояние?.ok === null) logEvent('info', 'парсер', 'PARSER_SKIPPED', `${имя}: самопроверка не выполнена — ${состояние.error || 'нет данных'}`);
    else logEvent('debug', 'парсер', 'PARSER_OK', `${имя}: самопроверка прошла`);
  }
  if (!bad.length) logEvent('info', 'парсер', 'PARSER_OK', 'Аниме-сайты отвечают как ожидалось (самопроверка)');
}

// Безымянный сервер раньше подписывался собственным адресом — и в списке
// выходило «31.59.102.186», а строкой ниже тот же адрес в ссылке. Теперь ему
// достаётся кошачье имя: короткое, запоминается с первого взгляда и сразу
// отличает «Барсика» от «Рыжика» лучше, чем два похожих IP.
const ИМЕНА_СЕРВЕРОВ = ['Барсик', 'Мурзик', 'Рыжик', 'Васька', 'Тишка', 'Пушок', 'Дымок', 'Персик',
  'Бублик', 'Тимофей', 'Маркиз', 'Захар', 'Тихон', 'Филя', 'Сёма', 'Кузя', 'Матвей', 'Борис',
  'Степан', 'Гоша', 'Яша', 'Тюбик', 'Батон', 'Компот'];

function randomServerName() {
  const занято = new Set(savedServers().map(item => String(item.name || '').toLowerCase()));
  const свободные = ИМЕНА_СЕРВЕРОВ.filter(имя => !занято.has(имя.toLowerCase()));
  if (свободные.length) return свободные[Math.floor(Math.random() * свободные.length)];
  return `Сервер ${savedServers().length + 1}`;
}

// Правка уже добавленного сервера: имя и адрес. Пароль здесь не нужен — ключ
// публикации уже лежит у нас, и переезд с голого IP на домен ничего не ломает.
function editServer(id, body) {
  const server = savedServers().find(item => item.id === String(id));
  if (!server) throw new Error('Сервер не найден.');
  const next = { ...server };
  if (body.name !== undefined) next.name = String(body.name).trim().slice(0, 60) || server.name;
  if (body.host !== undefined) {
    const адрес = String(body.host).trim().replace(/^\w+:\/\//, '').split(/[/:]/)[0];
    if (!адрес) throw new Error('Укажите адрес сервера.');
    if (!АДРЕС_СЕРВЕРА.test(адрес)) throw new Error('Адрес сервера: только буквы, цифры, точки и дефис.');
    next.host = адрес;
  }
  if (body.permanentLink !== undefined) {
    next.permanentLink = Boolean(body.permanentLink);
    if (next.permanentLink) next.channel = 'live';
    else if (!next.channel || next.channel === 'live') next.channel = randomChannel();
  }
  saveConfig({ servers: savedServers().map(item => item.id === next.id ? next : item) });
  if (server.host !== next.host) {
    routeRevision++;
    delete serverReach[next.id];
    probeAllServers();
  }
  if (config.outputMode === 'remote' && config.activeServerId === next.id) {
    // Сбрасываем и старую пометку об отказе канала: после смены адреса или
    // режима ссылки подключаемся заново с чистого листа, без залежавшегося
    // «сервер настроен по-старому».
    if (server.host !== next.host) remoteReachable = null;
    remoteChannelRejected = false;
    if (relayProcess) syncRtspPush();
  }
  log(`Сервер «${next.name}»: адрес ${next.host}`);
  return next;
}

// Подключение сервера, который уже настроен. Пароль root тут не нужен и не
// уместен: при установке сервер выдал ключ публикации, он лежит у него в
// /opt/vrcast-relay/publish.key — этим ключом хозяин делится с друзьями, и
// каждый из них вещает через ту же машину, ничего на ней не трогая.
async function attachServer(body) {
  const адрес = String(body.host || '').trim().replace(/^\w+:\/\//, '').split(/[/:]/)[0];
  const ключ = String(body.key || '').trim();
  if (!адрес) throw new Error('Укажите адрес сервера.');
  if (!АДРЕС_СЕРВЕРА.test(адрес)) throw new Error('Адрес сервера: только буквы, цифры, точки и дефис.');
  if (!ключ) throw new Error('Укажите ключ публикации — его выдаёт сервер при установке.');
  // «1.2.3.4:8554» из вывода установщика — порт берём прямо из адреса.
  const портИзАдреса = String(body.host || '').trim().replace(/^\w+:\/\//, '').match(/^[^/:]+:(\d+)/)?.[1];
  const порт = портСервера(body.rtspPort || портИзАдреса, SERVER_RTSP_PORT);
  const канал = String(body.channel || 'live').replace(/[^a-z0-9_-]/gi, '') || 'live';
  // Проверяем, что там вообще кто-то отвечает: адрес с опечаткой не должен
  // молча ложиться в список и всплывать только при запуске эфира.
  const revision = routeRevision;
  const route = await probeRoutes(путиПотока(), адресСервера(адрес, порт), bind => probeRtspServer(адрес, порт, bind));
  if (revision !== routeRevision) throw new Error('Сеть изменилась во время проверки. Повторите подключение.');
  if (!route.ok) throw new Error(`${адрес}:${порт} не отвечает на RTSP. Проверьте адрес и порт сервера.`);
  const прежний = savedServers().find(item => item.host === адрес);
  const entry = {
    id: прежний?.id || crypto.randomUUID(),
    name: String(body.name || прежний?.name || '').trim().slice(0, 60) || randomServerName(),
    host: адрес, sshPort: прежний?.sshPort || 22, user: прежний?.user || 'root', hostKey: прежний?.hostKey || '',
    channel: канал, publicIp: адрес, rtspPort: порт, hlsPort: прежний?.hlsPort || 0, publishKey: ключ,
    permanentLink: прежний?.permanentLink ?? true,
    addedAt: прежний?.addedAt || new Date().toISOString(),
  };
  сохранитьСервер(entry, route.address);
  log(`Сервер подключён: ${entry.name} · ${entry.host}`);
  return entry;
}

async function deployServer(body) {
  if (!tools.plink) throw new Error('Компонент SSH не найден.');
  const raw = String(body.host || '').trim().replace(/^ssh:\/\//i, '');
  const [hostName, sshPortRaw] = raw.split(':');
  const password = String(body.password || '');
  if (!hostName) throw new Error('Укажите адрес сервера.');
  // Годится и домен, и IP — проверяем только форму записи.
  if (!АДРЕС_СЕРВЕРА.test(hostName)) throw new Error('Адрес сервера: только буквы, цифры, точки и дефис.');
  if (!password) throw new Error('Укажите пароль root.');
  const existing = savedServers().find(item => item.host === hostName);
  if (!existing && savedServers().length >= 20) throw new Error('Сохранено 20 серверов. Удалите ненужный перед добавлением.');
  const server = { host: hostName, sshPort: портСервера(sshPortRaw, existing?.sshPort || 22),
    user: String(body.user || existing?.user || 'root').trim() || 'root', hostKey: existing?.hostKey || '' };
  const rtspPort = портСервера(body.rtspPort, Number(existing?.rtspPort) || SERVER_RTSP_PORT);
  if (!server.hostKey) server.hostKey = await sshDiscoverHostKey(server);
  log(`Свой сервер: разворачиваю на ${hostName}…`);
  const output = await sshRun(server, password, `VRCAST_MACHINE=1\nVRCAST_PORT=${rtspPort}\n${DEPLOY_SCRIPT}`);
  const result = /VRCAST_OK ip=(\S+) port=(\d+) hls=(\d+) key=(\S+)/.exec(output);
  if (!result) throw new Error('Сервер не вернул данные подключения.');
  const entry = {
    id: existing?.id || crypto.randomUUID(),
    name: String(body.name || existing?.name || '').trim().slice(0, 60) || randomServerName(),
    host: hostName, sshPort: server.sshPort, user: server.user, hostKey: server.hostKey,
    channel: String(body.channel || existing?.channel || 'live').replace(/[^a-z0-9_-]/gi, '').slice(0, 40) || 'live',
    publicIp: result[1], rtspPort: Number(result[2]), hlsPort: Number(result[3]), publishKey: result[4],
    permanentLink: existing?.permanentLink ?? true,
    addedAt: existing?.addedAt || new Date().toISOString(),
  };
  сохранитьСервер(entry);
  log(`Свой сервер готов: rtspt://${entry.host}:${entry.rtspPort}/live`);
  return entry;
}

async function removeServer(id, password = '') {
  const server = savedServers().find(item => item.id === String(id));
  if (!server) throw new Error('Сервер не найден.');
  let cleaned = false, reason = '';
  if (password && tools.plink) {
    if (!server.hostKey) server.hostKey = await sshDiscoverHostKey(server);
    try { await sshRun(server, password, `VRCAST_PORT_ARG=${server.rtspPort || SERVER_RTSP_PORT}\n${REMOVE_SCRIPT}`, 90000); cleaned = true; }
    catch (error) { reason = error.message; }
  }
  const servers = savedServers().filter(item => item.id !== server.id);
  const nextActive = config.activeServerId === server.id ? (servers[0]?.id || '') : config.activeServerId;
  const nextMode = !servers.length && config.outputMode === 'remote' ? 'local' : config.outputMode;
  saveConfig({ servers, activeServerId: nextActive, outputMode: nextMode });
  routeRevision++;
  delete serverReach[server.id];
  if (config.outputMode === 'remote') remoteReachable = serverReach[nextActive] ?? null;
  probeAllServers();
  // Рвём только то, что поменялось: удаление запасного сервера не должно
  // обрывать зрителей локального канала и активного сервера.
  syncRtspPush();
  log(cleaned ? `Сервер ${server.host} очищен и удалён из списка`
    : `Сервер ${server.host} удалён из списка${reason ? ` (на сервере не убрано: ${reason})` : ''}`);
  return { cleaned, reason };
}

function сохранитьСервер(entry, address) {
  const others = savedServers().filter(item => item.id !== entry.id);
  if (others.length >= 20) throw new Error('Сохранено 20 серверов. Удалите ненужный перед добавлением.');
  saveConfig({ servers: [...others, entry], activeServerId: entry.id });
  routeRevision++;
  if (address !== undefined) serverRoutes.set(`${entry.host}:${entry.rtspPort}`, { address, next: address });
  remoteReachable = null;
  remoteChannelRejected = false;
  probeAllServers();
  if (relayProcess && config.outputMode === 'remote') syncRtspPush();
}

function savedServers() {
  return Array.isArray(config.servers) ? config.servers : [];
}

// Свои серверы плюс серверы подключённых устройств (те не сохраняются).
function allServers() {
  return savedServers();
}

function activeServer() {
  return allServers().find(item => item.id === config.activeServerId) || null;
}

// Случайный путь для «временной» ссылки: буква впереди, чтобы путь RTSP был
// заведомо корректным. Такой адрес не угадать, и его можно сменить в любой миг.
function randomChannel() {
  return 's' + crypto.randomBytes(5).toString('hex');
}

// Меняем режим ссылки у сервера. Постоянная — путь всегда «live», раздал один
// раз и забыл. Временная — случайный путь, который хозяин может сбросить кнопкой.
function setServerLinkMode(id, { permanent, regenerate = false } = {}) {
  const server = savedServers().find(item => item.id === String(id));
  if (!server) throw new Error('Сервер не найден.');
  const next = { ...server };
  if (permanent !== undefined) next.permanentLink = Boolean(permanent);
  if (next.permanentLink === false) {
    if (regenerate || !next.channel || next.channel === 'live') next.channel = randomChannel();
  } else {
    next.channel = 'live';
  }
  saveConfig({ servers: savedServers().map(item => item.id === next.id ? next : item) });
  if (config.outputMode === 'remote' && config.activeServerId === next.id) {
    remoteReachable = null; remoteChannelRejected = false;
    if (relayProcess) syncRtspPush();
  }
  log(`Сервер «${next.name}»: ссылка ${next.permanentLink === false ? 'временная' : 'постоянная'}`);
  return next;
}

// «Белым» считаем только адрес, по которому машину реально видно из интернета.
// Кроме RFC1918 отсекаем и то, что наружу не выходит: CGNAT провайдера,
// тестовые диапазоны (в них часто сидят адаптеры VPN — тот же Koala Clash),
// multicast и прочее зарезервированное. Иначе адрес VPN выдавался бы за белый.
function isPrivateIp(ip) {
  const p = ip.split('.').map(Number);
  if (p.length !== 4 || p.some(n => Number.isNaN(n) || n < 0 || n > 255)) return true;
  const [a, b] = p;
  if (a === 10 || a === 127 || a === 0) return true;
  if (a === 169 && b === 254) return true;
  if (a === 192 && b === 168) return true;
  if (a === 172 && b >= 16 && b <= 31) return true;
  if (a === 100 && b >= 64 && b <= 127) return true; // CGNAT провайдера
  // 198.18.0.0/15 — служебный диапазон; его занимают VPN-туннели (Clash/mihomo,
  // Koala Clash). Иначе адрес туннеля выдавался друзьям как «белый IP».
  if (a === 198 && (b === 18 || b === 19)) return true;
  if (a >= 224) return true; // multicast и зарезервированное
  return false;
}

// Прямые ссылки на локальный канал. Достаточно одной ссылки для своей сети —
// берём домашний адрес (192.168/10), а не виртуальные адаптеры WSL/Hyper-V.
// Белый IP (задан вручную или реальный публичный на карте) даёт ссылку через
// интернет — она нужна не всем, поэтому появляется только когда есть.
function directAccess(settings) {
  return settings.directAccess === true || Boolean(settings.whiteIp);
}
function directLinks() {
  if (!directAccess(config)) return { local: '', white: '' };
  const ips = [...new Set(getLanAddresses())].filter(ip => /^[a-z0-9.:-]+$/i.test(ip));
  const ручной = String(config.whiteIp || '').trim();
  const локальные = ips.filter(ip => isPrivateIp(ip) && ip !== ручной);
  const домашний = локальные.find(ip => /^(192\.168\.|10\.)/.test(ip)) || локальные[0] || '';
  const белыйIp = ручной;
  return {
    local: домашний ? `rtspt://${домашний}:${RTSP_PORT}/live` : '',
    white: белыйIp ? `rtspt://${белыйIp}:${RTSP_PORT}/live` : '',
  };
}

// «Свой сервер»: тот же мгновенный RTSP, но на машине с белым IP — ссылка
// работает у друзей через интернет и не протухает, в отличие от туннеля.
function remoteRtspTarget() {
  if (config.outputMode !== 'remote') return null;
  const server = activeServer();
  if (!server?.host) return null;
  const port = Number(server.rtspPort) || SERVER_RTSP_PORT;
  const channel = (server.channel || 'live').replace(/[^a-z0-9_-]/gi, '') || 'live';
  return { host: server.host, port, name: server.name, channel, playUrl: `rtspt://${server.host}:${port}/${channel}`,
    // Запасная ссылка: обычный HLS с того же сервера. Нужна там, где RTSP не
    // проходит — Quest, строгие сети, старые плееры. Задержка больше, зато берёт везде.
    // Запасной HLS с MediaMTX не отдаётся напрямую: сервер отвечает перенаправлением
    // с cookie, за которым плееры не идут. Для Quest работает режим «Друзья».

    publishUrl: `rtsp://vrcast:${encodeURIComponent(server.publishKey || '')}@${server.host}:${port}/${channel}` };
}

function publicAddress() {
  if (config.outputMode === 'remote') return remoteRtspTarget()?.playUrl || rtspAddress();
  if (config.outputMode === 'tunnel' && tunnelUrl) return `${tunnelUrl}/stream/live.m3u8`;
  // Локально ссылка по умолчанию — RTSP: задержка ~0.5–1с вместо 3–15с у HLS.
  return rtspAddress() || `http://127.0.0.1:${PORT}/stream/live.m3u8`;
}

function outputReadiness() {
  if (config.outputMode === 'tunnel') {
    if (tunnelUrl && tunnelServes === true) return { ready: true, message: '' };
    return { ready: false, message: tunnelError || (tunnelUrl
      ? 'Публичная ссылка ещё проверяется. Дождитесь статуса «Готово» — эфир пока не запущен.'
      : 'Публичная ссылка ещё создаётся. Дождитесь её готовности — эфир пока не запущен.') };
  }
  if (config.outputMode === 'remote') {
    if (remoteReachable === true && remoteChannelLive) return { ready: true, message: '' };
    return { ready: false, message: remoteReachable === false
      ? 'Свой сервер недоступен. Проверьте адрес и ключ — эфир пока не запущен.'
      : 'Соединение со своим сервером ещё готовится. Дождитесь статуса «Готово».' };
  }
  return { ready: Boolean(channelLive), message: channelLive ? '' : 'Локальный канал ещё запускается. Подождите пару секунд.' };
}

function requireReadyOutput() {
  // Локальный RTSP — часть самого приложения: старт producer может происходить
  // одновременно с его прогревом. Блокировать нужно внешние режимы, где адрес
  // может быть мёртвым и пользователь иначе запустит эфир «в никуда».
  if (config.outputMode === 'local') return;
  // Туннель, который не поднялся, сам не перезапускается: раньше повтором был
  // каждый новый старт эфира. Сохраняем это — пробуем снова и просим подождать.
  if (config.outputMode === 'tunnel' && !activeKind && !пул.size) startPublicTunnel();
  const result = outputReadiness();
  if (!result.ready && !activeKind) throw Object.assign(new Error(result.message), { statusCode: 425, code: 'OUTPUT_NOT_READY' });
}

// ─── Автообновление ───────────────────────────────────────────────────────
// Новая версия берётся из релизов на GitHub. Сам EXE заменить на ходу нельзя
// (он занят), поэтому файл скачивается рядом, а подменяет его при выходе
// маленький сценарий: дожидается закрытия программы, копирует и запускает.
const UPDATE_REPO = 'Kevanko/VRCast-Bridge';
const UPDATE_DIR = join(DATA_DIR, 'update');
const UPDATE_FILE = join(UPDATE_DIR, 'VRCast Bridge.exe');

function versionIsNewer(candidate, current) {
  const parse = value => String(value).replace(/^v/i, '').split('.').map(part => Number(part) || 0);
  const [a, b] = [parse(candidate), parse(current)];
  for (let index = 0; index < Math.max(a.length, b.length); index++) {
    if ((a[index] || 0) !== (b[index] || 0)) return (a[index] || 0) > (b[index] || 0);
  }
  return false;
}



// Докачка недостающих компонентов. Идёт в фоне и по одному, чтобы не забивать
// канал: программа тем временем уже открыта и показывает, чего ждёт.
async function downloadTool(name) {
  const source = TOOL_SOURCES[name];
  if (!source || toolDownloads[name]?.state === 'work') return;
  mkdirSync(TOOL_DIR, { recursive: true });
  toolDownloads = { ...toolDownloads, [name]: { state: 'work', percent: 0, label: source.label } };
  try {
    const { url, digest } = await githubToolAsset(source.url);
    log(`Догружаю компонент: ${source.label}`);
    const temporary = join(TOOL_DIR, `${name}.part`);
    await downloadWithResume(url, temporary, (received, total) => {
      toolDownloads = { ...toolDownloads, [name]: { state: 'work',
        percent: total ? Math.round(received / total * 100) : 0, label: source.label,
        doneMb: Math.round(received / 1048576), totalMb: Math.round(total / 1048576) } };
    }, { digest });
    if (source.unpack) {
      // В Windows есть встроенный tar, он же распаковывает zip — свои
      // распаковщики и лишние зависимости для этого не нужны.
      const unpackDir = join(TOOL_DIR, `${name}-unpack`);
      rmSync(unpackDir, { recursive: true, force: true });
      mkdirSync(unpackDir, { recursive: true });
      const systemTar = IS_WIN ? join(process.env.SystemRoot || 'C:/Windows', 'System32', 'tar.exe') : '';
      const result = await spawnCollect(systemTar && existsSync(systemTar) ? systemTar : 'tar', ['-xf', temporary, '-C', unpackDir], 180000);
      if (result.status !== 0) logDetail(`Распаковка ${name}: ${String(result.stderr || '').slice(0, 200)}`);
      if (result.status !== 0) throw new Error('не удалось распаковать архив');
      for (const wanted of source.unpack) {
        const found = findFile(unpackDir, wanted);
        if (!found) throw new Error(`в архиве нет ${wanted}`);
        copyFileSync(found, join(TOOL_DIR, wanted));
        if (!IS_WIN) chmodSync(join(TOOL_DIR, wanted), 0o755);
      }
      rmSync(unpackDir, { recursive: true, force: true });
      rmSync(temporary, { force: true });
    } else {
      renameSync(temporary, join(TOOL_DIR, name));
      if (!IS_WIN) chmodSync(join(TOOL_DIR, name), 0o755);
    }
    toolDownloads = { ...toolDownloads, [name]: { state: 'done', percent: 100, label: source.label } };
    log(`Компонент готов: ${source.label}`);
    await refreshToolsAsync();
  } catch (error) {
    toolDownloads = { ...toolDownloads, [name]: { state: 'error', percent: 0, label: source.label, error: String(error.message || error) } };
    log(`Не удалось скачать «${source.label}»: ${error.message}`);
  }
}

function findFile(directory, name) {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const full = join(directory, entry.name);
    if (entry.isDirectory()) { const nested = findFile(full, name); if (nested) return nested; }
    else if (entry.name.toLowerCase() === name.toLowerCase()) return full;
  }
  return null;
}

async function probeFfmpegFeatures() {
  // Фильтры zmq есть не в каждой сборке FFmpeg (в «essentials» их нет). Без них
  // трек с zmq в графе не стартовал бы вовсе — тогда горячих команд нет, и
  // скорость с громкостью применяются перезапуском трека с той же позиции.
  if (tools.ffmpeg) {
    const probe = args => spawnCollect('ffmpeg', ['-hide_banner', ...args], 5000).then(r => r.stdout || '').catch(() => '');
    const [filters, noise] = await Promise.all([probe(['-filters']), probe(['-h', 'bsf=noise'])]);
    ffmpegHasZmq = /\bazmq\b/.test(filters);
    ffmpegCanDropPriming = /-drop\s+<string>/.test(noise);
  }
}

async function refreshToolsAsync() {
  const проба = async (name, args) => (await spawnCollect(name, args, 5000).catch(() => null))?.status === 0;
  tools.ffmpeg = await проба('ffmpeg', ['-version']);
  await probeFfmpegFeatures();
  // ytdlpPath() в конце возвращает 'yt-dlp' — оно всегда истинно, поэтому
  // проверяем именно наличие файла, а не путь.
  tools.ytdlp = Boolean(toolPath(exe('yt-dlp')));
  tools.cloudflared = Boolean(CLOUDFLARED());
  tools.mediamtx = Boolean(MEDIAMTX());
  tools.plink = Boolean(PLINK());
  // ffmpeg только что появился (докачан) — теперь есть чем проверить видеокарту.
  // Во время эфира не проверяем: проба синхронная и остановила бы поток.
  if (tools.ffmpeg && hardwareEncoder === undefined && !activeKind) {
    const прежний = encoder;
    encoder = pickEncoder(config.encoderMode);
    if (encoder !== прежний) log(`Кодировщик: ${encoder.label}`);
  }
}

// Если утилита лежит рядом с программой (папка tools возле EXE) — берём её
// оттуда и не качаем.
function importLocalTools() {
  const программа = process.env.VRCAST_EXE;
  if (!программа) return;
  const рядом = join(dirname(программа), 'tools');
  if (!existsSync(рядом)) return;
  mkdirSync(TOOL_DIR, { recursive: true });
  for (const name of [exe('yt-dlp'), exe('mediamtx'), exe('cloudflared'), exe('ffmpeg'), exe('ffprobe')]) {
    const источник = join(рядом, name);
    if (existsSync(источник) && !existsSync(join(TOOL_DIR, name))) {
      try { copyFileSync(источник, join(TOOL_DIR, name)); log(`Взял ${name} из папки рядом с программой`); } catch {}
    }
  }
}

async function ensureTools() {
  importLocalTools();
  // Свою папку с ffmpeg добавляем в PATH сразу — это не требует запуска утилит.
  // А сами проверки версий делаем без блокировки event loop: sync-вариант
  // тормозил старт на секунду (yt-dlp распаковывается ~1 с на запуск).
  addToolDirToPath();
  await refreshToolsAsync();
  // Сначала то, без чего не работает сама ссылка, — FFmpeg и MediaMTX, оба
  // сразу. Как только они есть, поднимаем локальный эфир и только потом
  // догружаем yt-dlp (нужен лишь для роликов из сети) и cloudflared (туннель).
  const важное = [];
  if (!tools.ffmpeg) важное.push(exe('ffmpeg'));
  if (!tools.mediamtx) важное.push(exe('mediamtx'));
  const остальное = [];
  if (!tools.ytdlp) остальное.push(exe('yt-dlp'));
  if (!tools.cloudflared) остальное.push(exe('cloudflared'));
  const поднять = async () => {
    // Свежескачанный ffmpeg лежит в своей папке — без неё в PATH его не найти.
    addToolDirToPath();
    await refreshToolsAsync();
    if (tools.mediamtx && !mediaMtxProcess) startMediaMtx();
    if (tools.ffmpeg && !relayProcess) { try { ensureRelay(профильКанала()); } catch {} }
  };
  await Promise.all(важное.map(name => downloadTool(name)));
  if (важное.length) await поднять();
  for (const name of остальное) await downloadTool(name);
  if (остальное.length) await refreshToolsAsync();
}

let updateRetryTimer = null;
let updateCheckInFlight = null;

function checkForUpdate() {
  if (!process.env.VRCAST_EXE || installingUpdate) return Promise.resolve();
  if (updateCheckInFlight) return updateCheckInFlight;
  clearTimeout(updateRetryTimer);
  updateRetryTimer = null;
  updateCheckInFlight = fetchUpdateInfo().finally(() => { updateCheckInFlight = null; });
  return updateCheckInFlight;
}

async function fetchUpdateInfo() {
  try {
    // VRCAST_UPDATE_API — только для тестов: подставной «GitHub» с релизом.
    const response = await fetch(process.env.VRCAST_UPDATE_API || `https://api.github.com/repos/${UPDATE_REPO}/releases/latest`, {
      headers: { 'User-Agent': 'VRCast-Bridge', Accept: 'application/vnd.github+json' },
      signal: AbortSignal.timeout(15000),
    });
    if (!response.ok) throw new Error(`GitHub ответил ${response.status}`);
    const release = await response.json();
    const version = String(release.tag_name || '').replace(/^v/i, '');
    updateState = { ...updateState, checked: true, error: '' };
    if (!versionIsNewer(version, status().appVersion)) return;
    // Берём файл по точному имени, а не первый попавшийся .exe: в релизе может
    // появиться помощник или деинсталлятор. GitHub заменяет пробел в имени
    // «VRCast Bridge.exe» точкой, поэтому годятся оба написания.
    const asset = (release.assets || []).find(item => /^vrcast[ .]bridge\.exe$/i.test(String(item.name || '')));
    if (!asset) return;
    // Не качаем сразу: раньше загрузка стартовала сама, ещё до того как человек
    // нажал «Обновить», — выглядело криво. Теперь запоминаем ссылку, а качаем
    // и ставим по кнопке (см. startUpdateInstall).
    updateState = { ...updateState, available: true, version, notes: String(release.body || '').slice(0, 400),
      assetUrl: asset.browser_download_url, assetDigest: asset.digest, assetSize: Number(asset.size) || 0 };
    log(`Доступна новая версия ${version} — нажмите «Обновить», чтобы скачать и поставить`);
  } catch (error) {
    updateState = { ...updateState, checked: true, error: error.message };
    logDetail(`Проверка обновления: ${error.message}`);
    // Интернет мог просто моргнуть. Пробуем ещё раз через десять минут,
    // иначе до перезапуска программы обновление так и останется недоступным.
    if (!updateRetryTimer) {
      updateRetryTimer = setTimeout(() => { updateRetryTimer = null; if (!updateState.available) checkForUpdate(); }, 600000);
      updateRetryTimer.unref();
    }
  }
}

// Читаем ответ кусками и считаем мегабайты: раньше файл забирался целиком
// одним вызовом, и полсотни мегабайт тянулись при полностью немом окне —
// «скачиваю…» без единой цифры и без понятия, сколько ещё ждать.
async function downloadUpdate(url, expectedSize) {
  try {
    mkdirSync(UPDATE_DIR, { recursive: true });
    const temporary = `${UPDATE_FILE}.part`;
    const totalMb = Math.round((expectedSize || 0) / 1048576);
    await downloadWithResume(url, temporary, (принято, всего) => {
      updateState = { ...updateState, percent: всего ? Math.round(принято / всего * 100) : 0,
        doneMb: Math.round(принято / 1048576), totalMb: Math.round((всего || expectedSize || 0) / 1048576) };
    }, { digest: updateState.assetDigest });
    if (expectedSize && statSync(temporary).size !== expectedSize) {
      rmSync(temporary, { force: true });
      throw new Error('файл скачался не полностью');
    }
    const подпись = await проверитьПодпись(temporary);
    if (!подпись.ok) {
      rmSync(temporary, { force: true });
      throw new Error(`подпись не совпала (${подпись.причина})`);
    }
    rmSync(UPDATE_FILE, { force: true });
    renameSync(temporary, UPDATE_FILE);
    updateState = { ...updateState, ready: true, percent: 100, doneMb: totalMb, totalMb };
    log(`Обновление ${updateState.version} готово к установке`);
  } catch (error) {
    updateState = { ...updateState, error: error.message, percent: 0 };
    log(`Не удалось скачать обновление: ${error.message}`);
    logDetail(`Загрузка обновления: ${error.message}`);
  }
}

// Совпадения размера мало: он ничего не говорит о том, чей это файл. Смотрим,
// что скачанное подписано ровно нашим сертификатом — сверяем отпечаток с
// закреплённым (launcher/assets/vrcast-code-signing.cer). Одно имя в Subject
// не годится: самоподписанный сертификат с тем же именем сделает кто угодно.
// Полного доверия к цепочке нет (сертификат свой, в Root у людей его нет),
// поэтому NotTrusted/UnknownError допустимы, а вот HashMismatch, NotSigned и
// прочее — отказ: файл повреждён или подписан не тем.
// При перевыпуске сертификата (sign.ps1, срок до 2031) отпечаток надо обновить.
const ОТПЕЧАТОК = 'D1362EF2063676955579167816AC5856633D3A94';
const ДОПУСТИМО = new Set(['Valid', 'NotTrusted', 'UnknownError']);

async function проверитьПодпись(файл) {
  const скрипт = '(Get-AuthenticodeSignature -LiteralPath $env:VRCAST_VERIFY_PATH) | '
    + 'ForEach-Object { $_.Status.ToString() + [char]124 + $_.SignerCertificate.Thumbprint }';
  // Powershell запускаем с чистым PSModulePath: у собранной программы он в
  // унаследованном окружении бывал пустым/битым, и модуль Microsoft.PowerShell
  // .Security не подгружался — Get-AuthenticodeSignature падал «команда найдена
  // в модуле, но не может загрузиться», подпись «не проверялась», обновление
  // срывалось. Системный путь к модулям всегда рабочий.
  const модули = `${process.env.SystemRoot || 'C:\\Windows'}\\System32\\WindowsPowerShell\\v1.0\\Modules`;
  const опции = { env: { ...process.env, PSModulePath: модули, VRCAST_VERIFY_PATH: файл } };
  // Свежескачанный 50-МБ exe Windows Defender сразу берёт на проверку и держит
  // файл открытым — Get-AuthenticodeSignature в этот момент не может его
  // прочитать и молча отдаёт пустоту («не удалось проверить»), из-за чего
  // обновление срывалось. Поэтому повторяем несколько раз с паузой: как только
  // антивирус отпускает файл, подпись читается.
  let строка = '';
  for (let попытка = 0; попытка < 6; попытка++) {
    const результат = await spawnCollect('powershell.exe',
      ['-NoProfile', '-NonInteractive', '-Command', скрипт], 25000, опции).catch(() => null);
    строка = String(результат?.stdout || '').trim();
    if (строка) break;
    logDetail(`Проверка подписи (попытка ${попытка + 1}): status=${результат?.status} stderr=${String(результат?.stderr || '').slice(0, 200)}`);
    await new Promise(resolve => setTimeout(resolve, 800));
  }
  if (!строка) return { ok: false, причина: 'не удалось проверить (файл занят антивирусом)' };
  const [состояние, отпечаток] = строка.split(String.fromCharCode(124));
  if (состояние === 'NotSigned') return { ok: false, причина: 'файл не подписан' };
  if (!ДОПУСТИМО.has(состояние)) return { ok: false, причина: `подпись недействительна: ${состояние}` };
  if (String(отпечаток || '').trim().toUpperCase() !== ОТПЕЧАТОК) return { ok: false, причина: 'чужой издатель' };
  return { ok: true, причина: состояние };
}


// Скачать (если ещё не скачано) и поставить — по кнопке «Обновить». Скачивание
// идёт в фоне, прогресс виден в статусе; когда файл готов и подпись сошлась,
// подменяем exe и перезапускаемся.
async function startUpdateInstall() {
  if (installingUpdate) return;
  if (!process.env.VRCAST_EXE) throw new Error('Обновление доступно только в собранной программе.');
  if (!updateState.available) throw new Error('Обновлений нет.');
  installingUpdate = true;
  updateState = { ...updateState, installing: true, swapReady: false, error: '' };
  try {
    if (!updateState.ready) {
      if (!updateState.assetUrl) throw new Error('Ссылка на обновление потерялась — проверьте обновления заново.');
      await downloadUpdate(updateState.assetUrl, updateState.assetSize || 0);
    }
    if (!updateState.ready) { installingUpdate = false; updateState = { ...updateState, installing: false }; return; }
    // Подменяет файл сама оболочка (vrcast://apply-update): окно увидит
    // swapReady и отдаст команду. Замену с проверкой и откатом выполняет только лаунчер.
    updateState = { ...updateState, swapReady: true };
    log(`Обновление ${updateState.version} проверено — передаю установку оболочке`);
  } catch (error) {
    installingUpdate = false;
    updateState = { ...updateState, installing: false, swapReady: false, error: error.message };
    log(`Установка обновления: ${error.message}`);
  }
}

// delivery.tunnel: что с публичной ссылкой и почему она менялась, простыми словами.
function статусСторожа() {
  const снимок = волчок.snapshot();
  // Ссылки нет совсем: все сервисы упали — это «не получилось», а не «восстанавливаю».
  if (!tunnelUrl && tunnelState === 'error') { снимок.state = 'failed'; снимок.lastError = снимок.lastError || tunnelError; }
  else if (!tunnelUrl && снимок.state === 'ok') снимок.state = 'checking';
  // Общую причину доставки (src/delivery.js) заменяем, только пока ссылка восстанавливается или не открывается.
  return { tunnel: снимок, tunnelEvents: событияСторожа.slice(-6),
    ...(снимок.state !== 'ok' && снимок.state !== 'checking' && снимок.friendsReason ? { friendsReason: снимок.friendsReason } : {}) };
}

function status(withLogs = true) {
  const карты = картыДляСтатуса();
  const target = remoteRtspTarget();
  const bound = target ? serverRoutes.get(`${target.host}:${target.port}`)?.address : активнаяЗапись()?.bind;
  const speed = Number(config.playbackSpeed) || 1;
  const runningElapsed = currentStartedAt ? Math.max(0, (Date.now() - currentStartedAt) / 1000) * speed : 0;
  const elapsed = queuePaused ? pausedPosition : sourcePosition + runningElapsed;
  // Сравниваем с форматом общего канала, как при запуске релея. У отдельного
  // источника может быть 30 кадров при уже работающем канале 60 кадров/с.
  const desiredProfile = профильКанала();
  const targetBitrateKbps = bitrateKbps(relayProfile || desiredProfile);
  const outputProfile = relayProfile && { ...relayProfile, bitrateKbps: activeProcess?.videoKbps || targetBitrateKbps };
  const deliveryReady = config.outputMode === 'tunnel' ? Boolean(tunnelUrl && tunnelServes === true)
    : config.outputMode === 'remote' ? Boolean(remoteReachable === true && remoteChannelLive) : Boolean(channelLive);
  const deliveryPhase = deliveryReady ? 'ready'
    : config.outputMode === 'tunnel' ? (tunnelState === 'error' || tunnelServes === false ? 'failed' : tunnelUrl ? 'verifying' : 'preparing')
    : config.outputMode === 'remote' ? (remoteReachable === false ? 'failed' : 'preparing') : 'preparing';
  return {
    appVersion: APP_VERSION,
    port: PORT,
    tools, toolDownloads, disk: { freeMb: freeDiskMb, totalMb: totalDiskMb, low: freeDiskMb !== null && freeDiskMb < 3000 }, running: Boolean(activeKind), activeKind, currentId, queue, collections: collectionsBrief(),
    progress: currentId ? { elapsed: currentDuration ? Math.min(elapsed, currentDuration) : elapsed, duration: currentDuration, buffered: скачаноДляСтатуса(currentId) } : null,
    playback: { paused: queuePaused, busy: playbackBusy, buffering: Boolean(playbackBusy && currentId && mediaCacheJobs.has(currentId)), revision: playbackRevision,
      speed, loopMode: config.loopMode || 'once', canSeek: activeKind === 'queue' && Boolean(currentDuration) },
    cache: { ...cacheReadiness(), total: queue.length, downloading: [...mediaCacheJobs.keys()],
      root: config.cacheRoot || '', path: mediaCacheDir(), drives: storageInfo.drives, sizeMb: storageInfo.sizeMb,
      limitGb: Number(config.cacheLimitGb) || 0 },
    audio: { levelDb: audioLevelDb, silent: audioLevelDb < -70,
      phase: activeKind !== 'screen' || config.audioMode === 'none' ? 'idle'
        : activeAuxProcess ? (audioLevelDb >= -70 ? 'capturing' : Date.now() - activeAudioStartedAt < 2500 ? 'initializing' : 'silent')
        : config.audioMode === 'device' ? 'capturing' : 'initializing',
      requestedPid: config.audioMode === 'process' ? config.audioProcessId : '', helperRunning: Boolean(activeAuxProcess),
      localMuted: Boolean(config.audioMode === 'process' && config.muteLocalApp) },
    performance: { encoder: encoder.label, hardware: encoder.hardware, continuousQueue: true, outputProfile,
      targetBitrateKbps, bitrateLimited: targetBitrateKbps < Number(config.videoBitrate),
      desiredProfile, pendingProfile: Boolean(activeKind && relayProfile && !sameProfile(relayProfile, desiredProfile)),
      remoteBacklogSec: config.outputMode === 'remote' && activeKind ? Number(remoteBacklogSec.toFixed(1)) : 0,
      remoteCapacityKbps: config.outputMode === 'remote' ? remoteCapacityKbps || сохранённыйКанал() : 0,
      remoteSpeedTest: config.outputMode === 'remote' ? замерСервера : null,
      remoteBudgetKbps: config.outputMode === 'remote' ? remoteBudgetKbps || стартовыйБюджет() : 0,
      encoderMode: config.encoderMode || 'auto', gpuLabel: hardwareEncoder ? hardwareEncoder.label : '',
      streamClock: Number(streamTimestamp().toFixed(3)),
      // На сколько последний отданный кадр отстаёт от настенных часов. Должно
      // стоять на месте: рост = копится задержка у зрителей.
      edgeLagSec: relayProcess && lastRelayPts ? Number((streamTimestamp() - lastRelayPts).toFixed(2)) : null,
      realtimeRatio: Number(hlsHealth.realtimeRatio.toFixed(2)), segmentAge: hlsHealth.segmentAge === null ? null : Number(hlsHealth.segmentAge.toFixed(1)),
      // Задержка живого края (та, что раньше росла до 22с) и журнал качества:
      // фризы с местом, просадки, автоматические сбросы задержки.
      // Наружу отдаём величину, а не знак: отставание потока — такая же
      // задержка, как убежавший вперёд край, а окно показывало её только со
      // знаком «+» и молчало про самый частый случай — захват экрана.
      liveLatencySec: Number(Math.abs(liveLatency || 0).toFixed(1)),
      maxLiveLatencySec: Number((maxLiveLatency || 0).toFixed(1)),
      quality: { ...qualityStats, currentFreezeSec: freezeState ? Number(((Date.now() - freezeState.startedAt) / 1000).toFixed(1)) : 0 },
      events: streamEvents.slice(-12) },
    stream: { ready: hlsHealth.ready, segmentCount: hlsHealth.segmentCount,
      state: !relayProcess ? 'offline' : hlsHealth.ready ? 'ready' : hlsHealth.segmentAge !== null && hlsHealth.segmentAge >= 4 ? 'stalled' : 'starting' },
    network: { vpn: vpnInterface, route: vpnRoute, adapters: картыСИнтернетом(карты), chosen: выбраннаяКарта(карты), bound: bound || '' },
    delivery: { mode: config.outputMode, phase: deliveryPhase, ready: deliveryReady,
      error: config.outputMode === 'tunnel' ? tunnelError : config.outputMode === 'remote' && remoteReachable === false ? 'Сервер не отвечает.' : '',
      ...describeDelivery({ config, decision: autoDecision(), tunnelUrl, tunnelServes, remoteLive: deliveryReady }),
      ...(config.outputMode === 'tunnel' ? статусСторожа() : {}) },
    parsers: { ...parsersState, message: parsersMessage(parsersState.kodik ? parsersState : null) },
    // linkReady — единственный честный признак «ссылку уже можно вставлять».
    linkReady: deliveryReady,
    rtsp: { available: Boolean(mediaMtxProcess && rtspPushProcesses.has('local')), live: channelLive, url: rtspAddress(),
      lanUrls: directAccess(config) ? getLanAddresses().map(ip => `rtspt://${ip}:${RTSP_PORT}/live`) : [],
      direct: directLinks(), whiteIp: config.whiteIp || '',
      remote: config.outputMode === 'remote'
        ? { configured: Boolean(remoteRtspTarget()), live: remoteChannelLive, pushing: rtspPushProcesses.has('remote'), reachable: remoteReachable,
            channel: remoteRtspTarget()?.channel || '', channelRejected: remoteChannelRejected,
            url: remoteRtspTarget()?.playUrl || '' }
        : null },
    tunnel: { state: tunnelState, ready: Boolean(tunnelUrl) && tunnelServes === true, provider: tunnelProvider,
      serves: tunnelServes, verifying: Boolean(tunnelUrl) && tunnelServes === null, metrics: tunnelMetrics,
      expiresInMinutes: tunnelProvider === 'Pinggy' ? 60 : null, url: tunnelUrl ? `${tunnelUrl}/stream/live.m3u8` : '', error: tunnelError,
      speeds: config.tunnelSpeeds || {}, test: проверкаТуннелей, options: ссылкиПула() },
    config: { ...config,
      pairedPhones: (config.pairedPhones || []).map(({ id, name, at, kind }) => ({ id, name, at, kind: kind || 'phone' })),
      servers: allServers().map(item => ({ id: item.id, name: item.name, host: item.host, owner: item.owner || '',
        rtspPort: item.rtspPort, addedAt: item.addedAt, reachable: serverReach[item.id] ?? null,
        permanentLink: item.permanentLink !== false, channel: item.channel || 'live', publishKey: undefined })) },
    playbackUrl: publicAddress(),
    webrtcUrl: mediaMtxProcess ? `http://127.0.0.1:${WEBRTC_PORT}/live/whep` : '',
    localPlaybackUrl: `http://127.0.0.1:${PORT}/stream/live.m3u8`,
    // Журнал (сотня строк) нужен только открытому окну журнала; опрос интерфейса
    // просит статус без него (?logs=0) — ответ на каждом тике заметно легче.
    logs: withLogs ? logLines : undefined, logFolder: LOG_DIR, update: updateState,
  };
}

// ponytail: грубый счётчик для UI — наличие каталога кеша, без обхода файлов.
// Точную проверку содержимого делает cachedMediaPath в момент воспроизведения.
// Что уже лежит в кеше. Раньше на каждый запрос состояния (а их 1,25 в
// секунду, круглосуточно) шёл обход каталога кеша синхронным readdirSync —
// прямо во время эфира. Теперь набор обновляется по событиям: при уборке,
// после удачной загрузки и при удалении трека.
let готовыеВКеше = new Set();
// Сколько трека уже скачано в кеш (0…1) — светлая полоса на перемотке, как на YouTube.
const скачаноДоля = new Map();

function обновитьГотовые() {
  try { готовыеВКеше = new Set(readdirSync(mediaCacheDir())); } catch { готовыеВКеше = new Set(); }
}

function cacheReadiness() {
  // Локальные файлы входят в счётчик, отметку «Скачано» ставим только ссылкам.
  const readyIds = [];
  let local = 0;
  for (const item of queue) {
    if (item.local) local++;
    else if (!mediaCacheJobs.has(item.id) && готовыеВКеше.has(cacheKey(item))) readyIds.push(item.id);
  }
  return { ready: local + readyIds.length, readyIds };
}

// Адреса сетевых карт помним 15 секунд. networkInterfaces() на Windows —
// синхронный опрос всех адаптеров (~4 мс, а с VPN-адаптерами и дольше), и
// окно звало его дважды на каждый запрос состояния, то есть дважды в 0,8 с,
// круглосуточно — прямо в event loop, через который идёт эфир. Адреса
// меняются редко, а 15 секунд запаздывания в списке ссылок никто не заметит.
let lanAddresses = null;
let lanAddressesAt = 0;

function getLanAddresses() {
  if (lanAddresses && Date.now() - lanAddressesAt < 15000) return lanAddresses;
  // Виртуальные адаптеры (VirtualBox, VMware, Hyper-V/WSL, VPN-сети) тоже дают
  // адреса 192.168.x, и «ссылка для своей сети» бралась с адаптера VirtualBox —
  // друзьям в той же сети она не открывалась. Настоящие карты ставим первыми;
  // виртуальные не выбрасываем — бывает, что других нет.
  const виртуальный = (name, mac) => /virtualbox|vmware|vethernet|hyper-v|wsl|loopback|radmin|hamachi|zerotier|tailscale|wireguard|openvpn|tap-|tun|mihomo|clash|meta|sing-box|koala/i.test(name)
    || /^(0a:00:27|00:50:56|00:0c:29|00:05:69|00:15:5d)/i.test(String(mac || ''));
  lanAddresses = Object.entries(networkInterfaces())
    .flatMap(([name, list]) => (list || []).map(item => ({ ...item, virtual: виртуальный(name, item.mac) })))
    .filter(item => item.family === 'IPv4' && !item.internal)
    .sort((a, b) => Number(a.virtual) - Number(b.virtual))
    .map(item => item.address);
  // VPN в режиме TUN (Koala Clash и т. п.) даёт адрес 198.18.x — с телефона он
  // недоступен, а попадал в QR-код. Оставляем частные адреса, если они есть.
  const частные = lanAddresses.filter(isPrivateAddress);
  if (частные.length) lanAddresses = частные;
  lanAddressesAt = Date.now();
  return lanAddresses;
}

function cleanHls() {
  previousPlaylist = null;
  hlsHealth = { ready: false, realtimeRatio: 0, segmentAge: null, segmentCount: 0, latest: '', updatedAt: 0 };
  // Канал начинается заново — фризы не ловим, пока он не выйдет на режим, иначе
  // сам разгон в начале засчитывался как фриз.
  streamWasReady = false;
  freezeState = null;
  rmSync(HLS_DIR, { recursive: true, force: true });
  mkdirSync(HLS_DIR, { recursive: true });
}

// Проверка идёт дважды в секунду всё время работы программы. Раньше она
// читала плейлист и сегмент синхронно — каждое такое чтение, которое
// антивирус растягивает на свежем файле, останавливало event loop вместе с
// потоком. Теперь чтение асинхронное, а флаг не даёт тикам наложиться.
let hlsHealthBusy = false;

async function inspectHlsHealth() {
  if (hlsHealthBusy) return;
  hlsHealthBusy = true;
  // Пока шло чтение, канал могли пересобрать (cleanHls заводит новое
  // состояние) — тогда прочитанное относится к старому каналу и выбрасывается.
  const снимок = hlsHealth;
  try {
    const playlist = await readLivePlaylist();
    if (!playlist) throw new Error('нет плейлиста');
    const uris = playlist.split(/\r?\n/).filter(line => /^segment-\d+\.ts$/i.test(line.trim()));
    const latest = uris.at(-1) || '';
    if (!latest) throw new Error('нет сегментов');
    const modified = (await stat(join(HLS_DIR, latest))).mtimeMs;
    if (снимок !== hlsHealth) return;
    const now = Date.now();
    if (latest !== hlsHealth.latest) {
      let ratio = hlsHealth.realtimeRatio;
      if (hlsHealth.latest && hlsHealth.updatedAt) {
        const previous = hlsHealth.latest.match(/segment-(\d+)\.ts/i);
        const current = latest.match(/segment-(\d+)\.ts/i);
        const advanced = previous && current ? Number(BigInt(current[1]) - BigInt(previous[1])) : 1;
        const wallSeconds = Math.max(0.05, (modified - hlsHealth.updatedAt) / 1000);
        const sample = Math.max(0, Math.min(2, advanced / wallSeconds));
        ratio = ratio ? ratio * 0.72 + sample * 0.28 : sample;
      }
      hlsHealth = { ...hlsHealth, latest, updatedAt: modified, realtimeRatio: ratio, segmentCount: uris.length };
    }
    const segmentAge = Math.max(0, (now - modified) / 1000);
    hlsHealth.segmentAge = segmentAge;
    hlsHealth.segmentCount = uris.length;
    hlsHealth.ready = uris.length >= 3 && segmentAge < 4 && (hlsHealth.realtimeRatio === 0 || hlsHealth.realtimeRatio >= 0.72);
    if (hlsHealth.ready) streamWasReady = true;
    trackStreamQuality(segmentAge);
    снимокЭфира(hlsHealth);
    autoReduceQuality(hlsHealth);
    watchStalledStream(hlsHealth);
  } catch {
    if (снимок !== hlsHealth) return;
    hlsHealth.ready = false;
    hlsHealth.segmentAge = null;
    // Плейлиста нет, а эфир идёт — это тоже фриз (край мёртв).
    if (activeKind) trackStreamQuality(null);
    // Сторож зависаний раньше смотрел только на живой плейлист: пропал он
    // (релей пересобрался и не поднялся) — и эфир стоял 33 с без перезапуска.
    const с = hlsHealth.updatedAt || relayStartedAt;
    if (activeKind && с) watchStalledStream({ segmentAge: (Date.now() - с) / 1000 });
  } finally { hlsHealthBusy = false; }
}

// ── Телеметрия качества и синхронизация задержки ────────────────────────────
const FREEZE_START = 2.5;   // сегмент не обновлялся столько секунд — считаем фризом
const FREEZE_CLEAR = 1.5;   // край снова живой — фриз закончился
const DRIFT_LIMIT = 5;      // накопленная задержка, после которой пересобираем канал

function trackStreamQuality(segmentAge) {
  const now = Date.now();
  // Задержка живого края: PTS последнего отданного кадра минус настенные часы.
  // Именно она незаметно росла до 22с — теперь мы её видим и правим.
  if (relayProcess && relayStartedAt && lastRelayPts > 0) {
    const измерено = lastRelayPts - streamTimestamp();
    liveLatency = Number.isFinite(liveLatency) && liveLatency ? liveLatency * 0.7 + измерено * 0.3 : измерено;
    if (activeKind && Math.abs(liveLatency) > maxLiveLatency) maxLiveLatency = Math.abs(liveLatency);
  } else {
    liveLatency = 0;
  }
  if (!activeKind) { freezeState = null; return; }

  const ratio = Number(hlsHealth.realtimeRatio) || 1;
  if (ratio && ratio < qualityStats.worstRatio) qualityStats.worstRatio = Number(ratio.toFixed(2));

  // Фриз: живой край перестал обновляться. Запоминаем начало с местом (какой
  // трек, секунда, задержка), в конце — длительность.
  const мёртв = segmentAge === null || segmentAge >= FREEZE_START;
  if (мёртв && streamWasReady && !freezeState && !queuePaused && !playbackBusy) {
    freezeState = { startedAt: now, context: streamContext(), latency: Number(Math.abs(liveLatency).toFixed(1)) };
  } else if (freezeState && segmentAge !== null && segmentAge < FREEZE_CLEAR) {
    const durationSec = Number(((now - freezeState.startedAt) / 1000).toFixed(1));
    if (durationSec >= 0.4) {
      qualityStats.freezes++;
      qualityStats.freezeSeconds = Number((qualityStats.freezeSeconds + durationSec).toFixed(1));
      recordStreamEvent('freeze', `фриз ${durationSec}с`, { durationSec, latencySec: freezeState.latency }, freezeState.context);
    }
    freezeState = null;
  }

  correctDrift();
}

// Синхронизация: когда живой край разъехался с настенными часами, возвращаем
// задержку к нулю, пересобрав канал с привязкой к «сейчас». Редкая пересборка
// (порог 5с, не чаще раза в 45с) вместо бесконечного роста до десятков секунд.
// Разъехаться он может в обе стороны, и обе — это задержка у зрителя:
//  · вперёд (+) — кадры несут будущее время, плеер их придерживает;
//  · назад (−) — кадры застревают в кодировщике и уходят позже, чем сняты.
// Раньше проверялся только знак «+», и минус — тот самый случай захвата экрана,
// где отставание копится час за часом, — не ловился вовсе: за всю историю
// журнала коррекция не сработала ни разу, пока задержка росла до 20 секунд.
function correctDrift() {
  if (!activeKind || queuePaused || playbackBusy) return;
  const отклонение = Math.abs(liveLatency);
  if (!Number.isFinite(liveLatency) || отклонение < DRIFT_LIMIT) return;
  // Минус ловим только у живого захвата экрана. У трека очереди отставание —
  // это время открытия сетевого источника (-re держит его постоянным до конца
  // трека), и пересборка лишь заново открывала бы его с тем же отставанием —
  // по кругу раз в 45с. А во время фриза минус растёт просто потому, что кадров
  // нет: это работа watchStalledStream, а не полная пересборка канала с resync.
  if (liveLatency < 0) {
    const живой = hlsHealth.segmentAge !== null && hlsHealth.segmentAge < FREEZE_START;
    if (activeKind !== 'screen' || freezeState || !живой) return;
  }
  if (Date.now() - driftCorrectedAt < 45000) return;
  const куда = liveLatency > 0 ? 'край убежал вперёд' : 'поток отстаёт';
  driftCorrectedAt = Date.now();
  qualityStats.driftCorrections++;
  recordStreamEvent('drift', `задержка выросла до ${отклонение.toFixed(1)}с (${куда}) — пересобираю канал и возвращаю к нулю`,
    { latencySec: Number(отклонение.toFixed(1)) });
  liveLatency = 0; maxLiveLatency = 0;
  try { reanchorRelay(); } catch (error) { log(`Сброс задержки: ${error.message}`); }
}

function resetQualityTelemetry() {
  liveLatency = 0; maxLiveLatency = 0; freezeState = null; streamEvents = [];
  driftCorrectedAt = 0;
  qualityStats.freezes = 0; qualityStats.freezeSeconds = 0; qualityStats.driftCorrections = 0;
  qualityStats.slowSpells = 0; qualityStats.worstRatio = 1;
}

// Когда машина не тянет заданное качество (нет аппаратного кодировщика или
// просто слабый процессор), поток отстаёт и сегменты стареют — зритель видит
// фризы. Вместо молчаливой деградации понижаем нагрузку сами: сначала кадры,
// потом разрешение, и говорим об этом в журнале.
let отставаний = 0;
// Смена продюсера (старт эфира, следующий трек) на пару секунд роняет темп
// сегментов — это переход, а не слабая машина. Без паузы автоснижение
// срабатывало на каждом старте: пересборка канала и минус 60 кадров.
let producerStartedAt = 0;
let lightMode = false;
let последнееСнижение = 0;

function autoReduceQuality(state) {
  if (config.autoQuality === false || !activeKind) return;
  if (Date.now() - producerStartedAt < 8000) { отставаний = 0; return; }
  const темп = Number(state.realtimeRatio) || 1;
  const возраст = Number(state.segmentAge) || 0;
  // Слабая машина — это кадры идут, но медленнее реального времени. Если кадров
  // нет вовсе (источник из сети не открылся), снижение качества не поможет, а
  // раньше оно навсегда роняло эфир до 480p из-за сетевой заминки. Зависания
  // лечит watchStalledStream.
  const плохо = темп < 0.9 && возраст < 3;
  отставаний = плохо ? отставаний + 1 : 0;
  if (отставаний < 5 || Date.now() - последнееСнижение < 60000) return;

  // Снижение живёт в памяти сеанса, а не в настройках. Раньше оно писалось в
  // config.json: один провал из-за проснувшегося антивируса — и выбранные
  // 1080p60 не возвращались никогда, пока человек сам не догадается.
  const текущий = sessionProfile(activeKind);
  let подпись = '';
  if (!lightMode && !encoder.hardware) { lightMode = true; подпись = 'лёгкое кодирование'; }
  else if (текущий.fps > 30) { degrade = { ...degrade, fps: 30 }; подпись = '30 кадров'; }
  else if (текущий.quality === '1080p') { degrade = { ...degrade, quality: '720p' }; подпись = '720p'; }
  else if (текущий.quality === '720p') { degrade = { ...degrade, quality: '480p' }; подпись = '480p'; }
  if (!подпись) return;

  отставаний = 0;
  последнееСнижение = Date.now();
  logEvent('warn', 'эфир', 'AIR_DEGRADE', `Поток не успевает — снижаю нагрузку: ${подпись} (до конца эфира, настройки не меняются) · кодировщик ${encoder.label}`, 'VRC-PWR-001');
  try {
    if (текущий.fps === профильКанала().fps && текущий.quality === профильКанала().quality && activeKind === 'queue' && activeProcess) {
      transitionQueue('seek', queue[queueIndex]?.live ? 0 : currentSourcePosition());
    } else restartRelaySession(профильКанала());
  } catch (error) { log(`Снижение качества: ${error.message}`); }
}

// Раз в 30 с во время эфира — состояние всего тракта в подробный журнал. По
// таким строкам видно, что деградировало первым: источник, кодировщик, релей,
// канал до сервера или сам компьютер (процессор, память).
let последнийСнимок = 0, прошлыеЯдра = null;
function загрузкаПроцессора() {
  const сейчас = cpus().map(ядро => ядро.times), было = прошлыеЯдра;
  прошлыеЯдра = сейчас;
  if (!было) return null;
  let занято = 0, всего = 0;
  сейчас.forEach((t, i) => {
    const b = было[i]; if (!b) return;
    const d = k => t[k] - b[k];
    const сумма = d('user') + d('nice') + d('sys') + d('idle') + d('irq');
    всего += сумма; занято += сумма - d('idle');
  });
  return всего ? Math.round(занято / всего * 100) : null;
}
function снимокЭфира(state) {
  if (!activeKind || Date.now() - последнийСнимок < 30000) return;
  последнийСнимок = Date.now();
  queueMicrotask(() => { ключевыхКадров = 0; });
  const p = sessionProfile(activeKind), цп = загрузкаПроцессора();
  logDetail(`[состояние] ${activeKind}${queuePaused ? ' (пауза)' : ''} · ${p.quality}/${p.fps} ${bitrateKbps(p)} кбит/с · ${encoder.label}`
    + ` · сегмент ${Number(state.segmentAge || 0).toFixed(1)} с, темп ${Number(state.realtimeRatio || 0).toFixed(2)}`
    + ` · продюсер молчит ${((Date.now() - последниеДанныеПродюсера) / 1000).toFixed(1)} с · ключевых кадров ${ключевыхКадров}${encoder.family === 'amf' ? ` (IDR AMD ${amfIdr ? 'включены' : 'не поддерживаются этим FFmpeg'})` : ''} · релей ${relayProcess ? `очередь ${relayProcess.stdin?.writableLength || 0} Б` : 'нет'}`
    + ` · вывод ${config.outputMode}${config.outputMode === 'remote' ? ` (сервер ${remoteChannelLive ? 'принимает' : 'не принимает'}, хвост ${remoteBacklogSec.toFixed(1)} с, бюджет ${remoteBudgetKbps || '—'}, канал ${remoteCapacityKbps || '—'} кбит/с)` : ''}`
    + `${config.outputMode === 'tunnel' ? ` (${tunnelProvider || 'ссылки нет'}, ${tunnelServes ? 'отдаёт' : 'не отдаёт'})` : ''}`
    + ` · процессор ${цп ?? '?'}% · память свободно ${(freemem() / 1024 ** 3).toFixed(1)} ГБ · программа ${Math.round(process.memoryUsage().rss / 1024 ** 2)} МБ`);
}

// Если сегменты перестали появляться совсем, никакое снижение качества уже не
// поможет: перезапускаем то, что сейчас в эфире, вместо бесконечной паузы у зрителя.
let последнийПерезапуск = 0;
// Когда продюсер в последний раз отдал данные: молчит он — встал кодировщик
// или источник; говорит, а сегментов нет — встал релей.
let последниеДанныеПродюсера = 0;
let зависанийПодряд = 0, последнееЗависание = 0;

function watchStalledStream(state) {
  if (!activeKind || queuePaused) return;
  // Пока идут пакеты заставки, свежесть HLS ничего не говорит о запуске
  // следующего источника. Проверяем его отдельно тем же таймером.
  const pending = activeKind === 'queue' && activeProcess;
  if (pending?.waitingSince) {
    if (!pending.startTimedOut && Date.now() - pending.waitingSince >= pending.startTimeoutMs) {
      pending.startTimedOut = true;
      logEvent('warn', 'эфир', 'AIR_STALL', 'Источник не выдал ни одного пакета с меткой времени за ' +
        pending.startTimeoutMs / 1000 + ' с. Останавливаю зависший запуск.', 'VRC-FFM-011');
      stopProducer(pending);
    }
    return;
  }
  // Первые секунды после старта продюсера в плейлисте ещё старые сегменты:
  // журнал друга — «встал 581,7 с» через секунду после старта эфира и
  // перемотка трека в начало.
  if (Date.now() - producerStartedAt < 8000) return;
  const возраст = Number(state.segmentAge) || 0;
  // Восемь секунд вместо двенадцати: столько зритель ещё готов ждать, а
  // ложных срабатываний на этом пороге в замерах не появилось — обычный
  // возраст куска держится около секунды даже на слабой машине.
  if (возраст < 8 || Date.now() - последнийПерезапуск < 45000) return;
  последнийПерезапуск = Date.now();
  const молчит = (Date.now() - последниеДанныеПродюсера) / 1000;
  logEvent('warn', 'эфир', 'AIR_STALL', `Поток встал (${возраст.toFixed(1)} с без новых кадров) — перезапускаю · продюсер ${activeProcess ? 'жив' : 'нет'}, молчит ${молчит.toFixed(1)} с`
    + ` · ${безВидеокарты ? 'без видеокарты' : 'декодирование на видеокарте'} · релей ${relayProcess ? `жив, очередь ${relayProcess.stdin?.writableLength || 0} Б` : 'нет'} · `
    + `пушеры ${[...rtspPushProcesses.keys()].join(', ') || 'нет'} · свой сервер ${remoteChannelLive ? 'принимает' : 'не принимает'} · кодировщик ${encoder.label} · ${activeKind}`, 'VRC-FFM-011');
  // Продюсер молчит раз за разом сразу после перезапуска на видеокарте — значит,
  // зависает её кодировщик (так было у друга с AMD: после каждого перезапуска
  // ни одного сегмента, и трек перезапускался по кругу каждые 45 с). До конца
  // эфира кодируем процессором; следующий эфир снова пробует видеокарту.
  зависанийПодряд = Date.now() - последнееЗависание < 150000 && молчит > 5 ? зависанийПодряд + 1 : (молчит > 5 ? 1 : 0);
  последнееЗависание = Date.now();
  if (encoder.hardware && зависанийПодряд >= 2) {
    зависанийПодряд = 0;
    logEvent('warn', 'ffmpeg', 'ENC_FALLBACK_CPU', `${encoder.label} перестаёт выдавать кадры раз за разом — до конца эфира декодирую и кодирую процессором`, 'VRC-GPU-001');
    encoder = CPU_ENCODER; безВидеокарты = true;
    try { restartRelaySession(профильКанала()); } catch (error) { log(`Переход на процессор: ${error.message}`); }
    return;
  }
  try {
    if (activeKind === 'screen') startScreen().catch(error => log(`Перезапуск захвата: ${error.message}`));
    // sourcePosition стоит на месте последней перемотки, само воспроизведение
    // его не двигает: фильм, зависший на 47-й минуте, откатывался в начало.
    else transitionQueue('seek', currentSourcePosition() + 0.1);
  } catch (error) { log(`Перезапуск потока: ${error.message}`); }
}

function startHlsHealthMonitor() {
  if (hlsHealthTimer) clearInterval(hlsHealthTimer);
  hlsHealthTimer = setInterval(inspectHlsHealth, 500);
  hlsHealthTimer.unref?.();
  // Пока канал не поднялся, спрашиваем часто: человек ждёт именно этого.
  // Пауза выбирается на каждом тике, а не один раз при запуске: раньше
  // channelLive был ложным в момент создания таймера, и опрос навсегда
  // оставался ежесекундным — в режиме «свой сервер» это 86 тысяч запросов
  // в сутки на чужую машину.
  // Пока канал поднимается — спрашиваем каждые полсекунды, чтобы «готово»
  // загоралось сразу, как сервер принял поток. Поднялся — раз в 5 секунд,
  // иначе это тысячи лишних запросов в сутки на чужую машину. Следующая
  // проверка планируется по итогу текущей: раньше таймер будил процесс каждые
  // 250 мс круглосуточно только затем, чтобы узнать, что ещё рано.
  const следующая = () => {
    if (shuttingDown) return;
    // В режиме «свой сервер» пауза выбирается по его каналу, а не по
    // локальному: иначе, пока VPS ещё не принял поток (или эфира нет вовсе),
    // опрос шёл дважды в секунду на чужую машину.
    const готово = config.outputMode === 'remote' ? remoteChannelLive || !relayProcess : channelLive;
    setTimeout(() => { watchChannel().catch(() => {}).finally(следующая); }, готово ? 5000 : 500).unref?.();
  };
  следующая();
}

function validWebUrl(value) {
  try { return ['http:', 'https:'].includes(new URL(value).protocol); }
  catch { return false; }
}

function attachProcessLogs(child, label) {
  child.stderr?.setEncoding('utf8');
  // Один сбой ffmpeg — это пачка строк-эхо. В журнал идут первые три разные,
  // остальное — одной строкой в конце. «[h264 @ 0000…]» срезаем: адрес у каждой
  // строки свой и мешал склеивать повторы.
  let pending = '', показано = 0, скрыто = 0;
  const были = new Set(), запущен = Date.now();
  child.stderr?.on('data', chunk => {
    pending += chunk;
    const lines = pending.split(/\r?\n/);
    pending = lines.pop() || '';
    for (const line of lines) {
      // «cannot be applied», «not found», «Unrecognized option» — ffmpeg так
      // говорит о несовместимых параметрах. Раньше эти строки отсекались, и в
      // журнале у друга была только «Error parsing options» без причины.
      if (!/error|failed|invalid|exception|denied|403|429|non-monoton|cannot be applied|not found|unrecognized/i.test(line)) continue;
      const text = line.trim().replace(/\[[^\]]*@ [0-9a-fx]+\]\s*/gi, '').replace(/\(\d+ > \d+\)/, '').slice(0, 260);
      if (были.has(text)) continue;
      // Серии Kodik начинаются с битого куска до первого ключевого кадра —
      // эти три строки на старте каждой серии ничего не значат.
      if (Date.now() - запущен < 3000 && /Invalid NAL unit size|Error splitting the input into NAL units|Decoding error: Invalid data|missing picture in access unit/i.test(text)) continue;
      были.add(text);
      // Раньше скрытые строки только считались, а надпись обещала их в файле.
      if (показано < 3) { показано++; logEvent('warn', компонентМетки(label), 'PROC_STDERR', `${label}: ${text}`, diagnoseFfmpeg(text)?.code || ''); }
      else { скрыто++; logger.write('debug', компонентМетки(label), 'PROC_STDERR', `${label}: ${text}`); }
    }
  });
  child.on('close', () => { if (скрыто) logger.write('info', компонентМетки(label), 'PROC_STDERR_MORE', `${label}: и ещё ${скрыто} похожих строк — полностью в vrcast-debug.log`); });
  child.on('error', error => logEvent('error', компонентМетки(label), 'PROC_SPAWN_ERROR', `${label}: ${error.message}`, diagnose(error.message)?.code || ''));
}
function компонентМетки(label) {
  return /^(System audio|Window|Track)/i.test(label) ? 'захват' : /RTSP push/i.test(label) ? 'доставка' : 'ffmpeg';
}

// Насколько тише играет захватываемое приложение на этом компьютере.
// Ниже 2% не опускаем: там уже нечего усиливать без слышимого шума.
function localAppLevel() {
  if (config.audioMode !== 'process') return 1;
  const level = Number(config.localAppVolume);
  return Number.isFinite(level) ? Math.max(0.02, Math.min(1, level)) : 1;
}

// Что программа снизила сама, чтобы вытянуть эфир. Живёт до остановки.
let degrade = null;

function streamProfile(kind = activeKind) {
  const качества = ['480p', '720p', '1080p'];
  const основа = kind === 'queue'
    ? { quality: качества.includes(config.mediaQuality) ? config.mediaQuality : '720p', fps: Number(config.mediaFps) === 60 ? 60 : 30 }
    : { quality: качества.includes(config.quality) ? config.quality : '720p', fps: Number(config.fps) === 60 ? 60 : 30 };
  let profile = degrade ? { ...основа, ...degrade } : основа;
  // Бесплатный HTTP-туннель — резервный путь, а не CDN. Ограничиваем его
  // профилем, который реально проходит через такие каналы без постоянного
  // переполнения и пятнадцатисекундного хвоста.
  // Быстрый канал (замер от ~11,6 Мбит/с: Cloudflare с выбранной картой даёт
  // 25–39, Serveo ~10) держит и 1080p/60 — там ограничение только мешает.
  if (config.outputMode === 'tunnel' && tunnelBudgetKbps < 4500) {
    if (profile.quality === '1080p') profile = { ...profile, quality: '720p' };
    if (profile.fps > 30) profile = { ...profile, fps: 30 };
    // Узкий канал: 720p на битрейте меньше 1,5 Мбит/с рассыпается на блоки,
    // 480p на том же битрейте выглядит чище.
    if (tunnelBudgetKbps && tunnelBudgetKbps < 1500) profile = { ...profile, quality: '480p' };
  }
  // Свой сервер с узким каналом: разрешение под битрейт. Меняется только при
  // новом сеансе (старт эфира) — посреди эфира смена разрешения рвёт плеер.
  if (config.outputMode === 'remote' && !(Number(config.videoBitrate) > 0)) {
    const бюджет = remoteBudgetKbps || стартовыйБюджет();
    if (бюджет && бюджет < 3600 && profile.quality === '1080p') profile = { ...profile, quality: '720p' };
    if (бюджет && бюджет < 2400 && profile.fps > 30) profile = { ...profile, fps: 30 };
    if (бюджет && бюджет < 1200) profile = { ...profile, quality: '480p' };
  }
  return { ...profile, encoderMode: config.encoderMode || 'auto', bitrateKbps: configuredBitrateKbps(profile) };
}

// Формат канала один на всё время работы программы: заставку смотрят заранее
// (ссылку вставляют в VRChat до эфира), и перезапуск канала в другом разрешении
// при старте эфира оставлял уже подключённого зрителя с мёртвым потоком —
// замер 14.10.2026: 0 кадров после старта захвата 1080p на заставке 720p, в
// VRChat зелёная или замершая картинка. Поэтому канал всегда идёт в большем из
// качеств «Экран» и «Видео» (и с большей частотой кадров), а источник
// подгоняется под него.
function профильКанала() {
  const видео = streamProfile('queue'), экран = streamProfile('screen');
  const выше = profileHeight(экран) > profileHeight(видео) ? экран : видео;
  const профиль = { ...выше, fps: Math.max(видео.fps, экран.fps) };
  return { ...профиль, bitrateKbps: configuredBitrateKbps(профиль) };
}

// Один сеанс релея = один формат кадра. Любая смена разрешения/fps/SAR/каналов
// внутри живого TS заставляет декодер AVPro переинициализироваться — плеер в
// VRChat ломается до resync. Пока релей жив, все производители обязаны выдавать
// его формат; желаемый профиль применяется только при перезапуске релея.
function sessionProfile(kind = activeKind) {
  return relayProcess && relayProfile ? { ...relayProfile } : streamProfile(kind);
}

// Кадровая частота — такая же часть формата сессии, как и разрешение: пока
// сравнивалось одно разрешение, переключатель 30/60 в живом эфире не делал
// ничего, потому что продюсер получал прежний профиль релея.
function sameProfile(left, right) {
  return Boolean(left && right) && left.quality === right.quality && left.fps === right.fps
    && left.encoderMode === right.encoderMode;
}

// Осознанная смена качества: релей перезапускается, но relayStartedAt сохраняется,
// чтобы таймстемпы продолжились и плеер пережил стык без resync.
function restartRelaySession(profile) {
  // Источник обязан перезапуститься вместе с сессией. Его вывод запайплен в
  // stdin убиваемого релея: после смены сессии он писал в никуда, а его
  // обработчик data продолжал лить пакеты в RTSP-пушеров одновременно с
  // заставкой — два муксера в один поток, у зрителя каша. Автопонижение
  // качества, которое должно было спасать эфир, ломало его гарантированно.
  const вид = activeKind;
  const позиция = вид === 'queue' ? currentSourcePosition() : 0;
  stopStandby();
  // Пушеры тут не гасятся: startRelay сам решит, нужен ли им перезапуск
  // (только при смене разрешения). Кормит их любой продюсер через pipeToRelay,
  // так что заставка, поднятая ниже, подхватывает их без паузы.
  const relay = relayProcess;
  // В первые секунды нового релея файл m3u8 ещё не создан. Предыдущие
  // сегменты остаются доступны 16 с. Не продлеваем срок при повторном сбое.
  if (relay && hlsHealth.latest && Date.now() - hlsHealth.updatedAt < 2000) {
    previousPlaylist = { path: livePlaylist, until: Date.now() + 3000 };
  }
  relayProcess = null;
  stopProducer(activeProcess);
  activeProcess = null;
  relay?.kill('SIGTERM');
  startRelay(profile);
  startStandby(profile);
  if (вид === 'screen') startScreen().catch(error => log(`Перезапуск захвата: ${error.message}`));
  else if (вид === 'queue' && currentId) transitionQueue('seek', позиция);
}

// Пересборка канала с полным сбросом часов потока: живой край снова привязан к
// «сейчас», накопленная задержка возвращается к нулю. В отличие от
// restartRelaySession, здесь relayStartedAt и lastRelayPts обнуляются — ценой
// одного resync у плеера, но зато задержка не растёт бесконечно.
// keepPushers — для подъёма после падения релея: пушеров кормят продюсеры, а
// не релей, они пережили его смерть, и глушить их — значит зря оборвать всех
// зрителей. Скачок часов назад ffmpeg пушера сглаживает сам (разрыв меток в
// MPEG-TS). Осознанная пересборка по-прежнему пересоздаёт их — это и есть resync.
function reanchorRelay(keepPushers = false) {
  const вид = activeKind;
  const позиция = вид === 'queue' ? currentSourcePosition() : 0;
  const profile = профильКанала();
  stopStandby();
  if (!keepPushers) stopRtspPush();
  const relay = relayProcess;
  relayProcess = null;
  stopProducer(activeProcess);
  activeProcess = null;
  relay?.kill('SIGTERM');
  cleanHls();
  lastRelayPts = 0;
  relayStartedAt = Date.now();
  startRelay(profile);
  startStandby(profile);
  if (вид === 'screen') startScreen().catch(error => log(`Пересборка канала: ${error.message}`));
  else if (вид === 'queue' && currentId) transitionQueue('seek', позиция);
}

// Битрейт задаёт человек, а «авто» подбирается по качеству. Через интернет
// (свой сервер или туннель) поток ужимается: домашний канал отдачи редко тянет
// больше 6 Мбит/с, а на переполнении канала появляются те самые фризы.
function autoBitrateKbps(profile) {
  if (profile.quality === '1080p') return profile.fps === 60 ? 8000 : 5500;
  if (profile.quality === '480p') return profile.fps === 60 ? 2200 : 1500;
  return profile.fps === 60 ? 4800 : 3200;
}

function configuredBitrateKbps(profile) {
  const выбран = Number(config.videoBitrate) || 0;
  let rate = выбран > 0 ? выбран : autoBitrateKbps(profile);
  if (config.outputMode === 'tunnel') return Math.min(rate, tunnelBudgetKbps || 2200);
  // Свой сервер: 4,5 Мбит/с для старта — отдача с ПК через VPN у пользователя
  // 5–7 Мбит/с, и 6 Мбит/с забивали канал. Если и этого много, remoteGate снизит сам.
  if (config.outputMode === 'remote' && !выбран) rate = Math.min(rate, 4500);
  return Math.max(600, Math.min(20000, Math.round(rate)));
}

function bitrateKbps(profile) {
  // Битрейт — настройка кодировщика, а не канала: релей копирует поток как
  // есть. Раньше здесь брался битрейт, с которым запустился релей, и смена в
  // меню не давала разницы до перезапуска эфира.
  const base = configuredBitrateKbps(profile);
  // Свой сервер не тянул — битрейт снижен под реальный канал (см. remoteGate).
  if (Number(config.videoBitrate) > 0) return base;
  const бюджет = config.outputMode === 'remote' ? remoteBudgetKbps || стартовыйБюджет() : 0;
  return бюджет ? Math.min(base, бюджет) : base;
}

// Ступень 480p нужна слабым машинам без аппаратного кодировщика: лучше
// показывать ровное видео поменьше, чем рваное побольше.
function profileHeight(profile) {
  if (profile.quality === '1080p') return 1080;
  if (profile.quality === '480p') return 480;
  return 720;
}

function bitrate(profile) {
  return `${bitrateKbps(profile)}k`;
}

// Релей только копирует H.264. Сравниваем с параметрами работающего
// кодировщика, даже если настройки уже были сохранены другим запросом.
let bitrateTimer = null;
function scheduleBitrateUpdate() {
  clearTimeout(bitrateTimer);
  if (!activeProcess || queuePaused || stopping || shuttingDown) return;
  const generation = playGeneration;
  bitrateTimer = setTimeout(() => {
    bitrateTimer = null;
    if (generation !== playGeneration || !activeProcess || queuePaused || stopping || shuttingDown) return;
    const target = bitrateKbps(sessionProfile());
    if (activeProcess.videoKbps === target) return;
    log(`Битрейт эфира: ${activeProcess.videoKbps} → ${target} кбит/с`);
    if (activeKind === 'queue') transitionQueue('seek', queue[queueIndex]?.live ? 0 : currentSourcePosition());
    else if (activeKind === 'screen' && !screenStarting) startScreen().catch(error => log(`Смена битрейта: ${error.message}`));
  }, 150);
}

// Сколько потоков отдаём libx264: половину ядер, но не меньше двух и не
// больше восьми (дальше выигрыша у zerolatency почти нет). Остальное — игре.
const X264_THREADS = Math.max(2, Math.min(8, Math.floor((availableParallelism?.() || 4) / 2)));

function producerEncodeArgs(profile = streamProfile(), still = false) {
  return buildProducerEncodeArgs({ family: encoder.family, profile, rate: bitrate(profile), remote: config.outputMode === 'remote' || config.outputMode === 'tunnel',
    amfIdr, lightMode, still, threads: X264_THREADS });
}

function relayOutputArgs(profile) {
  // Короткая история сегментов (~15с на диске): плеер, отставший сильнее,
  // получает 404 и сам возвращается к живому краю — задержка не может
  // накапливаться бесконечно, как раньше при минутной истории.
  // max_interleave_delta: без него при коротком провале звука на стыке муксер
  // придерживал видео до 10 с (значение по умолчанию), ожидая пару для чередования.
  return ['-c', 'copy', '-max_interleave_delta', '500000', '-flush_packets', '1', '-f', 'hls', '-hls_time', '1', '-hls_list_size', '12', '-hls_delete_threshold', '3',
    '-hls_start_number_source', 'epoch_us', '-hls_flags', 'delete_segments+omit_endlist+program_date_time+independent_segments+temp_file',
    '-hls_segment_filename', join(HLS_DIR, 'segment-%08d.ts'), livePlaylist];
}

function streamTimestamp() {
  return relayStartedAt ? Math.max(0, (Date.now() - relayStartedAt) / 1000 + 0.12) : 0;
}

// Каждый новый производитель обязан начинаться позже, чем успел досчитать
// предыдущий. Иначе на стыке (заглушка → трек, трек → трек) таймстемпы уходят
// назад: ffmpeg ругается Non-monotonic DTS и правит их, а плеер получает рывок.
function nextProducerTimestamp() {
  const base = streamTimestamp();
  // Точка стыка = настенные часы. lastRelayPts — только нижняя граница
  // монотонности (нельзя начать ЗА уже отданными кадрами, иначе AVPro ловит
  // non-monotonic DTS и рвётся). Запас — один кадр, минимально возможный.
  // Раньше здесь была ещё проекция previousNow и запас 0,04с: её «излишек»
  // копился на КАЖДОМ стыке (loop, смена трека), и за час живой край убегал
  // от настенных часов на те самые десятки секунд задержки. Теперь стык
  // добавляет ровно один кадр, а накопление добивает коррекция дрейфа.
  const frame = 1 / (sessionProfile().fps || 30);
  return Math.max(base, lastRelayPts + frame);
}

// Время последнего кадра, ушедшего в эфир. Сначала читалось из PCR — служебных
// часов потока, но они отстают от самих кадров примерно на треть секунды, и
// следующий ролик начинался ЗА уже показанным: в VRChat это выглядело как
// возврат старых кадров. Теперь берём метку самого кадра (PTS) из заголовка PES.
let lastRelayPts = 0;

// Каждый FFmpeg начинает нумерацию TS заново. Считаем только отданные
// пакеты после очереди на стыке, отдельно для каждого PID, включая PAT/PMT.
const relayContinuity = new Uint8Array(8192);
function trackRelayClock(chunk) {
  for (let offset = 0; offset + 188 <= chunk.length; offset += 188) {
    if (chunk[offset] !== 0x47) continue;                     // не начало пакета
    const pid = ((chunk[offset + 1] & 31) << 8) | chunk[offset + 2];
    const header = chunk[offset + 3];
    if (pid !== 0x1fff) {
      if (header & 0x10) relayContinuity[pid] = (relayContinuity[pid] + 1) & 15;
      chunk[offset + 3] = (header & 0xf0) | relayContinuity[pid];
    }
    if ((chunk[offset + 1] & 0x40) === 0) continue;           // не начало PES
    const adaptation = (chunk[offset + 3] & 0x30) >> 4;
    if (adaptation === 0 || adaptation === 2) continue;       // полезной нагрузки нет
    let payload = offset + 4;
    if (adaptation === 3) payload += 1 + chunk[offset + 4];   // пропускаем поле адаптации
    if (payload + 14 > offset + 188) continue;
    if (chunk[payload] !== 0 || chunk[payload + 1] !== 0 || chunk[payload + 2] !== 1) continue;
    if ((chunk[payload + 7] & 0x80) === 0) continue;          // метки времени нет
    const b = payload + 9;
    const pts = (chunk[b] & 0x0e) * 536870912
      + chunk[b + 1] * 4194304 + (chunk[b + 2] & 0xfe) * 16384
      + chunk[b + 3] * 128 + ((chunk[b + 4] & 0xfe) >> 1);
    const seconds = unwrapPts(pts, lastRelayPts * 90000) / 90000;
    // Скачок больше часа — чужая метка, её не берём.
    if (seconds > lastRelayPts && seconds - lastRelayPts < 3600) lastRelayPts = seconds;
  }
}

function markProducerTimestamp(timestamp) {
  return timestamp;
}

// Продюсер убираем мгновенно: сначала unpipe (релей не получит хвост), потом
// kill. Оборванный TS-пакет демуксер релея отбрасывает сам (+discardcorrupt),
// а мягкое завершение через «q» создавало наложение двух писателей в релей.
function stopProducer(child) {
  if (!child) return;
  if (activeFilterControl?.child === child) activeFilterControl = null;
  // Хвост уходящего процесса не должен попасть в эфир после того, как начал
  // писать следующий: его пакеты со старым временем отматывали плеер назад.
  // Поэтому сначала полностью отцепляем вывод, и только потом гасим процесс.
  child.stdout?.unpipe();
  child.stdout?.removeAllListeners('data');
  child.stdout?.resume();
  try { child.kill('SIGTERM'); } catch {}
}

// Тег #EXT-X-DISCONTINUITY при смене трека не вставляем: таймстемпы у всех
// производителей непрерывны (offset от wall-clock, релей сглаживает стыки
// через dts_delta_threshold), муксер релея один, PID'ы и счётчики не рвутся.
// AVPro в VRChat на live-разрывах ломался и требовал resync — без тега смена
// источника проходит как обычный IDR-кадр, по аналогии с ТВ-вещанием.

function mpegTsOutputArgs(profile = sessionProfile(), { still = false, copyVideo = false } = {}) {
  const timestamp = markProducerTimestamp(nextProducerTimestamp());
  return [...(copyVideo ? ['-c:v', 'copy'] : producerEncodeArgs(profile, still)), '-c:a', 'aac', '-b:a', '128k', '-ar', '48000', '-ac', '2',
    '-output_ts_offset', timestamp.toFixed(3), '-mpegts_flags', 'resend_headers', '-muxdelay', '0', '-muxpreload', '0',
    '-flush_packets', '1', '-f', 'mpegts', 'pipe:1'];
}

function observeAudio(stream) {
  stream.on('data', chunk => {
    for (let offset = 0; offset + 1 < chunk.length; offset += 32) {
      const sample = chunk.readInt16LE(offset) / 32768;
      audioSquares += sample * sample; audioSamples++;
    }
    if (audioSamples >= 6000) {
      audioLevelDb = Math.max(-96, 20 * Math.log10(Math.sqrt(audioSquares / audioSamples) || 0.000015));
      audioSquares = 0; audioSamples = 0;
    }
  });
}

// Хелпер звука завершаем закрытием stdin: только так он успевает вернуть
// приложению прежнюю громкость. Убийство — страховка, если не отреагировал.
// Помощника захвата окна сначала просим выйти сам (закрываем ввод) и только
// потом добиваем: убитый на месте, он не успевает закрыть сессию захвата,
// и жёлтая рамка остаётся висеть на чужом окне.
function stopWindowHelper(child) {
  if (!child) return;
  try { child.stdin?.end(); } catch {}
  const добить = setTimeout(() => { try { child.kill('SIGTERM'); } catch {} }, 400);
  добить.unref?.();
  child.once('close', () => clearTimeout(добить));
}

function stopAudioHelper(child) {
  if (!child) return;
  try { child.stdin?.end(); } catch {}
  const timer = setTimeout(() => { try { child.kill('SIGTERM'); } catch {} }, 900);
  // Возвращаем звук уведённым приложениям всегда, а не только когда помощника
  // пришлось убить: иначе увод, совпавший с закрытием, оставлял Spotify
  // беззвучным. Но не поверх нового помощника — тот уже увёл звук заново.
  child.once('close', () => { clearTimeout(timer); if (!shuttingDown && (!activeAuxProcess || activeAuxProcess === child)) restoreRoutedApps(); });
}

// «Не слышать у себя» уводит звук приложения на беззвучный выход, и Windows
// запоминает это для exe. Помощник возвращает всё сам при штатной остановке;
// если его пришлось убить (или программа упала), возвращаем по его списку.
function restoreRoutedApps() {
  const helper = helperPath('VRCast.AudioCapture.exe');
  if (!existsSync(helper) || !existsSync(join(DATA_DIR, 'routed-apps.txt'))) return;
  inBackground(spawn(helper, ['--unroute-pending'], { windowsHide: true, stdio: 'ignore' })).on('error', () => {});
}

function stopWindowWatch() {
  stopWindowWatcher();
  if (windowWatchTimer) clearInterval(windowWatchTimer);
  windowWatchTimer = null; windowCaptureState = null;
}

// Свёрнуто окно или закрыто — сообщает сам захватчик: он держит окно и знает
// об этом первым. Раньше об этом спрашивал отдельный процесс каждые три
// секунды, притом что помощник уже работал рядом.
// Пока окно свёрнуто, захвата нет — и о его возвращении сообщить некому.
// На это время запускаем тот же помощник в режиме наблюдения: он ничего не
// снимает и только сообщает, когда окно вернулось или закрылось.
let windowWatcher = null;

function stopWindowWatcher() {
  if (!windowWatcher) return;
  try { windowWatcher.kill('SIGTERM'); } catch {}
  windowWatcher = null;
}

function startWindowWatcher(handle) {
  stopWindowWatcher();
  if (IS_LINUX) {
    // Помощника нет: раз в две секунды сверяем окно со списком X11.
    const poll = async () => {
      const окно = (await listWindows().catch(() => [])).find(item => item.handle === String(handle));
      applyWindowState(!окно ? 'gone' : окно.minimized ? 'minimized' : 'visible');
    };
    const timer = setInterval(poll, 2000);
    timer.unref?.();
    windowWatcher = { kill: () => clearInterval(timer) };
    return;
  }
  const helper = helperPath('VRCast.WindowCapture.exe');
  if (!existsSync(helper)) return;
  const child = onAir(spawn(helper, ['--watch', '--hwnd', String(handle)], { windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] }));
  windowWatcher = child;
  child.stderr.setEncoding('utf8');
  let остаток = '';
  child.stderr.on('data', chunk => {
    остаток = (остаток + chunk).slice(-400);
    const строки = остаток.split(String.fromCharCode(10));
    остаток = строки.pop() || '';
    for (const строка of строки) {
      const метка = строка.match(/^state=(\w+)$/);
      if (метка) applyWindowState(метка[1]);
    }
  });
  child.on('close', () => { if (windowWatcher === child) windowWatcher = null; });
}

function applyWindowState(state) {
  if (activeKind !== 'screen' || config.captureMode !== 'window') return;
  const следующее = state === 'gone' ? 'missing' : state;
  окноПоНаблюдателю = { state: следующее, at: Date.now() };
  if (!windowCaptureState) { windowCaptureState = следующее; return; }
  // Выдержка 0,7 с: при разворачивании окно пару кадров «мигает» между
  // состояниями, и каждый такой миг раньше перезапускал захват — 8 раз за
  // секунду, резкий пролаг у зрителей.
  clearTimeout(окноТаймер);
  окноТаймер = setTimeout(() => {
    if (activeKind !== 'screen' || config.captureMode !== 'window' || окноПоНаблюдателю.state === windowCaptureState) return;
    windowCaptureState = окноПоНаблюдателю.state;
    log(windowCaptureState === 'visible' ? 'Окно снова на экране — захват продолжен' : 'Окно свернуто — показывается заглушка');
    startScreen().catch(error => log(`Наблюдение за окном: ${error.message}`));
  }, 700);
}
let окноТаймер = null;
let окноПоНаблюдателю = { state: '', at: 0 };

function runScreenProcess(args, audioHelperArgs = null, windowHelperArgs = null) {
  stopLivePreview();
  stopping = false;
  activeKind = 'screen';
  log(`Захват экрана · ${encoder.label} · ${config.quality}/${config.fps} FPS`);
  if (!standbyProcess?.cachedStandby) stopStandby();
  const stdio = ['ignore', 'pipe', 'pipe', audioHelperArgs ? 'pipe' : 'ignore', windowHelperArgs ? 'pipe' : 'ignore'];
  const child = onAirProducer(spawn('ffmpeg', args, { windowsHide: true, stdio }));
  child.videoKbps = Number.parseInt(args[args.indexOf('-b:v') + 1], 10);
  let aux = null;
  let windowCapture = null;
  activeProcess = child;
  pipeToRelay(child);
  if (audioHelperArgs) {
    const helper = helperPath('VRCast.AudioCapture.exe');
    if (!existsSync(helper)) {
      child.kill('SIGTERM'); activeProcess = null; activeKind = null;
      startStandby(sessionProfile('screen'));
      throw new Error('Компонент системного звука не найден.');
    }
    child.stdio[3].on('error', () => {});
    if (keepAudioHelper && activeAuxProcess) {
      // Тот же помощник, новый кодировщик: просто перецепляем вывод.
      aux = activeAuxProcess;
      aux.stdout.pipe(child.stdio[3]);
    } else {
      aux = onAir(spawn(helper, audioHelperArgs, { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] }));
      aux.stdin.on('error', () => {});
      activeAuxProcess = aux;
      activeAudioStartedAt = Date.now();
      aux.stdout.on('error', () => {});
      observeAudio(aux.stdout);
      aux.stdout.pipe(child.stdio[3]);
      attachProcessLogs(aux, 'System audio');
      aux.on('close', code => {
        // Эфир без звука хуже короткого перезапуска: если хелпер умер, а видео
        // ещё идёт — перезапускаем захват целиком один раз.
        if (activeAuxProcess !== aux || stopping || !activeProcess || !code) return;
        activeAuxProcess = null; audioHelperKey = '';
        if (!захватМожноПерезапустить(code)) return;
        log(`Компонент звука неожиданно остановился (код ${code}) — перезапускаю захват`);
        startScreen().catch(error => log(`Перезапуск захвата: ${error.message}`));
      });
    }
    audioHelperKey = audioHelperSignature();
    helperOwner.set(aux, child);
  }
  if (windowHelperArgs) {
    const helper = helperPath('VRCast.WindowCapture.exe');
    if (!existsSync(helper)) {
      child.kill('SIGTERM'); aux?.kill('SIGTERM'); activeProcess = null; activeAuxProcess = null; activeKind = null;
      // Без этого ссылка отдавала замороженный кадр: заставку сняли, новый
      // источник не поднялся, и никакой сторож это уже не чинил.
      startStandby(sessionProfile('screen'));
      throw new Error('Компонент изолированного захвата окна не найден.');
    }
    // Ввод открываем каналом: закрыть его — вежливый способ попросить помощника
    // выйти. Тогда он сам закрывает сессию захвата, и Windows снимает жёлтую
    // рамку вокруг окна сразу, а не спустя минуту после выхода из программы.
    child.stdio[4].on('error', () => {});
    if (keepWindowHelper && activeWindowProcess) {
      windowCapture = activeWindowProcess;
      windowCapture.stdout.pipe(child.stdio[4]);
    } else {
      windowCapture = onAir(spawn(helper, windowHelperArgs, { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] }));
      windowCapture.stdin.on('error', () => {});
      activeWindowProcess = windowCapture;
      windowCapture.stdout.on('error', () => {});
      windowCapture.stdout.pipe(child.stdio[4]);
      windowCapture.stderr.setEncoding('utf8');
      let остатокСостояния = '';
      windowCapture.stderr.on('data', chunk => {
        остатокСостояния = (остатокСостояния + chunk).slice(-400);
        const строки = остатокСостояния.split(String.fromCharCode(10));
        остатокСостояния = строки.pop() || '';
        for (const строка of строки) {
          const метка = строка.match(/^state=(\w+)$/);
          if (метка) applyWindowState(метка[1]);
          else if (строка.trim()) logDetail(`Window capture: ${строка.trim()}`);
        }
      });
      windowCapture.on('close', code => {
        // Смерть захватчика раньше проходила молча: эфир превращался в
        // заставку, и никто этого не замечал. У звукового помощника такой
        // перезапуск есть — теперь он есть и здесь.
        if (activeWindowProcess !== windowCapture || stopping || shuttingDown || !activeProcess || !code) return;
        activeWindowProcess = null; windowHelperKey = '';
        if (!захватМожноПерезапустить(code)) return;
        log(`Захват окна неожиданно остановился (код ${code}) — перезапускаю`);
        startScreen().catch(error => log(`Перезапуск захвата: ${error.message}`));
      });
    }
    windowHelperKey = [config.captureWindowHandle, windowHelperArgs[3], windowHelperArgs[5], windowHelperArgs[7]].join('|');
    helperOwner.set(windowCapture, child);
  }
  attachProcessLogs(child, 'FFmpeg');
  child.on('close', code => {
    // Помощников гасим только если это конец захвата, а не пересборка
    // кодировщика: при пересборке их вывод сейчас перецепят на новый ffmpeg.
    // Флагов keep* мало: там, где запуск не ждёт PowerShell (весь экран,
    // область, окно из свежего списка), новый ffmpeg успевает стартовать и
    // флаги сбрасываются раньше, чем приходит close старого, — и он убивал
    // помощника, уже перецепленного на новый. Эфир оставался без звука (или
    // без картинки окна) до следующего запуска. Гасим только своих.
    if (!keepAudioHelper && aux && activeAuxProcess === aux && helperOwner.get(aux) === child) { stopAudioHelper(aux); activeAuxProcess = null; audioHelperKey = ''; }
    if (!keepWindowHelper && windowCapture && activeWindowProcess === windowCapture && helperOwner.get(windowCapture) === child) { stopWindowHelper(windowCapture); activeWindowProcess = null; windowHelperKey = ''; }
    const wasCurrent = activeProcess === child;
    if (wasCurrent) activeProcess = null;
    if (wasCurrent && code) recoverEncoder(child);
    if (!stopping && code) log(`Захват остановился с кодом ${code}`);
    if (wasCurrent && relayProcess) startStandby(sessionProfile('screen'));
    if (wasCurrent && !relayProcess) activeKind = null;
    // Захват умер сам (сбой драйвера, устройства, ffmpeg), а не по «Стоп» или
    // смене источника — те сначала снимают activeProcess. Раньше эфир молча
    // оставался на заставке, а интерфейс показывал, что захват идёт.
    if (wasCurrent && !stopping && !shuttingDown && code !== 0 && activeKind === 'screen') перезапуститьЗахват(code);
  });
}

// Самовосстановление захвата: не больше трёх попыток в минуту, с паузой,
// растущей от попытки к попытке. Поколение сверяем при срабатывании таймера:
// «Стоп» или переключение за это время отменяют перезапуск.
let перезапускиЗахвата = [];
// Один предел на все причины перезапуска захвата (сам ffmpeg, помощник звука,
// помощник окна): не больше трёх в минуту. Раньше помощники перезапускали
// захват без счёта, и падающий в цикле звук крутил его бесконечно.
function захватМожноПерезапустить(code) {
  const сейчас = Date.now();
  перезапускиЗахвата = перезапускиЗахвата.filter(время => сейчас - время < 60000);
  if (перезапускиЗахвата.length >= 3) {
    log(`Захват экрана падает снова и снова (код ${code}) — остановлен. Ссылка работает, показывается заставка; запустите захват заново.`);
    stopActive();
    return false;
  }
  перезапускиЗахвата.push(сейчас);
  return true;
}

function перезапуститьЗахват(code) {
  if (!захватМожноПерезапустить(code)) return;
  const поколение = playGeneration;
  log(`Захват экрана неожиданно остановился (код ${code}) — перезапускаю`);
  setTimeout(() => {
    if (поколение !== playGeneration || stopping || shuttingDown || activeKind !== 'screen' || activeProcess || screenStarting) return;
    startScreen().catch(error => log(`Перезапуск захвата: ${error.message}`));
  }, 1000 * перезапускиЗахвата.length);
}

// Помощники звука и захвата окна переживают смену настроек кодировщика.
// Раньше любая правка битрейта гасила весь захват целиком: помощник звука
// перезапускался, звук пропадал на полсекунды, а громкость приложения в
// микшере Windows выставлялась заново. Если настройки самих помощников не
// изменились, их вывод просто перецепляется на новый ffmpeg.
let audioHelperKey = '';
// Какому ffmpeg сейчас отдаёт поток каждый помощник.
const helperOwner = new WeakMap();
let windowHelperKey = '';
let keepAudioHelper = false;
let keepWindowHelper = false;

function audioHelperSignature() {
  if (!['system', 'output', 'process', 'none'].includes(config.audioMode)) return '';
  return [config.audioMode, config.audioOutputId, config.audioProcessId, config.muteDevice || ''].join('|');
}

function audioHelperArguments() {
  if (IS_LINUX || config.audioMode === 'device') return null;
  // Тишина через помощника нужна, чтобы потом на лету включить звук. Нет
  // помощника — обходимся тишиной из FFmpeg (anullsrc), эфир всё равно пойдёт.
  if (config.audioMode === 'none') return existsSync(helperPath('VRCast.AudioCapture.exe')) ? ['--silence'] : null;
  if (!['system', 'output', 'process'].includes(config.audioMode)) return ['--silence'];
  const args = config.audioMode === 'output' && config.audioOutputId ? ['--device-id', config.audioOutputId]
    : config.audioMode === 'process' && /^\d+$/.test(String(config.audioProcessId)) ? ['--pid', String(config.audioProcessId)] : [];
  args.push('--stream-gain', Math.max(0, Math.min(6, Number(config.captureVolume) || 0)).toFixed(3));
  if (config.audioMode === 'process') args.push('--local-volume', localAppLevel().toFixed(3));
  if (config.audioMode === 'process' && config.muteLocalApp) args.push('--local-mute');
  if (config.audioMode === 'process' && config.muteDevice) args.push('--route-device', String(config.muteDevice));
  return args;
}

function updateAudioHelperControls() {
  if (!activeAuxProcess?.stdin?.writable) return false;
  try {
    activeAuxProcess.stdin.write(`stream-gain ${Math.max(0, Math.min(6, Number(config.captureVolume) || 0)).toFixed(3)}\n`);
    if (config.audioMode === 'process') {
      activeAuxProcess.stdin.write(`local-volume ${localAppLevel().toFixed(3)}\n`);
      activeAuxProcess.stdin.write(`local-mute ${config.muteLocalApp ? '1' : '0'}\n`);
    }
    return true;
  } catch { return false; }
}

async function replaceAudioHelperLive() {
  if (activeKind !== 'screen' || !activeProcess?.stdio?.[3]?.writable) return false;
  const args = audioHelperArguments();
  // Микрофон идёт через DirectShow прямо в ffmpeg. Его нельзя заменить внутри
  // открытого input без пересоздания producer; остальные режимы используют
  // единый PCM pipe и меняются бесшовно.
  if (!args) return false;
  if (config.audioMode === 'process' && !/^\d+$/.test(String(config.audioProcessId)))
    throw new Error('Для звука приложения выберите окно с работающим процессом.');
  const helper = helperPath('VRCast.AudioCapture.exe');
  if (!existsSync(helper)) throw new Error('Компонент системного звука не найден.');
  const owner = activeProcess, previous = activeAuxProcess, signature = audioHelperSignature();
  const next = onAir(spawn(helper, args, { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] }));
  next.stdin.on('error', () => {}); next.stdout.on('error', () => {});
  // Сохраняем прежний звук до прихода первых сэмплов. За время открытия
  // устройства эфир мог остановиться или сменить источник.
  const ready = await new Promise(resolve => {
    const finish = ok => {
      clearTimeout(timer);
      next.stdout.off('readable', readable);
      next.off('error', abort); next.off('close', abort); owner.off('close', abort);
      resolve(ok);
    };
    const readable = () => finish(next.stdout.readableLength > 0);
    const abort = () => finish(false);
    const timer = setTimeout(abort, 2500);
    next.stdout.once('readable', readable);
    next.once('error', abort); next.once('close', abort); owner.once('close', abort);
  });
  if (owner !== activeProcess || activeKind !== 'screen' || previous !== activeAuxProcess
    || signature !== audioHelperSignature() || !owner.stdio[3].writable || stopping || shuttingDown) {
    stopAudioHelper(next);
    return true;
  }
  if (!ready || next.exitCode !== null) { stopAudioHelper(next); throw new Error('Новый источник звука не запустился.'); }
  previous?.stdout?.unpipe(owner.stdio[3]);
  observeAudio(next.stdout);
  next.stdout.pipe(owner.stdio[3], { end: false });
  activeAuxProcess = next; activeAudioStartedAt = Date.now(); audioHelperKey = audioHelperSignature();
  helperOwner.set(next, activeProcess);
  attachProcessLogs(next, 'System audio');
  next.on('close', code => {
    if (activeAuxProcess !== next || stopping || !activeProcess || !code) return;
    activeAuxProcess = null; audioHelperKey = '';
    if (!захватМожноПерезапустить(code)) return;
    log(`Компонент звука неожиданно остановился (код ${code}) — перезапускаю захват`);
    startScreen().catch(error => log(`Перезапуск захвата: ${error.message}`));
  });
  stopAudioHelper(previous);
  log('Источник звука переключён без остановки видео');
  return true;
}

function windowHelperSignature(profile) {
  if (config.captureMode !== 'window') return '';
  const height = profileHeight(profile);
  return [config.captureWindowHandle, Math.round(height * 16 / 9 / 2) * 2, height, profile.fps].join('|');
}

let screenStarting = false;
async function startScreen() {
  // Проверки настроек — ДО остановки текущего эфира. Раньше они шли после
  // stopActive, и неудачная попытка переключиться с плейлиста на захват
  // (окно не выбрано) просто гасила работающий эфир у всех зрителей.
  if (config.captureMode === 'window' && !/^\d+$/.test(String(config.captureWindowHandle))) throw new Error('Выберите окно для захвата.');
  // Звук окна без процесса: раньше эта проверка стояла после добавления
  // --local-volume и не срабатывала никогда — помощник уходил без --pid, то есть
  // в режим ВСЕГО системного звука, и в эфир попадало всё (Discord, уведомления).
  if (config.audioMode === 'process' && !/^\d+$/.test(String(config.audioProcessId))) throw new Error('Для звука приложения выберите окно с работающим процессом.');
  if (NO_GPU) throw Object.assign(new Error('Захват экрана отключён в режиме VRCAST_NO_GPU.'), { status: 409 });
  if (screenStarting) throw new Error('Захват уже запускается.');
  screenStarting = true;
  try { await startScreenInner(); }
  catch (ошибка) {
    // Сорвались на полпути — оставленные помощники никому не нужны, иначе
    // подсветка захваченного окна так и висит, а звук приложения остаётся тише.
    if (keepAudioHelper || keepWindowHelper) {
      keepAudioHelper = false; keepWindowHelper = false;
      stopAudioHelper(activeAuxProcess); stopWindowHelper(activeWindowProcess);
      activeAuxProcess = null; activeWindowProcess = null; audioHelperKey = ''; windowHelperKey = '';
    }
    // Запуск перебили «Стоп» или другой источник — это не ошибка, молча выходим.
    if (ошибка.cancelled) return;
    throw ошибка;
  }
  finally { screenStarting = false; keepAudioHelper = false; keepWindowHelper = false; }
}

async function startScreenInner() {
  отменитьЗамеры();
  const wasLive = Boolean(activeKind);
  if (!wasLive) выбратьКодировщикЭфира();
  // Решаем до остановки: если настройки помощников те же, оставляем их жить.
  const текущийПрофиль = sessionProfile('screen');
  const тотЖеЗахват = wasLive && activeKind === 'screen';
  // Каждого помощника решаем отдельно: смена качества меняет размер кадра и
  // требует нового захвата окна, но звук при этом трогать незачем.
  keepAudioHelper = тотЖеЗахват && Boolean(activeAuxProcess) && audioHelperSignature() === audioHelperKey;
  keepWindowHelper = тотЖеЗахват && Boolean(activeWindowProcess) && windowHelperSignature(текущийПрофиль) === windowHelperKey;
  stopActive(false, true, true);
  // Список мониторов и окон спрашивается у PowerShell — это секунда и больше.
  // Нажатый за это время «Стоп» или запуск очереди раньше ничего не отменял:
  // захват всё равно поднимался поверх, и эфир показывал экран после «Стоп»
  // или вместо только что запущенной очереди. Любой из них меняет поколение.
  const поколение = playGeneration;
  const проверитьОтмену = () => {
    if (поколение !== playGeneration || shuttingDown) throw Object.assign(new Error('Запуск захвата отменён.'), { cancelled: true });
  };
  currentId = null; currentStartedAt = null; currentDuration = null;
  const desired = профильКанала();
  if (relayProcess && !sameProfile(relayProfile, desired) && !wasLive) restartRelaySession(desired);
  ensureRelay(desired);
  const profile = sessionProfile('screen');
  const height = profileHeight(profile);
  const width = Math.round(height * 16 / 9 / 2) * 2;
  const args = ['-hide_banner', '-loglevel', 'warning'];
  let windowHelperArgs = null;
  let captureRect = null;
  let selectedWindow = null;
  let ddagrabOutput = null;
  if (config.captureMode === 'window') {
    selectedWindow = (await listWindows()).find(item => item.handle === String(config.captureWindowHandle)) || null;
    проверитьОтмену();
      windowCaptureState = !selectedWindow ? 'missing' : selectedWindow.minimized ? 'minimized' : 'visible';
    // Список окон Windows во время анимации ещё говорит «свёрнуто», хотя
    // наблюдатель уже видит окно, — верим свежему слову наблюдателя.
    if (selectedWindow && Date.now() - окноПоНаблюдателю.at < 3000) windowCaptureState = окноПоНаблюдателю.state;
  } else if (config.captureMode === 'monitor') {
    const monitors = await listMonitors();
    проверитьОтмену();
    const monitor = monitors.find(item => item.id === config.captureMonitorId) || monitors.find(item => item.primary) || monitors[0];
    if (monitor) captureRect = { ...monitor, ambiguous: monitors.some(other => other !== monitor && other.width === monitor.width && other.height === monitor.height) };
    if (!captureRect) throw new Error('Система не вернула список мониторов.');
  } else if (config.captureMode === 'region') {
    captureRect = { x: Number(config.regionX) || 0, y: Number(config.regionY) || 0,
      width: Math.max(64, Number(config.regionWidth) || 1280), height: Math.max(64, Number(config.regionHeight) || 720) };
  }
  if (IS_LINUX && (config.captureMode !== 'window' || windowCaptureState === 'visible')) {
    if (process.env.XDG_SESSION_TYPE === 'wayland') log('Wayland: захват экрана идёт через XWayland и может показывать только X11-окна');
    if (config.captureMode === 'window') startWindowWatcher(config.captureWindowHandle);
    args.push('-fflags', 'nobuffer', ...очередьВхода(16), ...screenInput({ rect: captureRect, windowId: config.captureMode === 'window' ? config.captureWindowHandle : null, fps: profile.fps }));
  } else if (config.captureMode === 'window' && windowCaptureState === 'visible') {
    const captureWidth = width;
    const captureHeight = height;
    stopWindowWatcher();
    windowHelperArgs = ['--hwnd', String(config.captureWindowHandle), '--width', String(captureWidth), '--height', String(captureHeight), '--fps', String(profile.fps)];
    args.push('-fflags', 'nobuffer', ...очередьВхода(8), '-use_wallclock_as_timestamps', '1', '-f', 'rawvideo', '-pixel_format', 'nv12', '-video_size', `${captureWidth}x${captureHeight}`, '-framerate', String(profile.fps), '-i', 'pipe:4');
  } else if (config.captureMode === 'window') {
    // Окна на экране нет: показываем подложку и ждём его возвращения.
    startWindowWatcher(config.captureWindowHandle);
    args.push('-re', '-f', 'lavfi', '-i', `color=c=0x24202c:s=${width}x${height}:r=${profile.fps}`);
  } else if (config.captureMode === 'monitor' && (ddagrabOutput = await ddagrabIndexFor(captureRect)) !== null) {
    // Это не генератор вроде color или anullsrc, а живой источник со своим
    // темпом, поэтому «-re» здесь не нужен — так же, как и для gdigrab.
    args.push(...очередьВхода(16), '-f', 'lavfi', '-i', `ddagrab=output_idx=${ddagrabOutput}:framerate=${profile.fps}`);
  } else {
    args.push('-fflags', 'nobuffer', ...очередьВхода(16), ...screenInput({ rect: captureRect, fps: profile.fps }));
  }

  let audioHelperArgs = audioHelperArguments();
  const pulse = IS_LINUX ? pulseSource(config) : null;
  if (audioHelperArgs) {
    // Захват процесса идёт ПОСЛЕ регулятора громкости Windows: «тише у себя»
    // помощник компенсирует усилением (см. SessionMuter в audio-helper).
    // Без use_wallclock_as_timestamps: штамп времени чтения из пайпа + aresample
    // async образуют петлю (всплеск → тишина → всплеск дальше), разгоняющую
    // аудио-таймлайн на сотни секунд. Хелпер сам держит темп 1.0x по Stopwatch,
    // поэтому счётчик семплов ffmpeg — точные и монотонные таймстемпы.
    args.push('-fflags', 'nobuffer', ...очередьВхода(16), '-f', 's16le', '-ar', '48000', '-ac', '2', '-i', 'pipe:3', '-map', '0:v:0', '-map', '1:a:0');
  } else if (pulse) {
    args.push(...очередьВхода(32), '-f', 'pulse', '-i', pulse, '-map', '0:v:0', '-map', '1:a:0');
  } else if (!IS_LINUX && config.audioMode === 'device' && config.captureAudioDevice) {
    args.push(...очередьВхода(32), '-f', 'dshow', '-i', `audio=${config.captureAudioDevice}`, '-map', '0:v:0', '-map', '1:a:0');
  } else args.push('-re', '-f', 'lavfi', '-i', 'anullsrc=channel_layout=stereo:sample_rate=48000', '-map', '0:v:0', '-map', '1:a:0');
  // Кадр от Desktop Duplication лежит в памяти видеокарты — забираем его перед фильтрами.
  const fromGpu = ddagrabOutput === null ? '' : 'hwdownload,format=bgra,';
  args.push('-vf', `${fromGpu}scale=${width}:${height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad=${width}:${height}:(ow-iw)/2:(oh-ih)/2,setsar=1`,
    // Громкость системного звука и приложения крутит сам помощник (на лету).
    // Микрофон идёт через DirectShow мимо него — ему усиление ставим здесь.
    '-af', `aresample=async=1:first_pts=0:min_hard_comp=0.100,${config.audioMode === 'device' || pulse ? `volume=${Math.max(0, Math.min(6, Number(config.captureVolume) || 0)).toFixed(2)},` : ''}alimiter=limit=0.97:level=disabled`,
    '-r', String(profile.fps), '-fps_mode', 'cfr', ...mpegTsOutputArgs(profile));
  проверитьОтмену();
  runScreenProcess(args, audioHelperArgs, windowHelperArgs);
  startPublicTunnel();
}

// Локальный RTSP-сервер (MediaMTX): AVPro в VRChat играет rtspt:// с задержкой
// ~0.5–1с против 3–15с у HLS. Публикация — только с localhost по паролю,
// Чтение из сети включается отдельно. HLS остаётся для туннеля и Quest.
function startMediaMtx() {
  if (!tools.mediamtx || mediaMtxProcess || shuttingDown) return;
  перезапускMtxОтложен = false;
  // Порты RTSP и WebRTC считаются от порта программы: после его смены новые берутся при запуске.
  if (!process.env.VRCAST_RTSP_PORT) { RTSP_PORT = PORT + 1; WEBRTC_PORT = RTSP_PORT + 100; }
  // Имя файла настроек привязано к порту. Раньше он был один на всех, и две
  // запущенные копии программы (например, обычная и запасная на другом порту)
  // переписывали его друг за другом: вторая поднимала RTSP-сервер с чужими
  // портами, тот упирался в занятый адрес и падал — раз в две секунды по кругу.
  const configFile = join(RUN_DIR, `mediamtx-${RTSP_PORT}.yml`);
  // RTP-порт обязан быть чётным (RTP чётный, RTCP следующий нечётный) —
  // иначе MediaMTX отказывается стартовать и мгновенный канал не поднимается.
  const rtpPort = RTSP_PORT + 1 + ((RTSP_PORT + 1) % 2);
  // Все порты прибиты к своему диапазону: MediaMTX по умолчанию занимает
  // UDP 8000/8001 (RTP/RTCP) и 8892/8893 (Media-over-QUIC). Любая программа на
  // этих портах — и сервер не поднимался бы вовсе, а два экземпляра VRCast
  // конфликтовали бы между собой.
  const bind = directAccess(config) ? '' : '127.0.0.1';
  writeFileSync(configFile, [
    `logLevel: ${/^(error|warn|info|debug)$/.test(process.env.VRCAST_MEDIAMTX_LOG || '') ? process.env.VRCAST_MEDIAMTX_LOG : 'error'}`, `rtspAddress: ${bind}:${RTSP_PORT}`,
    `rtpAddress: ${bind}:${rtpPort}`, `rtcpAddress: ${bind}:${rtpPort + 1}`,
    `multicastRTPPort: ${rtpPort + 2}`, `multicastRTCPPort: ${rtpPort + 3}`,
    'rtmp: no', 'hls: no', 'srt: no', 'moq: no', 'api: no', 'metrics: no', 'pprof: no', 'playback: no',
    // Предпросмотр берётся отсюда: WebRTC отдаёт кадр за доли секунды,
    // тогда как HLS собирает секундные куски и всегда отстаёт.
    'webrtc: yes', `webrtcAddress: 127.0.0.1:${WEBRTC_PORT}`, `webrtcLocalUDPAddress: 127.0.0.1:${WEBRTC_PORT + 1}`,
    'webrtcIPsFromInterfaces: no', "webrtcAdditionalHosts: ['127.0.0.1']",
    'authInternalUsers:',
    '- user: any', '  permissions:', '  - action: read',
    `- user: vrcast`, `  pass: ${rtspPublishPass}`, `  ips: ['127.0.0.1']`, '  permissions:', '  - action: publish',
    'paths:', '  live: {}', '',
  ].join('\n'), 'utf8');
  // Конфиги других портов (старые запуски) больше никому не нужны: mediamtx читает файл только при старте.
  cleanStaleRun(RUN_DIR, { keep: basename(configFile) });
  // MediaMTX пишет свои ошибки в stdout, а не в stderr. Раньше stdout
  // выбрасывался, и при падении в журнале стояло «Причина: не сообщил» — хотя
  // сервер прямо говорил, что порт занят или зарезервирован Windows.
  const child = onAir(spawn(MEDIAMTX(), [configFile], { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }));
  mediaMtxProcess = child;
  const разобратьВывод = chunk => {
    const строка = String(chunk).trim().split(String.fromCharCode(10)).pop()?.trim();
    if (!строка) return;
    logDetail(`RTSP-сервер: ${строка.slice(0, 300)}`);
    const порт = строка.match(/listen (?:tcp|udp) [^:]*:(\d+): bind/i)?.[1];
    mediaMtxLastError = порт
      ? `порт ${порт} занят другой программой или зарезервирован Windows (Hyper-V/WSL) — задайте другой порт через VRCAST_PORT`
      : /inotify/i.test(строка)
        ? 'в Linux исчерпан лимит inotify — выполните: sudo sysctl fs.inotify.max_user_instances=512'
        : строка.slice(0, 200);
  };
  child.stdout?.setEncoding('utf8'); child.stdout?.on('data', разобратьВывод);
  child.stderr?.setEncoding('utf8'); child.stderr?.on('data', разобратьВывод);
  // Поднялись после падения — публикацию надо восстановить самим. Без этого
  // сервер работал, а канал оставался пустым: пушер умер вместе с ним, а его
  // собственная попытка перезапуска пришлась на те секунды, когда сервера ещё
  // не было, и больше никто не пробовал.
  setTimeout(() => { if (relayProcess && !stopping && !shuttingDown) startRtspPush(); }, 900).unref?.();
  attachProcessLogs(child, 'RTSP server');
  child.on('close', code => {
    if (mediaMtxProcess !== child) return; // штатная остановка или замена
    mediaMtxProcess = null;
    // code === null — убит сигналом (OOM-killer на Linux): это тоже падение, не тихий выход.
    if (stopping || shuttingDown || code === 0) return;
    // Бесконечный перезапуск раз в две секунды заваливал журнал и ничего не
    // чинил. Пробуем несколько раз с нарастающей паузой и говорим, почему.
    mediaMtxFailures += 1;
    if (mediaMtxFailures > 5) {
      logEvent('error', 'ffmpeg', 'MTX_GAVE_UP', `RTSP-сервер не запускается (код ${code}), перезапуски прекращены. Причина: ${mediaMtxLastError || 'не сообщил'}`, mtxКод());
      return;
    }
    const пауза = Math.min(15000, 1500 * mediaMtxFailures);
    logEvent('warn', 'ffmpeg', 'MTX_RESTART', `RTSP-сервер остановился (код ${code}), перезапускаю через ${Math.round(пауза / 1000)} с (попытка ${mediaMtxFailures})${mediaMtxLastError ? ` · ${mediaMtxLastError}` : ''}`, mtxКод());
    setTimeout(startMediaMtx, пауза);
  });
  // Продержался десять секунд — считаем, что поднялся.
  setTimeout(() => { if (mediaMtxProcess === child) mediaMtxFailures = 0; }, 10000).unref?.();
}
// Код из каталога: порт занят, иначе общий «падает снова и снова».
const mtxКод = () => (/занят/.test(mediaMtxLastError) ? 'VRC-MTX-001' : 'VRC-MTX-003');

// Готовность ссылки проверяем ровно так, как это делает плеер: спрашиваем у
// RTSP-сервера описание потока. Пока публикующего нет, он отвечает 404 — и
// VRChat на такой ответ показывает ошибку и больше сам не пробует. Раньше
// «канал готов» считалось по числу кусков HLS, то есть по другому пути, и
// человек вставлял ссылку в те несколько секунд, когда она ещё не играла.
let channelLive = false;
let channelProbeBusy = false;

// Живой ли RTSP-сервер вообще. Голый TCP-коннект тут врёт: за VPN (Koala Clash)
// хендшейк проходит даже к мёртвому серверу. OPTIONS честнее — на него отвечает
// только настоящий RTSP, и выключенный сервер перестаёт гореть зелёным.
function probeRtspServer(host, port, localAddress = '') {
  return probeRtspResponse({ host, port, localAddress, resolveAddress: реальныйАдрес });
}

function probeRtsp(host, port, channel, localAddress = '') {
  return probeRtspResponse({ host, port, channel, localAddress, resolveAddress: реальныйАдрес });
}

let remoteChannelLive = false;

async function watchChannel() {
  if (channelProbeBusy) return;
  channelProbeBusy = true;
  try {
    channelLive = mediaMtxProcess ? await probeRtsp('127.0.0.1', RTSP_PORT, 'live') : false;
    // Свой сервер спрашиваем тем же способом: человек вставляет в VRChat
    // именно его адрес, и «готово» должно означать «оттуда уже играет».
    // Без релея публиковать туда нечего — и чужую машину не дёргаем зря:
    // раньше в простое на неё уходило по два DESCRIBE в секунду без конца.
    const pusher = rtspPushProcesses.get('remote');
    const цель = pusher && relayProcess ? remoteRtspTarget() : null;
    remoteChannelLive = Boolean(цель
      && await probeRtsp(цель.host, цель.port, цель.channel, адресСервера(цель.host, цель.port))
      && pusher === rtspPushProcesses.get('remote') && цель.publishUrl === remoteRtspTarget()?.publishUrl);
  } finally { channelProbeBusy = false; }
}

// Перезапуск с ожиданием: новый процесс берёт те же порты, и пока старый не вышел, он упирается в «адрес занят».
function restartMediaMtx() {
  const old = mediaMtxProcess;
  if (!old) return startMediaMtx();
  let started = false;
  const start = () => { if (!started) { started = true; startMediaMtx(); } };
  old.once('close', () => setTimeout(start, 100));
  setTimeout(start, 4000).unref?.();
  // Смена доступа к локальному RTSP не должна обрывать показ на своём сервере.
  stopMediaMtx(true);
}

function stopMediaMtx(localOnly = false) {
  channelLive = false;
  if (localOnly) {
    clearTimeout(rtspPushTimers.get('local'));
    rtspPushTimers.delete('local');
    rtspPushProcesses.get('local')?.kill('SIGTERM');
    rtspPushProcesses.delete('local');
    rtspPushUrls.delete('local');
  } else stopRtspPush();
  mediaMtxProcess?.kill('SIGTERM');
  mediaMtxProcess = null;
}

function rtspTargets() {
  const targets = [{ id: 'local', url: `rtsp://vrcast:${rtspPublishPass}@127.0.0.1:${RTSP_PORT}/live` }];
  const remote = remoteRtspTarget();
  // Выбрана сетевая карта — пушер идёт через местный мост, который открывает
  // соединение до сервера с её адреса (ffmpeg сам так не умеет).
  const bind = remote && адресСервера(remote.host, remote.port);
  const мост = bind && remoteBridge?.address()?.port;
  if (remote && (!bind || мост)) targets.push({ id: 'remote', bind, url: мост ? remote.publishUrl.replace(`@${remote.host}:${remote.port}/`, `@127.0.0.1:${мост}/`) : remote.publishUrl });
  return targets;
}

// ── Замер канала до своего сервера ──────────────────────────────────────────
// Без замера скорость была видна только при заторе. Теперь несколько секунд
// шлём на сервер тяжёлый тестовый поток в отдельный канал vrcast-speedtest —
// тем же путём, что и эфир, включая выбранную сетевую карту.
// Считать «сколько ушло из программы» нельзя: VPN (mihomo) принимает данные
// у себя и буферизует, и выходило 187 Мбит/с при реальных 20. Поэтому поток
// идёт через свой мост: после отправки мы закрываем соединение со своей
// стороны, и сервер закрывает его в ответ только прочитав всё до байта —
// время до этого ответа и есть честная доставка.
// Во время эфира не меряем: замер отнял бы канал у зрителей.
const ЗАМЕР_СЕКУНД = 5, ЗАМЕР_ПОТОЛОК = 40 * 1024 * 1024; // 40 МБ — хватает до ~64 Мбит/с
let замерСервера = { running: false, kbps: 0, at: 0, error: '' };
async function замеритьКаналСервера(причина = '') {
  const remote = remoteRtspTarget();
  if (!remote || замерСервера.running || проверкаТуннелей.running || activeKind || shuttingDown) return;
  отменитьЗамеры();
  const { signal } = замеры;
  замерСервера = { ...замерСервера, running: true, error: '' };
  const карта = адресСервера(remote.host, remote.port);
  log(`Меряю канал до своего сервера «${remote.name}»${причина ? ` (${причина})` : ''}${карта ? ` через карту ${карта}` : ''}: ${ЗАМЕР_СЕКУНД} с тестового потока…`);
  let байт = 0, первый = 0, доставлено = 0, текст = '', ошибкаСети = '', мыЗакрыли = false;
  const sockets = new Set();
  function track(socket) {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
    return socket;
  }
  const closeSockets = () => { for (const socket of sockets) socket.destroy(); };
  signal.addEventListener('abort', closeSockets, { once: true });
  const мост = netCreateServer(async local => {
    if (signal.aborted) return local.destroy();
    track(local).pause(); local.on('error', () => {});
    const host = карта ? await реальныйАдрес(remote.host) : remote.host;
    if (signal.aborted || local.destroyed) return;
    const upstream = netConnect({ host, port: remote.port, ...(карта ? { localAddress: карта } : {}) });
    track(upstream);
    upstream.on('error', error => { ошибкаСети = error.message; local.destroy(); });
    upstream.on('end', () => { if (!мыЗакрыли) ошибкаСети = 'сервер сам оборвал соединение'; else if (первый && !доставлено) доставлено = Date.now(); });
    local.on('data', chunk => {
      if (байт >= ЗАМЕР_ПОТОЛОК) return;
      if (!первый) первый = Date.now();
      байт += chunk.length;
      if (!upstream.write(chunk)) { local.pause(); upstream.once('drain', () => local.resume()); }
    });
    // Закрываем свою сторону, как только ffmpeg ушёл или набрали потолок.
    const закрыть = () => { мыЗакрыли = true; upstream.end(); };
    local.on('close', закрыть);
    upstream.on('data', chunk => { if (!local.destroyed) local.write(chunk); });
    local.resume();
  });
  try {
    await new Promise((resolve, reject) => { мост.once('error', reject); мост.listen(0, '127.0.0.1', resolve); });
    signal.throwIfAborted();
    const адрес = `rtsp://vrcast:${encodeURIComponent(activeServer()?.publishKey || '')}@127.0.0.1:${мост.address().port}/vrcast-speedtest-${crypto.randomUUID().slice(0, 8)}`;
    // Путь у каждого замера свой: сервер не пускает второго отправителя в занятый путь
    // (overridePublisher: no) — замер с другого ПК или зависшая сессия ломали его всегда.
    await new Promise(resolve => {
      // Шум, сжатый без потерь: кадры огромные, кодировщику легко — упираемся в сеть, а не в процессор.
      const child = spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=1280x720:r=30,noise=alls=100:allf=t',
        '-c:v', 'libx264', '-preset', 'ultrafast', '-qp', '0', '-an', '-f', 'rtsp', '-rtsp_transport', 'tcp', адрес], { windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] });
      процессЗамера(child);
      child.stderr.setEncoding('utf8'); child.stderr.on('data', chunk => { текст = (текст + chunk).slice(-600); });
      const стоп = setTimeout(() => child.kill('SIGTERM'), ЗАМЕР_СЕКУНД * 1000 + 3000);
      const потолок = setInterval(() => { if (байт >= ЗАМЕР_ПОТОЛОК || (первый && Date.now() - первый > ЗАМЕР_СЕКУНД * 1000)) child.kill('SIGTERM'); }, 100);
      child.on('close', () => { clearTimeout(стоп); clearInterval(потолок); resolve(); });
      child.on('error', () => { clearTimeout(стоп); clearInterval(потолок); resolve(); });
    });
    // Ждём, пока сервер дочитает всё, что застряло в пути (у VPN бывает много).
    const предел = Date.now() + 45000;
    while (!signal.aborted && !доставлено && !ошибкаСети && байт > 0 && Date.now() < предел) await new Promise(resolve => setTimeout(resolve, 100));
    signal.throwIfAborted();
    if (ошибкаСети) throw new Error(`${карта ? `карта ${карта} ` : ''}не достаёт до сервера: ${ошибкаСети}`);
    if (!доставлено) throw new Error(байт ? 'сервер не подтвердил приём за 45 с — канал очень узкий или соединение рвётся' : 'поток не ушёл');
    const kbps = Math.round(байт * 8 / Math.max(0.5, (доставлено - первый) / 1000) / 1000);
    if (байт < 256 * 1024) {
      throw new Error(/400|404|Bad Request/i.test(текст) ? 'сервер не принял проверочный канал (старая настройка сервера — скорость будет видна во время эфира)'
        : /401|Unauthorized/i.test(текст) ? 'сервер не принял ключ публикации'
        : текст.trim().split(/\r?\n/).pop() || 'сервер оборвал проверочный поток');
    }
    if (remote.publishUrl !== remoteRtspTarget()?.publishUrl || карта !== адресСервера(remote.host, remote.port)) {
      throw new Error('Маршрут изменился во время замера');
    }
    remoteCapacityKbps = kbps; запомнитьКанал();
    замерСервера = { running: false, kbps, at: Date.now(), error: '' };
    log(`Канал до своего сервера: ~${(kbps / 1000).toFixed(1)} Мбит/с (${(байт / 1048576).toFixed(1)} МБ за ${((доставлено - первый) / 1000).toFixed(1)} с${карта ? `, карта ${карта}` : ''})`);
  } catch (error) {
    if (signal.aborted) {
      замерСервера = { running: false, kbps: 0, at: 0, error: '' };
      return;
    }
    замерСервера = { running: false, kbps: 0, at: Date.now(), error: error.message };
    log(`Замер канала до своего сервера не удался: ${error.message}`);
  } finally {
    signal.removeEventListener('abort', closeSockets);
    мост.close();
    closeSockets();
  }
}

const rtspPushFailures = new Map();
const rtspPushUrls = new Map();
const rtspPushStartedAt = new Map();
// Под какое разрешение запущены пушеры. Пока оно то же, смена сессии релея
// (fps, кодировщик, автоснижение, падение релея) их не трогает: пушер кормят
// продюсеры напрямую, а его перезапуск рвёт всех зрителей канала — MediaMTX
// сбрасывает читателей пути, а AVPro в VRChat сам не переподключается.
let rtspPushQuality = '';

// Переключение получателя без лишнего простоя: локальный пушер, который уже
// работает, не трогаем — рвётся только то, что реально изменилось (новый свой
// сервер, другой канал, уход в «этот ПК»). Раньше при каждой смене глушились
// все пушеры разом, и локальный канал с предпросмотром моргал на пару секунд.
const pushKey = target => JSON.stringify([target.url, target.bind, target.id === 'remote' && remoteRtspTarget()?.publishUrl]);
function syncRtspPush() {
  if (!relayProcess) { stopRtspPush(); return; }
  const нужные = new Map(rtspTargets().map(t => [t.id, pushKey(t)]));
  for (const [id, child] of [...rtspPushProcesses]) {
    if (нужные.get(id) === rtspPushUrls.get(id)) continue; // адрес не менялся — оставляем
    if (id === 'remote') remoteChannelLive = false;
    const timer = rtspPushTimers.get(id); if (timer) { clearTimeout(timer); rtspPushTimers.delete(id); }
    child.kill('SIGTERM'); rtspPushProcesses.delete(id); rtspPushUrls.delete(id);
  }
  startRtspPush();
  // Сразу спрашиваем канал, не дожидаясь тика опроса: «готово» загорается,
  // как только сервер реально принял поток, а не спустя лишнюю секунду.
  watchChannel().catch(() => {});
}

function startRtspPush() {
  for (const target of rtspTargets()) {
    if (rtspPushProcesses.has(target.id)) continue;
    // Локальный MediaMTX нужен только локальному получателю. Раньше без него
    // не стартовал и пушер на свой сервер — хотя тот от этого ПК не зависит.
    if (target.id === 'local' && !mediaMtxProcess) continue;
    // Видео копируется как есть (нулевая нагрузка и нулевая потеря качества).
    // Звук переупаковывается энкодером: RTSP-муксеру нужен AAC с global headers,
    // а из MPEG-TS он приходит в ADTS — с «-c copy» публикация просто не стартует
    // («AAC with no global headers»), aac_adtstoasc тут не помогает, потому что
    // заголовок SDP пишется до первого пакета.
    const child = onAir(spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-fflags', '+genpts+discardcorrupt',
      // Без nobuffer и с запасом на разбор: публикация стартует раньше, чем
      // relay выдаст первый кадр, и с урезанным probesize ffmpeg сдавался —
      // «dimensions not set», падение, перезапуск по кругу. Теперь он спокойно
      // ждёт появления видео и звука. RTSP-муксеру нужны оба параметра до
      // первого пакета, иначе header не пишется вовсе.
      '-probesize', '2000000', '-analyzeduration', '700000', '-f', 'mpegts', '-i', 'pipe:0',
      '-map', '0:v:0', '-map', '0:a:0', '-c:v', 'copy', '-c:a', 'aac', '-b:a', '128k', '-ar', '48000', '-ac', '2',
      // Пакеты уходят сразу, без придержки в муксере: каждая такая задержка
      // складывается с буфером плеера и в VRChat видна как отставание.
      '-muxdelay', '0', '-muxpreload', '0', '-flush_packets', '1', '-max_delay', '0', '-max_interleave_delta', '500000',
      // -rw_timeout муксер RTSP не читает вовсе (проверено: на молчащем сервере
      // пушер висел бесконечно). Свой сокет он настраивает опцией -timeout —
      // с ней зависший сервер отпускает пушера через 5 секунд, и тот
      // переподключается сам.
      '-f', 'rtsp', '-rtsp_transport', 'tcp', '-timeout', '5000000', target.url], { windowsHide: true, stdio: ['pipe', 'ignore', 'pipe'] }));
    rtspPushProcesses.set(target.id, child);
    rtspPushUrls.set(target.id, pushKey(target));
    rtspPushStartedAt.set(target.id, Date.now());
    child.stdin.on('error', () => {});
    if (target.id === 'remote') {
      // Ошибки публикации на свой сервер пишем целиком: без этого причина
      // («неверный пароль», «порт закрыт») не видна ни в журнале, ни пользователю.
      child.stderr.setEncoding('utf8');
      let tail = '', сообщил = false;
      child.stderr.on('data', chunk => {
        tail += chunk;
        const lines = tail.split(/\r?\n/);
        tail = lines.pop() || '';
        for (const line of lines) {
          // «[out#0/rtsp @ 0000…]» у каждого запуска свой — без него одинаковые
          // ошибки склеиваются. Одна причина = одна строка: «Error muxing»,
          // «Terminating thread», «Error writing trailer» — лишь её эхо.
          let text = line.trim().replace(/^\[[^\]]*@ [0-9a-fx]+\]\s*/i, '');
          if (/non-existing PPS|no frame!|Last message repeated/i.test(text)) continue;
          if (сообщил && /Error muxing|Task finished|Terminating thread|Error writing trailer|Conversion failed/i.test(text)) continue;
          if (/Broken pipe|Connection reset|forcibly closed/i.test(text)) text = 'сервер оборвал соединение — переподключаюсь';
          сообщил = true;
          if (text && text !== lastRemotePushError) {
            lastRemotePushError = text;
            // 400 на публикацию означает, что сервер принимает только тот путь,
            // который прописан в его настройке — обычно старый «live».
            if (/400 Bad Request/i.test(text)) {
              if (!remoteChannelRejected) { remoteChannelRejected = true; log('Свой сервер отклонил канал: нажмите «Настроить сервер», чтобы разрешить несколько каналов'); }
            }
            else ((rtspPushFailures.get('remote') || 0) >= 2 ? logDetail : log)(`Свой сервер: ${text.slice(0, 260)}`);
          }
        }
      });
      child.on('error', error => log(`Свой сервер: ${error.message}`));
    } else if ((rtspPushFailures.get(target.id) || 0) >= 2) {
      child.stderr.on('data', chunk => logDetail(`RTSP push: ${String(chunk).trim().slice(0, 300)}`));
    } else attachProcessLogs(child, 'RTSP push');
    const startedAt = Date.now();
    // Продержался несколько секунд — публикация пошла, счётчик быстрых падений
    // обнуляем, чтобы следующий разрыв снова начинал с короткой паузы.
    setTimeout(() => { if (rtspPushProcesses.get(target.id) === child) rtspPushFailures.set(target.id, 0); }, 5000).unref?.();
    child.on('close', () => {
      if (rtspPushProcesses.get(target.id) !== child) return;
      rtspPushProcesses.delete(target.id);
      if (target.id === 'remote') remoteChannelLive = false;
      // Обрыв одного получателя не трогает ни HLS, ни остальные каналы:
      // недоступный свой сервер не должен ронять локальную ссылку.
      if (stopping || shuttingDown || !relayProcess || rtspPushTimers.has(target.id)) return;
      // Пушер, упавший через доли секунды, — это публикация до первого
      // видеокадра («dimensions not set»): в потоке пока одна аудио-заглушка.
      // Раньше он перезапускался каждые 0,7 с без конца и заваливал журнал
      // сотнями строк. Теперь пауза растёт с числом быстрых падений.
      const быстро = Date.now() - startedAt < 4000;
      const счёт = быстро ? (rtspPushFailures.get(target.id) || 0) + 1 : 0;
      rtspPushFailures.set(target.id, счёт);
      const пауза = счёт > 3 ? Math.min(15000, 1500 * (счёт - 2)) : 700;
      rtspPushTimers.set(target.id, setTimeout(() => { rtspPushTimers.delete(target.id); startRtspPush(); }, пауза));
    });
  }
}

function stopRtspPush() {
  remoteChannelLive = false;
  for (const timer of rtspPushTimers.values()) clearTimeout(timer);
  rtspPushTimers.clear();
  for (const child of rtspPushProcesses.values()) child.kill('SIGTERM');
  rtspPushProcesses.clear();
  rtspPushUrls.clear();
}

// Единая точка подключения продюсера: HLS-релей через pipe (с backpressure),
// RTSP-пушер — вторым потребителем тех же чанков (без него поток не тормозится).
// Свой сервер не успевает принимать поток = аплинк не тянет текущий битрейт.
// Раньше лишние чанки просто молча отбрасывались, и у зрителя «прерывалась
// картинка» без единого слова в журнале. Теперь считаем сброшенные подряд
// пакеты и, если их много, пишем понятное событие с советом снизить битрейт.
let remoteDropStreak = 0;
let remoteCongestionAt = 0;
// Сколько реально пролезает до своего сервера. Замер у пользователя: отдача
// через VPN 5–7 Мбит/с, а 1080p/60 шло на 6 Мбит/с со звуком — канал забивался,
// хвост рос до 8 с (задержка «секунд 10»), потом пушер перезапускался и все
// зрители в VRChat отваливались. Теперь при заторе битрейт снижается сам.
let remoteBudgetKbps = 0;
let remoteBacklogSec = 0;
// Сколько канал до своего сервера реально принимает. Меряем без лишнего
// трафика: пока сервер не успевает (хвост растёт), всё, что ушло за секунду, —
// это и есть пропускная способность. Пока не упирались — неизвестна (0).
let remoteCapacityKbps = 0;
const remoteDrain = { at: 0, written: 0, backlog: 0 };
function measureRemoteDrain(sink, written) {
  const now = Date.now();
  remoteDrain.written += written;
  if (!remoteDrain.at) { remoteDrain.at = now; remoteDrain.backlog = sink.writableLength; return; }
  const dt = (now - remoteDrain.at) / 1000;
  if (dt < 1) return;
  const ушло = remoteDrain.written - (sink.writableLength - remoteDrain.backlog);
  // Мерим только когда канал забит (хвост больше полсекунды) — иначе видим
  // битрейт потока, а не предел канала.
  // Пушер, который только подключается (первые 10 с) или переподключается,
  // stdin не читает вовсе: такой «замер» давал 0,6 Мбит/с на канале в 20 и
  // навсегда ронял поток в 480p на 800 кбит/с.
  const освоился = remoteChannelLive && Date.now() - (rtspPushStartedAt.get('remote') || 0) > 10000;
  if (освоился && remoteBacklogSec > 0.5 && ушло > 0) {
    const kbps = ушло * 8 / dt / 1000;
    remoteCapacityKbps = remoteCapacityKbps ? Math.round(remoteCapacityKbps * 0.6 + kbps * 0.4) : Math.round(kbps);
    запомнитьКанал();
  }
  remoteDrain.at = now; remoteDrain.written = 0; remoteDrain.backlog = sink.writableLength;
}

// Замер канала запоминается у сервера отдельно для «через VPN» и «напрямую»:
// следующий эфир сразу стартует с подходящими битрейтом и разрешением, а не
// с 1080p/60 на 4,5 Мбит/с в канал на 1,9 — затор, выброшенные кадры и
// стоящая картинка у зрителя в первые минуты.
let каналЗаписанВ = 0;
// Сетевые карты с IPv4. VPN-адаптеры помечены.
function сетевыеКарты() {
  const карты = [];
  for (const [name, list] of Object.entries(networkInterfaces())) {
    for (const item of list || []) {
      if (item.family !== 'IPv4' || item.internal || item.address.startsWith('169.254.')) continue;
      карты.push({ name, address: item.address, vpn: VPN_NAME.test(name) || vpnAddress(item.address) });
    }
  }
  return карты;
}
// Есть ли у карты интернет: TCP до 1.1.1.1:443 с её адреса, не дольше 1,5 с.
// В настройках показываем только такие — VirtualBox, Hyper-V, WSL и прочие
// виртуальные карты без выхода в сеть только путали.
const интернетКарт = new Map(); // адрес → { online, rttMs, at }
function проверитьКарту(адрес) {
  return new Promise(resolve => {
    const начало = Date.now();
    const сокет = netConnect({ host: '1.1.1.1', port: 443, localAddress: адрес, timeout: 1500 });
    const итог = online => { сокет.destroy(); интернетКарт.set(адрес, { online, rttMs: online ? Date.now() - начало : 0, at: Date.now() }); resolve(online); };
    сокет.once('connect', () => итог(true));
    сокет.once('timeout', () => итог(false));
    сокет.once('error', () => итог(false));
  });
}
let картыПроверяются = false;
async function обновитьИнтернетКарт(карты) {
  if (картыПроверяются) return;
  картыПроверяются = true;
  try { await Promise.all(карты.map(карта => проверитьКарту(карта.address))); }
  finally { картыПроверяются = false; }
}
// Синхронный опрос Windows общий для всех клиентов статуса и SSE.
// При подключении по-прежнему проверяем актуальные карты без этого кеша.
let снимокКарт;
function картыДляСтатуса() {
  const now = performance.now();
  if (!снимокКарт || now - снимокКарт.at >= 5000) снимокКарт = { at: now, карты: сетевыеКарты() };
  return снимокКарт.карты;
}
// Все карты: выбрать можно только живую карту мимо VPN, но VPN и карты без сети
// тоже показываем (серыми) — чтобы было видно, что программа их нашла.
function картыСИнтернетом(карты) {
  if (!картыПроверяются) {
    const now = Date.now();
    const проверить = карты.filter(карта => !карта.vpn && now - (интернетКарт.get(карта.address)?.at || 0) > 60000);
    if (проверить.length) обновитьИнтернетКарт(проверить);
  }
  return карты.map(карта => ({ ...карта, online: Boolean(интернетКарт.get(карта.address)?.online),
    rttMs: интернетКарт.get(карта.address)?.rttMs || 0 }));
}
// Выбранная карта. Помним и адрес, и имя: роутер выдал новый адрес — карта та
// же, выбор не слетает. Кабель вынули — идём как система.
function выбраннаяКарта(карты = сетевыеКарты()) {
  const адрес = config.remoteBindAddress, имя = config.remoteBindName;
  if (адрес && карты.some(карта => карта.address === адрес && !карта.vpn && (!имя || карта.name === имя))) return адрес;
  return (имя && карты.find(карта => карта.name === имя && !карта.vpn)?.address) || '';
}

// Настоящий адрес хоста через DNS-over-HTTPS. Системный DNS под mihomo отдаёт
// подставные 198.18.x.x, а до них с выбранной карты мимо TUN не достучаться.
const реальныеАдреса = new Map();
async function dohA(name, type = 'A') {
  const ответ = await fetch(`https://cloudflare-dns.com/dns-query?name=${encodeURIComponent(name)}&type=${type}`,
    { headers: { accept: 'application/dns-json' }, signal: AbortSignal.timeout(6000) });
  return ((await ответ.json()).Answer || []).map(запись => String(запись.data));
}
async function реальныйАдрес(host) {
  if (/^\d+\.\d+\.\d+\.\d+$/.test(host)) return host;
  const кеш = реальныеАдреса.get(host);
  if (кеш && Date.now() - кеш.at < 10 * 60000) return кеш.ip;
  const ip = (await dohA(host).catch(() => [])).find(адрес => /^\d+\.\d+\.\d+\.\d+$/.test(адрес)) || host;
  реальныеАдреса.set(host, { ip, at: Date.now() });
  return ip;
}

// Местный мост до host:port с выбранной сетевой карты — для клиентов, которые
// сами к адресу привязаться не умеют (plink туннелей). Один на направление.
const мосты = new Map();
function мостДо(host, port, карта) {
  const ключ = `${host}:${port}/${карта}`;
  if (мосты.has(ключ)) return мосты.get(ключ);
  const готов = new Promise((resolve, reject) => {
    const мост = netCreateServer(async local => {
      local.pause(); local.on('error', () => {});
      const ip = await реальныйАдрес(host);
      if (local.destroyed) return;
      const upstream = netConnect({ host: ip, port, localAddress: карта });
      upstream.setNoDelay(true); local.setNoDelay(true);
      upstream.on('error', () => local.destroy());
      local.on('close', () => upstream.destroy());
      upstream.on('close', () => local.destroy());
      local.pipe(upstream); upstream.pipe(local); local.resume();
    });
    мост.on('error', error => { мосты.delete(ключ); reject(error); });
    мост.listen(0, '127.0.0.1', () => resolve(мост.address().port));
  });
  мосты.set(ключ, готов);
  return готов;
}

let remoteBridge = null;
function startRemoteBridge() {
  remoteBridge = netCreateServer(async local => {
    local.pause(); local.on('error', () => {});
    const цель = remoteRtspTarget();
    if (!цель) return local.destroy();
    const адрес = адресСервера(цель.host, цель.port);
    if (!адрес) return local.destroy();
    const ip = await реальныйАдрес(цель.host);
    if (local.destroyed || цель.publishUrl !== remoteRtspTarget()?.publishUrl) return local.destroy();
    const upstream = netConnect({ host: ip, port: цель.port, localAddress: адрес });
    upstream.setNoDelay(true); local.setNoDelay(true);
    upstream.on('error', error => {
      log(`Сетевая карта ${адрес || '(системная)'} не достаёт до сервера: ${error.message}`);
      local.destroy();
    });
    local.on('close', () => upstream.destroy());
    upstream.on('close', () => local.destroy());
    local.pipe(upstream); upstream.pipe(local);
  });
  remoteBridge.on('error', error => { log(`Мост до своего сервера: ${error.message}`); remoteBridge = null; });
  remoteBridge.listen(0, '127.0.0.1');
}

function mihomoPipes() {
  try { return readdirSync('\\\\.\\pipe\\').filter(name => /mihomo|clash|verge/i.test(name)); }
  catch { return []; }
}

function mihomoConnections(pipe) {
  return new Promise(resolve => {
    const request = http.get({ socketPath: `\\\\.\\pipe\\${pipe}`, path: '/connections', timeout: 2000 }, response => {
      let text = '';
      response.setEncoding('utf8');
      response.on('error', () => resolve(null));
      response.on('data', chunk => {
        if (text.length + chunk.length > 4 * 1024 * 1024) { request.destroy(); resolve(null); return; }
        text += chunk;
      });
      response.on('end', () => { try { resolve(JSON.parse(text).connections || null); } catch { resolve(null); } });
    });
    request.on('timeout', () => request.destroy());
    request.on('error', () => resolve(null));
  });
}

async function проверитьМаршрут() {
  if (!vpnInterface || config.outputMode === 'local') { vpnRoute = ''; return; }
  // Поток идёт с выбранной карты — мимо TUN, mihomo его и не видит. Так и для
  // своего сервера, и для туннелей (Cloudflare, Serveo, Pinggy).
  const target = remoteRtspTarget();
  const bound = target ? rtspPushProcesses.has('remote') && адресСервера(target.host, target.port) : активнаяЗапись()?.bind;
  if (bound) { vpnRoute = 'direct'; return; }
  // Наружу поток несут только эти процессы: ffmpeg (свой сервер) и клиенты туннелей.
  const sender = target ? rtspPushProcesses.get('remote') : tunnelProcess;
  if (!sender?.pid) { vpnRoute = ''; return; }
  const port = target?.port || (активнаяЗапись()?.key === 'cloudflare' ? 7844 : активнаяЗапись()?.key === 'pinggy' ? 443 : 22);
  const наши = target ? /^ffmpeg(\.exe)?$/i : активнаяЗапись()?.key === 'cloudflare' ? /^cloudflared(\.exe)?$/i : /^(ssh|plink)(\.exe)?$/i;
  for (const pipe of mihomoPipes()) {
    const list = await mihomoConnections(pipe);
    if (sender !== (target ? rtspPushProcesses.get('remote') : tunnelProcess)) return;
    if (!Array.isArray(list)) continue;
    const свои = list.filter(item => наши.test(item?.metadata?.process || '')
      && Number(item.metadata.destinationPort) === port && (!item.metadata.processId || Number(item.metadata.processId) === sender.pid)
      && !/^127\./.test(item.metadata?.destinationIP || ''));
    // Своих соединений через mihomo нет — значит, и сказать нечего. Раньше
    // здесь оставалось прошлое «через VPN» и висело, когда путь уже сменился.
    if (!свои.length) { vpnRoute = ''; return; }
    const мимо = свои.every(item => Array.isArray(item.chains) && item.chains.length === 1 && item.chains[0] === 'DIRECT');
    const было = vpnRoute;
    vpnRoute = мимо ? 'direct' : 'vpn';
    if (было && было !== vpnRoute) remoteCapacityKbps = 0;
    return;
  }
  vpnRoute = '';
}

function маршрут() { return vpnInterface && vpnRoute !== 'direct' ? 'vpn' : 'direct'; }
function сохранённыйКанал() {
  return Number(activeServer()?.channelKbps?.[маршрут()]) || 0;
}
function запомнитьКанал() {
  const server = activeServer();
  if (!server || !remoteCapacityKbps || Date.now() - каналЗаписанВ < 30000) return;
  const было = сохранённыйКанал();
  if (было && Math.abs(remoteCapacityKbps - было) / было < 0.15) return;
  каналЗаписанВ = Date.now();
  server.channelKbps = { ...(server.channelKbps || {}), [маршрут()]: remoteCapacityKbps };
  saveConfig({ servers: savedServers() });
}
// Стартовый битрейт по прошлому замеру: 60% канала, как при заторе, плюс
// 30% сверху — каждый эфир чуть пробует больше, иначе однажды замеренный
// плохой канал ограничивал бы поток навсегда.
function стартовыйБюджет() {
  const канал = сохранённыйКанал();
  return канал ? Math.max(800, Math.round(канал * 0.78 - 160)) : 0;
}

// VPN на этом ПК: у TUN-клиентов (mihomo/Clash, WireGuard, Amnezia, v2ray…)
// свой интерфейс, у mihomo ещё и адреса 198.18.x.x. Через VPN поток до своего
// сервера идёт кругом и упирается в его скорость — об этом стоит предупредить.
const VPN_NAME = /mihomo|clash|meta|wintun|wireguard|amnezia|v2ray|xray|sing-?box|hiddify|nekoray|outline|openvpn|tap-windows|\btun\b|vpn/i;
const vpnAddress = address => /^198\.(18|19)\./.test(address);
function detectVpn() {
  for (const [name, addresses] of Object.entries(networkInterfaces())) {
    const адреса = addresses || [];
    if (адреса.every(item => item.internal)) continue;
    if (VPN_NAME.test(name) || адреса.some(item => vpnAddress(item.address))) return name;
  }
  return '';
}

// Подача на свой сервер с пониманием MPEG-TS. Затор нельзя лечить ни
// перезапуском пушера (рвёт зрителей), ни выбрасыванием случайных кусков
// (битые кадры). Поэтому режем ровно по 188-байтным пакетам и, если хвост
// перевалил за секунду, выбрасываем всё до следующего ключевого кадра видео:
// у зрителя короткий скачок вперёд, соединение живо, задержка не копится.
const remoteGates = new WeakMap();
function isVideoKeyframePacket(data, offset) {
  if (data[offset] !== 0x47 || !(data[offset + 1] & 0x40)) return false;     // начало PES
  const control = (data[offset + 3] >> 4) & 3;
  if (control !== 3 || data[offset + 4] === 0 || !(data[offset + 5] & 0x40)) return false; // random_access
  const payload = offset + 5 + data[offset + 4];
  return payload + 4 <= offset + 188 && data[payload] === 0 && data[payload + 1] === 0 && data[payload + 2] === 1
    && (data[payload + 3] & 0xf0) === 0xe0;                                  // поток видео
}

// Ключевые кадры в потоке (по локальному каналу) — в снимок состояния раз в
// 30 с. Ноль — значит кодировщик их не даёт, и картинка после сбоя не соберётся.
let ключевыхКадров = 0;
function writeRemote(pusher, chunk, секунда, свой = true) {
  let gate = remoteGates.get(pusher);
  if (!gate) remoteGates.set(pusher, gate = { rest: Buffer.alloc(0), dropping: false });
  let data = gate.rest.length ? Buffer.concat([gate.rest, chunk]) : chunk;
  // На стыке продюсеров старый мог оборваться посреди пакета — ищем синхронизацию.
  let start = 0;
  while (start + 376 < data.length && !(data[start] === 0x47 && data[start + 188] === 0x47 && data[start + 376] === 0x47)) start++;
  const usable = start + Math.floor((data.length - start) / 188) * 188;
  gate.rest = Buffer.from(data.subarray(usable));
  data = data.subarray(start, usable);
  if (!data.length) return;
  const sink = pusher.stdin;
  if (свой) remoteBacklogSec = sink.writableLength / Math.max(1, секунда);
  if (!gate.dropping && sink.writableLength > Math.max(192 * 1024, секунда)) {
    gate.dropping = true;
    if (свой) remoteCongested();
  }
  if (свой) measureRemoteDrain(sink, 0);
  if (!свой) for (let o = 0; o + 188 <= data.length; o += 188) if (isVideoKeyframePacket(data, o)) ключевыхКадров++;
  if (gate.dropping) {
    if (sink.writableLength > секунда * 0.3) return;
    let offset = 0;
    while (offset < data.length && !isVideoKeyframePacket(data, offset)) offset += 188;
    if (offset >= data.length) return;
    gate.dropping = false;
    data = data.subarray(offset);
  }
  sink.write(data);
  if (свой) remoteDrain.written += data.length;
}

// Затор на своём сервере: снижаем битрейт на 30% (до 800 кбит/с — лучше мыльная
// картинка, чем рывки и отставание) и
// тихо перезапускаем источник с того же места — стык проходит как смена трека.
function remoteCongested() {
  noteRemoteCongestion(true);
  if (!remoteChannelLive || Date.now() - (rtspPushStartedAt.get('remote') || 0) < 10000) return;
  // Битрейт выбран вручную — не трогаем: человек сам решил, что ему важнее.
  if (Number(config.videoBitrate) > 0) return;
  const сейчас = bitrateKbps(sessionProfile());
  const новый = Math.max(800, Math.round(сейчас * 0.7));
  if (новый >= сейчас) return;
  remoteBudgetKbps = новый; бюджетМенялсяВ = Date.now();
  log(`Свой сервер не успевает принимать поток — снижаю битрейт до ${новый} кбит/с (было ${сейчас})`);
  if (activeKind === 'queue' && activeProcess && !queuePaused) transitionQueue('seek', currentSourcePosition());
  else if (activeKind === 'screen') startScreen().catch(error => log(`Снижение битрейта: ${error.message}`));
}
let бюджетМенялсяВ = 0;
function поднятьБюджет() {
  if (config.outputMode !== 'remote' || !remoteBudgetKbps || Number(config.videoBitrate) > 0) return;
  if (!activeKind || queuePaused || !remoteChannelLive || remoteBacklogSec > 0.2) return;
  if (Date.now() - Math.max(бюджетМенялсяВ, remoteCongestionAt) < 60000) return;
  const цель = configuredBitrateKbps(sessionProfile());
  const новый = Math.round(remoteBudgetKbps * 1.25);
  const было = remoteBudgetKbps;
  remoteBudgetKbps = новый >= цель ? 0 : новый; бюджетМенялсяВ = Date.now();
  if (!remoteBudgetKbps) remoteCapacityKbps = 0;
  log(`Канал до своего сервера свободен — поднимаю битрейт: ${было} → ${remoteBudgetKbps || цель} кбит/с`);
  if (activeKind === 'queue' && activeProcess) transitionQueue('seek', currentSourcePosition());
  else if (activeKind === 'screen') startScreen().catch(error => log(`Подъём битрейта: ${error.message}`));
}
function noteRemoteCongestion(force = false) {
  // Пушер, который ещё подключается к серверу, stdin не читает вовсе — это не
  // перегруженный аплинк. Раньше каждый старт эфира на свой сервер и каждый
  // переподключенный пушер давали ложное «аплинк не тянет».
  if (!remoteChannelLive || Date.now() - (rtspPushStartedAt.get('remote') || 0) < 10000) return;
  remoteDropStreak++;
  if ((!force && remoteDropStreak < 40) || Date.now() - remoteCongestionAt < 20000) return;
  remoteCongestionAt = Date.now();
  remoteDropStreak = 0;
  qualityStats.slowSpells++;
  recordStreamEvent('remote-congestion',
    'свой сервер не успевает принимать поток — лишнее до ключевого кадра выброшено, битрейт снижается',
    { bitrateKbps: bitrateKbps(sessionProfile()) });
}

// ── Метки времени по первому кадру ──────────────────────────────────────────
// Раньше метка нового продюсера назначалась в момент запуска ffmpeg, а первый
// кадр выходил через 0,5–3 с (открыть источник, поднять NVENC). Весь трек шёл
// с этим опозданием: плеер VRChat на каждом стыке недобирал данных,
// перебуферизовался и больше не догонял — задержка росла ступеньками
// («со временем всё больше»). Теперь время первого пакета = «сейчас» (но не
// раньше уже отданного), и все PTS/DTS/PCR продюсера сдвигаются на одну
// величину — звук и видео вместе, без рассинхрона.
const readPts = (b, at) => ((b[at] >> 1) & 7) * 1073741824 + b[at + 1] * 4194304 + (b[at + 2] >> 1) * 32768 + b[at + 3] * 128 + (b[at + 4] >> 1);
function writePts(b, at, value) {
  const v = ((value % TS_WRAP) + TS_WRAP) % TS_WRAP;
  b[at] = (b[at] & 0xf1) | ((Math.floor(v / 1073741824) & 7) << 1) | 1;
  b[at + 1] = Math.floor(v / 4194304) & 0xff;
  b[at + 2] = ((Math.floor(v / 32768) & 0x7f) << 1) | 1;
  b[at + 3] = Math.floor(v / 128) & 0xff;
  b[at + 4] = ((v & 0x7f) << 1) | 1;
}
const readPcr = (b, at) => b[at] * 33554432 + b[at + 1] * 131072 + b[at + 2] * 512 + b[at + 3] * 2 + (b[at + 4] >> 7);
function writePcr(b, at, value) {
  const v = ((value % TS_WRAP) + TS_WRAP) % TS_WRAP;
  b[at] = Math.floor(v / 33554432) & 0xff;
  b[at + 1] = Math.floor(v / 131072) & 0xff;
  b[at + 2] = Math.floor(v / 512) & 0xff;
  b[at + 3] = Math.floor(v / 2) & 0xff;
  b[at + 4] = (b[at + 4] & 0x7f) | ((v & 1) << 7);
}

// Режет поток продюсера ровно по 188-байтным пакетам и сдвигает его метки.
// state.target — время (с), с которого продюсер начал; известно с первого пакета.
// ── Энергия музыки для живого фона ──────────────────────────────────────────
// Маленький ffmpeg слушает только звук эфира: моно 4 кГц —
// меньше процента процессора. Громкость 20 раз в секунду уходит окнам,
// подписанным на /api/energy. Никто не слушает или эфира нет — процесса нет.
// Кормится тем же потоком, что уходит в эфир; не успевает — куски пропускаются,
// эфир от этого не ждёт никогда.
const слушателиЭнергии = new Set();
let энергияFfmpeg = null;
function кормитьЭнергию(chunk) {
  if (!слушателиЭнергии.size) return;
  if (!энергияFfmpeg) запуститьЭнергию();
  const вход = энергияFfmpeg?.stdin;
  if (вход?.writable && вход.writableLength < 512 * 1024) вход.write(chunk);
}
function запуститьЭнергию() {
  const child = spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-probesize', '500000', '-analyzeduration', '500000',
    '-f', 'mpegts', '-i', 'pipe:0', '-map', '0:a:0?', '-vn',
    '-af', 'aresample=4000', '-ac', '1', '-f', 's16le', 'pipe:1'], { windowsHide: true, stdio: ['pipe', 'pipe', 'ignore'] });
  энергияFfmpeg = child;
  child.stdin.on('error', () => {});
  let хвост = Buffer.alloc(0);
  const ОКНО = 200 * 2; // 50 мс при 4 кГц, по 2 байта
  child.stdout.on('data', chunk => {
    хвост = хвост.length ? Buffer.concat([хвост, chunk]) : chunk;
    while (хвост.length >= ОКНО) {
      let сумма = 0;
      for (let i = 0; i < ОКНО; i += 2) { const x = хвост.readInt16LE(i); сумма += x * x; }
      хвост = хвост.subarray(ОКНО);
      // Громкость всего трека (до 2 кГц), −48…−12 дБ → 0…1: фон следует за
      // музыкой целиком, а не мигает на каждый удар бочки.
      const дб = 10 * Math.log10(сумма / 200 / 1073741824 + 1e-12);
      const уровень = Math.max(0, Math.min(1, (дб + 48) / 36)).toFixed(2);
      for (const res of слушателиЭнергии) sendSse(res, `data: ${уровень}\n\n`);
    }
  });
  child.on('close', () => { if (энергияFfmpeg === child) энергияFfmpeg = null; });
  child.on('error', () => { if (энергияFfmpeg === child) энергияFfmpeg = null; });
}
function остановитьЭнергию() {
  if (!энергияFfmpeg) return;
  try { энергияFfmpeg.stdin.end(); энергияFfmpeg.kill('SIGTERM'); } catch {}
  энергияFfmpeg = null;
}

// Самая поздняя метка кадра в куске, в секундах (0 — меток нет).
function maxChunkPts(chunk) {
  let max = 0;
  for (let o = 0; o + 188 <= chunk.length; o += 188) {
    if (chunk[o] !== 0x47) continue;
    const { ptsAt } = packetTimes(chunk, o);
    if (ptsAt >= 0) max = Math.max(max, unwrapPts(readPts(chunk, ptsAt), lastRelayPts * 90000) / 90000);
  }
  return max;
}

// Где в 188-байтном пакете лежат PCR, PTS и DTS (-1 — нет).
function packetTimes(data, o) {
  const control = (data[o + 3] >> 4) & 3;
  let payload = o + 4, pcrAt = -1, ptsAt = -1, dtsAt = -1;
  if (control & 2) {
    const length = data[o + 4];
    if (length >= 7 && (data[o + 5] & 0x10)) pcrAt = o + 6;
    payload = o + 5 + length;
  }
  if ((control & 1) && (data[o + 1] & 0x40) && payload + 14 <= o + 188
    && data[payload] === 0 && data[payload + 1] === 0 && data[payload + 2] === 1) {
    const flags = data[payload + 7] >> 6;
    if (flags & 2) ptsAt = payload + 9;
    if (flags === 3) dtsAt = payload + 14;
  }
  return { pcrAt, ptsAt, dtsAt };
}

function retimeChunk(child, chunk) {
  const st = child.__ts ||= { rest: Buffer.alloc(0), delta: null, target: 0 };
  let data = st.rest.length ? Buffer.concat([st.rest, chunk]) : chunk;
  let start = 0;
  while (start + 376 < data.length && !(data[start] === 0x47 && data[start + 188] === 0x47 && data[start + 376] === 0x47)) start++;
  const usable = start + Math.floor((data.length - start) / 188) * 188;
  st.rest = Buffer.from(data.subarray(usable));
  data = data.subarray(start, usable);
  if (st.delta === null) {
    // Равняемся по самой ранней метке кадра (DTS/PTS), а не по PCR: PCR идёт
    // раньше кадров на задержку муксера, и выравнивание по нему давало дыру.
    let первая = Infinity;
    for (let o = 0; o + 188 <= data.length; o += 188) {
      if (data[o] !== 0x47) continue;
      const { ptsAt, dtsAt } = packetTimes(data, o);
      const at = dtsAt >= 0 ? dtsAt : ptsAt;
      if (at >= 0) {
        const ticks = readPts(data, at);
        первая = первая === Infinity ? ticks : Math.min(первая, unwrapPts(ticks, первая));
      }
    }
    // Кадров ещё нет (только таблицы) — копим, пока не придёт первый.
    if (первая === Infinity) {
      // Таблицы PAT/PMT до первого кадра занимают несколько пакетов. Поток
      // без меток не должен накапливаться и сканироваться заново без предела.
      if (data.length > 512 * 1024) {
        st.rest = Buffer.alloc(0);
        log('Видеопоток не содержит меток времени, останавливаю источник');
        stopProducer(child);
      } else st.rest = Buffer.concat([data, st.rest]);
      return Buffer.alloc(0);
    }
    // Ровно следующий кадр за последним отданным: lastRelayPts — максимум и по
    // звуку, так что назад не уходит ни одна дорожка. Любой запас сверху — дыра
    // в метках, которую плеер VRChat выжидает, и задержка растёт с каждым стыком.
    // Короткое опоздание запуска не должно превращаться в пропуск кадров
    // у зрителя. Оставляем до 80 мс на разброс времени инициализации FFmpeg,
    // но не переносим более длинное отставание на следующие ролики.
    const active = child === activeProcess;
    const handoff = relayHandoff(streamTimestamp(), lastRelayPts, sessionProfile().fps,
      active && standbyProcess?.cachedStandby, active && activeKind === 'queue');
    if (handoff.shiftMs) relayStartedAt += handoff.shiftMs;
    st.target = handoff.target;
    st.delta = Math.round(st.target * 90000) - первая;
  }
  for (let o = 0; o + 188 <= data.length; o += 188) {
    if (data[o] !== 0x47) continue;
    const { pcrAt, ptsAt, dtsAt } = packetTimes(data, o);
    if (pcrAt >= 0) writePcr(data, pcrAt, readPcr(data, pcrAt) + st.delta);
    if (ptsAt >= 0) writePts(data, ptsAt, readPts(data, ptsAt) + st.delta);
    if (dtsAt >= 0) writePts(data, dtsAt, readPts(data, dtsAt) + st.delta);
  }
  return data;
}

// При естественном конце файла FFmpeg может закрыться раньше, чем наступит
// время последних кадров. Сохраняем их ритм до первых данных нового источника.
let finishingProducer = null;
function pipeToRelay(child, onFirstPacket = null) {
  producerStartedAt = Date.now();
  // Сколько потока может копить получатель, который не успевает. Перезапуск
  // пушера рвёт всех его зрителей, поэтому запас большой: 8 с для своего
  // сервера (короткая просадка аплинка его не трогает) и 10 с для локального
  // MediaMTX — только чтобы зависший приёмник не съел всю память. Выкидывать
  // отдельные чанки нельзя: чанк не равен TS-пакету, зритель получал зелёные блоки.
  const секунда = Math.round(bitrateKbps(sessionProfile()) * 125);
  const допуск = { remote: Math.max(2 * 1024 * 1024, секунда * 8), local: Math.max(2 * 1024 * 1024, секунда * 10) };
  child.stdout.on('error', () => {});
  // Данные не уходят раньше своего времени. Продюсер после старта кодировщика
  // выдаёт кадры с опережением в 20–30 мс; новый трек обязан продолжать метки
  // старого, поэтому опережение переходило в следующий и копилось: +0,02–0,07 с
  // на каждое переключение, и плеер VRChat держал всё это в своём буфере как
  // задержку. Кусок придерживается, пока часы эфира не дойдут до его метки.
  const очередь = [];
  let таймер = null, последний = 0, waitingDrain = false;
  const живой = () => child === activeProcess || child === outgoingProducer || child === standbyProcess || child === finishingProducer;
  const выдать = () => {
    таймер = null;
    // Продюсер уже сменили — его придержанный хвост лёг бы поверх нового.
    if (!живой()) { очередь.length = 0; return; }
    while (!waitingDrain && очередь.length && очередь[0][0] <= Date.now() + 2) deliver(очередь.shift()[1]);
    if (waitingDrain) return;
    if (очередь.length) таймер = setTimeout(выдать, Math.max(1, очередь[0][0] - Date.now()));
    else if (child === finishingProducer) finishingProducer = null;
  };
  const send = raw => {
    if (!живой()) return;
    const chunk = retimeChunk(child, raw);
    if (!chunk.length) return;
    // В начале stdout могут прийти только таблицы TS или часть пакета.
    // Обрезаем старый поток лишь после получения первой метки нового.
    if (child === activeProcess && standbyProcess?.cachedStandby) stopStandby();
    if (child === activeProcess && outgoingProducer) releaseOutgoing();
    if (onFirstPacket && child === activeProcess) {
      onFirstPacket();
      onFirstPacket = null;
    }
    if (finishingProducer && finishingProducer !== child) finishingProducer = null;
    const метка = maxChunkPts(chunk);
    const рано = метка ? Math.min(1000, Math.max(0, (метка - streamTimestamp()) * 1000)) : 0;
    const когда = последний = Math.max(последний, Date.now() + рано);
    if (!очередь.length && когда <= Date.now() + 2) { deliver(chunk); return; }
    очередь.push([когда, chunk]);
    таймер ||= setTimeout(выдать, Math.max(1, очередь[0][0] - Date.now()));
  };
  const deliver = chunk => {
    последниеДанныеПродюсера = Date.now();
    trackRelayClock(chunk);
    кормитьЭнергию(chunk);
    // Релея может не быть те доли секунды, пока он поднимается после падения.
    // Обработчик его ошибок вешается один раз при запуске релея.
    const relayIn = relayProcess?.stdin;
    if (relayIn?.writable && !relayIn.write(chunk) && !waitingDrain) {
      // Тот же backpressure, что давал pipe(): релей не успевает — ждём его.
      waitingDrain = true;
      child.stdout.pause();
      const resume = () => {
        for (const event of ['drain', 'close', 'error']) relayIn.off(event, resume);
        waitingDrain = false;
        if (!живой()) { очередь.length = 0; return; }
        if (очередь.length && !таймер) выдать();
        if (!waitingDrain) child.stdout.resume();
      };
      for (const event of ['drain', 'close', 'error']) relayIn.once(event, resume);
    }
    for (const [id, pusher] of rtspPushProcesses) {
      const sink = pusher.stdin;
      if (!sink?.writable) continue;
      if (id === 'remote' && remoteChannelLive) { writeRemote(pusher, chunk, секунда); continue; }
      // Локальный MediaMTX тоже не должен копить хвост: он превращается в
      // задержку у зрителя. Тот же сброс до ключевого кадра, но без снижения битрейта.
      if (id === 'local') { writeRemote(pusher, chunk, секунда, false); continue; }
      if (sink.writableLength >= (допуск[id] || допуск.local)) {
        // Пушер своего сервера, который ещё подключается, stdin не читает — это
        // не перегрузка: ждём, как и noteRemoteCongestion, а не рвём по кругу.
        if (id === 'remote' && (!remoteChannelLive || Date.now() - (rtspPushStartedAt.get('remote') || 0) < 10000)) continue;
        if (id === 'remote') noteRemoteCongestion(true);
        else log('Локальный RTSP не успевает принимать поток — переподключаю его');
        pusher.kill('SIGTERM');
        continue;
      }
      sink.write(chunk);
      if (id === 'remote') remoteDropStreak = 0;
    }
  };
  child.stdout.on('data', send);
}

// ── Стык треков без замершего кадра ─────────────────────────────────────────
// Старт FFmpeg с NVENC занимает ~0,5 с. Раньше старый трек гасили сразу, и эти
// полсекунды зритель смотрел на замерший кадр. Теперь старый продолжает идти
// («уходящий»), пока новый запускается; новый начинает с метки времени на
// момент своего запуска, а старый обрезается, как только дошёл до неё. Оба
// отстают от настенных часов одинаково, поэтому стык ложится почти встык.
let outgoingProducer = null;
let handoffTimer = null;

function releaseOutgoing() {
  clearTimeout(handoffTimer); handoffTimer = null;
  const old = outgoingProducer; outgoingProducer = null;
  if (old) stopProducer(old);
}

function abortHandoff() {
  clearTimeout(naturalEndTimer);
  clearTimeout(queueStartTimer);
  releaseOutgoing();
}

// Вместо stopProducer(activeProcess) при переходе: трек уходит, но звучит.
function handOff(natural = false) {
  const old = activeProcess;
  // Отменённый до первого пакета трек не должен заговорить поверх
  // заставки или уже звучащего трека при следующем переключении.
  if (old.waitingSince) {
    clearTimeout(naturalEndTimer);
    clearTimeout(queueStartTimer);
    activeProcess = null;
    stopProducer(old);
    consumeManualTransition();
    return;
  }
  abortHandoff();
  outgoingProducer = old; activeProcess = null; activeFilterControl = null;
  const тишина = code => {
    if (outgoingProducer !== old) return;
    if (natural && code === 0) finishingProducer = old;
    releaseOutgoing();
    // У следующего трека свой таймер заставки на случай медленного открытия.
    if (natural && code === 0) return;
    if (!activeProcess && activeKind === 'queue' && !queuePaused && !stopping) startStandby(sessionProfile('queue'));
  };
  // Уходящий доиграл, а новый ещё не открылся (ролик из сети разбирается) —
  // заставка. И дольше 4 с старый не держим: человек нажал «дальше».
  old.once('close', тишина);
  handoffTimer = setTimeout(тишина, 4000);
  consumeManualTransition();
}

let relayFailures = 0;
let relayRecoveryTimer = null;

function scheduleRelayRecovery() {
  if (relayRecoveryTimer) return;
  relayFailures += 1;
  if (relayFailures > 5) {
    log('Релей эфира падает раз за разом — перестаю поднимать сам. Начните показ заново.');
    return;
  }
  relayRecoveryTimer = setTimeout(() => {
    relayRecoveryTimer = null;
    if (relayProcess || stopping || shuttingDown || !tools.ffmpeg) return;
    try {
      // Часы потока начинаются заново: прежний релей унёс их с собой.
      if (activeKind) reanchorRelay(true);
      // Заставка, пережившая релей, писала в его мёртвый stdin, а новому
      // релею startStandby её не давал («уже идёт») — канал вставал пустым.
      else { stopStandby(); ensureRelay(профильКанала()); }
    } catch (error) { log(`Восстановление канала: ${error.message}`); }
  }, Math.min(10000, 800 * relayFailures));
  relayRecoveryTimer.unref?.();
}

// Очередь пакетов на входе. В свежих сборках FFmpeg (с сентября 2026)
// -thread_queue_size стал только выходным параметром: перед -i он валит весь
// запуск («cannot be applied to input url … Error parsing options»). У друзей
// с новой сборкой из-за этого не поднимался релей — и никакая ссылка не
// работала. Один раз спрашиваем у своего ffmpeg, понимает ли он его на входе.
let входнаяОчередь = null;
function очередьВхода(размер) {
  if (входнаяОчередь === null) {
    const проба = spawnSync('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-thread_queue_size', '8', '-f', 'lavfi', '-i', 'nullsrc=s=16x16:d=0.04', '-f', 'null', '-'],
      { windowsHide: true, timeout: 8000, encoding: 'utf8' });
    входнаяОчередь = проба.status === 0;
    if (!входнаяОчередь) log('FFmpeg новой версии: очередь входа задаётся по-новому — подстраиваюсь');
  }
  return входнаяОчередь ? ['-thread_queue_size', String(размер)] : [];
}

function startRelay(profile) {
  // При смене качества старый FFmpeg ещё может дописывать свой .tmp.
  // Публичный адрес один, файлы плейлистов у процессов разные.
  const playlist = livePlaylist = join(HLS_DIR, 'live-' + crypto.randomUUID() + '.m3u8');
  hlsHealth = { ...hlsHealth, latest: '', updatedAt: 0, realtimeRatio: 0, ready: false, segmentCount: 0 };
  finishingProducer = null;
  relayProfile = { ...profile };
  // Без низкого dts_delta_threshold: один мусорный PTS из оборванного пакета
  // «компенсировался» глобальным сдвигом в минус, таймстемпы заворачивались
  // через 2^33 и AVPro ломался до resync. Непрерывность обеспечивают
  // output_ts_offset продюсеров, а не коррекции демуксера.
  const args = ['-hide_banner', '-loglevel', 'warning', '-fflags', '+genpts+discardcorrupt',
    '-probesize', '1000000', '-analyzeduration', '1000000', ...очередьВхода(1024), '-f', 'mpegts', '-i', 'pipe:0',
    '-map', '0:v:0', '-map', '0:a:0', ...relayOutputArgs(profile)];
  relayProcess = onAir(spawn('ffmpeg', args, { windowsHide: true, stdio: ['pipe', 'ignore', 'pipe'] }));
  relayProcess.stdin.on('error', error => {
    if (!stopping) log(`Канал HLS: ${error.message}`);
  });
  attachProcessLogs(relayProcess, 'HLS relay');
  const relay = relayProcess;
  relay.on('close', code => {
    // Уже запрошенные сегменты остаются доступными ещё одно окно.
    setTimeout(async () => {
      const raw = await readFile(playlist, 'utf8').catch(() => '');
      for (const name of raw.split(/\r?\n/).filter(line => /^segment-\d+\.ts$/.test(line))) {
        await rm(join(HLS_DIR, name), { force: true }).catch(() => {});
      }
      await rm(playlist, { force: true }).catch(() => {});
    }, 16000).unref();
    // Остановили сами (смена сессии, пересборка, выход) — к этому моменту
    // relayProcess уже другой или пуст. Раньше и на это писалось «релей
    // остановился», пугая человека на каждой смене качества.
    if (relayProcess !== relay) return;
    relayProcess = null; relayStartedAt = 0; relayProfile = null;
    if (stopping || shuttingDown) return;
    // Релей умер сам. Раньше его не поднимал никто: HLS и RTSP вставали
    // насовсем, сторож перезапускал трек в пустоту («Cannot read properties of
    // null»), и эфир останавливался. Спасало разве что автоснижение качества,
    // заодно без нужды урезавшее кадры до конца эфира.
    log(`Релей эфира неожиданно остановился (код ${code ?? 'нет'}) — поднимаю канал заново`);
    scheduleRelayRecovery();
  });
  setTimeout(() => { if (relayProcess === relay) relayFailures = 0; }, 20000).unref?.();
  // Пушеры перезапускаются вместе с сессией только при смене разрешения: у них
  // свой muxer, и с другим размером кадра он остался бы со старыми параметрами
  // потока. Во всех остальных случаях (fps, кодировщик, падение релея) они
  // продолжают работать — иначе каждый зритель канала отваливался бы.
  const тотЖеКадр = rtspPushQuality === profile.quality && rtspPushProcesses.size > 0;
  if (!тотЖеКадр) stopRtspPush();
  rtspPushQuality = profile.quality;
  startMediaMtx();
  if (тотЖеКадр) syncRtspPush();
  else startRtspPush();
}

function stopStandby() {
  pauseFrameProcess?.kill('SIGTERM');
  pauseFrameProcess = null;
  if (!standbyProcess) return;
  stopProducer(standbyProcess);
  standbyProcess = null;
}

function latestHlsSegment(delaySeconds = 0) {
  try {
    const segments = readdirSync(HLS_DIR).filter(name => /^segment-\d+\.ts$/i.test(name))
      .map(name => ({ path: join(HLS_DIR, name), modified: statSync(join(HLS_DIR, name)).mtimeMs }))
      .sort((left, right) => right.modified - left.modified);
    return segments[Math.min(segments.length - 1, Math.max(0, Math.round(delaySeconds)))]?.path || null;
  } catch { return null; }
}

// Стоп-кадр готовится ЗАРАНЕЕ, пока трек ещё играет: раньше сначала гасился
// продюсер, поднималась заставка «ожидание медиа», и только потом отдельным
// запуском ffmpeg доставался кадр — из-за этого пауза срабатывала с задержкой
// и с чужой картинкой посередине.
function preparePausedFrame(media, position, preferredBroadcastFrame = null, preferOriginal = false) {
  return new Promise(resolvePromise => {
    const broadcastFrameSource = preferOriginal ? null : (preferredBroadcastFrame && existsSync(preferredBroadcastFrame) ? preferredBroadcastFrame : latestHlsSegment());
    const source = broadcastFrameSource || media?.combinedUrl || media?.videoUrl;
    if (!source || (media && !media.hasVideo)) return resolvePromise(null);
    const profile = sessionProfile('queue');
    const height = profileHeight(profile);
    const width = Math.round(height * 16 / 9 / 2) * 2;
    const frameFile = join(TMP_DIR, 'pause-frame.png');
    rmSync(frameFile, { force: true });
    const seekArgs = broadcastFrameSource ? [] : ['-ss', Math.max(0, Number(position) || 0).toFixed(3)];
    const frameFilter = `${broadcastFrameSource ? 'reverse,' : ''}scale=${width}:${height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad=${width}:${height}:(ow-iw)/2:(oh-ih)/2,setsar=1`;
    const extractor = onAir(spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', ...seekArgs, '-i', source,
      '-frames:v', '1', '-vf', frameFilter,
      '-c:v', 'png', '-threads', '1', '-update', '1', '-y', frameFile],
    { windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] }));
    pauseFrameProcess = extractor;
    attachProcessLogs(extractor, 'Pause frame');
    const timer = setTimeout(() => { try { extractor.kill('SIGTERM'); } catch {} }, 4000);
    extractor.on('close', code => {
      clearTimeout(timer);
      if (pauseFrameProcess === extractor) pauseFrameProcess = null;
      resolvePromise(code === 0 && existsSync(frameFile) ? frameFile : null);
    });
  });
}

// Неподвижная картинка (заставка, стоп-кадр паузы) раньше подавалась как
// «-re -loop 1 -framerate N -i файл»: демуксер image2 на каждом кадре заново
// читал PNG с диска, декодер его распаковывал, scale масштабировал — 60 раз в
// секунду ради одной и той же картинки. Заставка идёт всегда, пока открыта
// программа, и на простое это съедало полъядра — больше, чем сам эфир трека
// (замер: 7,7 с процессора за 15 с против 0,3 с). Теперь картинка читается и
// готовится один раз, loop повторяет уже готовый кадр (сразу в формате
// кодировщика — без перевода цвета на каждом кадре), setpts ставит ровные
// метки, а realtime держит темп настенных часов вместо «-re», которому больше
// нечего читать. Проверено на выдаче в трубу: шаг меток ровно 1/fps, без рывков.
function stillFrameFilter(fps) {
  const формат = encoder.family === 'qsv' ? 'nv12' : 'yuv420p';
  return `format=${формат},loop=loop=-1:size=1:start=0,setpts=N/(${fps}*TB),realtime`;
}

function startPausedFrameProducer(frameFile) {
  const profile = sessionProfile('queue');
  stopStandby();
  const args = ['-hide_banner', '-loglevel', 'warning', '-i', frameFile,
    '-re', '-f', 'lavfi', '-i', 'anullsrc=channel_layout=stereo:sample_rate=48000', '-map', '0:v:0', '-map', '1:a:0',
    '-vf', stillFrameFilter(profile.fps), '-r', String(profile.fps), '-fps_mode', 'cfr', ...mpegTsOutputArgs(profile, { still: true })];
  const child = onAirProducer(spawn('ffmpeg', args, { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }));
  standbyProcess = child;
  pipeToRelay(child);
  attachProcessLogs(child, 'Paused frame');
  child.on('close', code => {
    if (standbyProcess !== child) return;
    standbyProcess = null;
    if (queuePaused && code && recoverEncoder(child)) startPausedFrameProducer(frameFile);
    else if (queuePaused) startStandby(profile);
  });
}

// Пауза целиком: кадр готовим при живом продюсере, затем меняем источник одним
// движением. Зритель видит замирание там же, где обычная задержка канала.
async function pauseWithFrozenFrame(generation, frameSource, preferOriginal) {
  // Перемотка сетевого ролика на паузе меняет позицию продолжения,
  // но не должна отменять остановку ещё работающего источника.
  const revision = ++pauseFrameRevision;
  const valid = () => !stopping && generation === playGeneration && queuePaused && revision === pauseFrameRevision;
  pauseFrameProcess?.kill('SIGTERM');
  const item = queue[queueIndex];
  let media = null;
  // Кадр берём из уже готового куска эфира. Разбирать ссылку через yt-dlp
  // здесь нельзя: это секунды, и пауза из-за них срабатывала с опозданием.
  // При перемотке старый HLS-фрагмент показывает предыдущую позицию.
  // Для локального файла берём кадр из новой позиции без сетевых запросов.
  const useOriginal = preferOriginal && item?.local;
  const готовыйКадр = useOriginal ? null : frameSource || latestHlsSegment();
  if (!готовыйКадр && item) {
    try { media = await resolveItem(item); }
    catch (error) { log(`Стоп-кадр: ${error.message}`); }
    if (!valid()) return;
  }
  const frameFile = await preparePausedFrame(media, pausedPosition, готовыйКадр, useOriginal).catch(() => null);
  if (!valid()) return;
  const producer = activeProcess;
  activeProcess = null;
  currentStartedAt = null;
  stopProducer(producer);
  if (frameFile) startPausedFrameProducer(frameFile);
  else startStandby(sessionProfile('queue'));
}

// Готовим секунду видео один раз для каждого профиля. В цикле копируем H.264,
// звук оставляем непрерывным, без повторения задержки AAC на каждом стыке.
const standbyClip = join(TMP_DIR, 'standby.mp4');
let standbyKey = '';
function startStandby(profile = sessionProfile(), fallback = false) {
  if (!relayProcess || standbyProcess || activeProcess || shuttingDown) return;
  const height = profileHeight(profile);
  const width = Math.round(height * 16 / 9 / 2) * 2;
  // «-re» обязателен на КАЖДОМ lavfi-входе: непейсируемый anullsrc генерирует
  // тишину со скоростью CPU, обгоняет видео на max_interleave_delta, и муксер
  // сливает аудио-таймлайн на сотни секунд вперёд — плеер ломается до resync.
  // Заставка «ожидание медиа» вместо разрывго экрана: эфир не пропадает никогда,
  // пока открыта программа, поэтому зрителю не нужно переподключаться после
  // остановки или между треками — он просто видит экран ожидания.
  const hasImage = existsSync(STANDBY_IMAGE);
  const videoInput = hasImage
    ? ['-i', STANDBY_IMAGE]
    : ['-re', '-f', 'lavfi', '-i', `color=c=0x17121f:s=${width}x${height}:r=${profile.fps}`];
  const fit = `scale=${width}:${height}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad=${width}:${height}:(ow-iw)/2:(oh-ih)/2,setsar=1`;
  const cached = hasImage && !fallback;
  const encode = producerEncodeArgs(profile, true);
  const key = JSON.stringify([width, height, profile.fps, encode]);
  if (cached && (key !== standbyKey || !existsSync(standbyClip))) {
    standbyKey = '';
    const build = inBackground(следитьЗаПроцессом(spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-y',
      '-framerate', String(profile.fps), '-i', STANDBY_IMAGE, '-vf', fit + ',loop=loop=-1:size=1:start=0',
      '-frames:v', String(profile.fps), ...encode, '-an', standbyClip],
    { windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] })));
    standbyProcess = build;
    const timeout = setTimeout(() => build.kill(), 12000);
    build.once('error', error => log(`Заставка: ${error.message}`));
    build.once('close', code => {
      clearTimeout(timeout);
      if (standbyProcess !== build) return;
      standbyProcess = null;
      if (code && recoverEncoder(build)) return startStandby(profile);
      if (code === 0) standbyKey = key;
      startStandby(profile, code !== 0 || !existsSync(standbyClip));
    });
    return;
  }
  const args = ['-hide_banner', '-loglevel', 'warning',
    ...(cached ? ['-stream_loop', '-1', '-re', '-i', standbyClip] : videoInput),
    '-re', '-f', 'lavfi', '-i', 'anullsrc=channel_layout=stereo:sample_rate=48000', '-map', '0:v:0', '-map', '1:a:0',
    ...(cached ? [] : ['-vf', hasImage ? `${fit},${stillFrameFilter(profile.fps)}` : fit,
      '-r', String(profile.fps), '-fps_mode', 'cfr']), ...mpegTsOutputArgs(profile, { still: true, copyVideo: cached })];
  const child = onAirProducer(spawn('ffmpeg', args, { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }));
  // Готовую заставку можно копировать, пока открывается новый источник.
  // При её перекодировании второй аппаратный сеанс запускать не надо.
  child.cachedStandby = cached;
  standbyProcess = child;
  pipeToRelay(child);
  attachProcessLogs(child, 'Standby');
  child.on('close', code => {
    if (standbyProcess !== child) return;
    standbyProcess = null;
    if (!cached && code && recoverEncoder(child)) return startStandby(profile);
    if (cached) {
      standbyKey = '';
      startStandby(profile, true);
    }
  });
}

function ensureRelay(profile = streamProfile()) {
  if (!relayProcess) {
    cleanHls();
    lastRelayPts = 0;
    relayStartedAt = Date.now();
    resetQualityTelemetry();
    try { startRelay(profile); }
    catch (error) { relayStartedAt = 0; relayProfile = null; throw error; }
  }
  startStandby(profile);
}

function startQueue(initialIndex = 0) {
  if (!queue.length) throw new Error('Очередь пуста. Добавьте ссылку или файл.');
  отменитьЗамеры();
  const wasLive = Boolean(activeKind);
  if (!wasLive) выбратьКодировщикЭфира();
  stopActive(false, true, true);
  stopping = false;
  activeKind = 'queue';
  currentId = null;
  currentStartedAt = null;
  queueIndex = -1;
  sourcePosition = 0;
  pausedPosition = 0;
  queuePaused = false;
  manualTransition = null;
  мгновенныхПадений = 0;
  playbackBusy = true;
  playbackRevision++;
  playGeneration++;
  try {
    const desired = профильКанала();
    // Смена источника посреди эфира перенимает формат сессии (ноль разрывов);
    // профиль применяется только при старте из простоя.
    if (relayProcess && !sameProfile(relayProfile, desired) && !wasLive) restartRelaySession(desired);
    ensureRelay(desired);
    startPublicTunnel();
  } catch (error) { activeKind = null; playbackBusy = false; throw error; }
  const generation = playGeneration;
  // Ролик запоминаем по id: за эти 180 мс очередь могли подменить (смена коллекции), и тот же номер
  // указал бы на чужой ролик. Исчез вместе со списком — играет первый из нового.
  const wantedId = queue[initialIndex]?.id;
  queueStartTimer = setTimeout(() => {
    queueStartTimer = null;
    const at = wantedId ? queue.findIndex(entry => entry.id === wantedId) : -1;
    startQueueItem(Math.max(0, Math.min(queue.length - 1, at >= 0 ? at : initialIndex)), 0, generation);
  }, 180);
}

function spawnJson(command, args, timeout = 60000) {
  return new Promise((resolvePromise, reject) => {
    // Приоритет обычный, не фоновый: через spawnJson yt-dlp разбирает ссылку
    // трека, который сейчас пойдёт в эфир, и человек ждёт его прямо сейчас —
    // в фоне под нагрузкой игры это растягивалось бы на лишние секунды заставки.
    const child = spawn(command, args, { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '', stderr = '';
    const timer = setTimeout(() => { child.kill('SIGTERM'); reject(new Error('Источник отвечает слишком долго.')); }, timeout);
    child.stdout.setEncoding('utf8'); child.stderr.setEncoding('utf8');
    child.stdout.on('data', chunk => { stdout += chunk; });
    child.stderr.on('data', chunk => { stderr += chunk; });
    child.on('error', error => { clearTimeout(timer); reject(error); });
    child.on('close', code => {
      clearTimeout(timer);
      if (code !== 0) return reject(new Error((stderr || 'Не удалось открыть источник').trim().split(/\r?\n/).pop()));
      try { resolvePromise(JSON.parse(stdout)); }
      catch { reject(new Error('Источник вернул неправильные данные.')); }
    });
  });
}

async function resolveRemoteMedia(entryUrl) {
  // Из сети берём не больше, чем уходит в эфир: при 720p/30 тянуть 4K/60 —
  // лишние мегабиты и декодирование, из-за которых эфир «не успевал».
  const профиль = профильКанала();
  const h = profileHeight(профиль), f = `[height<=${h}][fps<=${профиль.fps}]`;
  const preferred = [
    `bestvideo[vcodec^=avc1]${f}+bestaudio[acodec^=mp4a]`,
    `bestvideo[vcodec^=avc1]${f}+bestaudio`,
    `bestvideo${f}+bestaudio`,
    `bestvideo[vcodec^=avc1][height<=${h}]+bestaudio`,
    `bestvideo[height<=${h}]+bestaudio`,
    `best[height<=${h}]`,
    'best',
  ].join('/');
  const data = await spawnJson(ytdlpPath(), ['--no-warnings', '--no-playlist', '--dump-single-json',
    '-f', preferred, entryUrl], 70000);
  const formats = Array.isArray(data.requested_formats) ? data.requested_formats : [];
  const video = formats.find(format => format.vcodec && format.vcodec !== 'none');
  const audio = formats.find(format => format.acodec && format.acodec !== 'none');
  // Часть площадок отдаёт видео только со своими заголовками (Referer и
  // User-Agent). Без них прямое проигрывание упирается в 403.
  const headers = video?.http_headers || audio?.http_headers || data.http_headers || null;
  return {
    headers, title: data.title || entryUrl, duration: data.duration || null,
    videoUrl: video?.url || (data.vcodec && data.vcodec !== 'none' ? data.url : null),
    audioUrl: audio?.url || (data.acodec && data.acodec !== 'none' ? data.url : null),
    combinedUrl: formats.length ? null : data.url,
    hasVideo: Boolean(video || (data.vcodec && data.vcodec !== 'none')),
    hasAudio: Boolean(audio || (data.acodec && data.acodec !== 'none')),
  };
}

// Серия с аниме-сайта: прямую ссылку добываем каждый раз заново (живёт ~час).
async function resolveAnimeMedia(item) {
  const { url, duration } = await resolveAnime(item.sourceUrl);
  if (duration && !item.duration) { item.duration = duration; saveQueueSoon(); }
  return { title: item.title, duration: item.duration || duration, combinedUrl: /\.m3u8(\?|$)/i.test(url) ? черезПрокси(item.id, url) : url,
    videoUrl: null, audioUrl: null, headers: null, hasVideo: true, hasAudio: true };
}

// ── Свой прокси HLS для серий ───────────────────────────────────────────────
// ffmpeg не отдаёт ни кадра, пока не скачает первый кусок серии целиком:
// 2,5 МБ с CDN — около 2 с (замерено, никакие probesize не помогают). Поэтому
// серия играет через наш адрес, а первые два куска соседних серий лежат в
// памяти заранее — переход на нескачанную серию начинается сразу.
const hlsПрокси = new Map(); // id трека → { url, плейлист, кэш: Map(номер → Promise<Buffer>) }
const ПРОКСИ_КУСКОВ = 2;
function черезПрокси(id, upstream) {
  if (hlsПрокси.get(id)?.url !== upstream) hlsПрокси.set(id, { url: upstream, плейлист: null, кэш: new Map() });
  return `http://127.0.0.1:${PORT}/hls-proxy/${encodeURIComponent(id)}/index.m3u8`;
}
function плейлистПрокси(entry) {
  entry.плейлист ||= fetch(entry.url, { signal: AbortSignal.timeout(15000) })
    .then(ответ => { if (!ответ.ok) throw new Error(`плейлист серии: ответ ${ответ.status}`); return ответ.text(); })
    .then(текст => {
      const сегменты = [];
      // Вложенный плейлист (выбор качества) не проксируем — отдаём как есть, с полными адресами.
      const вложенный = текст.split(/\r?\n/).some(line => line && !line.startsWith('#') && /\.m3u8(\?|$)/i.test(line));
      const строки = текст.split(/\r?\n/).map(line => {
        if (line.startsWith('#')) return line.replace(/URI="([^"]+)"/g, (m, uri) => `URI="${new URL(uri, entry.url).href}"`);
        if (!line.trim()) return line;
        const адрес = new URL(line.trim(), entry.url).href;
        if (вложенный) return адрес;
        сегменты.push(адрес);
        return `seg/${сегменты.length - 1}.ts`;
      });
      return { текст: строки.join('\n'), сегменты };
    })
    .catch(error => { entry.плейлист = null; throw error; });
  return entry.плейлист;
}
async function прогретьНачало(id) {
  const entry = hlsПрокси.get(id);
  if (!entry) return;
  const { сегменты } = await плейлистПрокси(entry);
  for (let n = 0; n < Math.min(ПРОКСИ_КУСКОВ, сегменты.length); n++) {
    if (entry.кэш.has(n)) continue;
    const кусок = fetch(сегменты[n], { signal: AbortSignal.timeout(30000) })
      .then(ответ => { if (!ответ.ok) throw new Error(String(ответ.status)); return ответ.arrayBuffer(); })
      .then(data => Buffer.from(data));
    entry.кэш.set(n, кусок);
    await кусок.catch(() => entry.кэш.delete(n));
  }
}
async function отдатьПрокси(res, id, номер) {
  const entry = hlsПрокси.get(id);
  if (!entry) return json(res, 404, { error: 'Серия не найдена.' });
  const { текст, сегменты } = await плейлистПрокси(entry);
  if (номер === null) {
    // Без keep-alive: куски идут раз в 6 с, а сервер рвёт простаивающее соединение
    // через 5 с — ffmpeg ругался «keepalive request failed» на каждом куске.
    res.shouldKeepAlive = false;
    res.writeHead(200, { 'Content-Type': 'application/vnd.apple.mpegurl', 'Cache-Control': 'no-store' });
    return res.end(текст);
  }
  res.shouldKeepAlive = false;
  const готовый = await entry.кэш.get(номер)?.catch(() => null);
  if (готовый) {
    res.writeHead(200, { 'Content-Type': 'video/mp2t', 'Content-Length': готовый.length });
    return res.end(готовый);
  }
  if (!сегменты[номер]) return json(res, 404, { error: 'Нет такого куска.' });
  const стоп = new AbortController();
  res.on('close', () => стоп.abort());
  const ответ = await fetch(сегменты[номер], { signal: стоп.signal });
  if (!ответ.ok || !ответ.body) return json(res, 502, { error: `CDN ответил ${ответ.status}` });
  res.writeHead(200, { 'Content-Type': 'video/mp2t', ...(ответ.headers.get('content-length') ? { 'Content-Length': ответ.headers.get('content-length') } : {}) });
  Readable.fromWeb(ответ.body).on('error', () => res.destroy()).pipe(res);
}

function resolveItem(item) {
  if (item.direct) {
    return Promise.resolve({ title: item.title, duration: item.duration, combinedUrl: item.sourceUrl,
      videoUrl: null, audioUrl: null, hasVideo: true, hasAudio: true, live: Boolean(item.live) });
  }
  if (item.local) {
    return Promise.resolve({ title: item.title, duration: item.duration, combinedUrl: item.sourceUrl, videoUrl: null, audioUrl: null, hasVideo: item.hasVideo, hasAudio: item.hasAudio });
  }
  const cached = resolvedMedia.get(item.id);
  if (!cached || Date.now() - cached.createdAt > 12 * 60 * 1000) {
    const promise = (item.anime ? resolveAnimeMedia(item) : источникТрека(item).then(resolveRemoteMedia)).catch(error => { resolvedMedia.delete(item.id); throw error; });
    resolvedMedia.set(item.id, { createdAt: Date.now(), promise });
  }
  return resolvedMedia.get(item.id).promise;
}

// Треки, которые не открылись. Без этой памяти очередь долбит один и тот же
// недоступный ролик по кругу: прогрев, прямой поток, снова прогрев — журнал
// забивается, а канал дёргается. Удалённые ролики отсекаются навсегда,
// временные сбои — на минуту.
const mediaFailures = new Map();
const PERMANENT_FAILURE = /video unavailable|private video|removed by the uploader|account associated|недоступ|has been terminated|copyright/i;

function rememberMediaFailure(itemId, reason) {
  const text = String(reason || '').slice(0, 400);
  const permanent = PERMANENT_FAILURE.test(text);
  mediaFailures.set(itemId, { permanent, until: Date.now() + (permanent ? 0 : 60000), reason: text });
  const item = queue.find(entry => entry.id === itemId);
  if (permanent && item && !item.unavailable) {
    item.unavailable = true;
    saveQueue();
    log(`Трек недоступен и пропускается: ${item.title}`);
  }
  logDetail(`Ошибка трека ${item?.title || itemId}: ${text}`);
}

function mediaFailure(itemId) {
  const failure = mediaFailures.get(itemId);
  if (!failure) return null;
  if (!failure.permanent && Date.now() > failure.until) { mediaFailures.delete(itemId); return null; }
  return failure;
}

// Не всякий ролик получается положить в кеш: прямая ссылка на файл, который
// yt-dlp не понимает, отдаёт 404 при каждой попытке. Раньше это значило новый
// запуск yt-dlp на каждую смену трека — процессор дёргался каждые 13 секунд, и
// видео в эфире шло рывками при идеальном звуке. Теперь после неудачи трек
// откладывается: сначала на пять минут, потом на полчаса, потом до перезапуска.
const cacheDeclined = new Map();
const CACHE_BACKOFF = [5 * 60000, 30 * 60000, Infinity];

// Убрали трек из очереди — стираем и всё, что о нём помнили. Эти карты
// чистились лениво, только при обращении: за долгий сеанс с кучей
// добавлений-удалений в них копились записи по ушедшим трекам.
function forgetItemState(id) {
  resolvedMedia.delete(id);
  mediaFailures.delete(id);
  cacheDeclined.delete(id);
}

function declineCache(itemId, reason) {
  const было = cacheDeclined.get(itemId)?.tries || 0;
  const tries = было + 1;
  cacheDeclined.set(itemId, { tries, until: Date.now() + CACHE_BACKOFF[Math.min(tries - 1, CACHE_BACKOFF.length - 1)] });
  logDetail(`Кеш недоступен для ${itemId} (попытка ${tries}): ${String(reason).slice(0, 200)}`);
}

function cacheDeclinedNow(itemId) {
  const запись = cacheDeclined.get(itemId);
  if (!запись) return false;
  if (Date.now() > запись.until) { cacheDeclined.delete(itemId); return false; }
  return true;
}

function clearMediaFailure(itemId) {
  mediaFailures.delete(itemId);
  const item = queue.find(entry => entry.id === itemId);
  if (item?.unavailable) { item.unavailable = false; saveQueue(); }
}

// Кеш привязан к адресу ролика, а не к id записи в очереди. Раньше ключом был
// id, а загрузка сохранённого списка выдаёт каждому треку новый id — кеш не
// находился, и уборка стирала его как «чужой». Тот же клип в другом списке
// теперь сразу играет с диска.
const ключиКеша = new Map();
function cacheKey(item) {
  let key = ключиКеша.get(item.sourceUrl);
  if (!key) {
    key = 'u' + crypto.createHash('sha1').update(item.sourceUrl).digest('hex').slice(0, 24);
    ключиКеша.set(item.sourceUrl, key);
  }
  return key;
}

// Ролики, которые хранить стоит: текущая очередь и все сохранённые списки.
function нужныеКлючиКеша(прочие = collections.allItems()) {
  const keys = new Set();
  for (const item of queue) if (!item.local) keys.add(cacheKey(item));
  for (const item of прочие) if (!item.local && typeof item.sourceUrl === 'string') keys.add(cacheKey(item));
  return keys;
}

function занятыеКлючиКеша() {
  return new Set(queue.filter(item => mediaCacheJobs.has(item.id) || item.id === currentId).map(cacheKey));
}

// Кеш, собранный старыми версиями (папки по id), переносим под новые ключи —
// скачанное не пропадает.
function перенестиСтарыйКеш() {
  try {
    const имеющиеся = new Set(readdirSync(mediaCacheDir()));
    const все = queue;
    for (const item of все) {
      if (item.local || !item.id || !имеющиеся.has(String(item.id))) continue;
      const key = cacheKey(item);
      if (имеющиеся.has(key)) continue;
      try { renameSync(join(mediaCacheDir(), String(item.id)), join(mediaCacheDir(), key)); имеющиеся.add(key); } catch {}
    }
  } catch {}
}

function cachedMediaPath(key) {
  const directory = join(mediaCacheDir(), String(key));
  try {
    return readdirSync(directory).map(name => join(directory, name))
      .find(file => !/\.(part|ytdl|temp)$/i.test(file) && statSync(file).isFile() && statSync(file).size > 1024) || '';
  } catch { return ''; }
}

async function cachedMedia(item, filePath) {
  const [info, startAt] = await Promise.all([mediaInfoAsync(filePath), первыйКлючевой(filePath)]);
  return { title: item.title, duration: info.duration || item.duration, combinedUrl: filePath, videoUrl: null, audioUrl: null,
    hasVideo: info.hasVideo, hasAudio: info.hasAudio, cached: true, startAt };
}

// Скачанные серии с Kodik начинаются не с ключевого кадра: первый — на 2-й
// секунде, до него «Invalid NAL unit» и нечего показать. ffmpeg ждал его в
// реальном времени, и каждая серия выходила в эфир через ~2,2 с. Стартуем
// сразу с первого ключевого кадра. Ответ на файл запоминаем.
const ключевыеКадры = new Map();
async function первыйКлючевой(filePath) {
  if (ключевыеКадры.has(filePath)) return ключевыеКадры.get(filePath);
  const result = await spawnCollect('ffprobe', ['-v', 'quiet', '-select_streams', 'v:0', '-read_intervals', '%+8',
    '-show_entries', 'packet=pts_time,flags', '-of', 'csv=p=0', filePath], 8000).catch(() => null);
  const строка = String(result?.stdout || '').split(/\r?\n/).find(line => /,K/.test(line));
  const время = строка ? Number(строка.split(',')[0]) : 0;
  const startAt = Number.isFinite(время) && время > 0.3 && время < 8 ? время : 0;
  ключевыеКадры.set(filePath, startAt);
  return startAt;
}

// На тесном диске кеш ужимается: иначе он доедает остаток места, а без места
// ffmpeg не может дописывать сегменты и эфир встаёт рывками.
function mediaCacheLimit() {
  const ГБ = 1024 * 1024 * 1024;
  const заданный = Number(config.cacheLimitGb) || 0;
  if (заданный > 0) return заданный * ГБ;
  // «Авто»: храним, пока есть место, оставляя диску 15 ГБ запаса (иначе
  // ffmpeg встанет на записи сегментов), но не больше 100 ГБ. Раньше было
  // 4 ГБ — на списке из 170 клипов кеш вытеснял сам себя по кругу.
  if (freeDiskMb === null) return 4 * ГБ;
  const кеш = (storageInfo.sizeMb || 0) * 1024 * 1024;
  return Math.max(ГБ, Math.min(100 * ГБ, кеш + Math.max(0, freeDiskMb * 1024 * 1024 - 15 * ГБ)));
}

// Регулярная уборка: кеш по лимиту, папки удалённых треков, ненужные превью
// и временные файлы. Без неё мусор копился до конца свободного места.
function cleanupStorage() {
  trimMediaCache();
  обновитьГотовые();
  storageInfo = { ...storageInfo, sizeMb: mediaCacheSizeMb() };
  listDrives().then(drives => { storageInfo = { ...storageInfo, drives }; }).catch(() => {});
  // Кеш и превью неактивных коллекций тоже нужны: их роликов в очереди сейчас нет.
  const прочие = collections.allItems();
  const alive = new Set([...queue, ...прочие].map(item => String(item.id)));
  for (const item of [...queue, ...прочие]) { const m = /^\/thumbs\/([^/?]+)\.jpg/.exec(item.thumbnail || ''); if (m) alive.add(decodeURIComponent(m[1])); }
  try {
    // Удаляем только то, чего нет ни в очереди, ни в одном сохранённом списке.
    const нужные = нужныеКлючиКеша(прочие), занятые = занятыеКлючиКеша();
    for (const name of readdirSync(mediaCacheDir())) {
      if (нужные.has(name) || занятые.has(name)) continue;
      rmSync(join(mediaCacheDir(), name), { recursive: true, force: true });
    }
  } catch {}
  try {
    for (const name of readdirSync(THUMB_DIR)) {
      if (!alive.has(name.replace(/\.[a-z0-9]+$/i, ''))) rmSync(join(THUMB_DIR, name), { force: true });
    }
  } catch {}
}

let storageInfo = { sizeMb: 0, drives: [] };
перенестиСтарыйКеш();

function mediaCacheSizeMb() {
  try {
    let total = 0;
    for (const name of readdirSync(mediaCacheDir())) {
      const directory = join(mediaCacheDir(), name);
      try { for (const file of readdirSync(directory)) total += statSync(join(directory, file)).size; } catch {}
    }
    return Math.round(total / 1048576);
  } catch { return 0; }
}

function trimMediaCache(maxBytes = mediaCacheLimit()) {
  try {
    const entries = readdirSync(mediaCacheDir()).flatMap(name => {
      const directory = join(mediaCacheDir(), name);
      try {
        const files = readdirSync(directory).map(file => join(directory, file)).filter(file => statSync(file).isFile());
        return [{ directory, size: files.reduce((sum, file) => sum + statSync(file).size, 0), modified: statSync(directory).mtimeMs }];
      } catch { return []; }
    });
    // Вытесняем сначала то, чего нет в очереди, потом давно не игранное.
    // Ближайшие треки (их прогрев только что скачал) не трогаем вовсе.
    const вОчереди = new Set(queue.filter(item => !item.local).map(cacheKey));
    const ближайшие = new Set(ближайшиеТреки(PREFETCH_AHEAD).map(cacheKey));
    const занятые = занятыеКлючиКеша();
    entries.sort((left, right) => (вОчереди.has(basename(left.directory)) - вОчереди.has(basename(right.directory))) || left.modified - right.modified);
    let total = entries.reduce((sum, entry) => sum + entry.size, 0);
    for (const entry of entries) {
      if (total <= maxBytes) break;
      const key = basename(entry.directory);
      if (занятые.has(key) || ближайшие.has(key)) continue;
      rmSync(entry.directory, { recursive: true, force: true }); total -= entry.size;
      готовыеВКеше.delete(key);
    }
  } catch {}
}

function downloadRemoteMedia(item) {
  const existing = cachedMediaPath(cacheKey(item));
  if (existing) {
    // Касаемся папки: уборка по месту вытесняет давно не игранное первым.
    try { const now = new Date(); utimesSync(join(mediaCacheDir(), cacheKey(item)), now, now); } catch {}
    return cachedMedia(item, existing).catch(() => {
      try { rmSync(join(mediaCacheDir(), cacheKey(item)), { recursive: true, force: true }); } catch {}
      return startCacheDownload(item);
    });
  }
  return startCacheDownload(item);
}

function скачаноДляСтатуса(id) {
  const item = queue.find(entry => entry.id === id);
  if (!item || item.local || item.direct) return 1;
  if (готовыеВКеше.has(cacheKey(item)) && !mediaCacheJobs.has(id)) return 1;
  return Math.round((скачаноДоля.get(id) || 0) * 1000) / 1000;
}

function startCacheDownload(item) {
  if (mediaCacheJobs.has(item.id)) return mediaCacheJobs.get(item.id);
  const directory = join(mediaCacheDir(), cacheKey(item));
  mkdirSync(directory, { recursive: true });
  let promise;
  // У серии с аниме-сайта yt-dlp качает не страницу, а свежую прямую ссылку.
  const источник = item.anime ? resolveAnime(item.sourceUrl).then(media => media.url) : источникТрека(item);
  promise = источник.then(sourceUrl => new Promise((resolvePromise, reject) => {
    log(`Буферизация трека: ${item.title}`);
    // Во время эфира качаем бережно: четыре потока на полной скорости забивают
    // канал, и картинка у зрителя начинает отставать, хотя сам поток исправен.
    const эфирИдёт = Boolean(activeKind);
    const height = profileHeight(профильКанала());
    const args = ['--no-warnings', '--no-playlist', '--newline', '--retries', '8', '--fragment-retries', '8',
      '--concurrent-fragments', эфирИдёт ? '1' : '4', ...(эфирИдёт ? ['--limit-rate', '4M'] : []),
      // «<=?» пропускает и форматы без известной высоты: у прямых файлов и
      // страниц, разобранных общим разборщиком, её нет, и строгое «<=» давало
      // «Requested format is not available» — такие ролики не кешировались никогда.
      '--socket-timeout', '20', '-f',
      `bv*[vcodec^=avc1][height<=?${height}]+ba[ext=m4a]/b[ext=mp4][height<=?${height}]/best[height<=?${height}]`,
      '--merge-output-format', 'mp4', '--remux-video', 'mp4', '-o', join(directory, 'source.%(ext)s'), sourceUrl];
    const child = inBackground(spawn(ytdlpPath(), args, { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }));
    mediaCacheProcesses.set(child, item.id);
    const доля = downloadShare();
    скачаноДоля.set(item.id, 0);
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', chunk => { for (const line of chunk.split('\n')) { const d = доля(line); if (d !== null) скачаноДоля.set(item.id, Math.max(скачаноДоля.get(item.id) || 0, d)); } });
    let stderr = '';
    child.stderr.setEncoding('utf8'); child.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(-16000); });
    child.on('error', reject);
    child.on('close', code => {
      mediaCacheProcesses.delete(child);
      // Загрузку оборвали мы сами (старт эфира, переход по треку) — это не
      // отказ источника. Раньше такой обрыв записывался в неудачи кеша, и
      // ролик, прогревавшийся к эфиру, от нажатия «Старт» переставал качаться
      // на 5 минут, потом на полчаса, потом до перезапуска — и шёл напрямую из сети.
      if (cancelledCacheDownloads.has(child)) {
        cancelledCacheDownloads.delete(child);
        return reject(Object.assign(new Error('Загрузка остановлена.'), { cancelled: true }));
      }
      if (code !== 0) return reject(new Error((stderr || `yt-dlp завершился с кодом ${code}`).trim().split(/\r?\n/).pop()));
      const file = cachedMediaPath(cacheKey(item));
      if (!file) return reject(new Error('Загруженный файл не найден.'));
      cachedMedia(item, file).then(resolvePromise, reject);
    });
  })).then(async media => {
    log(`Трек буферизирован: ${item.title}`); готовыеВКеше.add(cacheKey(item));
    if (activeKind) {
      // Во время эфира учитываем только новый файл, не обходим весь диск.
      const file = await stat(media.combinedUrl).catch(() => null);
      if (file) storageInfo.sizeMb += Math.ceil(file.size / 1048576);
    } else {
      trimMediaCache();
      storageInfo = { ...storageInfo, sizeMb: mediaCacheSizeMb() };
    }
    return media;
  }).finally(() => { скачаноДоля.delete(item.id); if (mediaCacheJobs.get(item.id) === promise) mediaCacheJobs.delete(item.id); });
  mediaCacheJobs.set(item.id, promise);
  return promise;
}

// Долгие ролики не буферизуем: фильм на два часа — это гигабайты, и эфир
// стоял в ожидании, пока yt-dlp тянет файл целиком. Такие играем прямо из сети.
const CACHE_MAX_SECONDS = 25 * 60;

function stableQueueMedia(item) {
  if (item.local) return resolveItem(item);
  // Живой поток скачать нельзя: он бесконечный. Играем напрямую.
  if (item.live) return resolveItem(item);
  const готовый = cachedMediaPath(cacheKey(item));
  // Прямая ссылка на файл — это уже готовый mp4. Гонять его через yt-dlp
  // бессмысленно: тот разбирает страницы, а не файлы, и на таких ссылках
  // просто падает с 404. Играем прямо из сети.
  if (!готовый && item.direct) return resolveItem(item);
  // Ещё не скачан — не ждём загрузку (раньше до 20 с заставки): включаем сразу
  // из сети, как в браузере, а на диск он докачивается фоном к следующему разу.
  if (!готовый) {
    if (!cacheDeclinedNow(item.id) && !(Number(item.duration) > CACHE_MAX_SECONDS)) {
      downloadRemoteMedia(item).then(() => clearMediaFailure(item.id)).catch(error => {
        // Загрузку оборвал старт эфира или переход — докачиваем чуть позже,
        // иначе играющий ролик так и оставался только в сети.
        if (error.cancelled) {
          setTimeout(() => { if (queue.includes(item) && !cachedMediaPath(cacheKey(item))) downloadRemoteMedia(item).catch(() => {}); }, 3000);
          return;
        }
        logDetail(`Буфер не собрался для «${item.title}»: ${error.message}`);
        declineCache(item.id, error.message);
      });
    }
    return resolveItem(item);
  }
  return downloadRemoteMedia(item).then(media => { clearMediaFailure(item.id); return media; }).catch(error => {
    if (error.cancelled) return resolveItem(item);
    // Прямой поток YouTube живёт минуты и часто отдаёт 403 — на него
    // переключаемся молча, но причину пишем в файл для разбора.
    logDetail(`Буфер не собрался для «${item.title}»: ${error.message}`);
    declineCache(item.id, error.message);
    if (/403|forbidden|unavailable|private/i.test(String(error.message))) rememberMediaFailure(item.id, error.message);
    return resolveItem(item);
  });
}

const cancelledCacheDownloads = new WeakSet();

function stopMediaCacheDownloads() {
  for (const [child, itemId] of mediaCacheProcesses) {
    mediaCacheJobs.delete(itemId);
    cancelledCacheDownloads.add(child);
    try { child.kill('SIGTERM'); } catch {}
  }
  mediaCacheProcesses.clear();
}

function preloadNext(index) {
  // prefetchQueue уже берёт следующие треки — отдельный вызов на соседний
  // ролик только дублировал работу.
  if (queue.length) prefetchQueue(index);
  заранееРазобрать(index);
}

// Пока соседний ролик не скачан, переход на него ждал разбора ссылки (у серий
// аниме ~2 с, у YouTube 2–4 с) — и лишь потом ffmpeg начинал открывать сеть.
// Разбираем соседей сразу при старте трека, а следующий — ещё раз за 90 с до
// конца: разбор живёт 12 минут, серия дольше. Скачанные не трогаем.
let таймерРазбора = null;
function заранееРазобрать(index) {
  clearTimeout(таймерРазбора);
  const сосед = i => {
    const item = queue[(i + queue.length) % queue.length];
    if (!item || item.local || item.direct || item.live || item.unavailable || item.id === currentId) return null;
    if (cachedMediaPath(cacheKey(item)) || mediaFailure(item.id)?.permanent) return null;
    return item;
  };
  const разобрать = item => { if (item) resolveItem(item).then(() => item.anime && прогретьНачало(item.id)).catch(() => {}); };
  const следующий = сосед(index + 1), прошлый = index > 0 || config.loopMode === 'all' ? сосед(index - 1) : null;
  // Куски в памяти держим только у соседей: остальное — лишние мегабайты.
  const оставить = new Set([currentId, следующий?.id, прошлый?.id]);
  for (const [id, entry] of hlsПрокси) if (!оставить.has(id)) entry.кэш.clear();
  разобрать(следующий);
  разобрать(прошлый);
  const осталось = (Number(currentDuration) || 0) - sourcePosition;
  if (осталось > 12 * 60) {
    таймерРазбора = setTimeout(() => { if (activeKind === 'queue' && queueIndex === index) разобрать(сосед(index + 1)); }, (осталось - 90) * 1000);
    таймерРазбора.unref?.();
  }
}

// Переключение на трек, который ещё не скачан, стоит секунд: yt-dlp сначала
// разбирает ссылку, потом качает. Поэтому фоном держим наготове ближайшие
// треки — тогда «следующий», клик по списку и повтор идут из локального файла
// и переключаются мгновенно. Всю очередь качать нельзя: на плейлисте в полсотни
// роликов это часы работы yt-dlp фоном, и эфир от такой нагрузки дёргается.
const PREFETCH_AHEAD = 10;
const ПРОГРЕВ_СЕРИЙ = 3;

// Ближайшие по порядку воспроизведения треки из сети, начиная со следующего.
function ближайшиеТреки(count, fromIndex = queueIndex) {
  const out = [];
  for (let шаг = 0; шаг < Math.min(count, queue.length); шаг++) {
    const item = queue[(Math.max(0, fromIndex) + шаг) % queue.length];
    if (item && !item.local) out.push(item);
  }
  return out;
}
// Паузы между остановкой прежнего источника и запуском следующего. Числа
// подобраны замерами: меньше — ffmpeg не успевает освободить устройство
// захвата, больше — переход становится заметен глазу.
const ПАУЗА_ПЕРЕХОДА = 40;
const ПАУЗА_ОЧЕРЕДИ = 25;
const ПАУЗА_ПОВТОРА = 120;

let prefetching = false;
let prefetchPending = null;
let одинаковыхОшибок = 0, прошлаяОшибка = '';
async function prefetchQueue(fromIndex = queueIndex) {
  if (!queue.length) return;
  // Просьбу прогреть, пришедшую посреди прогрева, не теряем: её шлёт старт
  // трека, а старт эфира как раз обрывает текущие загрузки — и без повтора
  // ближайшие ролики оставались некешированными до следующей смены трека.
  if (prefetching) { prefetchPending = fromIndex; return; }
  prefetching = true;
  try {
    // Сначала ближайшие 10 — целиком, чтобы переключения шли с диска. Потом
    // фоном вся остальная очередь, пока кешу хватает места: так к середине
    // списка всё уже лежит локально и ждать не приходится вовсе.
    const ближайшие = ближайшиеТреки(queue.length, fromIndex);
    for (const [номер, item] of ближайшие.entries()) {
      if (shuttingDown) return;
      if (freeDiskMb !== null && freeDiskMb < 3000) break;
      if (activeKind && storageInfo.sizeMb * 1048576 >= mediaCacheLimit()) break;
      if (номер >= PREFETCH_AHEAD && (storageInfo.sizeMb || 0) * 1024 * 1024 > mediaCacheLimit() * 0.9) break;
      // Пометка «недоступен» живёт в queue.json, а память об ошибках — только до
      // перезапуска: без этой проверки каждый запуск заново гонял yt-dlp по
      // удалённому ролику.
      if (!item || item.local || item.direct || item.live || item.unavailable || item.id === currentId) continue;
      // Серии по 350 МБ: весь сериал на 366 серий — это 120 ГБ и часы загрузки.
      // Качаем только ближайшие три, остальные играют прямо с сайта (с
      // перемоткой, как в браузере), а к своему времени подкачаются сами.
      if (item.anime && номер >= ПРОГРЕВ_СЕРИЙ) continue;
      if (cachedMediaPath(cacheKey(item)) || cacheDeclinedNow(item.id) || mediaFailure(item.id)) continue;
      if (!queue.some(entry => entry.id === item.id)) continue;
      // Прогрев качает по одному и ждёт каждый: stableQueueMedia для
      // нескачанного сразу отдаёт сеть и не ждёт загрузку — всё качалось бы разом.
      if (Number(item.duration) > CACHE_MAX_SECONDS) continue;
      try { await downloadRemoteMedia(item); clearMediaFailure(item.id); }
      catch (error) {
        // Загрузку оборвали мы сами (старт эфира, переход) — это не отказ
        // источника: откладывать ролик на 5 минут нельзя, прогрев вернётся сам.
        if (error.cancelled) continue;
        declineCache(item.id, error.message);
        // Одна и та же ошибка у нескольких роликов подряд — это не ролики, а
        // общая причина (сайт, сеть, загрузчик). Говорим один раз и понятно,
        // а не строчкой на каждую из двадцати серий.
        const суть = String(error.message).replace(/https?:\/\/\S+/g, '').trim();
        одинаковыхОшибок = суть === прошлаяОшибка ? одинаковыхОшибок + 1 : 1;
        прошлаяОшибка = суть;
        if (одинаковыхОшибок <= 2) log(`Не удалось заранее скачать «${item.title}»: ${error.message.slice(0, 200)} — ролик сыграет прямо из сети`);
        if (одинаковыхОшибок === 3) {
          log(`Прогрев остановлен: у нескольких роликов подряд одна ошибка («${суть.slice(0, 120)}»). Ролики будут играть из сети; проверьте ссылку или интернет`);
          break;
        }
      }
    }
  } finally {
    одинаковыхОшибок = 0; прошлаяОшибка = '';
    prefetching = false;
    if (prefetchPending !== null && !shuttingDown) {
      const следующий = prefetchPending;
      prefetchPending = null;
      prefetchQueue(следующий).catch(() => {});
    }
  }
}

// Декодирование отдаём видеокарте: при неудаче ffmpeg сам возвращается к
// программному пути, поэтому флаг безопасен для любых источников.
// Декодирование на видеокарте. После отката «до конца эфира без видеокарты»
// (она перестала выдавать кадры) декодируем процессором: на части драйверов
// AMD зависает и декодер d3d11va, а не только кодировщик.
let безВидеокарты = false;
const HWACCEL = () => (gpuAllowed() && !безВидеокарты ? ['-hwaccel', 'auto'] : []);
// Сетевой вход: -reconnect срабатывает только на ошибку, а подвисший сегмент
// (Rutube через VPN) FFmpeg ждал молча — кадры вставали, сторож перезапускал
// трек каждые 45 с. Таймаут чтения 15 с превращает зависание в ошибку и
// переподключение.
const СЕТЕВОЙ_ВХОД = ['-rw_timeout', '15000000', '-reconnect', '1', '-reconnect_streamed', '1', '-reconnect_delay_max', '3'];

// Порты для zmq берём у системы: расчёт от PORT пересекался у двух копий
// программы, zmq не мог занять порт, и FFmpeg падал на старте трека.
function freePort() {
  return new Promise((resolvePromise, reject) => {
    const probe = netCreateServer(); probe.unref(); probe.on('error', reject);
    probe.listen(0, '127.0.0.1', () => { const { port } = probe.address(); probe.close(() => resolvePromise(port)); });
  });
}

async function nextFilterControl() {
  return { videoPort: await freePort(), audioPort: await freePort() };
}

// Фильтр zmq в FFmpeg — REP-сокет. Говорим с ним сами по ZMTP 3.0 (NULL, без
// шифрования): приветствие, READY, запрос из пустого разделителя и текста.
// Раньше для этого запускался отдельный .NET-помощник на 25 МБ — ~300 мс на
// каждую команду и лишний вес в установщике.
function zmqFrame(flags, body) {
  if (body.length < 256) return Buffer.concat([Buffer.from([flags, body.length]), body]);
  const head = Buffer.alloc(9); head[0] = flags | 2; head.writeBigUInt64BE(BigInt(body.length), 1);
  return Buffer.concat([head, body]);
}

function zmqRequest(port, text, timeoutMs = 1500) {
  return new Promise((resolvePromise, reject) => {
    const socket = netConnect(port, '127.0.0.1');
    const greeting = Buffer.alloc(64); greeting[0] = 0xff; greeting[9] = 0x7f; greeting[10] = 3; greeting.write('NULL', 12);
    const ready = Buffer.from('\x05READY\x0bSocket-Type\x00\x00\x00\x03REQ', 'latin1');
    let buffer = Buffer.alloc(0), greeted = false;
    const finish = (error, value) => { clearTimeout(timer); socket.destroy(); error ? reject(error) : resolvePromise(value); };
    const timer = setTimeout(() => finish(new Error('FFmpeg не ответил на команду')), timeoutMs);
    socket.on('error', error => finish(error));
    socket.on('connect', () => socket.write(greeting));
    socket.on('data', chunk => {
      buffer = Buffer.concat([buffer, chunk]);
      if (!greeted) {
        if (buffer.length < 64) return;
        buffer = buffer.subarray(64); greeted = true;
        socket.write(Buffer.concat([zmqFrame(4, ready), zmqFrame(1, Buffer.alloc(0)), zmqFrame(0, Buffer.from(text))]));
      }
      while (buffer.length >= 2) {
        const flags = buffer[0], head = flags & 2 ? 9 : 2;
        if (buffer.length < head) return;
        const size = flags & 2 ? Number(buffer.readBigUInt64BE(1)) : buffer[1];
        if (buffer.length < head + size) return;
        const body = buffer.subarray(head, head + size); buffer = buffer.subarray(head + size);
        // Команды (READY) и пустой разделитель пропускаем; ответ — последний кадр.
        if (!(flags & 4) && !(flags & 1) && size) return finish(null, body.toString());
      }
    });
  });
}

async function sendFilterCommand(port, target, command, value) {
  if (!port) throw new Error('Медиапоток ещё не готов к настройке.');
  const reply = await zmqRequest(port, `${target} ${command} ${value}`);
  if (!/^0\s/.test(reply)) throw new Error(`FFmpeg не принял настройку: ${reply.slice(0, 120)}`);
}

// Скорость и громкость меняются командой в уже идущий FFmpeg — без разрыва.
// Не вышло (FFmpeg без zmq, трек ещё открывается) — прежний путь: перезапуск
// трека с той же позиции. Позицию берём ДО смены скорости в настройках.
async function applyMediaLive(hot, position, speedChanged = false) {
  // Пока команда шла, трек мог смениться или встать на паузу — тогда позицию
  // не трогаем: она уже чужая.
  const child = activeProcess, generation = playGeneration;
  // Во время стыка параметры уже сохранены и попадут в новый FFmpeg.
  // Перемотка здесь отменила бы ожидающий переход к следующему треку.
  if (!child) return;
  const тотЖе = () => activeProcess === child && generation === playGeneration && !queuePaused;
  try {
    await hot();
    if (speedChanged && тотЖе() && !child.waitingSince) {
      sourcePosition = position;
      currentStartedAt = Date.now();
      scheduleNaturalEnd(child);
    }
  }
  catch (error) {
    if (!тотЖе()) return;
    if (activeFilterControl) log(`Настройка на лету не прошла (${error.message}) — перезапускаю трек с той же позиции`);
    transitionQueue('seek', position);
  }
}

async function hotMediaVolume(volume) {
  const control = activeFilterControl;
  if (!control || control.child !== activeProcess) throw new Error('Медиапоток ещё не готов к настройке.');
  await sendFilterCommand(control.audioPort, 'volume@media_volume', 'volume', Number(volume).toFixed(3));
}

async function hotMediaSpeed(speed) {
  const control = activeFilterControl;
  if (!control || control.child !== activeProcess) throw new Error('Медиапоток ещё не готов к настройке.');
  await Promise.all([
    sendFilterCommand(control.audioPort, 'atempo@media_tempo', 'tempo', Number(speed).toFixed(3)),
    sendFilterCommand(control.videoPort, 'setpts@media_pts', 'expr', setptsExpression(speed)),
  ]);
}

function queueProducerArgs(media, timestampOffset, seekPosition = 0, control = null, item = null) {
  const profile = sessionProfile('queue');
  const font = subtitleFont(process.platform, existsSync, process.env);
  return buildQueueProducerArgs({ media, timestampOffset, seekPosition, control, profile,
    speed: config.playbackSpeed, volume: config.mediaVolume, encodeArgs: producerEncodeArgs(profile), dropPriming: ffmpegCanDropPriming,
    hwaccel: HWACCEL(), inputQueue: очередьВхода, netInput: СЕТЕВОЙ_ВХОД,
    // Дорожки и субтитры относятся к файлу целиком — у раздельных видео/звук-потоков их нет.
    subtitle: item?.subtitle || null, subStyle: item?.subStyle || 'normal', audioTrack: item?.audioTrack || 0,
    platform: process.platform, fontName: font.fontName, fontsDir: font.fontsDir });
}

let мгновенныхПадений = 0;

async function startQueueItem(index, position = 0, generation = playGeneration, retry = 0) {
  if (stopping || generation !== playGeneration || preparingNext || activeProcess || queuePaused || !queue.length) return;
  playbackBusy = true;
  preparingNext = true;
  queueIndex = Math.max(0, Math.min(queue.length - 1, index));
  let item = queue[queueIndex];
  // Пропавший локальный файл перед запуском проверяем заново (без блокировки:
  // отключённый сетевой диск отвечает секундами). Нет файла — пропускаем, как
  // и ролик, удалённый с сайта; появился — играем. Перепроверяется только
  // пометка «файла нет»: файл, который не прочитал ffprobe, от повторного
  // access() целым не станет, и раньше он снова срывал эфир.
  let файлаНет = false;
  try {
    if (item?.local && item.missing) {
      // Заставку поднимаем до ожидания диска: сетевая папка может молчать
      // десятки секунд, и всё это время у релея не было бы источника.
      if (!activeProcess && !outgoingProducer && !queuePaused) startStandby(sessionProfile('queue'));
      файлаНет = await access(item.sourceUrl).then(() => false, () => true);
      // Пока ждали диск, могли нажать «Стоп», паузу или выбрать другой трек.
      if (generation !== playGeneration) return;
      if (stopping || queuePaused || manualTransition) {
        preparingNext = false;
        return consumeManualTransition(generation);
      }
      if (файлаНет) log(`Файл недоступен и пропускается: ${item.title}`);
      else { item.missing = false; item.unavailable = false; saveQueue(); }
    } else if (item?.local && item.unavailable) файлаНет = true;
  } catch (error) {
    // Без этого исключение здесь оставляло preparingNext навсегда поднятым,
    // и очередь молча переставала реагировать на любые переключения.
    if (generation !== playGeneration) return;
    preparingNext = false;
    log(`Подготовка трека: ${error.message}`);
    return;
  }
  // Недоступный трек не пытаемся открыть: ищем ближайший рабочий дальше, а при
  // повторе всей очереди — по кругу. Раньше недоступные треки в хвосте
  // останавливали эфир, хотя в начале очереди было что играть.
  if (item && (файлаНет || mediaFailure(item.id)?.permanent)) {
    const рабочий = entry => !mediaFailure(entry.id)?.permanent && !(entry.local && entry.unavailable);
    const порядок = queue.map((entry, index) => index).filter(index => index > queueIndex);
    if (config.loopMode === 'all') порядок.push(...queue.map((entry, index) => index).filter(index => index < queueIndex));
    const workable = порядок.find(index => рабочий(queue[index])) ?? -1;
    preparingNext = false;
    if (workable >= 0) return startQueueItem(workable, 0, generation);
    log('В очереди не осталось доступных треков');
    return stopActive();
  }
  currentId = item.id;
  currentStartedAt = null;
  currentDuration = item.duration || null;
  sourcePosition = Math.max(0, Number(position) || 0);
  pausedPosition = sourcePosition;
  queuePaused = false;
  log(`Подготовка: ${item.title}`);
  const началоПодготовки = Date.now();
  // Перемотка и переход заставку не поднимают — рассчитано на то, что источник
  // откроется за доли секунды. Но разбор ссылки или докачка идут секундами, и
  // всё это время релею нечего слать: край замирал, сторож принимал это за
  // фриз — снижал качество до конца эфира и пересобирал канал. Если источник
  // не готов быстро, на это время показываем заставку.
  const заставка = setTimeout(() => {
    if (generation === playGeneration && !activeProcess && !outgoingProducer && !queuePaused && !stopping) startStandby(sessionProfile('queue'));
  }, 500);
  try {
    // Ждать источник бесконечно нельзя: пока висит preparingNext, любое
    // переключение молча игнорируется — именно так эфир и «зависал намертво».
    // Не уложились — играем прямо из сети, а докачка идёт своим чередом.
    // Таймер обязательно снимается: без этого он срабатывал даже после
    // удачного старта — на каждом треке лишний разбор ссылки через yt-dlp,
    // строка в журнале и рывок в эфире ровно через двадцать секунд.
    // Перемотка или продолжение трека, который уже играет напрямую, пока его
    // докачка ещё идёт, не должны снова ждать эту докачку по 20 секунд: он
    // уже доказал, что готовится долго, и прямая ссылка на него уже разобрана.
    const ждать = sourcePosition > 0 && mediaCacheJobs.has(item.id) ? 1500 : 20000;
    let запасной = null;
    const media = await Promise.race([
      stableQueueMedia(item).then(результат => { clearTimeout(запасной); запасной = null; return результат; }),
      new Promise((resolvePromise, rejectPromise) => {
        запасной = setTimeout(() => {
          запасной = null;
          log(`Источник «${item.title}» готовится дольше обычного — включаю напрямую`);
          resolveItem(item).then(resolvePromise, rejectPromise);
        }, ждать);
      }),
    ]).finally(() => { if (запасной) { clearTimeout(запасной); запасной = null; } });
    const control = ffmpegHasZmq ? await nextFilterControl().catch(() => null) : null;
    if (stopping || generation !== playGeneration || queuePaused) return;
    // A seek/jump issued while yt-dlp was resolving supersedes this item.
    if (manualTransition) return;
    currentDuration = media.duration || item.duration || null;
    if (!sourcePosition && media.startAt) sourcePosition = pausedPosition = media.startAt;
    if (!standbyProcess?.cachedStandby) stopStandby();
    const offset = markProducerTimestamp(nextProducerTimestamp());
    const child = onAirProducer(spawn('ffmpeg', queueProducerArgs(media, offset, sourcePosition, control, item), { windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }));
    child.videoKbps = bitrateKbps(sessionProfile('queue'));
    activeProcess = child;
    activeFilterControl = control && { ...control, child };
    child.waitingSince = Date.now();
    child.startTimeoutMs = item.local || media.cached ? 12000 : 30000;
    pipeToRelay(child, () => {
      currentStartedAt = Date.now();
      child.startupMs = currentStartedAt - child.waitingSince;
      child.waitingSince = 0;
      playbackBusy = false;
      scheduleNaturalEnd(child);
      log(`Сейчас играет: ${item.title} — в эфире через ${((currentStartedAt - началоПодготовки) / 1000).toFixed(1)} с`);
    });
    attachProcessLogs(child, 'Track');
    preloadNext(queueIndex);
    child.on('close', (exitCode, signal) => {
      // В Linux убитый сигналом процесс закрывается с кодом null: это авария
      // (например, OOM-killer), а не конец файла.
      const code = child.startTimedOut ? 1 : exitCode ?? (signal ? 1 : 0);
      // A rapid seek/jump may already have replaced this producer.  In that
      // case its late close event must not advance or stop the new track.
      if (activeProcess !== child) return;
      clearTimeout(naturalEndTimer);
      const ranFor = currentStartedAt ? (Date.now() - currentStartedAt) / 1000 : 0;
      if (code === 0 && !manualTransition && !stopping && !queuePaused && generation === playGeneration) {
        finishingProducer = child;
      }
      activeProcess = null;
      if (activeFilterControl?.child === child) activeFilterControl = null;
      currentStartedAt = null;
      if (stopping || generation !== playGeneration) return;
      // На паузе показом занимается pauseWithFrozenFrame. Без этой проверки
      // закрытие продюсера принималось за «трек доиграл» и эфир мог встать.
      if (queuePaused) return;
      if (manualTransition) return consumeManualTransition(generation);
      playbackBusy = false;
      if (child.startTimedOut && (item.local || media.cached) && encoder.hardware && !stopping && !shuttingDown) {
        logEvent('warn', 'ffmpeg', 'ENC_FALLBACK_CPU', 'Затянулся запуск локального видео. Пробую тот же кадр на процессоре.', 'VRC-GPU-001');
        encoder = CPU_ENCODER;
        безВидеокарты = true;
        прошлыйКодировщик = encoder.label;
        playbackBusy = true;
        return scheduleQueueStart(queueIndex, sourcePosition, generation, retry, ПАУЗА_ПОВТОРА);
      }
      if (code && recoverEncoder(child)) {
        const live = item.live || media.live || (!item.local && !currentDuration);
        const elapsed = child.__ts?.delta == null ? 0 : ranFor * (Number(config.playbackSpeed) || 1);
        playbackBusy = true;
        if (!outgoingProducer) startStandby(sessionProfile('queue'));
        return scheduleQueueStart(queueIndex, live ? 0 : sourcePosition + elapsed, generation, retry, ПАУЗА_ПОВТОРА);
      }
      // При переходе на другой трек заставку не поднимаем: следующий
      // производитель стартует через десятки миллисекунд, а лишний запуск
      // ffmpeg только добавлял задержку на каждое переключение.
      if (code) startStandby(sessionProfile('queue'));
      if (code && code !== 255 && !item.local && retry < 1 && ranFor < 8) {
        resolvedMedia.delete(item.id);
        playbackBusy = true;
        log(`Источник устарел — обновляю прямую ссылку: ${item.title}`);
        return scheduleQueueStart(queueIndex, sourcePosition, generation, retry + 1, ПАУЗА_ПОВТОРА);
      }
      // Трек, отыгравший уже какое-то время, с ненулевым кодом — это авария
      // (ffmpeg упал или его убили, оборвалась сеть), а не конец файла: штатный
      // EOF даёт код 0. Раньше такой трек молча считался доигранным. Продолжаем
      // тот же трек с места падения, но не больше двух раз подряд; у ролика из
      // сети заодно берём свежую прямую ссылку — старая могла протухнуть.
      // Прямой эфир (или ролик из сети без длительности — так yt-dlp отдаёт
      // трансляции) продолжать «с места» нельзя: перемотка по живому потоку
      // уводила в прошлое или в никуда. Его поднимаем с живого края.
      const живой = Boolean(item.live || media.live || (!item.local && !currentDuration));
      const позиция = живой ? 0 : sourcePosition + ranFor * (Number(config.playbackSpeed) || 1);
      const доКонца = currentDuration && !живой ? currentDuration - позиция : Infinity;
      if (code && code !== 255 && ranFor >= 2 && доКонца > 2 && retry < 2) {
        if (!item.local) resolvedMedia.delete(item.id);
        playbackBusy = true;
        // Трек отыграл больше двух секунд — это не «мгновенное падение».
        мгновенныхПадений = 0;
        log(живой ? `Эфир прервался (код ${code}) — подключаюсь заново: ${item.title}`
          : `Трек прервался (код ${code}) — продолжаю с ${Math.floor(позиция)} с: ${item.title}`);
        return scheduleQueueStart(queueIndex, позиция, generation, retry + 1, ПАУЗА_ПОВТОРА);
      }
      if (code && code !== 255) log(`Трек завершился с кодом ${code}`);
      // Трек, который падает сразу (файл испорчен или пропал после добавления),
      // при повторе «один трек» или в зацикленной очереди из таких файлов
      // перезапускался без конца — несколько ffmpeg в секунду и журнал,
      // забитый ошибками. Три мгновенных падения подряд — останавливаем эфир.
      мгновенныхПадений = code && code !== 255 && ranFor < 2 ? мгновенныхПадений + 1 : 0;
      if (мгновенныхПадений >= 3) {
        мгновенныхПадений = 0;
        log('Треки не открываются один за другим — эфир остановлен. Проверьте файлы в очереди.');
        return stopActive();
      }
      if (config.loopMode === 'one') return scheduleQueueStart(queueIndex, 0, generation);
      const nextIndex = queueIndex + 1;
      if (nextIndex < queue.length) return scheduleQueueStart(nextIndex, 0, generation);
      if (config.loopMode === 'all') return scheduleQueueStart(0, 0, generation);
      log('Очередь проиграна один раз');
      stopActive();
    });
  } catch (error) {
    if (generation !== playGeneration || manualTransition || queuePaused) return;
    rememberMediaFailure(item.id, error.message);
    log(`Не удалось открыть «${item.title}»: ${error.message}`);
    if (!stopping && generation === playGeneration) {
      const next = queueIndex + 1;
      if (next < queue.length) scheduleQueueStart(next, 0, generation, 0, 150);
      else if (config.loopMode === 'all' && queue.length > 1 && queue.some(entry => !entry.unavailable && !mediaFailure(entry.id))) {
        scheduleQueueStart(0, 0, generation, 0, 150);
      }
      else stopActive();
    }
  } finally {
    clearTimeout(заставка);
    if (generation === playGeneration) {
      preparingNext = false;
      consumeManualTransition(generation);
    }
  }
}

// EOF, повтор после сбоя и кнопки используют один таймер. Новая команда
// отменяет предыдущую, даже если FFmpeg ещё не успел запуститься.
function scheduleQueueStart(index, position, generation, retry = 0, delay = ПАУЗА_ПЕРЕХОДА) {
  clearTimeout(queueStartTimer);
  queueStartTimer = setTimeout(() => {
    queueStartTimer = null;
    if (generation !== playGeneration || queuePaused || stopping) return;
    manualTransition = null;
    startQueueItem(index, position, generation, retry);
  }, delay);
}

function consumeManualTransition(generation = playGeneration) {
  if (activeProcess || preparingNext || stopping || generation !== playGeneration || !manualTransition) return;
  const transition = manualTransition;
  const index = transition.type === 'seek' ? queueIndex : transition.index;
  scheduleQueueStart(index, transition.position || 0, generation, 0, ПАУЗА_ОЧЕРЕДИ);
}

// Почему остановлен эфир: кто остановил (кнопка, выход, очередь кончилась) — в
// журнал одной строкой, с тем, что в эфире было.
let причинаОстановки = '';
function stopActive(clearCurrent = true, keepTunnel = true, keepRelay = true) {
  if (activeKind && clearCurrent) {
    const контекст = streamContext();
    logEvent('info', 'эфир', 'AIR_STOP', `Эфир остановлен — ${причинаОстановки || 'очередь закончилась или источник не открылся (см. строки выше)'} · был ${контекст.kind}${контекст.title ? `: ${контекст.title}` : ''}${контекст.position !== null ? ` на ${контекст.position} с` : ''}`);
  }
  причинаОстановки = '';
  stopping = true;
  stopMediaCacheDownloads();
  stopWindowWatch();
  остановитьЭнергию();
  playGeneration++;
  preparingNext = false;
  activeAuxProcess?.stdout?.unpipe();
  activeWindowProcess?.stdout?.unpipe();
  if (!keepAudioHelper) stopAudioHelper(activeAuxProcess);
  if (!keepWindowHelper) stopWindowHelper(activeWindowProcess);
  abortHandoff();
  finishingProducer = null;
  stopProducer(activeProcess);
  // На паузе в эфире стоит стоп-кадр трека — он живёт на месте заставки, и
  // startStandby его не трогал: после «Стоп» зрители так и видели замерший
  // кадр фильма вместо экрана ожидания.
  if (queuePaused) stopStandby();
  if (!keepRelay) { stopStandby(); stopRtspPush(); relayProcess?.kill('SIGTERM'); relayProcess = null; relayStartedAt = 0; relayProfile = null; }
  if (!keepTunnel) stopPublicTunnel();
  activeProcess = null; activeKind = null;
  activeFilterControl = null;
  if (!keepAudioHelper) { activeAuxProcess = null; audioHelperKey = ''; }
  if (!keepWindowHelper) { activeWindowProcess = null; windowHelperKey = ''; }
  audioLevelDb = -96; audioSamples = 0; audioSquares = 0;
  if (!keepAudioHelper) activeAudioStartedAt = 0;
  queuePaused = false; manualTransition = null; playbackBusy = false;
  if (clearCurrent) { currentId = null; currentStartedAt = null; currentDuration = null; }
  // Новый эфир начинается с того качества, которое выбрал человек.
  degrade = null; lightMode = false;
  if (keepRelay) startStandby();
  // Разбор закончен. Дальше флаг обязан быть снят: на него завязаны все
  // самовосстановления — упавший пушер, упавший RTSP-сервер, оборванный туннель.
  // Пока он висел до следующего запуска, после «Остановить» программа теряла
  // способность чинить себя: окно открыто, «Готово» горит, а поток мёртв.
  stopping = false;
  // Отложенный перезапуск RTSP-сервера — только если эфир и правда закончился, а
  // не переключается (переключение тоже проходит через stopActive).
  if (перезапускMtxОтложен) setTimeout(() => { if (перезапускMtxОтложен && !activeKind) { перезапускMtxОтложен = false; restartMediaMtx(); } }, 1500);
}

function currentSourcePosition() {
  if (queuePaused) return pausedPosition;
  return sourcePosition + (currentStartedAt ? (Date.now() - currentStartedAt) / 1000 * (Number(config.playbackSpeed) || 1) : 0);
}

const часы = секунды => { const t = Math.max(0, Math.round(Number(секунды) || 0)), ч = Math.floor(t / 3600), м = Math.floor(t / 60) % 60, с = String(t % 60).padStart(2, '0'); return ч ? `${ч}:${String(м).padStart(2, '0')}:${с}` : `${м}:${с}`; };
function transitionQueue(type, value = null) {
  if (activeKind !== 'queue') throw new Error('Очередь сейчас не играет.');
  const название = queue.find(entry => entry.id === currentId)?.title || '';
  const visiblePosition = value == null ? NaN : Number(value);
  if (type === 'pause' && !queuePaused) log(`Пауза: «${название}» на ${часы(Number.isFinite(visiblePosition) ? visiblePosition : currentSourcePosition())}`);
  else if (type === 'resume' && queuePaused) log(`Продолжаю «${название}» с ${часы(pausedPosition)}`);
  else if (type === 'seek') log(`Перемотка «${название}» на ${часы(value)}`);
  else if (type === 'next' || type === 'previous') log(type === 'next' ? 'Следующее видео по кнопке' : 'Предыдущее видео по кнопке');
  if (type === 'pause') {
    if (queuePaused) return;
    abortHandoff();
    const pausingPendingSeek = manualTransition?.type === 'seek' || playbackBusy;
    pausedPosition = Number.isFinite(visiblePosition) ? Math.max(0, Math.min(currentDuration || Number.MAX_SAFE_INTEGER, visiblePosition)) : currentSourcePosition();
    queuePaused = true;
    currentStartedAt = null;
    playbackBusy = false;
    manualTransition = null;
    pauseWithFrozenFrame(playGeneration, pausingPendingSeek ? null : latestHlsSegment(0), pausingPendingSeek);
    return;
  } else if (type === 'resume') {
    if (!queuePaused) return;
    queuePaused = false;
    sourcePosition = pausedPosition;
    currentStartedAt = null;
    playbackBusy = true;
    playbackRevision++;
    manualTransition = { type: 'seek', position: pausedPosition };
  } else if (type === 'seek') {
    const position = Math.max(0, Math.min(currentDuration || Number.MAX_SAFE_INTEGER, Number(value) || 0));
    pausedPosition = position;
    sourcePosition = position;
    playbackRevision++;
    if (queuePaused) {
      playbackBusy = false;
      if (queue[queueIndex]?.local) {
        clearTimeout(queueStartTimer);
        queueStartTimer = setTimeout(() => pauseWithFrozenFrame(playGeneration, null, true), 120);
      }
      return;
    }
    currentStartedAt = null;
    playbackBusy = true;
    manualTransition = { type: 'seek', position };
  } else if (type === 'next' || type === 'previous') {
    stopMediaCacheDownloads();
    let target = queueIndex + (type === 'next' ? 1 : -1);
    if (target >= queue.length) target = config.loopMode === 'all' ? 0 : queue.length - 1;
    if (target < 0) target = config.loopMode === 'all' ? queue.length - 1 : 0;
    queuePaused = false;
    sourcePosition = 0; pausedPosition = 0; currentStartedAt = null;
    playbackBusy = true; playbackRevision++;
    manualTransition = { type: 'jump', index: target, position: 0 };
  }
  if (activeProcess) handOff();
  else consumeManualTransition();
}

function transitionQueueTo(index, position = 0) {
  if (activeKind !== 'queue') throw new Error('Очередь сейчас не играет.');
  stopMediaCacheDownloads();
  const target = Math.max(0, Math.min(queue.length - 1, Number(index) || 0));
  queuePaused = false;
  sourcePosition = Math.max(0, Number(position) || 0); pausedPosition = sourcePosition; currentStartedAt = null;
  playbackBusy = true; playbackRevision++;
  manualTransition = { type: 'jump', index: target, position: Math.max(0, Number(position) || 0) };
  if (activeProcess) handOff();
  else consumeManualTransition();
}

// Текущая позиция начинается с первого пакета. Для запуска следующего
// трека оставляем время на открытие кодировщика отдельно от этого счётчика.
function scheduleNaturalEnd(child) {
  clearTimeout(naturalEndTimer);
  if (!child || !currentStartedAt || !currentDuration || queue[queueIndex]?.live) return;
  const remaining = (currentDuration - currentSourcePosition()) * 1000 / (Number(config.playbackSpeed) || 1);
  if (!Number.isFinite(remaining) || remaining < 100) return;
  // Учитываем таймер запуска и один кадр. Периодический опрос давал
  // разброс до 100 мс на каждом стыке и будил процесс даже в простое.
  const leadMs = Math.min(child.startupMs || 0, 500, remaining / 4);
  const delay = remaining - leadMs - ПАУЗА_ОЧЕРЕДИ - 1000 / (sessionProfile().fps || 30);
  naturalEndTimer = setTimeout(() => {
    if (activeProcess !== child || activeKind !== 'queue' || outgoingProducer || queuePaused
      || preparingNext || manualTransition || stopping || !currentStartedAt) return;
    if (delay > 2147483647) return scheduleNaturalEnd(child);
    advanceAtNaturalEnd();
  }, Math.min(2147483647, Math.max(1, delay)));
  naturalEndTimer.unref?.();
}

function advanceAtNaturalEnd() {
  const item = queue[queueIndex];
  if (!item || item.live) return;
  let next = config.loopMode === 'one' ? queueIndex : queueIndex + 1;
  if (next >= queue.length) { if (config.loopMode !== 'all') return; next = 0; }
  sourcePosition = 0; pausedPosition = 0; currentStartedAt = null; playbackRevision++;
  manualTransition = { type: 'jump', index: next, position: 0 };
  handOff(true);
}

async function playbackCommand(body) {
  const action = String(body.action || '');
  if (action === 'pause') transitionQueue('pause', body.position);
  else if (action === 'resume') transitionQueue('resume');
  else if (action === 'toggle') transitionQueue(queuePaused ? 'resume' : 'pause');
  else if (action === 'seek') transitionQueue('seek', body.position);
  else if (action === 'next') transitionQueue('next');
  else if (action === 'previous') transitionQueue('previous');
  else if (action === 'jump') {
    const index = queue.findIndex(item => item.id === String(body.id || ''));
    if (index < 0) throw new Error('Трек больше не найден в очереди.');
    if (activeKind !== 'queue') { requireReadyOutput(); startQueue(index); }
    else transitionQueueTo(index, 0);
  }
  else if (action === 'loop') saveConfig({ loopMode: ['once', 'one', 'all'].includes(body.mode) ? body.mode : 'once' });
  else if (action === 'speed') {
    const position = activeKind === 'queue' ? currentSourcePosition() : 0;
    const speed = [0.5, 0.75, 1, 1.25, 1.5, 2].includes(Number(body.speed)) ? Number(body.speed) : 1;
    saveConfig({ playbackSpeed: speed });
    if (activeKind === 'queue') {
      if (queuePaused) pausedPosition = position;
      else await applyMediaLive(() => hotMediaSpeed(speed), position, true);
    }
  } else if (action === 'volume') {
    // До 4× — как и ползунок в настройках (400%). Раньше здесь стоял предел 2,
    // и усиление выше 200% при живом эфире молча срезалось: ползунок ехал, а
    // громче не становилось.
    const volume = Math.max(0, Math.min(4, Number(body.volume) || 0));
    saveConfig({ mediaVolume: volume });
    if (activeKind === 'queue' && !queuePaused) await applyMediaLive(() => hotMediaVolume(volume), currentSourcePosition());
  } else throw new Error('Неизвестная команда плеера.');
  return status();
}

// Имя файла в прямой ссылке часто ничего не значит: у кинохостингов это
// «720.mp4» или «index.m3u8» — по такой подписи в списке не найдёшь ничего.
// Берём название из самого файла, а если его нет — имя сайта и качество.
const БЕЗЛИКИЕ_ИМЕНА = /^(\d{3,4}p?|video|movie|index|master|playlist|stream|out|file|media)$/i;

function directTitle(rawUrl, сведения) {
  const адрес = new URL(rawUrl);
  const файл = decodeURIComponent(адрес.pathname.split('/').filter(Boolean).pop() || '');
  const основа = файл.replace(/\.[a-z0-9]{2,5}$/i, '');
  const изФайла = String(сведения?.title || '').trim();
  if (изФайла && !БЕЗЛИКИЕ_ИМЕНА.test(изФайла)) return изФайла.slice(0, 200);
  if (основа && !БЕЗЛИКИЕ_ИМЕНА.test(основа)) return файл.slice(0, 200);
  const сайт = адрес.hostname.replace(/^www\./i, '').split('.').slice(0, -1).join('.') || адрес.hostname;
  const качество = сведения?.height ? ` ${сведения.height}p` : (основа ? ` ${основа}` : '');
  return `Видео с ${сайт}${качество}`.slice(0, 200);
}

// Разбор прямой ссылки: ffprobe идёт по сети и читает только заголовок файла,
// поэтому двухчасовой фильм разбирается за те же секунды, что и клип.
async function directMediaInfo(rawUrl) {
  const результат = await spawnCollect('ffprobe', ['-v', 'error', '-rw_timeout', '15000000',
    '-show_entries', 'format=duration,format_name,tags=title:stream=codec_type,codec_name,height:stream_disposition=attached_pic',
    '-of', 'json', rawUrl], 40000).catch(() => null);
  if (!результат || результат.status !== 0) {
    const причина = String(результат?.stderr || '').trim().split(String.fromCharCode(10)).pop().trim() || 'сервер не ответил';
    logDetail(`Прямая ссылка не открылась: ${rawUrl.slice(0, 160)} — ${причина}`);
    throw new Error(`Ссылка не открывается: ${причина.replace(/^.*?: /, '').slice(0, 160)}. У ссылок с кинохостингов обычно есть срок годности — возьмите свежую.`);
  }
  try {
    const данные = JSON.parse(результат.stdout);
    const видео = (данные.streams || []).find(настоящееВидео);
    return {
      duration: Number(данные.format?.duration) || null,
      title: данные.format?.tags?.title || '',
      height: Number(видео?.height) || 0,
      hasVideo: Boolean(видео),
      hasAudio: (данные.streams || []).some(поток => поток.codec_type === 'audio'),
    };
  } catch { return null; }
}

// Серии по выбору из окна добавления: одна, с выбранной до конца или все.
async function addAnime(rawUrl, choice = {}) {
  let серии;
  try { серии = await listAnime(rawUrl, choice || {}); }
  catch (error) { throw new Error(`Не удалось получить серии: ${error.message}`); }
  if (серии.length > 2000) throw new Error('Слишком много серий за раз — добавьте по сезонам.');
  const added = серии.map(серия => ({ id: crypto.randomUUID(), title: серия.title, sourceUrl: серия.sourceUrl,
    duration: null, thumbnail: серия.thumbnail || '', local: false, hasVideo: true, hasAudio: true, anime: true }));
  const известные = new Map(queue.filter(entry => entry.anime).map(entry => [entry.sourceUrl, entry]));
  for (const item of added) { const был = известные.get(item.sourceUrl); if (был?.duration) item.duration = был.duration; if (был && !нетКадра(был)) item.thumbnail = был.thumbnail; }
  appendItems(added);
  saveQueue();
  log(`Добавлено серий: ${added.length}${added.length === 1 ? ` — ${added[0].title}` : ''}`);
  prefetchQueue(0);
  кадрыДляСерий(added);
  return added;
}

// Длительность серий — без скачивания: из плейлиста потока (два запроса к
// сайту на серию). По одной и с паузой, чтобы 366 серий не легли пачкой
// запросов на сайт и не тормозили эфир; очередь сразу показывает 24:26.
let сохранениеОчереди = null;
function saveQueueSoon() {
  сохранениеОчереди ||= setTimeout(() => { сохранениеОчереди = null; saveQueue(); }, 3000);
}

// Разобранный, но ещё не подтверждённый плейлист: второй раз его не разбираем.
const ждутПодтверждения = new Map();
const СПРОСИТЬ_ОТ = 10;

async function addUrl(rawUrl, options = {}) {
  if (spotifyLinks(rawUrl).length) return addSpotify(rawUrl, options);
  if (!validWebUrl(rawUrl)) throw new Error('Вставьте полную ссылку с http:// или https://');
  const host = new URL(rawUrl).hostname.toLowerCase();
  if (host === 'open.spotify.com') throw new Error('Это не трек, альбом или плейлист Spotify.');
  if (!tools.ytdlp) throw new Error('Компонент загрузки видео не найден.');
  if (isAnimeUrl(rawUrl)) return addAnime(rawUrl, options.anime);
  const direct = DIRECT_LIVE.test(rawUrl) || DIRECT_FILE.test(rawUrl);
  if (direct) {
    const live = DIRECT_LIVE.test(rawUrl);
    // Прямую ссылку сразу открываем и смотрим, что там: длительность, есть ли
    // картинка, есть ли звук. Раньше она добавлялась вслепую — и мёртвая
    // ссылка молча ложилась в список без длительности, а человек узнавал об
    // этом только когда очередь до неё доходила и ничего не запускалось.
    const сведения = live ? null : await directMediaInfo(rawUrl);
    const item = {
      id: crypto.randomUUID(), title: directTitle(rawUrl, сведения),
      sourceUrl: rawUrl, duration: сведения?.duration || null, thumbnail: '', local: false,
      hasVideo: сведения ? сведения.hasVideo : true, hasAudio: сведения ? сведения.hasAudio : true,
      direct: true, live,
    };
    appendItems([item]);
    saveQueue();
    log(`Добавлена прямая ссылка${live ? ' (живой поток)' : ''}: ${item.title}`);
    if (!live) prefetchQueue(0);
    return [item];
  }
  // Сначала обычный разбор, затем «общий» — он вытаскивает плеер прямо со
  // страницы. Так добавляются аниме-сайты и прочие площадки, для которых
  // отдельного разборщика нет.
  // «Только это видео» из ссылки, где есть и ролик, и плейлист (YouTube ?v=…&list=…).
  const одно = new URL(rawUrl).searchParams.get('v');
  const отложенный = ждутПодтверждения.get(rawUrl);
  ждутПодтверждения.delete(rawUrl);
  let flat = options.confirm === 'all' && отложенный && Date.now() - отложенный.at < 10 * 60000 ? отложенный.flat : null;
  const толькоОдно = options.confirm === 'single' && одно ? ['--no-playlist'] : [];
  if (!flat) try {
    flat = await spawnJson(ytdlpPath(), ['--no-warnings', ...толькоОдно, '--flat-playlist', '--dump-single-json', rawUrl], 70000);
  } catch (error) {
    log(`Пробую разобрать страницу целиком: ${host}`);
    logDetail(`Обычный разбор не удался для ${rawUrl}: ${error.message}`);
    try {
      flat = await spawnJson(ytdlpPath(), ['--no-warnings', '--force-generic-extractor', '--dump-single-json', rawUrl], 90000);
    } catch (generic) {
      logDetail(`Общий разбор тоже не удался для ${rawUrl}: ${generic.message}`);
      // Большинство русских аниме-сайтов встраивают плеер Kodik — берём его.
      const kodik = await findKodikOnPage(rawUrl).catch(() => null);
      if (kodik) return addAnime(kodik, options.anime);
      if (/confirm you.?re not a bot|Sign in to confirm|not a bot/i.test(error.message + generic.message)) {
        throw new Error('YouTube не отдаёт это видео (за VPN его общий IP часто в чёрном списке проверки «вы не бот»). Попробуйте другой ролик, отключите VPN или вставьте прямую ссылку на файл.');
      }
      throw new Error(`${error.message}. Попробуйте вставить прямую ссылку на видео (…mp4 или …m3u8) — её страница обычно отдаёт в плеере.`);
    }
  }
  const entries = Array.isArray(flat.entries) ? flat.entries.filter(Boolean) : [];
  const candidates = entries.length ? entries : [flat];
  if (candidates.length > 2000) throw new Error('За один раз можно добавить до 2000 видео.');
  // Много видео разом — сперва спросить: случайно вставленный плейлист на
  // сотню роликов иначе молча забивал очередь и начинал качаться.
  if (candidates.length > СПРОСИТЬ_ОТ && !options.confirm) {
    ждутПодтверждения.set(rawUrl, { flat, at: Date.now() });
    return { ask: { count: candidates.length, title: flat.title || '', single: Boolean(одно) } };
  }
  const added = candidates.map(entry => {
    let sourceUrl = entry.webpage_url || entry.url || rawUrl;
    if (!validWebUrl(sourceUrl) && entry.id && /youtube|youtu\.be/.test(host)) sourceUrl = `https://www.youtube.com/watch?v=${entry.id}`;
    return {
      id: crypto.randomUUID(), title: entry.title || flat.title || sourceUrl, sourceUrl,
      duration: entry.duration || null, thumbnail: entry.thumbnail || (entry.thumbnails?.at(-1)?.url ?? ''),
      local: false, hasVideo: true, hasAudio: true,
    };
  });
  appendItems(added);
  saveQueue();
  log(`Добавлено по ссылке: ${added.length}`);
  // Качаем сразу, не дожидаясь эфира: тогда первый запуск и любой переход
  // между треками идут с диска и не ждут разбора ссылки.
  prefetchQueue(0);
  return added;
}

// Spotify: плейлист, альбом, трек или несколько треков, скопированных в
// Spotify (Ctrl+C). Список берём сразу, а ролик на YouTube ищем, только когда
// трек начинают качать или играть, — так сотня треков добавляется мгновенно.
async function addSpotify(rawUrl, options) {
  if (!tools.ytdlp) throw new Error('Компонент загрузки видео не найден.');
  const отложенный = ждутПодтверждения.get(rawUrl);
  ждутПодтверждения.delete(rawUrl);
  const found = options.confirm === 'all' && отложенный?.spotify && Date.now() - отложенный.at < 10 * 60000
    ? отложенный.spotify : await spotifyTracks(rawUrl);
  if (!found.tracks.length) throw new Error('В этой ссылке Spotify нет доступных треков.');
  if (found.tracks.length > СПРОСИТЬ_ОТ && !options.confirm) {
    ждутПодтверждения.set(rawUrl, { spotify: found, at: Date.now() });
    return { ask: { count: found.tracks.length, title: found.title, single: false } };
  }
  const added = found.tracks.map(track => ({
    id: crypto.randomUUID(), title: track.artist ? `${track.artist} — ${track.title}` : track.title,
    sourceUrl: `https://open.spotify.com/track/${track.id}`, search: track.artist ? `${track.artist} - ${track.title}` : track.title,
    duration: track.duration, thumbnail: track.cover, local: false, hasVideo: true, hasAudio: true,
  }));
  appendItems(added);
  saveQueue();
  log(`Добавлено из Spotify${found.title ? ` «${found.title}»` : ''}: ${added.length} — звук возьмём с YouTube`);
  prefetchQueue(0);
  обложкиSpotify(found.tracks.filter(track => !track.cover).map(track => [added[found.tracks.indexOf(track)].id, track.id]));
  return added;
}

// Свои обложки треков плейлиста подтягиваем в фоне, по восемь запросов: добавление не ждёт.
async function обложкиSpotify(пары) {
  const очередь = [...пары];
  await Promise.all(Array.from({ length: Math.min(8, очередь.length) }, async () => {
    for (let пара; (пара = очередь.shift());) {
      const обложка = await spotifyCover(пара[1]).catch(() => '');
      const item = обложка && queue.find(entry => entry.id === пара[0]);
      if (item) item.thumbnail = обложка;
    }
  }));
  if (пары.length) saveQueue();
}

// Ссылка, которую качает и играет yt-dlp. Для трека из Spotify — первый ролик
// поиска на YouTube; найденный адрес запоминается вместе с очередью.
const поискиYouTube = new Map();
function источникТрека(item) {
  if (!item.search || item.foundUrl) return Promise.resolve(item.foundUrl || item.sourceUrl);
  if (!поискиYouTube.has(item.id)) {
    const поиск = spawnJson(ytdlpPath(), ['--no-warnings', '--flat-playlist', '--dump-single-json', `ytsearch5:${item.search}`], 45000).then(result => {
      const entry = closestByDuration(result.entries || [], item.duration);
      const url = entry?.url && validWebUrl(entry.url) ? entry.url : entry?.id ? `https://www.youtube.com/watch?v=${entry.id}` : '';
      if (!url) throw new Error(`На YouTube не нашлось «${item.search}»`);
      item.foundUrl = url;
      for (const same of queue) if (same.id === item.id) same.foundUrl = url;
      saveQueue();
      logDetail(`Spotify → YouTube: «${item.search}» → ${url}`);
      return url;
    }).finally(() => поискиYouTube.delete(item.id));
    поискиYouTube.set(item.id, поиск);
  }
  return поискиYouTube.get(item.id);
}

const FFPROBE_ARGS = ['-v', 'error', '-show_entries',
  'format=duration,format_name:stream=index,codec_type,codec_name:stream_tags=language,title:stream_disposition=attached_pic,default', '-of', 'json'];

async function mediaInfoAsync(filePath) {
  const result = await spawnCollect('ffprobe', [...FFPROBE_ARGS, filePath], 20000);
  if (result.status !== 0) throw new Error('FFprobe не смог прочитать файл.');
  return parseMediaInfo(result.stdout);
}

// Обложка альбома лежит в файле как «видео» из одного кадра. Считать её видео
// нельзя: у музыкального файла тогда выбиралась картинка вместо звуковой
// дорожки, эфир получал один кадр и обрывался, а у фильма с постером первым
// потоком в эфир уходил постер вместо самого фильма.
function настоящееВидео(stream) {
  return stream.codec_type === 'video' && !stream.disposition?.attached_pic;
}

function parseMediaInfo(stdout) {
  const data = JSON.parse(stdout);
  const videoCodec = data.streams?.find(настоящееВидео)?.codec_name || '';
  const audioCodec = data.streams?.find(stream => stream.codec_type === 'audio')?.codec_name || '';
  return {
    duration: Number(data.format?.duration) || null,
    hasVideo: data.streams?.some(настоящееВидео) || false,
    hasAudio: data.streams?.some(stream => stream.codec_type === 'audio') || false,
    videoCodec, audioCodec,
    ...(() => { const { audio, subtitles } = parseTracks(data.streams); return { audioTracks: audio, subTracks: subtitles }; })(),
  };
}

// Превью делаются по два за раз. Раньше на каждый добавленный файл сразу
// запускался свой ffmpeg: папка из восьмидесяти роликов — восемьдесят
// процессов одновременно, и идущий эфир от этого рвался гарантированно.
const очередьПревью = [];
const previewChildren = new Set();
let занятоПревью = 0;

// source — откуда снять кадр, если не из самого файла: { input: путь, ссылка
// или Promise с ними, at: секунда кадра, done: вызвать по окончании }.
function generateThumbnail(item, source = null) {
  // Раньше превью делалось только для видео. Но у музыки внутри часто лежит
  // обложка альбома — берём её. Так у трека в списке появляется картинка, а
  // не серый квадрат.
  очередьПревью.push([item, source]);
  качатьПревью();
}

function качатьПревью() {
  // По два (в эфире — по одному): один кадр — это секунда работы ffmpeg на низком приоритете.
  while (занятоПревью < (activeKind ? 1 : 2) && очередьПревью.length) {
    const [item, source] = очередьПревью.shift();
    занятоПревью++;
    const дальше = () => { занятоПревью--; source?.done?.(); качатьПревью(); };
    Promise.resolve(source?.input ?? item.sourceUrl).then(input => {
      const destination = join(THUMB_DIR, `${item.id}.jpg`);
      // Для видео — кадр на первой секунде (у серии — из середины, мимо
      // заставки); для музыки — встроенная обложка.
      const args = item.hasVideo || source?.input
        ? ['-hide_banner', '-loglevel', 'error', '-ss', String(source?.at ?? 1), '-i', input,
           '-frames:v', '1', '-vf', 'scale=320:-2', '-q:v', '4', '-y', destination]
        : ['-hide_banner', '-loglevel', 'error', '-i', input,
           '-an', '-map', 'disp:attached_pic', '-vf', 'scale=320:-2', '-q:v', '4', '-y', destination];
      const child = inBackground(spawn('ffmpeg', args, { windowsHide: true, stdio: 'ignore' }));
      previewChildren.add(child);
      const готово = () => { if (previewChildren.delete(child)) дальше(); };
      child.on('close', code => {
        if (code === 0) {
          const кадр = `/thumbs/${item.id}.jpg?v=${Date.now()}`;
          // Серия могла лежать и в очереди, и в сохранённом списке.
          item.thumbnail = кадр;
          // В списках у серии другой id (при открытии списка id новые) — ищем по ссылке.
          if (item.anime) запомнитьОСерии(item.sourceUrl, { thumbnail: кадр });
          else { for (const entry of queue) if (entry.id === item.id) entry.thumbnail = кадр; saveQueueSoon(); }
        }
        готово();
      });
      child.on('error', готово);
    }, дальше);
  }
}

// Серии аниме: у площадки одна обложка на весь тайтл и нет длительности.
// Каждую серию разбираем один раз — длительность и свой кадр из середины (из
// скачанного файла, если он есть, иначе из потока) — и пишем и в очередь, и
// во все списки с этой серией: при следующем открытии ничего не грузится заново.
const кадрыСерий = [];
let кадрыИдут = false;
const нетКадра = item => !String(item.thumbnail || '').startsWith('/thumbs/') || thumbFileMissing(item);
const нуженРазбор = item => item.anime && (нетКадра(item) || !item.duration);

// Длительности серий хранятся и отдельно, по ссылке: удалили список и
// добавили тайтл заново — время уже известно, сайт не спрашиваем.
const MEDIA_INFO_FILE = join(DATA_DIR, 'media-info.json');
const сведенияОСериях = (() => { try { return new Map(Object.entries(JSON.parse(readFileSync(MEDIA_INFO_FILE, 'utf8')))); } catch { return new Map(); } })();
let сохранениеСведений = null;
function запомнитьОСерии(sourceUrl, поля) {
  for (const entry of queue) if (entry.sourceUrl === sourceUrl) Object.assign(entry, поля);
  if (поля.duration || поля.thumbnail) {
    сведенияОСериях.set(sourceUrl, { ...сведенияОСериях.get(sourceUrl), ...поля });
    сохранениеСведений ||= setTimeout(() => { сохранениеСведений = null; writeJsonAtomic(MEDIA_INFO_FILE, Object.fromEntries(сведенияОСериях)); }, 3000);
  }
  saveQueueSoon();
}
// Подставить известное время сериям без него (после добавления, открытия списка, запуска).
function временаИзКеша(items) {
  let есть = 0;
  for (const item of items) if (item.anime && !item.duration && сведенияОСериях.get(item.sourceUrl)?.duration) { item.duration = сведенияОСериях.get(item.sourceUrl).duration; есть++; }
  return есть;
}

let кадрыОбещание = Promise.resolve();
function кадрыДляСерий(items) {
  if (временаИзКеша(items)) { saveQueueSoon(); }
  for (const item of items) if (нуженРазбор(item) && !кадрыСерий.some(other => other.sourceUrl === item.sourceUrl)) кадрыСерий.push(item);
  if (кадрыИдут) return кадрыОбещание;
  кадрыИдут = true;
  // Сначала время у всех — по восемь серий разом (это лишь запрос к сайту),
  // потом кадры — по четыре (это ещё и кусок видео). По порядку списка.
  const поОчереди = (пачка, сколько, шаг) => { const список = [...пачка]; return Promise.all(Array.from({ length: сколько }, async () => {
    for (let item; (item = список.shift());) { if (shuttingDown) return; await шаг(item).catch(() => {}); }
  })); };
  кадрыОбещание = (async () => {
    while (кадрыСерий.length) {
      const пачка = кадрыСерий.splice(0);
      // Сайт отвечает «429, слишком много запросов», если спрашивать быстро:
      // по три серии с паузой, на 429 — ждём и повторяем.
      const неВышло = [];
      await поОчереди(пачка, 3, async item => {
        if (item.duration) return;
        for (let попытка = 1; ; попытка++) {
          try {
            const media = await resolveAnime(item.sourceUrl);
            if (media?.duration && !item.duration) запомнитьОСерии(item.sourceUrl, { duration: media.duration });
            break;
          } catch (error) {
            if (!/429|5\d\d|timeout|fetch failed/i.test(String(error.message)) || попытка >= 5) { неВышло.push(item); break; }
            await new Promise(resolve => setTimeout(resolve, 4000 * попытка));
          }
        }
        await new Promise(resolve => setTimeout(resolve, 250));
      });
      // Не вышло — вернёмся к ним через минуту, а не бросаем до перезапуска.
      if (неВышло.length) setTimeout(() => кадрыДляСерий(неВышло), 60000).unref?.();
      // Кадры — по два: им тоже нужна ссылка с сайта, а он не любит частых запросов.
      await поОчереди(пачка, 2, async item => {
        if (!нетКадра(item) || shuttingDown || (!item.дляОбложки && !queue.some(other => other.sourceUrl === item.sourceUrl))) return; // список сменили — чужие кадры не нужны
        const вход = cachedMediaPath(cacheKey(item)) || (await resolveAnime(item.sourceUrl))?.url;
        if (!вход) return;
        const at = Math.round((Number(item.duration) || 1440) * 0.4);
        await new Promise(done => generateThumbnail(item, { input: вход, at, done }));
      });
    }
  })().finally(() => { кадрыИдут = false; });
  return кадрыОбещание;
}

// Превью нового списка после смены коллекции, импорта и запуска. Файла /thumbs/…
// могло не оказаться (уборка, перенос данных): тогда в списке висел пустой значок.
// Сетевые ссылки (http) оставляем как есть. Первые ~30 строк — сразу, остальные
// малыми порциями и только пока нет эфира: тот же низкий приоритет, что у остального
// фона, а во время эфира они ждут. Серии аниме идут через кадрыДляСерий (по два).
let превьюПоколение = 0;
const превьюПорция = 12, превьюВидимых = 30;
const спать = мс => new Promise(done => setTimeout(done, мс).unref?.());
function восстановитьПревью(items, новыйСписок = true) {
  const поколение = новыйСписок ? ++превьюПоколение : превьюПоколение;
  let правка = false;
  const нужные = [];
  for (const item of items) {
    const путь = String(item.thumbnail || '');
    if (путь && !путь.startsWith('/thumbs/')) continue; // ссылка из данных
    if (путь && !thumbFileMissing(item)) continue;
    if (путь) { item.thumbnail = ''; правка = true; }
    if (item.anime) {
      const известный = сведенияОСериях.get(item.sourceUrl)?.thumbnail;
      if (известный && !thumbFileMissing({ thumbnail: известный })) { item.thumbnail = известный; правка = true; }
      else нужные.push(item);
    } else if (item.local && !item.unavailable && (item.hasVideo || item.hasAudio)) нужные.push(item);
  }
  if (правка) saveQueueSoon();
  if (!нужные.length) return Promise.resolve();
  const запустить = порция => Promise.all([
    кадрыДляСерий(порция.filter(item => item.anime)),
    ...порция.filter(item => !item.anime).map(item => new Promise(done => generateThumbnail(item, { done }))),
  ]).catch(() => {});
  return (async () => {
    // В эфире — только самое видимое (10), остальное ждёт конца эфира.
    const видимых = activeKind ? 10 : превьюВидимых;
    await запустить(нужные.slice(0, видимых));
    for (let i = видимых; i < нужные.length; i += превьюПорция) {
      await спать(8000);
      while (activeKind && !shuttingDown && поколение === превьюПоколение) await спать(30000);
      if (shuttingDown || поколение !== превьюПоколение) return;
      await запустить(нужные.slice(i, i + превьюПорция));
    }
  })().catch(() => {});
}

// Обложки неактивных коллекций: один кадр первого ролика на коллекцию (а не весь список),
// по одному, не в эфир. Остальные превью такой коллекции вернутся, когда её откроют.
async function восстановитьОбложки() {
  for (const entry of collections.list()) {
    while (activeKind && !shuttingDown) await спать(30000);
    if (shuttingDown) return;
    if (entry.id === collections.active) continue;
    try {
      const first = normalizeList(collections.read(entry.id).items)[0];
      if (!first || (first.thumbnail && !first.thumbnail.startsWith('/thumbs/')) || (first.thumbnail && !thumbFileMissing(first))) continue;
      first.thumbnail = '';
      const известный = first.anime && сведенияОСериях.get(first.sourceUrl)?.thumbnail;
      if (известный && !thumbFileMissing({ thumbnail: известный })) first.thumbnail = известный;
      else if (first.anime) { first.дляОбложки = true; await кадрыДляСерий([first]); }
      else if (first.local && !first.unavailable) await new Promise(done => generateThumbnail(first, { done }));
      if (!first.thumbnail || entry.id === collections.active) continue; // пока ждали, коллекцию могли открыть
      const data = collections.read(entry.id);
      if (data.items[0]?.sourceUrl === first.sourceUrl) { data.items[0].thumbnail = first.thumbnail; collections.save(data.items, { id: entry.id }); }
    } catch {}
  }
}

// Дорожки элемента: встроенные из ffprobe (для локального файла — свежие) и
// одноимённые файлы субтитров рядом. Для сетевых роликов дорожек нет.
async function trackInfo(item) {
  let audio = item.audioTracks || [], subtitles = item.subTracks || [], external = [];
  if (item.local && !item.unavailable) {
    try {
      const info = await mediaInfoAsync(item.sourceUrl);
      audio = item.audioTracks = info.audioTracks; subtitles = item.subTracks = info.subTracks;
    } catch {}
    try {
      const dir = dirname(item.sourceUrl);
      external = findSidecarSubtitles(basename(item.sourceUrl), readdirSync(dir)).map(f => ({ path: join(dir, f.name), name: f.name, lang: f.lang, ext: f.ext }));
    } catch {}
  }
  return { id: item.id, audio, subtitles, external, audioTrack: item.audioTrack || 0, subtitle: item.subtitle || null, subStyle: item.subStyle || 'normal' };
}

// Выбор дорожки/субтитров. Поля необязательные; subtitle: null — выключить.
// Играющий сейчас элемент перезапускается с текущей позиции.
async function setTracks(item, body) {
  const info = await trackInfo(item);
  if ('audioTrack' in body) {
    const n = Math.floor(Number(body.audioTrack));
    if (!Number.isInteger(n) || n < 0 || (info.audio.length ? n >= info.audio.length : n > 0)) throw new Error('Такой звуковой дорожки нет.');
    if (n > 0) item.audioTrack = n; else delete item.audioTrack;
  }
  if ('subStyle' in body) {
    if (!['small', 'normal', 'large'].includes(body.subStyle)) throw new Error('Размер субтитров: small, normal или large.');
    item.subStyle = body.subStyle;
  }
  if ('subtitle' in body) {
    const sub = body.subtitle;
    if (sub === null) delete item.subtitle;
    else if (sub?.kind === 'external') {
      const path = resolve(String(sub.path || ''));
      if (!EXTERNAL_SUB_EXTENSIONS.includes(extname(path).toLowerCase()) || !existsSync(path) || !statSync(path).isFile()) throw new Error('Файл субтитров не найден или имеет неподдерживаемый тип.');
      item.subtitle = { kind: 'external', path };
    } else if (sub?.kind === 'embedded') {
      const found = info.subtitles[Math.floor(Number(sub.index))];
      if (!item.local || !found) throw new Error('Такой встроенной дорожки субтитров нет.');
      item.subtitle = { kind: 'embedded', index: found.index, ...(found.bitmap ? { bitmap: true } : {}) };
    } else throw new Error('subtitle: null, {kind:"external",path} или {kind:"embedded",index}.');
  }
  saveQueue();
  if (activeKind === 'queue' && item.id === currentId && activeProcess) {
    log(`Дорожки изменены для «${item.title}» — перезапуск с текущей позиции`);
    transitionQueue('seek', currentSourcePosition());
  }
  return trackInfo(item);
}

async function addLocalFiles(paths) {
  const added = [];
  for (const rawPath of paths.slice(0, 100)) {
    const filePath = resolve(String(rawPath));
    if (!existsSync(filePath) || !statSync(filePath).isFile() || !MEDIA_EXTENSIONS.has(extname(filePath).toLowerCase())) continue;
    let info;
    try { info = await mediaInfoAsync(filePath); }
    catch {
      // ffprobe не прочитал файл — он битый или в неподдерживаемом формате.
      // Кладём в список помеченным недоступным, чтобы он краснел и его было
      // видно, а не молча срывал добавление всей пачки из-за одного файла.
      const item = { id: crypto.randomUUID(), title: basename(filePath), sourceUrl: filePath,
        thumbnail: '', local: true, probed: true, unavailable: true, hasVideo: false, hasAudio: false };
      added.push(item);
      continue;
    }
    if (!info.hasVideo && !info.hasAudio) continue;
    const item = { id: crypto.randomUUID(), title: basename(filePath), sourceUrl: filePath, thumbnail: '', local: true, probed: true, unavailable: false, ...info };
    try {
      const [best] = findSidecarSubtitles(basename(filePath), readdirSync(dirname(filePath)));
      if (best) item.subtitle = { kind: 'external', path: join(dirname(filePath), best.name) };
    } catch {}
    added.push(item);
  }
  if (!added.length) throw new Error('Не найдено поддерживаемых видео или аудиофайлов.');
  appendItems(added);
  saveQueue();
  for (const item of added) if (!item.unavailable) generateThumbnail(item);
  log(`Добавлено с компьютера: ${added.length}`);
  return added;
}

async function listAudioDevices() {
  if (!tools.ffmpeg) return [];
  if (IS_LINUX) return (await listAudioLinux(spawnCollect)).sources;
  const result = await spawnCollect('ffmpeg', ['-hide_banner', '-list_devices', 'true', '-f', 'dshow', '-i', 'dummy'], 10000);
  const devices = [];
  for (const line of String(result.stderr || '').split(/\r?\n/)) {
    const match = line.match(/\]\s+"(.+?)"\s+\(audio\)/);
    if (match && !devices.includes(match[1])) devices.push(match[1]);
  }
  return devices;
}

async function listAudioOutputs() {
  if (IS_LINUX) return (await listAudioLinux(spawnCollect)).sinks;
  const helper = helperPath('VRCast.AudioCapture.exe');
  if (!existsSync(helper)) return [];
  const result = await spawnCollect(helper, ['--list-devices'], 10000);
  if (result.status !== 0 || !result.stdout.trim()) return [];
  try { return JSON.parse(result.stdout); } catch { return []; }
}

async function runPowerShellJson(script) {
  const result = await spawnCollect('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', script], 10000);
  if (result.status !== 0 || !result.stdout.trim()) return [];
  try { const parsed = JSON.parse(result.stdout); return Array.isArray(parsed) ? parsed : [parsed]; }
  catch { return []; }
}

// Захват монитора: GDI копирует каждый кадр силами процессора (замер на
// 2560x1440@60 — 1,38 ядра, из них 0,5 в ядре системы), Desktop Duplication
// отдаёт кадр видеокартой — 0,98 ядра и почти без системного времени, что
// заодно перестаёт мешать игре. Windows называет мониторы \\.\DISPLAYn, а
// ddagrab выбирает их по номеру выхода видеокарты; совпадает не всегда, поэтому
// номер подбираем пробным кадром и сверяем разрешение. Не сошлось — остаёмся на GDI.
const ddagrabIndexes = new Map();

async function ddagrabIndexFor(monitor) {
  if (!gpuAllowed() || безВидеокарты) return null;
  if (!monitor || monitor.ambiguous || !tools.ffmpeg) return null;
  const cached = ddagrabIndexes.get(monitor.id);
  const geometry = [monitor.x, monitor.y, monitor.width, monitor.height].join(',');
  if (cached?.geometry === geometry && Date.now() - cached.at < 30000) return cached.index;
  const guess = Math.max(0, (Number(String(monitor.id).match(/(\d+)$/)?.[1]) || 1) - 1);
  let found = null;
  for (const index of [...new Set([guess, 0, 1, 2, 3])]) {
    const probe = await spawnCollect('ffmpeg', ['-hide_banner', '-loglevel', 'info', '-f', 'lavfi',
      // Успешная проба укладывается примерно в треть секунды, девять секунд —
      // это только ожидание отказа. На машине без Desktop Duplication перебор
      // четырёх выходов замораживал запуск захвата на полминуты.
      '-i', `ddagrab=output_idx=${index}:framerate=10`, '-frames:v', '1', '-f', 'null', '-'], 2500).catch(() => null);
    const size = `${probe?.stderr || ''}`.match(/,\s(\d{3,5})x(\d{3,5})/);
    if (size && Number(size[1]) === monitor.width && Number(size[2]) === monitor.height) { found = index; break; }
  }
  ddagrabIndexes.set(monitor.id, { geometry, index: found, at: Date.now() });
  log(found === null
    ? `Монитор ${monitor.id}: аппаратный захват недоступен, работаю через GDI`
    : `Монитор ${monitor.id}: аппаратный захват экрана (выход ${found})`);
  return found;
}

// Запасной путь: если PowerShell недоступен или урезан (в песочнице Windows он
// просто не запускается), спрашиваем размер рабочего стола у самого ffmpeg —
// иначе захват экрана становится недоступен вовсе.
async function desktopAsMonitor() {
  const проба = await spawnCollect('ffmpeg', ['-hide_banner', ...screenInput({ fps: 1 }),
    '-frames:v', '1', '-f', 'null', '-'], 12000);
  const размер = `${проба.stderr || ''}`.match(/,\s(\d{3,5})x(\d{3,5})[,\s]/);
  if (!размер) return [];
  return [{ id: 'desktop', name: 'Весь экран', x: 0, y: 0,
    width: Number(размер[1]), height: Number(размер[2]), primary: true }];
}

async function listMonitors() {
  if (IS_LINUX) {
    const список = await listMonitorsX11(spawnCollect);
    if (список.length) return список;
    return desktopAsMonitor();
  }
  const script = `[Console]::OutputEncoding=[Text.UTF8Encoding]::new(); Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Screen]::AllScreens | ForEach-Object { [pscustomobject]@{ id=$_.DeviceName; name=if($_.Primary){'Основной монитор'}else{$_.DeviceName}; x=$_.Bounds.X; y=$_.Bounds.Y; width=$_.Bounds.Width; height=$_.Bounds.Height; primary=$_.Primary } } | ConvertTo-Json -Compress`;
  const список = await runPowerShellJson(script).catch(() => []);
  if (список.length) return список;
  log('Список мониторов не получен, беру рабочий стол целиком');
  return desktopAsMonitor();
}

// Список окон стоит дорого: PowerShell компилирует служебный класс заново на
// каждый вызов, а вызывают его при открытии списка, смене режима звука и на
// каждом старте захвата. Держим ответ пару секунд.
let окнаКеш = { время: 0, список: [] };

async function listWindows() {
  if (Date.now() - окнаКеш.время < 2000) return окнаКеш.список;
  const свежие = await listWindowsRaw();
  окнаКеш = { время: Date.now(), список: свежие };
  return свежие;
}

async function listWindowsRaw() {
  if (IS_LINUX) {
    const окна = await listWindowsX11(spawnCollect);
    return окна.map(({ path, ...окно }) => ({ ...окно, icon: '' }));
  }
  const script = `[Console]::OutputEncoding=[Text.UTF8Encoding]::new(); Add-Type -TypeDefinition @'
using System; using System.Text; using System.Diagnostics; using System.Collections.Generic; using System.Runtime.InteropServices;
public static class VRCastWindows {
  public sealed class Entry { public int id; public string process; public string title; public string handle; public string path; public int x,y,width,height; public bool minimized; }
  [StructLayout(LayoutKind.Sequential)] struct RECT { public int Left,Top,Right,Bottom; }
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] static extern bool IsIconic(IntPtr h);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern int GetWindowTextLength(IntPtr h);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint p);
  [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr h, int a, out int v, int s);
  public static Entry[] List() { var result=new List<Entry>(); EnumWindows((h,l)=>{ try { int len=GetWindowTextLength(h); int cloaked=0; bool iconic=IsIconic(h); DwmGetWindowAttribute(h,14,out cloaked,4); if((!IsWindowVisible(h)&&!iconic)||(cloaked!=0&&!iconic)||len<1)return true; var text=new StringBuilder(len+1); GetWindowText(h,text,text.Capacity); uint pid; RECT r; GetWindowThreadProcessId(h,out pid); if(!GetWindowRect(h,out r))return true; int width=Math.Max(1,r.Right-r.Left),height=Math.Max(1,r.Bottom-r.Top); if(!iconic&&(width<16||height<16))return true; var p=Process.GetProcessById((int)pid); string exe=""; try{ exe=p.MainModule.FileName; }catch{} result.Add(new Entry{id=(int)pid,process=p.ProcessName,title=text.ToString(),handle=h.ToInt64().ToString(),path=exe,x=r.Left,y=r.Top,width=width,height=height,minimized=iconic}); } catch {} return true; },IntPtr.Zero); return result.ToArray(); }
}
'@; [VRCastWindows]::List() | Sort-Object title | ConvertTo-Json -Compress`;
  const junkProcesses = new Set(['dwm', 'csrss', 'winlogon', 'textinputhost', 'shellexperiencehost', 'searchhost']);
  const окна = (await runPowerShellJson(script)).filter(item => item.handle && item.title && !junkProcesses.has(String(item.process || '').toLowerCase()));
  await ensureAppIcons(окна.map(item => item.path));
  for (const окно of окна) {
    const ключ = окно.path ? iconKey(окно.path) : '';
    окно.icon = ключ && existsSync(join(ICON_DIR, `${ключ}.png`)) ? `/api/app-icon?key=${ключ}` : '';
    delete окно.path;
  }
  return окна;
}

// Значок приложения рядом с названием окна: в списке из двадцати одинаковых
// заголовков глазом ищется именно иконка. Вытаскиваем её один раз на каждый
// exe и кладём в файл — дальше список строится без единого запуска PowerShell.
const ICON_DIR = join(DATA_DIR, 'app-icons');

function iconKey(path) {
  return crypto.createHash('sha1').update(String(path).toLowerCase()).digest('hex');
}

async function ensureAppIcons(paths) {
  if (!IS_WIN) return;
  const нужны = [...new Set(paths.filter(Boolean))].filter(path => !existsSync(join(ICON_DIR, `${iconKey(path)}.png`)));
  if (!нужны.length) return;
  mkdirSync(ICON_DIR, { recursive: true });
  const script = 'Add-Type -AssemblyName System.Drawing; foreach($i in (ConvertFrom-Json -InputObject $env:VRCAST_ICON_PATHS)){ $icon=$bitmap=$null; try{ $icon=[System.Drawing.Icon]::ExtractAssociatedIcon($i.s); $bitmap=$icon.ToBitmap(); $bitmap.Save($i.d,[System.Drawing.Imaging.ImageFormat]::Png) }catch{} finally{ if($bitmap){$bitmap.Dispose()}; if($icon){$icon.Dispose()} } }';
  for (let i = 0; i < нужны.length; i += 24) {
    const paths = нужны.slice(i, i + 24).map(s => ({ s, d: join(ICON_DIR, `${iconKey(s)}.png`) }));
    await spawnCollect('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', script], 15000,
      { env: { ...process.env, VRCAST_ICON_PATHS: JSON.stringify(paths) } }).catch(() => {});
  }
}

async function selectedCaptureRect() {
  if (config.captureMode === 'window') return (await listWindows()).find(item => item.handle === String(config.captureWindowHandle)) || null;
  if (config.captureMode === 'monitor') {
    const monitors = await listMonitors();
    return monitors.find(item => item.id === config.captureMonitorId) || monitors.find(item => item.primary) || monitors[0] || null;
  }
  if (config.captureMode === 'region') return { x: Number(config.regionX) || 0, y: Number(config.regionY) || 0,
    width: Math.max(64, Number(config.regionWidth) || 1280), height: Math.max(64, Number(config.regionHeight) || 720) };
  return null;
}

// Живой предпросмотр источника: один ffmpeg переписывает картинку пятнадцать
// раз в секунду, пока человек смотрит вкладку «Экран». Раньше на каждый кадр
// запускался отдельный ffmpeg — отсюда и «будто два кадра в секунду», и стена
// процессов на простое. Через пять секунд без запросов поток гаснет сам.
let previewProcess = null;
let previewKind = '';
let previewLastAsked = 0;
let previewIdleTimer = null;

function stopLivePreview() {
  if (previewIdleTimer) { clearInterval(previewIdleTimer); previewIdleTimer = null; }
  if (!previewProcess) return;
  try { previewProcess.kill('SIGTERM'); } catch {}
  previewProcess = null; previewKind = '';
}

async function ensureLivePreview() {
  previewLastAsked = Date.now();
  if (activeKind) { stopLivePreview(); return false; }
  const rect = await selectedCaptureRect();
  if (config.captureMode === 'window' && (!rect || rect.minimized)) { stopLivePreview(); return false; }
  const вид = [config.captureMode, config.captureMonitorId, config.captureWindowHandle,
    config.regionX, config.regionY, config.regionWidth, config.regionHeight].join('|');
  if (previewProcess && previewKind === вид) return true;
  stopLivePreview();

  const кадры = '15';
  if (config.captureMode === 'window' && IS_WIN) {
    const helper = helperPath('VRCast.WindowCapture.exe');
    if (!existsSync(helper)) return false;
    const захват = inBackground(spawn(helper, ['--hwnd', String(rect.handle), '--width', '960', '--height', '540', '--fps', кадры],
      { windowsHide: true, stdio: ['pipe', 'pipe', 'ignore'] }));
    const перевод = inBackground(spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'rawvideo', '-pixel_format', 'nv12',
      '-video_size', '960x540', '-framerate', кадры, '-i', 'pipe:0',
      '-vf', `fps=${кадры}`, '-q:v', '5', '-update', '1', '-y', CAPTURE_PREVIEW],
      { windowsHide: true, stdio: ['pipe', 'ignore', 'ignore'] }));
    захват.stdout.on('error', () => {}); перевод.stdin.on('error', () => {});
    захват.stdout.pipe(перевод.stdin);
    перевод.on('close', () => { try { захват.stdin.end(); } catch {} });
    previewProcess = { kill: () => { try { захват.stdin.end(); } catch {} try { перевод.kill('SIGTERM'); } catch {} } };
  } else {
    const args = ['-hide_banner', '-loglevel', 'error',
      ...screenInput({ rect, windowId: config.captureMode === 'window' ? rect.handle : null, fps: кадры })];
    args.push('-vf', 'scale=960:-2:flags=fast_bilinear', '-q:v', '5', '-update', '1', '-y', CAPTURE_PREVIEW);
    previewProcess = inBackground(spawn('ffmpeg', args, { windowsHide: true, stdio: 'ignore' }));
  }
  previewKind = вид;
  previewIdleTimer = setInterval(() => {
    if (Date.now() - previewLastAsked > 5000 || activeKind) stopLivePreview();
  }, 2000);
  previewIdleTimer.unref?.();
  return true;
}

async function generateCapturePreview() {
  if (NO_GPU) return { unavailable: true, minimized: false, rect: null, reason: 'Захват экрана отключён в режиме VRCAST_NO_GPU.' };
  // Во время эфира скриншоты не делаем: параллельный захват дерётся за GPU/CPU
  // с рабочим кодировщиком, а монитор в UI и так показывает сам поток.
  if (activeKind === 'screen') {
    if (existsSync(CAPTURE_PREVIEW)) return { url: `/api/capture-preview?time=${Date.now()}`, rect: null };
    throw new Error('Идёт эфир — предпросмотр показывает сам поток.');
  }
  // Живой поток уже пишет картинку — снимать отдельный кадр незачем.
  if (await ensureLivePreview()) {
    const rect = await selectedCaptureRect();
    if (!existsSync(CAPTURE_PREVIEW)) return { unavailable: true, minimized: false, rect, reason: 'Кадр ещё готовится.' };
    return { url: `/api/capture-preview?time=${Date.now()}`, rect, live: true };
  }
  const rect = await selectedCaptureRect();
  const args = ['-hide_banner', '-loglevel', 'error'];
  if (config.captureMode === 'window') {
    if (!rect) return { unavailable: true, minimized: false, rect: null };
    if (rect.minimized) return { unavailable: false, minimized: true, rect };
  }
  if (config.captureMode === 'window' && IS_WIN) {
    const helper = helperPath('VRCast.WindowCapture.exe');
    if (!existsSync(helper)) throw new Error('Компонент изолированного захвата окна не найден.');
    const capture = inBackground(spawn(helper, ['--hwnd', rect.handle, '--width', '960', '--height', '540', '--fps', '5'], { windowsHide: true, stdio: ['pipe', 'pipe', 'pipe'] }));
    const converter = inBackground(spawn('ffmpeg', ['-hide_banner', '-loglevel', 'error', '-f', 'rawvideo', '-pixel_format', 'nv12', '-video_size', '960x540', '-framerate', '5', '-i', 'pipe:0', '-frames:v', '1', '-q:v', '3', '-y', CAPTURE_PREVIEW], { windowsHide: true, stdio: ['pipe', 'ignore', 'pipe'] }));
    capture.stdout.on('error', () => {}); converter.stdin.on('error', () => {});
    capture.stdout.pipe(converter.stdin);
    let errorText = '';
    capture.stderr.on('data', chunk => { errorText += chunk; }); converter.stderr.on('data', chunk => { errorText += chunk; });
    await new Promise((resolvePromise, reject) => {
      const timer = setTimeout(() => { capture.kill('SIGTERM'); converter.kill('SIGTERM'); reject(new Error('Предпросмотр окна отвечает слишком долго.')); }, 8000);
      converter.on('close', code => { clearTimeout(timer); capture.kill('SIGTERM'); code === 0 ? resolvePromise() : reject(new Error(errorText.trim().split(/\r?\n/).pop() || 'Не удалось получить кадр окна.')); });
      converter.on('error', reject); capture.on('error', reject);
    });
    return { url: `/api/capture-preview?time=${Date.now()}`, rect };
  }
  args.push(...screenInput({ rect, windowId: config.captureMode === 'window' ? rect.handle : null, fps: 1 }));
  args.push('-frames:v', '1', '-vf', 'scale=960:-2:flags=fast_bilinear', '-q:v', '3', '-y', CAPTURE_PREVIEW);
  const result = await spawnCollect('ffmpeg', args, 12000);
  if (result.status !== 0 || !existsSync(CAPTURE_PREVIEW)) throw new Error((result.stderr || 'Не удалось получить изображение источника.').trim().split(/\r?\n/).pop());
  return { url: `/api/capture-preview?time=${Date.now()}`, rect };
}

function json(res, code, body) {
  // Ответы, в которых есть полный статус, отдаём устройствам из сети без данных о серверах.
  if (res.forNetwork && body) {
    if (body.config) body = дляСети(body, res.paired);
    else if (body.status?.config) body = { ...body, status: дляСети(body.status, res.paired) };
  }
  res.writeHead(code, { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store' });
  res.end(JSON.stringify(body));
}

async function readBody(req) {
  let body = '';
  for await (const chunk of req) { body += chunk; if (body.length > 2_000_000) throw new Error('Слишком большой запрос'); }
  return body ? JSON.parse(body) : {};
}

const mime = {
  '.html': 'text/html; charset=utf-8', '.css': 'text/css; charset=utf-8', '.js': 'text/javascript; charset=utf-8',
  '.m3u8': 'application/vnd.apple.mpegurl', '.ts': 'video/mp2t', '.svg': 'image/svg+xml', '.png': 'image/png', '.jpg': 'image/jpeg',
};

// Разрешение читать из чужой вкладки даём только публичной ссылке. На своём
// адресе оно позволяло любому сайту вычитывать плейлист эфира — то есть
// смотреть чужой экран, пока идёт трансляция.
function общийДоступ(public_) { return public_ ? { 'Access-Control-Allow-Origin': '*' } : {}; }

async function serveFile(res, base, relative, cache = false, public_ = false, head = false) {
  const safe = normalize(relative).replace(/^(\.\.(\\|\/|$))+/, '');
  const file = join(base, safe);
  if (!file.startsWith(base + sep)) return false;
  // Не задерживаем пересылку TS, пока Windows проверяет свежий файл.
  // Заголовки и тело относятся к одному открытому файлу даже при ротации.
  const handle = await open(file, 'r').catch(() => null);
  if (!handle) return false;
  let streaming = false;
  try {
    const info = await handle.stat();
    if (!info.isFile() || res.destroyed) return false;
    res.writeHead(200, { 'Content-Type': mime[extname(file)] || 'application/octet-stream',
      'Content-Length': info.size, 'Cache-Control': cache ? 'public, max-age=3600' : 'no-store', ...общийДоступ(public_) });
    if (head || !info.size) res.end();
    else {
      const body = handle.createReadStream({ end: info.size - 1 });
      streaming = true;
      void pipeline(body, res).catch(() => res.destroy());
    }
    return true;
  } finally {
    if (!streaming) await handle.close();
  }
}

function serveRangeMp4(req, res, filePath, public_ = false) {
  if (!existsSync(filePath)) return false;
  const size = statSync(filePath).size;
  const range = String(req.headers.range || '').match(/^bytes=(\d*)-(\d*)$/);
  const типы = { '.webm': 'video/webm', '.m4v': 'video/mp4', '.mp3': 'audio/mpeg', '.m4a': 'audio/mp4',
    '.aac': 'audio/aac', '.ogg': 'audio/ogg', '.opus': 'audio/ogg', '.wav': 'audio/wav' };
  const common = { 'Content-Type': типы[extname(filePath).toLowerCase()] || 'video/mp4', 'Accept-Ranges': 'bytes',
    'Cache-Control': 'no-cache, no-store', 'CDN-Cache-Control': 'no-store', ...общийДоступ(public_) };
  if (!range) {
    res.writeHead(200, { ...common, 'Content-Length': size });
    if (req.method === 'HEAD') res.end(); else void pipeline(createReadStream(filePath), res).catch(() => res.destroy());
    return true;
  }
  // «bytes=-N» — это последние N байт, а не первые: так плееры дочитывают
  // индекс MP4 с конца файла, и раньше они получали вместо него начало.
  const suffix = !range[1] && range[2];
  const start = suffix ? Math.max(0, size - Number(range[2])) : range[1] ? Math.min(size - 1, Number(range[1])) : 0;
  const end = !suffix && range[2] ? Math.min(size - 1, Number(range[2])) : size - 1;
  if (start > end || !Number.isFinite(start) || !Number.isFinite(end)) {
    res.writeHead(416, { 'Content-Range': `bytes */${size}` }); res.end(); return true;
  }
  res.writeHead(206, { ...common, 'Content-Length': end - start + 1, 'Content-Range': `bytes ${start}-${end}/${size}` });
  if (req.method === 'HEAD') res.end(); else void pipeline(createReadStream(filePath, { start, end }), res).catch(() => res.destroy());
  return true;
}

async function readLivePlaylist() {
  // При смене сессии проверяем новый файл первым. Как только он появился,
  // поздняя операция чтения старого списка не должна откатить номера назад.
  for (let attempt = 0; attempt < 2; attempt++) {
    const current = livePlaylist;
    const raw = await readFile(current, 'utf8').catch(() => null);
    if (current !== livePlaylist) continue;
    if (raw?.includes('#EXTINF:')) {
      previousPlaylist = null;
      return raw;
    }
    const previous = previousPlaylist;
    if (!previous || Date.now() >= previous.until) return null;
    const old = await readFile(previous.path, 'utf8').catch(() => null);
    if (current !== livePlaylist || previous !== previousPlaylist) continue;
    return Date.now() < previous.until ? old : null;
  }
  return null;
}

function prepareLivePlaylist(raw, segmentLimit, startOffset) {
  const lines = raw.trimEnd().split(/\r?\n/);
  const uriIndexes = lines.map((line, index) => line && !line.startsWith('#') ? index : -1).filter(index => index >= 0);
  if (!uriIndexes.length) return raw;
  const keepFrom = Math.max(0, uriIndexes.length - segmentLimit);
  const firstSegmentTag = lines.findIndex(line => line.startsWith('#EXT-X-PROGRAM-DATE-TIME') || line.startsWith('#EXTINF'));
  const bodyStart = keepFrom === 0 ? firstSegmentTag : uriIndexes[keepFrom - 1] + 1;
  const header = lines.slice(0, Math.max(1, firstSegmentTag));
  const sequenceIndex = header.findIndex(line => line.startsWith('#EXT-X-MEDIA-SEQUENCE:'));
  if (sequenceIndex >= 0) {
    const sequence = Number(header[sequenceIndex].split(':')[1]) || 0;
    header[sequenceIndex] = `#EXT-X-MEDIA-SEQUENCE:${sequence + keepFrom}`;
  }
  header.splice(1, 0, `#EXT-X-START:TIME-OFFSET=-${startOffset},PRECISE=YES`);
  return [...header, ...lines.slice(bodyStart), ''].join('\n');
}

// Приём файла с телефона: тело запроса пишется на диск как есть. Имя очищаем от
// путей и служебных символов, тип проверяем по расширению, размер ограничиваем
// свободным местом — загрузка не должна забить диск.
function safeUploadName(raw) {
  const name = basename(String(raw || '').replace(/\\/g, '/')).replace(/[\u0000-\u001f<>:"|?*]/g, '_').trim().slice(-120);
  return name && name !== '.' && name !== '..' ? name : '';
}

let uploadInProgress = false;
async function receiveUpload(req, rawName) {
  if (uploadInProgress) throw Object.assign(new Error('Дождитесь окончания загрузки предыдущего файла.'), { status: 409 });
  uploadInProgress = true;
  try { return await saveUpload(req, rawName); }
  finally { uploadInProgress = false; }
}

async function saveUpload(req, rawName) {
  const name = safeUploadName(rawName);
  if (!name || !MEDIA_EXTENSIONS.has(extname(name).toLowerCase())) throw new Error('Нужен видео- или аудиофайл (mp4, mkv, webm, mov, mp3 и т. п.).');
  const size = Number(req.headers['content-length']) || 0;
  mkdirSync(UPLOAD_DIR, { recursive: true });
  const { bavail, bsize } = await statfs(UPLOAD_DIR);
  const free = bavail * bsize;
  if (size && size > free - 2 * 1024 ** 3) throw new Error('На компьютере не хватает места для этого файла.');
  const target = join(UPLOAD_DIR, `${crypto.randomUUID().slice(0, 8)}-${name}`);
  const partial = `${target}.part`;
  // Без Content-Length (chunked) размер заранее не виден — считаем на лету и
  // обрываем, как только файл перестаёт помещаться: иначе он забил бы диск.
  const предел = Math.max(0, free - 2 * 1024 ** 3);
  let пришло = 0;
  const счётчик = new Transform({ transform(chunk, _enc, done) {
    пришло += chunk.length;
    done(пришло > предел ? new Error('На компьютере не хватает места для этого файла.') : null, chunk);
  } });
  try {
    await pipeline(req, счётчик, createWriteStream(partial));
    if (size && statSync(partial).size !== size) throw new Error('Файл пришёл не полностью, попробуйте ещё раз.');
    renameSync(partial, target);
  } catch (error) { rmSync(partial, { force: true }); throw error; }
  log(`Файл с устройства: ${name} (${Math.round(statSync(target).size / 1048576)} МБ)`);
  return target;
}

// Трек убрали из очереди — присланный файл больше не нужен (если его не держит другой трек).
// FFmpeg может ещё держать ролик открытым при создании превью в Windows.
// Перед каждой повторной попыткой сверяем ссылки во всех коллекциях.
async function dropUploadedFiles(items) {
  const pending = new Set(items.filter(item => item?.local && item.sourceUrl)
    .map(item => resolve(item.sourceUrl)).filter(file => dirname(file) === UPLOAD_DIR));
  for (const delay of [0, 60, 150, 300, 600]) {
    if (!pending.size) return;
    if (delay) await new Promise(done => setTimeout(done, delay));
    for (const other of [...queue, ...collections.allItems()]) {
      if (other.local && other.sourceUrl) pending.delete(resolve(other.sourceUrl));
    }
    for (const file of pending) {
      try { rmSync(file, { force: true }); pending.delete(file); }
      catch (error) {
        if (!['EBUSY', 'EPERM', 'EACCES'].includes(error.code)) pending.delete(file);
        logDetail(`Удаление загрузки: ${error.code}`);
      }
    }
  }
  if (pending.size) log(`Файлы загрузок ещё заняты: ${pending.size}`);
}

// Состояние для телефона: приложение подписывается и получает полный статус при
// каждом изменении, без опроса. Heartbeat держит соединение за Wi-Fi-роутером.
const слушателиСобытий = new Set();
let последнееСобытие = '';
let таймерСобытий = null;
let тактыСобытий = 0;

// Телефону незачем знать адреса и пользователей своих серверов: оставляем названия.
function дляСети(state, paired = false) {
  const servers = (state.config.servers || []).map(({ id, name, reachable, permanentLink, owner }) => ({ id, name, reachable, permanentLink, owner }));
  return { ...state, config: { ...state.config, servers, pairedPhones: undefined, accessPin: undefined, deviceId: undefined, whiteIp: paired ? state.config.whiteIp : '', remoteBindAddress: '' } };
}

// Привязка телефона к ПК: шестизначный код показан в настройках программы, действует
// десять минут и меняется после каждой привязки. Телефон получает ключ и дальше
// предъявляет его для настроек эфира.
const deviceName = () => String(config.deviceName || '').trim() || hostname();
const accessPinSet = () => /^\d{4,8}$/.test(String(config.accessPin || ''));
let pairingPin = '', pinIssuedAt = 0;
function rotatePin() { pairingPin = String(crypto.randomInt(0, 1000000)).padStart(6, '0'); pinIssuedAt = Date.now(); }
function currentPin() { if (!pairingPin || Date.now() - pinIssuedAt > 600000) rotatePin(); return pairingPin; }
const pairFailures = new Map();

function isPairedRequest(req) {
  if (isLoopbackAddress(req.socket.remoteAddress)) return true;
  const token = String(req.headers['x-vrcast-token'] || '');
  if (!token) return false;
  const hash = hashToken(token);
  return (config.pairedPhones || []).some(phone => sameSecret(phone.hash, hash));
}

let pairFailuresAll = [];
function pairPhone(req, body) {
  const ip = req.socket.remoteAddress;
  const recent = (pairFailures.get(ip) || []).filter(time => Date.now() - time < 300000);
  // Адресов в сети много: без общего лимита код подбирался бы с десятков IP сразу.
  pairFailuresAll = pairFailuresAll.filter(time => Date.now() - time < 300000);
  for (const [address, times] of pairFailures) if (!times.some(time => Date.now() - time < 300000)) pairFailures.delete(address);
  if (recent.length >= 5 || pairFailuresAll.length >= 15) throw Object.assign(new Error('Слишком много попыток. Подождите пять минут.'), { status: 429 });
  const given = String(body.code || '').replace(/\D/g, '');
  if (!sameSecret(given, currentPin()) && !(accessPinSet() && sameSecret(given, String(config.accessPin)))) {
    pairFailures.set(ip, [...recent, Date.now()]);
    pairFailuresAll.push(Date.now());
    throw Object.assign(new Error(accessPinSet() ? 'Неверный PIN.' : 'Неверный код. Он показан в настройках программы на ПК.'), { status: 403 });
  }
  const token = crypto.randomBytes(24).toString('base64url');
  const phone = { id: crypto.randomUUID().slice(0, 8), name: String(body.name || 'Устройство').slice(0, 40), kind: ['pc', 'web'].includes(body.kind) ? body.kind : 'phone', hash: hashToken(token), at: new Date().toISOString() };
  saveConfig({ pairedPhones: [phone, ...(config.pairedPhones || [])].slice(0, 20) });
  отозватьОтвязанныеПотоки();
  rotatePin();
  pairFailures.delete(ip);
  log(`Устройство привязано: ${phone.name}`);
  return token;
}

function pairedByToken(token) {
  if (!token) return null;
  const hash = hashToken(token);
  return (config.pairedPhones || []).find(phone => sameSecret(phone.hash, hash)) || null;
}

function отозватьОтвязанныеПотоки() {
  for (const res of слушателиСобытий) {
    if (res.networkToken !== null && !pairedByToken(res.networkToken)) {
      слушателиСобытий.delete(res);
      res.destroy();
    }
  }
}

function рассылкаСобытий(только = null) {
  отозватьОтвязанныеПотоки();
  if (только && !слушателиСобытий.has(только)) return;
  const текст = JSON.stringify(дляСети(status(false)));
  const событие = `data: ${текст}\n\n`;
  if (только) { sendSse(только, событие); return; }
  if (текст === последнееСобытие) return;
  последнееСобытие = текст;
  for (const res of слушателиСобытий) sendSse(res, событие);
}

function запуститьСобытия() {
  if (таймерСобытий) return;
  таймерСобытий = setInterval(() => {
    try {
      рассылкаСобытий();
      if (++тактыСобытий % 37 === 0) {
        for (const res of слушателиСобытий) sendSse(res, ': ping\n\n', { heartbeat: true });
      }
    } catch {}
  }, 400);
  таймерСобытий.unref?.();
}

function остановитьСобытия() {
  clearInterval(таймерСобытий);
  таймерСобытий = null; последнееСобытие = '';
}

function закрытьСерверИВыйти() {
  shuttingDown = true;
  отменитьЗамеры();
  clearInterval(hlsHealthTimer);
  for (const timer of [warmTimer, tunnelSwitchTimer, outputSwitchTimer, handoffTimer, relayRecoveryTimer]) clearTimeout(timer);
  остановитьСобытия();
  остановитьЭнергию();
  for (const res of [...слушателиСобытий, ...слушателиЭнергии]) closeSse(res);
  server.close(() => process.exit(process.exitCode ?? 0));
  server.closeIdleConnections?.();
  setTimeout(() => server.closeAllConnections?.(), 300).unref();
  setTimeout(() => process.exit(process.exitCode ?? 0), 2000).unref();
}

// Включили или выключили пульт: меняем адрес прослушивания.
// Выключено — слушаем только свой компьютер (и системе не за что просить файрвол).
let слушаемАдрес = HOST;
let перепривязкаИдёт = false;
// Порт свободен? Проверка перед сменой: занятый порт уронил бы программу.
function portIsFree(port, host) {
  return new Promise(resolve => {
    const probe = netCreateServer();
    probe.once('error', error => resolve(error));
    probe.listen(port, host, () => probe.close(() => resolve(null)));
  });
}
// Новый порт из настроек вступает в силу сразу, без перезапуска программы. Окно и телефоны переходят сами.
// Перезапуск MediaMTX рвёт эфир у зрителей. Во время эфира откладываем его до
// остановки (смена порта, включение доступа по сети, переименование ПК).
let перезапускMtxОтложен = false;
function перезапуститьMtxКогдаМожно(причина) {
  if (!mediaMtxProcess) return;
  if (!activeKind) return restartMediaMtx();
  if (!перезапускMtxОтложен) log(`${причина} — применю после остановки эфира, чтобы не оборвать зрителей`);
  перезапускMtxОтложен = true;
}
// Слушать другой порт или адрес. Не вышло (занят) — возвращаемся на прежний,
// а не роняем программу посреди эфира.
function перепривязать(порт, адрес, прежнийПорт, прежнийАдрес, послеУспеха) {
  // Идущие запросы и потоки не рвём: окно шлёт их сразу после ответа на смену
  // настройки (раздел «Телефон» включает доступ по сети), и принудительный
  // обрыв давал ERR_CONNECTION_* на lan-info, pair/pin и energy. Старые
  // соединения доживают на прежнем сокете (адрес проверяется в каждом запросе),
  // а при смене порта закрываем только простаивающие: иначе клиент мог бы
  // продолжать ходить на старый порт по уже открытому соединению.
  // Начиная с Node 19 server.close() сам закрывает и простаивающие соединения —
  // а окно как раз собирается ими воспользоваться. На время закрытия слушателя
  // подменяем этот метод пустышкой.
  server.closeIdleConnections = () => {};
  server.close();
  delete server.closeIdleConnections;
  if (порт !== прежнийПорт) server.closeIdleConnections?.();
  const откат = error => {
    log(`Не удалось занять ${адрес}:${порт} (${error.code || error.message}) — остаюсь на ${прежнийАдрес}:${прежнийПорт}`);
    PORT = прежнийПорт; слушаемАдрес = прежнийАдрес;
    const прежняяСеть = { port: прежнийПорт, lanAccess: прежнийАдрес === '0.0.0.0' };
    try { saveConfig(прежняяСеть); }
    catch (ошибка) {
      config = { ...config, ...прежняяСеть };
      log(`Не удалось записать прежние сетевые настройки: ${ошибка.code || ошибка.message}`);
    }
    const ошибкаОтката = ошибка => { перепривязкаИдёт = false; log(`Не удалось восстановить слушатель: ${ошибка.code || ошибка.message}`); };
    server.once('error', ошибкаОтката);
    server.listen(прежнийПорт, прежнийАдрес, () => { server.off('error', ошибкаОтката); перепривязкаИдёт = false; });
  };
  server.once('error', откат);
  server.listen(порт, адрес, () => {
    server.off('error', откат);
    перепривязкаИдёт = false;
    послеУспеха?.();
  });
}

function applyPortChange() {
  if (process.env.VRCAST_PORT) return;
  const wanted = validPort(config.port) ? Number(config.port) : 4717;
  if (wanted === PORT) { перепривязкаИдёт = false; return; }
  const old = PORT;
  PORT = wanted;
  const прежнийАдрес = слушаемАдрес;
  слушаемАдрес = config.lanAccess === true ? '0.0.0.0' : HOST;
  перепривязать(PORT, слушаемАдрес, old, прежнийАдрес, () => {
    log(`Порт программы: ${old} → ${PORT}`);
    if (прежнийАдрес !== HOST && слушаемАдрес === HOST) закрытьСетевыеСоединения();
    // Переподнимаем службы только после успешной смены порта.
    if (tunnelProcess) { stopPublicTunnel(); if (config.outputMode === 'tunnel') setTimeout(startPublicTunnel, 500); }
    перезапуститьMtxКогдаМожно('Быстрые ссылки RTSP сменят порт');
  });
}
// Открытые соединения: при выключении доступа по сети рвём только чужие
// (телефоны), а соединения самого окна остаются нетронутыми.
const соединенияСервера = new Set();
function закрытьСетевыеСоединения() {
  for (const сокет of соединенияСервера) if (!isLoopbackAddress(сокет.remoteAddress)) сокет.destroy();
}

function applyLanAccess() {
  const wanted = config.lanAccess === true ? '0.0.0.0' : HOST;
  if (wanted !== слушаемАдрес) {
    const прежний = слушаемАдрес;
    слушаемАдрес = wanted;
    перепривязать(PORT, wanted, PORT, прежний);
  } else перепривязкаИдёт = false;
  if (config.lanAccess !== true) закрытьСетевыеСоединения();
  log(config.lanAccess === true ? 'Доступ с других устройств включён' : 'Доступ с других устройств выключен');
}

// Свои адреса: только они имеют право на пульт управления.
const localHosts = () => new Set([`127.0.0.1:${PORT}`, `localhost:${PORT}`, `[::1]:${PORT}`]);

const server = http.createServer(async (req, res) => {
  try {
    const url = new URL(req.url, `http://${req.headers.host || 'localhost'}`);
    const requestHost = String(req.headers.host || '').split(':')[0].toLowerCase();
    // Раньше список адресов был записан руками и туннель localhost.run в него
    // не попал. По такой ссылке отдавалось окно плейлиста, рассчитанное на этот
    // же компьютер: четыре секунды истории и старт в полутора секундах от края.
    // Через интернет игроку этого не хватало никогда — «ссылка для друзей не
    // грузит». Заодно через неё открывался весь пульт управления, а не только
    // поток. Теперь адрес берётся у самого туннеля.
    const tunnelHost = (() => { try { return tunnelUrl ? new URL(tunnelUrl).hostname.toLowerCase() : ''; } catch { return ''; } })();
    // Туннель приходит к нам с этого же ПК; подставленный Host из сети — не туннель.
    const publicTunnelHost = isLoopbackAddress(req.socket.remoteAddress) && Boolean((tunnelHost && requestHost === tunnelHost)
      || /\.(trycloudflare\.com|pinggy-free\.link|free\.pinggy\.net|serveo\.net|serveousercontent\.com)$/.test(requestHost));
    if (publicTunnelHost && !url.pathname.startsWith('/stream/')
      && url.pathname !== '/watch' && url.pathname !== '/vendor/hls.min.js') {
      return json(res, 404, { error: 'Через публичную ссылку доступен только медиапоток.' });
    }
    // Пульт управления открыт только со своего же адреса. Без этой проверки
    // любая открытая вкладка в браузере могла послать сюда простой POST без
    // предварительного запроса — включить захват экрана, поднять публичную
    // ссылку, снести сервер по SSH — и подменой DNS выдать себя за 127.0.0.1.
    const hostHeader = String(req.headers.host || '').toLowerCase();
    const fromNetwork = !publicTunnelHost && !isLoopbackAddress(req.socket.remoteAddress);
    if (fromNetwork) {
      // Устройство из своей сети (телефон): только при включённом «пульте для
      // телефона» и только к разрешённым маршрутам — без ключей, настроек и выхода.
      if (!config.lanAccess || !isPrivateAddress(req.socket.remoteAddress) || !lanHostAllowed(hostHeader, PORT)) {
        return json(res, 403, { error: 'Доступ с других устройств выключен.' });
      }
      res.forNetwork = true;
      res.paired = isPairedRequest(req);
      // Без привязки — только узнать имя ПК, открыть пульт, ввести код и смотреть поток.
      // Раньше без PIN любой в той же Wi-Fi управлял эфиром и читал файлы очереди.
      if (!res.paired && !lanRouteOpenWithPin(req.method, url.pathname)) {
        return accessPinSet()
          ? json(res, 401, { error: 'Нужен PIN этого ПК.', code: 'pin' })
          : json(res, 401, { error: 'Нужна привязка к ПК: введите код из настроек программы.', code: 'pairing' });
      }
      if (!lanRouteAllowed(req.method, url.pathname)) {
        if (!lanRoutePaired(req.method, url.pathname)) return json(res, 403, { error: 'Это действие доступно только на самом компьютере.' });
        if (!res.paired) return json(res, 401, { error: 'Нужна привязка к ПК: введите код из настроек программы.', code: 'pairing' });
      }
      const origin = String(req.headers.origin || '');
      if (origin && origin !== `http://${hostHeader}`) return json(res, 403, { error: 'Запрос со стороннего сайта.' });
    } else {
      if (!publicTunnelHost && !localHosts().has(hostHeader)) {
        return json(res, 403, { error: 'Обращение с чужого адреса.' });
      }
      const origin = String(req.headers.origin || '');
      if (origin && origin !== `http://${hostHeader}` && !publicTunnelHost) {
        return json(res, 403, { error: 'Запрос со стороннего сайта.' });
      }
    }
    const прокси = req.method === 'GET' && url.pathname.match(/^\/hls-proxy\/([^/]+)\/(?:index\.m3u8|seg\/(\d+)\.ts)$/);
    if (прокси) return await отдатьПрокси(res, decodeURIComponent(прокси[1]), прокси[2] === undefined ? null : Number(прокси[2]));
    if (req.method === 'GET' && url.pathname === '/api/status') return json(res, 200, status(url.searchParams.get('logs') !== '0'));
    if (req.method === 'POST' && url.pathname === '/api/link/check') return json(res, 200, await checkViewerLink());
    if (req.method === 'POST' && url.pathname === '/api/parsers/check') { await runParsersCheck(); return json(res, 200, { ...parsersState, message: parsersMessage(parsersState) }); }
    if (req.method === 'POST' && url.pathname === '/api/delivery/auto') {
      const body = await readBody(req);
      saveConfig({ deliveryAuto: body.auto !== false });
      if (config.deliveryAuto) applyAutoDelivery(true);
      return json(res, 200, status(false).delivery);
    }
    if (req.method === 'GET' && url.pathname === '/api/capture-preview') {
      if (existsSync(CAPTURE_PREVIEW)) { res.writeHead(200, { 'Content-Type': 'image/jpeg', 'Cache-Control': 'no-store' }); await pipeline(createReadStream(CAPTURE_PREVIEW), res).catch(() => res.destroy()); return; }
      return json(res, 404, { error: 'Предпросмотр ещё не создан.' });
    }
    if (req.method === 'GET' && url.pathname === '/api/app-icon') {
      const ключ = String(url.searchParams.get('key') || '');
      const файл = join(ICON_DIR, `${ключ}.png`);
      if (!/^[0-9a-f]{40}$/.test(ключ) || !existsSync(файл)) return json(res, 404, { error: 'Значок не найден.' });
      res.writeHead(200, { 'Content-Type': 'image/png', 'Cache-Control': 'max-age=3600' });
      await pipeline(createReadStream(файл), res).catch(() => res.destroy()); return;
    }
    if (req.method === 'POST' && url.pathname === '/api/capture-preview') return json(res, 200, await generateCapturePreview());
    if (req.method === 'GET' && url.pathname === '/api/capture-sources') {
      const [windows, monitors, audioDevices, audioOutputs] = await Promise.all([listWindows(), listMonitors(), listAudioDevices(), listAudioOutputs()]);
      return json(res, 200, { windows, monitors, audioDevices, audioOutputs });
    }
    if (req.method === 'GET' && url.pathname === '/api/windows') return json(res, 200, await listWindows());
    // Окно «Журнал»: записи текущего запуска. level=important (по умолчанию: предупреждения,
    // ошибки и ключевые события) | all (всё важное и обычное) | debug (вместе с подробностями).
    // Для записей с кодом приходит разбор из каталога диагностики на нужном языке.
    if (req.method === 'GET' && url.pathname === '/api/logs') {
      const lang = url.searchParams.get('lang') === 'en' ? 'en' : 'ru';
      const level = ['important', 'all', 'debug'].includes(url.searchParams.get('level')) ? url.searchParams.get('level') : 'important';
      const лимит = Math.max(20, Math.min(1000, Number(url.searchParams.get('limit')) || 300));
      const записи = logEntries({ minLevel: level === 'debug' ? 'debug' : 'info', limit: 1000 })
        .filter(e => level !== 'important' || levelRank(e.level) >= 2 || ВАЖНЫЕ_СОБЫТИЯ.test(e.event)).slice(-лимит);
      const проблемы = {};
      for (const e of записи) if (e.code && !проблемы[e.code]) { const разбор = describeProblem(e.code, lang); if (разбор) проблемы[e.code] = разбор; }
      return json(res, 200, { level, folder: LOG_DIR, problems: проблемы,
        entries: записи.map(e => ({ time: stampTime(e.ts), level: e.level, component: e.component, event: e.event, message: redact(e.message), code: e.code || '', count: e.count })) });
    }
    // «Отчёт для помощи»: собирается, сохраняется в logs\vrcast-report.txt и возвращается текстом
    // (кнопка «Скопировать отчёт»). open=true дополнительно показывает файл в проводнике.
    if (req.method === 'POST' && url.pathname === '/api/report') {
      const тело = await readBody(req).catch(() => ({}));
      const текст = await собратьОтчётТекст(тело.lang === 'en' ? 'en' : 'ru');
      const файл = join(LOG_DIR, 'vrcast-report.txt');
      await writeFile(файл, текст, 'utf8');
      logger.write('info', 'сервер', 'REPORT_BUILT', `Отчёт для помощи собран (${Math.round(Buffer.byteLength(текст) / 1024)} КБ): logs\\vrcast-report.txt`);
      if (тело.open === true) {
        if (IS_WIN) spawn('explorer.exe', [`/select,${файл}`], { windowsHide: true, detached: true, stdio: 'ignore' }).on('error', () => {}).unref();
        else spawn('xdg-open', [LOG_DIR], { detached: true, stdio: 'ignore' }).on('error', () => {}).unref();
      }
      return json(res, 200, { ok: true, file: файл, text: текст });
    }
    if (req.method === 'POST' && url.pathname === '/api/logs/open') {
      // Открыть папку через проводник: копировать путь руками неудобно.
      spawn(IS_WIN ? 'explorer.exe' : 'xdg-open', [LOG_DIR], { windowsHide: true, detached: true, stdio: 'ignore' }).on('error', () => {}).unref();
      return json(res, 200, { ok: true });
    }
    if (req.method === 'POST' && url.pathname === '/api/cache/clear') {
      // Играющий и качающийся треки не трогаем: файл занят, и эфир оборвётся.
      let удалено = 0, оставлено = 0;
      try {
        for (const name of readdirSync(mediaCacheDir())) {
          if (занятыеКлючиКеша().has(name)) { оставлено++; continue; }
          rmSync(join(mediaCacheDir(), name), { recursive: true, force: true }); удалено++;
        }
      } catch {}
      log(`Скачанные видео удалены: ${удалено}${оставлено ? `, оставлено занятых эфиром — ${оставлено}` : ''}`);
      cleanupStorage();
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/update/check') {
      // Кнопка «Проверить» в настройках: спрашиваем GitHub сейчас.
      await checkForUpdate();
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/update/apply') {
      // Качаем и ставим по кнопке. Отвечаем сразу (202), прогресс — в статусе;
      // когда файл готов, сервер сам подменит exe и перезапустится.
      // Версия могла выйти после последней проверки — спрашиваем GitHub заново.
      void (updateCheckInFlight ?? (updateState.available ? Promise.resolve() : checkForUpdate()))
        .then(startUpdateInstall)
        .catch(error => log(`Установка обновления: ${error.message}`));
      return json(res, 202, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/update/apply-script') {
      // Оболочка не подтвердила запуск. Никогда не обходим проверку подписи
      // или резервное копирование через внешний сценарий подмены.
      if (installingUpdate && updateState.swapReady) {
        installingUpdate = false;
        updateState = { ...updateState, installing: false, swapReady: false, ready: false,
          error: 'Оболочка не установила обновление. Повторите попытку или скачайте установщик со страницы релизов.' };
      }
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/servers') {
      const body = await readBody(req);
      const server = await deployServer(body);
      return json(res, 201, { server: { id: server.id, name: server.name, host: server.host, rtspPort: server.rtspPort }, status: status() });
    }
    if (req.method === 'POST' && url.pathname === '/api/servers/attach') {
      const body = await readBody(req);
      const server = await attachServer(body);
      return json(res, 201, { server: { id: server.id, name: server.name, host: server.host }, status: status() });
    }
    // Ключ публикации отдаём только своему интерфейсу — чтобы человек мог его
    // скопировать и передать другу. Наружу он не уходит: пульт закрыт по Host.
    if (req.method === 'GET' && /^\/api\/servers\/[^/]+\/key$/.test(url.pathname)) {
      const id = decodeURIComponent(url.pathname.split('/')[3]);
      const server = savedServers().find(item => item.id === id);
      if (!server) return json(res, 404, { error: 'Сервер не найден.' });
      return json(res, 200, { key: server.publishKey || '', host: server.host, rtspPort: server.rtspPort || SERVER_RTSP_PORT });
    }
    if (req.method === 'POST' && /^\/api\/servers\/[^/]+\/edit$/.test(url.pathname)) {
      const id = decodeURIComponent(url.pathname.split('/')[3]);
      const body = await readBody(req);
      const server = editServer(id, body);
      return json(res, 200, { server: { id: server.id, name: server.name, host: server.host }, status: status() });
    }
    if (req.method === 'POST' && /^\/api\/servers\/[^/]+\/channel$/.test(url.pathname)) {
      const id = decodeURIComponent(url.pathname.split('/')[3]);
      const body = await readBody(req);
      const channel = String(body.channel || 'live').replace(/[^a-z0-9_-]/gi, '').slice(0, 40) || 'live';
      const list = savedServers().map(item => item.id === id ? { ...item, channel } : item);
      saveConfig({ servers: list });
      remoteChannelRejected = false;
      // Перезапускается только пушер, чей адрес поменялся (тот же канал —
      // никто из зрителей не отваливается).
      if (config.outputMode === 'remote') syncRtspPush();
      log(`Свой сервер: канал ${channel}`);
      return json(res, 200, status());
    }
    if (req.method === 'POST' && /^\/api\/servers\/[^/]+\/linkmode$/.test(url.pathname)) {
      const id = decodeURIComponent(url.pathname.split('/')[3]);
      const body = await readBody(req);
      setServerLinkMode(id, { permanent: body.permanent, regenerate: Boolean(body.regenerate) });
      return json(res, 200, status());
    }
    if (req.method === 'POST' && /^\/api\/servers\/[^/]+\/remove$/.test(url.pathname)) {
      const id = decodeURIComponent(url.pathname.split('/')[3]);
      const body = await readBody(req);
      const result = await removeServer(id, String(body.password || ''));
      return json(res, 200, { ...result, status: status() });
    }
    if (req.method === 'POST' && /^\/api\/servers\/[^/]+\/activate$/.test(url.pathname)) {
      const id = decodeURIComponent(url.pathname.split('/')[3]);
      if (!allServers().some(item => item.id === id)) throw new Error('Сервер не найден.');
      // Уже вещаем через этот же сервер — не дёргаем пушер заново. Раньше
      // быстрые повторные тычки по карточке рвали и поднимали RTSP по кругу,
      // и переключение будто зависало.
      if (config.outputMode === 'remote' && config.activeServerId === id) return json(res, 200, status());
      saveConfig({ activeServerId: id, outputMode: 'remote' });
      remoteReachable = null; remoteChannelRejected = false;
      probeAllServers();
      stopPublicTunnel();
      syncRtspPush();
      log(`Эфир переключён на свой сервер: ${activeServer()?.name || id}`);
      return json(res, 200, status());
    }
    if (url.pathname === '/api/collections' || url.pathname.startsWith('/api/collections/')) {
      try {
        const parts = url.pathname.split('/').filter(Boolean).slice(2);
        const view = extra => ({ ...collectionsView(true), ...extra });
        if (!parts.length && req.method === 'GET') return json(res, 200, view());
        if (!parts.length && req.method === 'POST') { createCollection((await readBody(req)).name); return json(res, 201, view({ status: status(false) })); }
        if (parts[0] === 'folder' && req.method === 'GET') return json(res, 200, { path: COLLECTIONS_DIR });
        if (parts[0] === 'open-folder' && req.method === 'POST') {
          if (res.forNetwork) return json(res, 403, { error: 'Это действие доступно только на самом компьютере.' });
          mkdirSync(COLLECTIONS_DIR, { recursive: true }); openFolder(COLLECTIONS_DIR);
          return json(res, 200, { ok: true, path: COLLECTIONS_DIR });
        }
        const id = decodeURIComponent(parts[0] || '');
        if (!collections.has(id)) return json(res, 404, { error: 'Коллекция не найдена.' });
        if (parts.length === 2 && parts[1] === 'activate' && req.method === 'POST') { activateCollection(id); return json(res, 200, view({ status: status(false) })); }
        if (parts.length === 2 && parts[1] === 'clear' && req.method === 'POST') {
          if (id === collections.active) { const previous = [...queue]; очиститьОчередь(); await dropUploadedFiles(previous); }
          else collections.clear(id);
          return json(res, 200, view({ status: status(false) }));
        }
        if (parts.length === 2 && parts[1] === 'duplicate' && req.method === 'POST') {
          if (id === collections.active) collections.save(queue, { loopMode: config.loopMode });
          collections.duplicate(id); return json(res, 201, view());
        }
        if (parts.length === 1 && req.method === 'PATCH') { collections.rename(id, (await readBody(req)).name); return json(res, 200, view()); }
        if (parts.length === 1 && req.method === 'DELETE') {
          const wasActive = id === collections.active;
          if (wasActive) collections.save(queue, { loopMode: config.loopMode });
          const next = collections.remove(id);
          if (wasActive) { const data = collections.read(next); replaceQueue(normalizeList(data.items)); if (['once', 'one', 'all'].includes(data.loopMode)) saveConfig({ loopMode: data.loopMode }); }
          log('Коллекция удалена');
          return json(res, 200, view({ status: status(false) }));
        }
      } catch (error) { return json(res, error.status || 400, { error: error.message }); }
    }
    if (req.method === 'POST' && url.pathname === '/api/queue') {
      const body = await readBody(req);
      const rawUrl = String(body.url || '').trim();
      if (fromNetwork && !await allowedPhoneUrl(rawUrl)) return json(res, 403, { error: 'С телефона доступна только внешняя ссылка на видео.' });
      const result = await addUrl(rawUrl, { anime: body.anime, confirm: body.confirm });
      // Большой плейлист — сначала спрашиваем, ничего не добавляя.
      if (result.ask) return json(res, 200, { ask: result.ask });
      return json(res, 201, { added: result, status: status() });
    }
    if (req.method === 'POST' && url.pathname === '/api/pair') {
      try { return json(res, 200, { token: pairPhone(req, await readBody(req)) }); }
      catch (error) { return json(res, error.status || 400, { error: error.message }); }
    }
    if (req.method === 'POST' && url.pathname === '/api/pair/forget') {
      const current = pairedByToken(String(req.headers['x-vrcast-token'] || ''));
      if (!current) return json(res, 401, { error: 'Устройство не привязано.' });
      saveConfig({ pairedPhones: config.pairedPhones.filter(phone => phone.hash !== current.hash) });
      отозватьОтвязанныеПотоки();
      return json(res, 200, { ok: true });
    }
    if (req.method === 'GET' && url.pathname === '/api/pair/check') return json(res, 200, { paired: true, id: pairedByToken(String(req.headers['x-vrcast-token'] || ''))?.id || '' });
    if (req.method === 'GET' && url.pathname === '/api/pair/pin') return json(res, 200, { pin: currentPin(), phones: (config.pairedPhones || []).length });
    if (req.method === 'POST' && url.pathname === '/api/pair/pin/rotate') { rotatePin(); return json(res, 200, { pin: pairingPin, phones: (config.pairedPhones || []).length }); }
    if (req.method === 'POST' && url.pathname === '/api/pair/remove') {
      const body = await readBody(req);
      saveConfig({ pairedPhones: (config.pairedPhones || []).filter(phone => phone.id !== String(body.id)) });
      отозватьОтвязанныеПотоки();
      return json(res, 200, { phones: (config.pairedPhones || []).length });
    }
    if (req.method === 'POST' && url.pathname === '/api/pair/rename') {
      const body = await readBody(req);
      const name = String(body.name || '').replace(/[\u0000-\u001f]/g, '').trim().slice(0, 40);
      if (!name) return json(res, 400, { error: 'Имя не может быть пустым.' });
      saveConfig({ pairedPhones: (config.pairedPhones || []).map(phone => phone.id === String(body.id) ? { ...phone, name } : phone) });
      return json(res, 200, { phones: (config.pairedPhones || []).length });
    }
    if (req.method === 'POST' && url.pathname === '/api/pair/clear') { saveConfig({ pairedPhones: [] }); отозватьОтвязанныеПотоки(); rotatePin(); log('Все телефоны отвязаны'); return json(res, 200, { pin: pairingPin, phones: 0 }); }
    if (req.method === 'GET' && url.pathname === '/api/lan-info') {
      const pinRequired = accessPinSet();
      if (pinRequired && !isPairedRequest(req)) return json(res, 200, { name: deviceName(), version: APP_VERSION, port: PORT, pinRequired, theme: config.theme || '' });
      const { rtsp, playbackUrl } = status(false);
      if (!config.deviceId) saveConfig({ deviceId: crypto.randomUUID() });
      return json(res, 200, { id: config.deviceId, kind: 'pc', name: deviceName(), version: APP_VERSION, port: PORT, rtspPort: RTSP_PORT, lanAccess: config.lanAccess === true, pinRequired, theme: config.theme || '',
        addresses: getLanAddresses().map(address => `http://${address}:${PORT}`), playbackUrl, rtspLanUrls: rtsp?.lanUrls || [] });
    }
    if (req.method === 'GET' && (url.pathname === '/api/events' || url.pathname === '/api/energy')) {
      if (shuttingDown) return json(res, 503, { error: 'Программа закрывается.' });
      const события = url.pathname === '/api/events';
      const слушатели = события ? слушателиСобытий : слушателиЭнергии;
      слушатели.add(res);
      res.once('close', () => {
        слушатели.delete(res);
        if (!слушатели.size) (события ? остановитьСобытия : остановитьЭнергию)();
      });
      res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache', Connection: 'keep-alive' });
      sendSse(res, события ? 'retry: 2000\n\n' : 'retry: 3000\n\n');
      if (события) {
        res.networkToken = fromNetwork ? String(req.headers['x-vrcast-token'] || '') : null;
        рассылкаСобытий(res);
        запуститьСобытия();
      }
      return;
    }
    if (req.method === 'POST' && url.pathname === '/api/servers/speedtest') {
      if (activeKind) throw new Error('Остановите эфир — замер забьёт канал и помешает зрителям.');
      if (проверкаТуннелей.running) throw new Error('Дождитесь окончания проверки туннелей.');
      if (!remoteRtspTarget()) throw new Error('Сначала выберите свой сервер.');
      замеритьКаналСервера('по кнопке').catch(() => {});
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/tunnels/test') {
      if (activeKind) throw new Error('Остановите эфир — проверка забьёт канал и помешает зрителям.');
      if (замерСервера.running) throw new Error('Дождитесь окончания замера скорости сервера.');
      проверитьТуннели().catch(error => log(`Проверка туннелей: ${error.message}`));
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/queue/inspect') {
      // Для аниме-сайтов — сведения для окна выбора: серии, озвучки, качество.
      const rawUrl = String((await readBody(req)).url || '').trim();
      if (!validWebUrl(rawUrl) || !isAnimeUrl(rawUrl)) return json(res, 200, { kind: 'other' });
      if (fromNetwork && !await allowedPhoneUrl(rawUrl)) return json(res, 403, { error: 'С телефона доступна только внешняя ссылка на видео.' });
      try { return json(res, 200, { kind: 'anime', ...await inspectAnime(rawUrl) }); }
      catch (error) { throw new Error(`Не удалось получить серии: ${error.message}`); }
    }
    if (req.method === 'POST' && url.pathname === '/api/queue/local') {
      const body = await readBody(req); const added = await addLocalFiles(Array.isArray(body.paths) ? body.paths : []);
      return json(res, 201, { added, status: status() });
    }
    if (req.method === 'GET' && url.pathname === '/api/queue/export') {
      const data = JSON.stringify(exportQueue(), null, 2);
      res.writeHead(200, { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store',
        'Content-Disposition': `attachment; filename="vrcast-queue-${new Date().toISOString().slice(0, 10)}.json"` });
      res.end(data); return;
    }
    if (req.method === 'POST' && url.pathname === '/api/queue/import') {
      const added = importQueue(await readBody(req));
      return json(res, 200, { added, status: status() });
    }
    if (req.method === 'POST' && url.pathname === '/api/queue/move') {
      // Перетаскивание в очереди: ролик встаёт на новое место, играющий
      // продолжает играть, а «следующий» считается уже по новому порядку.
      const body = await readBody(req);
      const from = queue.findIndex(item => item.id === String(body.id || ''));
      if (from < 0) throw new Error('Ролик не найден в очереди.');
      const to = Math.max(0, Math.min(queue.length - 1, Math.round(Number(body.to) || 0)));
      if (from !== to) {
        const [item] = queue.splice(from, 1);
        queue.splice(to, 0, item);
        log(`Порядок: «${item.title}» перенесено с ${from + 1}-го на ${to + 1}-е место`);
        if (currentId) queueIndex = Math.max(0, queue.findIndex(entry => entry.id === currentId));
        saveQueue(); prefetchQueue(0);
      }
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/queue/upload') {
      const file = await receiveUpload(req, url.searchParams.get('name'));
      const added = await addLocalFiles([file]);
      // Нечитаемый файл addLocalFiles кладёт в очередь «недоступным»; присланное с телефона так не оставляем.
      if (!added.length || added.some(item => item.unavailable)) {
        queue = queue.filter(item => !added.includes(item)); saveQueue(); rmSync(file, { force: true });
        throw new Error('Файл не удалось прочитать: это не видео и не звук.');
      }
      for (const item of added) item.title = safeUploadName(url.searchParams.get('name')) || item.title;
      saveQueue();
      return json(res, 201, { added, status: status() });
    }
    if ((req.method === 'GET' || req.method === 'POST') && /^\/api\/queue\/[^/]+\/tracks$/.test(url.pathname)) {
      const item = queue.find(entry => entry.id === decodeURIComponent(url.pathname.split('/')[3]));
      if (!item) return json(res, 404, { error: 'Ролик не найден в очереди.' });
      if (req.method === 'GET') return json(res, 200, await trackInfo(item));
      return json(res, 200, await setTracks(item, await readBody(req)));
    }
    if (req.method === 'DELETE' && url.pathname.startsWith('/api/queue/')) {
      const id = decodeURIComponent(url.pathname.split('/').pop());
      const removedIndex = queue.findIndex(item => item.id === id);
      if (removedIndex >= 0) log(`Убрано из очереди: «${queue[removedIndex].title}»${id === currentId && activeKind === 'queue' ? ' — оно играло, перехожу к следующему' : ''}`);
      const removedItem = removedIndex >= 0 ? queue[removedIndex] : null;
      // Чужой файл убрали: владельцу сообщим при следующем обмене, и он уберёт его у себя.
      queue = queue.filter(item => item.id !== id); forgetItemState(id); saveQueue();
      // Удаление играющего трека раньше оставляло висячий currentId и сбитый
      // queueIndex: UI показывал «эфир не запущен», а очередь после трека вставала.
      if (activeKind === 'queue' && removedIndex >= 0) {
        if (id === currentId) {
          if (!queue.length) stopActive();
          else transitionQueueTo(Math.min(removedIndex, queue.length - 1), 0);
        } else if (removedIndex < queueIndex) queueIndex--;
      }
      if (removedItem) await dropUploadedFiles([removedItem]);
      return json(res, 200, status());
    }
    if (req.method === 'DELETE' && url.pathname === '/api/queue') {
      const previous = [...queue];
      очиститьОчередь();
      await dropUploadedFiles(previous);
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/config') {
      let body = await readBody(req);
      if (перепривязкаИдёт) return json(res, 409, { error: 'Настройки сети ещё применяются. Повторите сохранение.' });
      // Телефон меняет только настройки эфира; кеш, порт, доступ из сети и прочее — на самом ПК.
      if (res.forNetwork) body = pickNetworkConfig(body);
      const next = {
        outputMode: ['local', 'tunnel', 'remote'].includes(body.outputMode) ? body.outputMode : (config.outputMode || 'local'),
        // Явная смена способа доставки в настройках выключает авто; вернуть — deliveryAuto: true.
        deliveryAuto: typeof body.deliveryAuto === 'boolean' ? body.deliveryAuto
          : (['local', 'tunnel', 'remote'].includes(body.outputMode) && body.outputMode !== config.outputMode ? false : isAutoDelivery(config)),
        cacheRoot: typeof body.cacheRoot === 'string' ? body.cacheRoot.trim().slice(0, 300) : config.cacheRoot,
        videoBitrate: ближайшийБитрейт(body.videoBitrate ?? config.videoBitrate),
        autoQuality: body.autoQuality === undefined ? config.autoQuality !== false : Boolean(body.autoQuality),
        encoderMode: ['auto', 'gpu', 'cpu'].includes(body.encoderMode) ? body.encoderMode : (config.encoderMode || 'auto'),
        whiteIp: body.whiteIp === undefined ? (config.whiteIp || '') : String(body.whiteIp).trim().replace(/^\w+:\/\//, '').split(/[/:]/)[0].slice(0, 60).replace(/[^a-z0-9.:-]/gi, ''),
        directAccess: typeof body.directAccess === 'boolean' ? body.directAccess : config.directAccess === true,
        tunnelProvider: ['auto', ...Object.keys(ТУННЕЛИ)].includes(body.tunnelProvider) ? body.tunnelProvider : (config.tunnelProvider || 'auto'),
        // Только адрес одной из карт этого ПК — чужое значение не пройдёт.
        routeAuto: body.remoteBindAddress === undefined ? config.routeAuto : body.remoteBindAddress === '__auto',
        remoteBindAddress: body.remoteBindAddress === undefined ? (config.remoteBindAddress || '')
          : сетевыеКарты().some(карта => карта.address === body.remoteBindAddress) ? body.remoteBindAddress : '',
        remoteBindName: body.remoteBindAddress === undefined ? (config.remoteBindName || '')
          : сетевыеКарты().find(карта => карта.address === body.remoteBindAddress)?.name || '',
        cacheLimitGb: Math.max(0, Math.min(200, Number(body.cacheLimitGb ?? config.cacheLimitGb ?? 0) || 0)),
        // Только настоящий булев: строка «false» из кривого запроса не должна
        // превращаться в true и молча прятать окно вместо выхода.
        closeToTray: typeof body.closeToTray === 'boolean' ? body.closeToTray : config.closeToTray !== false,
        lanAccess: typeof body.lanAccess === 'boolean' ? body.lanAccess : config.lanAccess === true,
        deviceName: typeof body.deviceName === 'string' ? body.deviceName.replace(/[\u0000-\u001f]/g, '').trim().slice(0, 40) : (config.deviceName || ''),
        // PIN — только цифры, 4–8; пустая строка выключает. Неверный формат не меняет прежний PIN.
        accessPin: typeof body.accessPin === 'string' && (body.accessPin === '' || /^\d{4,8}$/.test(body.accessPin)) ? body.accessPin : (config.accessPin || ''),
        port: body.port === undefined ? (validPort(config.port) ? Number(config.port) : 4717) : (validPort(body.port) ? Number(body.port) : (validPort(config.port) ? Number(config.port) : 4717)),
        activeServerId: allServers().some(item => item.id === String(body.activeServerId || ''))
          ? String(body.activeServerId) : (activeServer() ? config.activeServerId : (savedServers()[0]?.id || '')),
        // Каждое поле откатывается к прежнему значению, если его не прислали.
        // Раньше половина полей падала в значение по умолчанию, и любой
        // частичный запрос молча сбрасывал выбранный монитор, окно и звук.
        quality: ['480p', '720p', '1080p'].includes(body.quality) ? body.quality : (config.quality || '720p'),
        fps: [30, 60].includes(Number(body.fps)) ? Number(body.fps) : (config.fps || 30),
        captureMode: ['desktop', 'monitor', 'window', 'region'].includes(body.captureMode) ? body.captureMode : (config.captureMode || 'monitor'),
        captureMonitorId: String(body.captureMonitorId ?? config.captureMonitorId ?? '').slice(0, 180),
        captureWindowHandle: String(body.captureWindowHandle ?? config.captureWindowHandle ?? '').replace(/\D/g, '').slice(0, 24),
        regionX: Math.max(-16384, Math.min(16384, Number(body.regionX ?? config.regionX) || 0)), regionY: Math.max(-16384, Math.min(16384, Number(body.regionY ?? config.regionY) || 0)),
        regionWidth: Math.max(64, Math.min(7680, Number(body.regionWidth ?? config.regionWidth) || 1280)), regionHeight: Math.max(64, Math.min(4320, Number(body.regionHeight ?? config.regionHeight) || 720)),
        audioMode: ['none', 'system', 'output', 'process', 'device'].includes(body.audioMode) ? body.audioMode : (config.audioMode || 'system'),
        captureAudioDevice: String(body.captureAudioDevice ?? config.captureAudioDevice ?? '').slice(0, 180),
        audioOutputId: String(body.audioOutputId ?? config.audioOutputId ?? '').slice(0, 500),
        audioProcessId: String(body.audioProcessId ?? config.audioProcessId ?? '').replace(/\D/g, '').slice(0, 16),
        loopMode: ['once', 'one', 'all'].includes(body.loopMode) ? body.loopMode : (config.loopMode || 'once'),
        playbackSpeed: [0.5, 0.75, 1, 1.25, 1.5, 2].includes(Number(body.playbackSpeed)) ? Number(body.playbackSpeed) : (config.playbackSpeed || 1),
        captureVolume: Math.max(0, Math.min(6, Number(body.captureVolume ?? config.captureVolume ?? 1.5))),
        localAppVolume: Math.max(0.02, Math.min(1, Number(body.localAppVolume ?? config.localAppVolume ?? 1))),
        muteLocalApp: body.muteLocalApp === undefined ? Boolean(config.muteLocalApp) : Boolean(body.muteLocalApp),
        muteDevice: body.muteDevice === undefined ? String(config.muteDevice || '') : String(body.muteDevice || '').slice(0, 300),
        mediaVolume: Math.max(0, Math.min(4, Number(body.mediaVolume ?? config.mediaVolume ?? 1))),
        mediaQuality: ['480p', '720p', '1080p'].includes(body.mediaQuality) ? body.mediaQuality : (config.mediaQuality || '720p'),
        mediaFps: [30, 60].includes(Number(body.mediaFps)) ? Number(body.mediaFps) : (config.mediaFps || 30),
        // Тема окна — её же берёт пульт в браузере телефона.
        theme: /^[a-z-]{1,24}$/.test(body.theme || '') ? body.theme : (config.theme || ''),
        uiLang: ['auto', 'ru', 'en'].includes(body.uiLang) ? body.uiLang : (config.uiLang || 'auto'),
        uiFont: ['', 'unbounded', 'exo', 'rubik', 'comfortaa', 'serif', 'lora', 'mono', 'pixel'].includes(body.uiFont) ? body.uiFont : (config.uiFont || ''),
        uiScale: [0.9, 1, 1.1, 1.2].includes(Number(body.uiScale)) ? Number(body.uiScale) : (Number(config.uiScale) || 1),
      };
      const previousOutput = config.outputMode;
      const previousConfig = { ...config };
      const previousRemoteTarget = remoteRtspTarget();
      const previousEncoderMode = config.encoderMode;
      const previousTunnelProvider = config.tunnelProvider;
      const applyLive = Boolean(body.applyLive);
      // Смена диска для кеша: проверяем, что папка создаётся и туда можно писать,
      // и только потом сохраняем — иначе загрузки молча перестанут работать.
      const previousCacheDir = mediaCacheDir();
      if (next.cacheRoot !== config.cacheRoot) {
        const target = next.cacheRoot ? join(next.cacheRoot, 'VRCastBridge-cache') : DEFAULT_CACHE_DIR;
        try {
          mkdirSync(target, { recursive: true });
          const probe = join(target, '.write-test');
          writeFileSync(probe, 'ok'); rmSync(probe, { force: true });
        } catch { return json(res, 400, { error: `Не удаётся писать в ${target}. Выберите другой диск.` }); }
      }
      if (!process.env.VRCAST_PORT && next.port !== PORT) {
        let ошибкаПорта = await portIsFree(next.port, next.lanAccess ? '0.0.0.0' : HOST);
        if (!ошибкаПорта && !next.lanAccess) {
          const ошибкаВсехАдресов = await portIsFree(next.port, '0.0.0.0');
          if (ошибкаВсехАдресов?.code === 'EADDRINUSE') ошибкаПорта = ошибкаВсехАдресов;
        }
        if (ошибкаПорта) return json(res, 400, { error: ошибкаПорта.code === 'EADDRINUSE' ? `Порт ${next.port} занят другой программой` : `Не удалось проверить порт ${next.port}: ${ошибкаПорта.code || ошибкаПорта.message}` });
        if (перепривязкаИдёт) return json(res, 409, { error: 'Настройки сети ещё применяются. Повторите сохранение.' });
      }
      const меняетсяПорт = !process.env.VRCAST_PORT && next.port !== PORT;
      const меняетсяАдрес = Boolean(previousConfig.lanAccess) !== next.lanAccess;
      saveConfig(next);
      if (меняетсяПорт || меняетсяАдрес) перепривязкаИдёт = true;
      if (directAccess(previousConfig) !== directAccess(config)) {
        if (!directAccess(config)) restartMediaMtx();
        else if (!меняетсяПорт) перезапуститьMtxКогдаМожно('Прямая ссылка');
      }
      // Что поменяли — в подробный журнал: «перестало работать после того, как…»
      // видно по времени. Только простые значения; ключи, пароли и списки — нет.
      const изменения = Object.keys(config).filter(ключ => !/key|pin|secret|token|password|deviceId/i.test(ключ)
        && ['string', 'number', 'boolean'].includes(typeof config[ключ]) && config[ключ] !== previousConfig[ключ])
        .map(ключ => `${ключ}: ${JSON.stringify(previousConfig[ключ] ?? null)} → ${JSON.stringify(config[ключ])}`);
      // Важные настройки (вывод, кодировщик, порт, качество, сеть) — в основной журнал,
      // оформление и прочее — только в подробный.
      const важные = изменения.filter(строка => /^(outputMode|encoderMode|port|tunnelProvider|cacheRoot|quality|fps|mediaQuality|mediaFps|videoBitrate|remoteBindAddress|activeServerId|lanAccess)\b/.test(строка));
      if (важные.length) logEvent('info', 'настройки', 'CFG_CHANGE', важные.join(' · '));
      const прочие = изменения.filter(строка => !важные.includes(строка));
      if (прочие.length) logger.write('debug', 'настройки', 'CFG_MINOR', прочие.join(' · '));
      if (меняетсяПорт) res.once('close', () => setTimeout(applyPortChange, 80));
      if (Boolean(previousConfig.lanAccess) !== config.lanAccess || (config.lanAccess && (previousConfig.deviceName || '') !== config.deviceName)) {
        // Адрес прослушивания меняем до ответа: окно шлёт следующие запросы
        // (lan-info, pair/pin) только после него, и они не попадают в момент
        // переоткрытия слушателя. Само соединение с ответом при этом не рвётся.
        if (!меняетсяПорт) applyLanAccess();
      }
      // Сменили карту — поток переподключается через неё, замер канала заново.
      const routeChanged = previousConfig.routeAuto !== config.routeAuto || (previousConfig.remoteBindAddress || '') !== config.remoteBindAddress;
      if (routeChanged) {
        routeRevision++;
        serverRoutes.clear();
        vpnRoute = '';
        remoteChannelLive = false;
        remoteReachable = null;
        probeAllServers();
        remoteCapacityKbps = 0; remoteBudgetKbps = 0;
        log(config.routeAuto ? 'Сетевая карта для сервера и туннелей — Авто'
          : config.remoteBindAddress ? 'Для сервера и туннелей выбрана сетевая карта вручную' : 'Сетевая карта для сервера и туннелей — Как в системе');
        if (relayProcess) syncRtspPush();
      }
      const encoderChanged = previousEncoderMode !== config.encoderMode;
      if (encoderChanged && !activeKind) {
        encoder = pickEncoder(config.encoderMode);
        log(`Кодировщик: ${encoder.label}`);
      }
      if (mediaCacheDir() !== previousCacheDir) {
        // Старую папку убираем: треки перекачаются на новое место сами.
        // Удаляем только свою папку кеша: cacheRoot приходит извне, и рекурсивное
        // удаление по произвольному пути — слишком дорогая ошибка.
        try {
          if (basename(previousCacheDir) === 'VRCastBridge-cache' || previousCacheDir === DEFAULT_CACHE_DIR) {
            rmSync(previousCacheDir, { recursive: true, force: true });
          }
        } catch {}
        ensureCacheDir();
        log(`Кеш видео теперь в ${mediaCacheDir()}`);
      }
      const previousRemote = previousRemoteTarget?.publishUrl || '';
      // Состояние сервера проверяем сразу при смене, а не ждём общий цикл:
      // иначе первые двадцать секунд в интерфейсе висит неизвестность.
      if (previousOutput !== config.outputMode || previousRemote !== (remoteRtspTarget()?.publishUrl || '')) {
        remoteReachable = null;
        probeAllServers();
      }
      // Сменили сервис в режиме «Быстрая ссылка» — остальные ссылки уже подняты,
      // берём выбранную без перезапуска. Сменили карту — ссылки пойдут другим
      // путём, поднимаем их заново.
      if (previousTunnelProvider !== config.tunnelProvider && config.outputMode === 'tunnel' && previousOutput === config.outputMode) сменаСервиса();
      const картаСменилась = routeChanged && config.outputMode === 'tunnel';
      if (previousOutput !== config.outputMode || картаСменилась) {
        clearTimeout(tunnelSwitchTimer);
        tunnelSwitchTimer = setTimeout(() => {
          if (config.outputMode === 'tunnel') { stopPublicTunnel(); startPublicTunnel(); }
          else { stopPublicTunnel(); tunnelError = ''; tunnelState = 'idle'; }
        }, 600);
      }
      // Смена адреса своего сервера подхватывается на лету: пересоздаётся
      // только изменившийся пушер, локальный канал и предпросмотр не рвутся.
      if (previousOutput !== config.outputMode || previousRemote !== (remoteRtspTarget()?.publishUrl || '')) {
        clearTimeout(outputSwitchTimer);
        outputSwitchTimer = setTimeout(syncRtspPush, 250);
      }
      if (applyLive && activeKind) {
        const formatFields = ['quality', 'fps', 'mediaQuality', 'mediaFps', 'encoderMode'];
        if (activeProcess && activeProcess.videoKbps !== bitrateKbps(sessionProfile())) scheduleBitrateUpdate();
        const sourceFields = ['captureMode', 'captureMonitorId', 'captureWindowHandle', 'regionX', 'regionY',
          'regionWidth', 'regionHeight'];
        const audioSourceFields = ['audioMode', 'captureAudioDevice', 'audioOutputId', 'audioProcessId', 'muteDevice'];
        const formatChanged = formatFields.some(key => previousConfig[key] !== config[key]);
        const sourceChanged = sourceFields.some(key => previousConfig[key] !== config[key]);
        const audioSourceChanged = audioSourceFields.some(key => previousConfig[key] !== config[key]);
        const audioControlChanged = ['captureVolume', 'localAppVolume', 'muteLocalApp']
          .some(key => previousConfig[key] !== config[key]);
        // Разрешение/FPS/кодировщик — формат уже открытой H.264-сессии. Его
        // смена требует переинициализации AVPro, поэтому сохраняем выбор для
        // следующего эфира, но текущий relay/pusher не трогаем.
        if (formatChanged) log('Формат сохранён и применится при следующем запуске эфира — текущий канал не прерываю');
        if (activeKind === 'screen') {
          // Помощник звука переживает перезапуск захвата со старыми настройками —
          // громкость и «не слышать у себя» досылаем ему отдельно.
          if (sourceChanged) { await startScreen(); updateAudioHelperControls(); }
          else if (audioSourceChanged && !(await replaceAudioHelperLive())) await startScreen();
          else if (audioControlChanged && !updateAudioHelperControls() && config.audioMode === 'device') {
            log('Громкость микрофона применится при следующем запуске эфира');
          }
        } else if (activeKind === 'queue' && currentId) {
          // Позиция — по прежней скорости: config уже сохранён с новой.
          const position = sourcePosition + (currentStartedAt ? (Date.now() - currentStartedAt) / 1000 * (Number(previousConfig.playbackSpeed) || 1) : 0);
          // На паузе ничего не шлём: «продолжить» и так перезапускает трек с новыми настройками.
          if (!queuePaused && (previousConfig.playbackSpeed !== config.playbackSpeed || previousConfig.mediaVolume !== config.mediaVolume)) {
            await applyMediaLive(async () => {
              if (previousConfig.playbackSpeed !== config.playbackSpeed) await hotMediaSpeed(config.playbackSpeed);
              if (previousConfig.mediaVolume !== config.mediaVolume) await hotMediaVolume(config.mediaVolume);
            }, position, previousConfig.playbackSpeed !== config.playbackSpeed);
          }
        }
      }
      return json(res, 200, status());
    }
    if (req.method === 'POST' && url.pathname === '/api/start/screen') { requireReadyOutput(); await startScreen(); return json(res, 200, status()); }
    if (req.method === 'POST' && url.pathname === '/api/start/queue') {
      const body = await readBody(req).catch(() => ({}));
      requireReadyOutput();
      const индекс = body.id ? queue.findIndex(item => item.id === String(body.id)) : 0;
      log(`Старт эфира очереди с «${queue[индекс < 0 ? 0 : индекс]?.title || 'первого видео'}» (всего ${queue.length})`);
      startQueue(индекс < 0 ? 0 : индекс);
      return json(res, 200, status());
    }
    // Локальный предпросмотр: отдаём файл трека прямо браузеру, без эфира.
    // Так видео можно посмотреть и проиграть до запуска трансляции.
    if (req.method === 'GET' && url.pathname.startsWith('/api/local-media/')) {
      const id = decodeURIComponent(url.pathname.slice('/api/local-media/'.length));
      const item = queue.find(entry => entry.id === id);
      if (!item?.local || !existsSync(item.sourceUrl)) return json(res, 404, { error: 'Файл не найден.' });
      // Браузер играет mp4/webm/m4v и звук напрямую; mkv и прочее — только через эфир.
      if (!/\.(mp4|webm|m4v|m4a|mp3|aac|ogg|opus|wav)$/i.test(item.sourceUrl)) return json(res, 415, { error: 'Этот формат смотрится только в эфире.' });
      return void serveRangeMp4(req, res, item.sourceUrl);
    }
    if (req.method === 'POST' && url.pathname === '/api/skip') { transitionQueue('next'); return json(res, 200, status()); }
    if (req.method === 'POST' && url.pathname === '/api/playback') { const body = await readBody(req); const reply = await playbackCommand(body); return json(res, 200, reply); }
    if (req.method === 'POST' && url.pathname === '/api/stop') { причинаОстановки = 'нажата кнопка «Стоп»'; stopActive(); return json(res, 200, status()); }
    if (req.method === 'POST' && url.pathname === '/api/shutdown') {
      shuttingDown = true;
      // Без этой строки штатный выход в журнале не отличить от падения.
      log('Программа закрывается');
      if (hlsHealthTimer) clearInterval(hlsHealthTimer);
      причинаОстановки = 'выход из программы'; stopActive(true, true, false); stopPublicTunnel(); stopMediaMtx(); json(res, 200, { ok: true });
      // Перед выходом обязательно возвращаем звук приложениям, уведённым
      // «не слышать у себя». Раньше выход был через 100 мс, лаунчер тут же
      // гасил всё дерево процессов вместе с помощником — и Spotify оставался
      // без звука. Даём помощнику секунду закрыться штатно и добиваем возврат сами.
      setTimeout(finishShutdown, 1000);
      return;
    }
    // Проверка, что через публичную ссылку отвечаем именно мы, а не заглушка сервиса.
    if (req.method === 'GET' && url.pathname === '/stream/ping') {
      res.writeHead(200, { 'Content-Type': 'text/plain', 'Cache-Control': 'no-store' });
      return void res.end('vrcast');
    }
    if (req.method === 'GET' && url.pathname === '/stream/speedtest.bin') {
      // Зрителям тестовый файл не нужен. Принимаем только одноразовый
      // запрос, который сейчас выполняет наш замер через эту ссылку.
      if ((publicTunnelHost || fromNetwork) && !pendingSamples.delete(url.search)) {
        return json(res, 404, { error: 'Нет активного замера.' });
      }
      const block = url.searchParams.get('sample') === '1' ? SHORT_SPEEDTEST : SPEEDTEST;
      res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': block.length, 'Cache-Control': 'no-store' });
      return void res.end(block);
    }
    if ((req.method === 'GET' || req.method === 'HEAD') && url.pathname.startsWith('/stream/')) {
      const head = req.method === 'HEAD';
      // Плейлист читаем асинхронно: его спрашивает каждый зритель и окно
      // предпросмотра примерно раз в секунду, и синхронное чтение (которое
      // антивирус, проверяющий свежий файл, растягивает до десятков мс) каждый
      // раз останавливало event loop, через который идёт поток.
      const живой = url.pathname === '/stream/live.m3u8' || url.pathname === '/stream/preview.m3u8'
        ? await readLivePlaylist() : null;
      if (живой !== null) {
        const preview = url.pathname === '/stream/preview.m3u8';
        const { limit, offset } = publicTunnelHost
          ? segmentWindow(tunnelBudgetKbps, активнаяЗапись()?.ttfbMs) : { limit: 4, offset: 1.5 };
        const playlist = prepareLivePlaylist(живой, preview ? 60 : limit, preview ? 2 : offset);
        res.writeHead(200, { 'Content-Type': mime['.m3u8'], 'Cache-Control': 'no-cache, no-store, must-revalidate',
          'CDN-Cache-Control': 'no-store', 'Cloudflare-CDN-Cache-Control': 'no-store', 'Surrogate-Control': 'no-store',
          'Pragma': 'no-cache', 'Expires': '0', ...общийДоступ(publicTunnelHost) });
        res.end(head ? undefined : playlist); return;
      }
      if (await serveFile(res, HLS_DIR, url.pathname.slice(8), false, publicTunnelHost, head)) {
        if (publicTunnelHost && !head && requestHost === tunnelHost) void checkTunnelDemand(url.pathname, req.headers['user-agent']);
        return;
      }
      return json(res, 404, { error: 'Поток ещё запускается.' });
    }
    if (req.method === 'GET' && url.pathname.startsWith('/thumbs/')) {
      if (await serveFile(res, THUMB_DIR, url.pathname.slice(8), true)) return; return json(res, 404, { error: 'Превью ещё создаётся.' });
    }
    if (req.method === 'GET') {
      // /m — мобильная страница управления: открывается в браузере телефона по QR-коду, без приложения.
      const relative = url.pathname === '/' ? 'index.html' : url.pathname === '/watch' ? 'watch.html' : (url.pathname === '/m' || url.pathname === '/m/') ? 'm/index.html' : url.pathname.slice(1);
      // Версию в адресах стилей и скриптов подставляем на лету: иначе WebView2
      // отдаёт файлы прошлой версии из кеша и обновлённый интерфейс не виден.
      if (relative === 'index.html' || relative === 'm/index.html') {
        // Метка = версия + время изменения файлов: при одинаковой версии
        // WebView брал из кеша старые app.js и styles.css, и новый интерфейс
        // не появлялся после обновления.
        const метка = assetVersion;
        const html = readFileSync(join(PUBLIC_DIR, relative), 'utf8').replaceAll('?v=__V__', `?v=${метка}`);
        res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store' });
        res.end(html);
        return;
      }
      if (await serveFile(res, PUBLIC_DIR, relative, false)) return;
    }
    json(res, 404, { error: 'Не найдено' });
  } catch (error) {
    // Пока кодировщик качается, каждая попытка кадра давала «spawn ffmpeg ENOENT»
    // и журнал забивался сотней одинаковых строк.
    const скачивается = /spawn ffmpeg ENOENT/i.test(String(error.message)) && !tools.ffmpeg;
    if (!скачивается) logEvent(Number(error.statusCode) >= 500 ? 'error' : 'warn', 'сервер', 'API_ERROR', `${req.method} ${String(req.url || '').split('?')[0]}: ${error.message}`);
    json(res, Number(error.statusCode) || 400, { error: скачивается ? 'Кодировщик ещё скачивается, подождите' : error.message,
      code: error.code || undefined });
  }
});
server.on('connection', сокет => { соединенияСервера.add(сокет); сокет.once('close', () => соединенияСервера.delete(сокет)); });

слушаемАдрес = config.lanAccess === true ? '0.0.0.0' : HOST;
server.listen(PORT, слушаемАдрес, () => {
  restoreRoutedApps();
  startRemoteBridge();
  vpnInterface = detectVpn();
  setInterval(() => { vpnInterface = detectVpn(); }, 30000).unref?.();
  setInterval(() => { проверитьМаршрут().catch(() => {}); }, 10000).unref?.();
  setInterval(поднятьБюджет, 5000).unref?.();
  logEvent('info', 'система', 'SESSION_START', `=== запуск VRCast Bridge ${APP_VERSION} (pid ${process.pid}) · http://${HOST}:${PORT} · кодировщик ${encoder.label} · ffmpeg ${tools.ffmpeg ? 'есть' : 'НЕТ'} · yt-dlp ${tools.ytdlp ? 'есть' : 'НЕТ'} ===`);
  if (vpnInterface) logEvent('info', 'сеть', 'NET_VPN', `Включён VPN (${vpnInterface}) — проверю, идёт ли поток через него или по правилу мимо`);
  // Подробная шапка (ОС, железо, версии инструментов, сеть) — когда уже известны VPN и карты.
  setTimeout(запланироватьСведения, 2500).unref?.();
  startHlsHealthMonitor();
  watchFreeSpace();
  watchRemoteServer();
  волчок.start();
  setInterval(проверитьЗапасные, 60000).unref?.();
  if (!process.env.VRCAST_NO_TOOL_DOWNLOAD) планОбновленияCloudflared();
  ensureCacheDir();
  cleanupStorage();
  setInterval(() => {
    if (!activeKind && !shuttingDown) cleanupStorage();
  }, 10 * 60 * 1000).unref();
  // Свои кадры серий аниме — в фоне, когда программа уже запустилась.
  // Уже известное время серий из списков — тоже в кеш по ссылке.
  for (const item of queue) if (item.anime && item.duration && !сведенияОСериях.has(item.sourceUrl)) сведенияОСериях.set(item.sourceUrl, { duration: item.duration });
  setTimeout(() => восстановитьПревью(queue), 15000).unref?.();
  setTimeout(() => { восстановитьОбложки().catch(() => {}); }, 40000).unref?.();
  // Скачанный установщик после перезапуска уже не нужен — это 200 МБ на диске.
  try { rmSync(UPDATE_DIR, { recursive: true, force: true }); } catch {}
  if (!process.env.VRCAST_NO_TOOL_DOWNLOAD) { refreshYtdlp(); ensureTools(); }
  else probeFfmpegFeatures();
  // Первые ролики списка держим наготове с самого запуска: переход «экран →
  // видео» и первый запуск тогда идут из готового файла, без ожидания сети.
  setTimeout(() => { prefetchQueue(0).catch(() => {}); }, 5000);
  // Чиним библиотеку в фоне: пропавшие превью и пометки битых файлов.
  setTimeout(() => { repairLibrary().catch(() => {}); }, 1500);
  // Проверяем не сразу: пусть эфир поднимется первым, обновление подождёт.
  // Ручная проверка уже могла завершиться и привести к отказу установки.
  // Не стираем причину отказа повторной проверкой того же релиза.
  setTimeout(() => { if (!updateState.checked) checkForUpdate(); }, 8000);
  // Программа живёт в трее неделями — одной проверки при запуске мало:
  // вышедшую позже версию она бы так и не увидела.
  setInterval(() => { if (!updateState.available) checkForUpdate(); }, 6 * 3600 * 1000).unref();
  if (tools.mediamtx) { startMediaMtx(); log(`Мгновенный канал RTSP: rtspt://127.0.0.1:${RTSP_PORT}/live`); }
  if (tools.ffmpeg) ensureRelay(профильКанала());
  if (config.outputMode === 'tunnel') setTimeout(startPublicTunnel, 250);
  // Тестовый запуск (VRCAST_PORT) сам ничего не поднимает и не ходит в интернет.
  if (!process.env.VRCAST_PORT) {
    setTimeout(applyAutoDelivery, 3500).unref?.();
    setInterval(applyAutoDelivery, 5000).unref?.();
  }
  if (!process.env.VRCAST_PORT) setTimeout(() => { runParsersCheck().catch(error => logDetail(`[аниме] самопроверка: ${error.message}`)); }, 6000).unref?.();
});
server.on('error', error => {
  // Занятый порт смертелен только при запуске; при смене порта на ходу откатываемся (перепривязать).
  if (error.code === 'EADDRINUSE' && !server.listening && !первыйЗапускПрошёл) { console.error(`Порт ${PORT} уже занят.`); logEvent('error', 'сервер', 'PORT_BUSY', `Порт ${PORT} уже занят другой программой или второй копией VRCast — запуск прекращён`, 'VRC-PRT-001'); process.exit(1); }
  logEvent('error', 'сервер', 'SRV_LISTEN_ERROR', `Сервер программы: ${error.message}`);
});
let первыйЗапускПрошёл = false;
server.once('listening', () => { первыйЗапускПрошёл = true; });
// После необработанного исключения состояние очереди и дочерних процессов
// неизвестно. Восстанавливаем звук и сообщаем оболочке об аварийном выходе.
process.on('uncaughtException', error => {
  process.exitCode = 1;
  setTimeout(() => process.exit(1), 7000).unref();
  logEvent('error', 'сервер', 'UNCAUGHT', `Аварийное завершение: ${String(error?.message || error).slice(0, 160)} ⏎ ${String(error?.stack || '').split('\n').slice(1, 5).join(' ⏎ ')}`, 'VRC-SYS-001');
  завершитьПоСигналу();
});
process.on('unhandledRejection', reason => {
  logEvent('error', 'сервер', 'UNHANDLED_REJECTION', `Необработанный промис: ${String(reason?.message || reason).slice(0, 160)} ⏎ ${String(reason?.stack || '').split('\n').slice(1, 5).join(' ⏎ ')}`, 'VRC-SYS-001');
});
// Остаток очереди записи журнала — на диск перед выходом (единственное место, где запись синхронная).
process.on('exit', () => logger.flushSync());

// Последний рубеж: перед выходом синхронно валим все дочерние процессы, кого
// ещё видим. Оболочка держит их в группе процессов Windows и добьёт даже при
// снятии через диспетчер, но при обычном выходе node гасим сами и сразу — без
// этого relay/ffmpeg успевали пережить закрытие на секунды и жрали процессор.
function killAllChildren() {
  const дети = [activeProcess, activeAuxProcess, activeWindowProcess, relayProcess, standbyProcess,
    pauseFrameProcess, mediaMtxProcess, tunnelProcess, previewProcess, windowWatcher,
    // mediaCacheProcesses хранит процесс в ключе (значение — id трека): раньше
    // здесь брались значения, и загрузки yt-dlp переживали выход программы.
    ...rtspPushProcesses.values(), ...mediaCacheProcesses.keys(), ...tunnelCandidates, ...процессыЗамеров, ...previewChildren];
  for (const child of дети) { try { child?.kill('SIGKILL'); } catch {} }
}
process.on('exit', killAllChildren);
function finishShutdown() {
  const helper = helperPath('VRCast.AudioCapture.exe');
  if (existsSync(helper) && existsSync(join(DATA_DIR, 'routed-apps.txt'))) {
    try { spawnSync(helper, ['--unroute-pending'], { windowsHide: true, stdio: 'ignore', timeout: 3000 }); } catch {}
  }
  закрытьСерверИВыйти();
}

function завершитьПоСигналу() {
  if (shuttingDown) return;
  shuttingDown = true;
  if (hlsHealthTimer) clearInterval(hlsHealthTimer);
  const hadAudio = Boolean(activeAuxProcess);
  причинаОстановки = 'выход из программы'; stopActive(true, true, false); stopPublicTunnel(); stopMediaMtx();
  if (hadAudio) setTimeout(finishShutdown, 1000);
  else finishShutdown();
}
process.on('SIGINT', завершитьПоСигналу);
process.on('SIGTERM', завершитьПоСигналу);
