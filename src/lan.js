// Доступ из локальной сети (веб-пульт для телефона): кто и куда может обращаться.
import crypto from 'node:crypto';
import { lookup } from 'node:dns/promises';
import { BlockList, isIP } from 'node:net';

// Сетевой пульт не должен запрашивать от имени ПК адреса во внутренней сети.
// Локальный пользователь по-прежнему может открывать домашний медиасервер.
const internal = new BlockList();
for (const [ip, bits] of [['0.0.0.0', 8], ['10.0.0.0', 8], ['100.64.0.0', 10],
  ['127.0.0.0', 8], ['169.254.0.0', 16], ['172.16.0.0', 12], ['192.168.0.0', 16], ['224.0.0.0', 3]])
  internal.addSubnet(ip, bits, 'ipv4');
for (const [ip, bits] of [['::', 96], ['fc00::', 7], ['fe80::', 10], ['ff00::', 8]])
  internal.addSubnet(ip, bits, 'ipv6');

export async function allowedPhoneUrl(input, resolve = lookup) {
  try {
    const url = new URL(input);
    if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password) return false;
    const host = url.hostname.replace(/^\[|\]$|\.$/g, '');
    if (/(^|\.)(localhost|local|internal|home\.arpa)$/i.test(host)) return false;
    if (!isIP(host) && !host.includes('.')) return false;
    const addresses = isIP(host) ? [{ address: host }] : await resolve(host, { all: true });
    return addresses.length > 0 && addresses.every(({ address }) =>
      isIP(address) && !internal.check(address, isIP(address) === 6 ? 'ipv6' : 'ipv4'));
  } catch { return false; }
}

// ::ffff:192.168.1.5 -> 192.168.1.5
const plain = address => String(address || '').replace(/^::ffff:/i, '');

export function isLoopbackAddress(address) {
  const value = plain(address);
  return value === '::1' || value.startsWith('127.');
}

export function isPrivateAddress(address) {
  const value = plain(address).toLowerCase();
  const v4 = value.match(/^(\d+)\.(\d+)\.\d+\.\d+$/);
  if (v4) {
    const [a, b] = [Number(v4[1]), Number(v4[2])];
    return a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 169 && b === 254);
  }
  return /^f[cd][0-9a-f]{2}:/.test(value) || /^fe80:/.test(value);
}

// Host запроса из сети: IP-адрес или имя .local с нашим портом. Любые другие
// имена отбрасываем — так подмена DNS не выдаст чужой сайт за пульт.
export function lanHostAllowed(host, port) {
  const value = String(host || '').toLowerCase();
  const m = value.match(/^(\[[0-9a-f:.]+\]|[0-9.]+|[a-z0-9-]+\.local):(\d+)$/);
  return Boolean(m) && Number(m[2]) === port;
}

const ALLOWED = [
  ['GET', /^\/api\/(status|events|lan-info|capture-preview)$/],
  ['GET', /^\/(thumbs|stream|api\/local-media)\//],
  ['GET', /^\/(watch|vendor\/hls\.min\.js)$/], // страница зрителя: плеер и диагностика, без управления
  ['GET', /^\/m(\/[\w.-]*)?$/], // мобильная страница управления (в браузере телефона): сама по себе секретов не содержит
  ['POST', /^\/api\/(playback|stop|skip|queue|queue\/inspect|queue\/move|queue\/upload|pair)$/],
  ['POST', /^\/api\/start\/queue$/],
  ['DELETE', /^\/api\/queue(\/[^/]+)?$/],
];

// ПК с PIN: без ключа привязки пускаем только узнать имя, ввести PIN и посмотреть поток.
const OPEN_WITH_PIN = [
  ['GET', /^\/api\/lan-info$/],
  ['GET', /^\/(watch|vendor\/hls\.min\.js)$/],
  ['GET', /^\/m(\/[\w.-]*)?$/],
  ['POST', /^\/api\/pair$/],
  ['GET', /^\/stream\//],
];
export const lanRouteOpenWithPin = (method, pathname) => OPEN_WITH_PIN.some(([m, pattern]) => m === (method === 'HEAD' ? 'GET' : method) && pattern.test(pathname));

// Настройки эфира: только привязанному телефону (знает код с ПК). Серверы и ключи сюда не входят.
const PAIRED = [
  ['GET', /^\/api\/pair\/check$/],
  ['POST', /^\/api\/pair\/forget$/],
  ['POST', /^\/api\/start\/screen$/], // захват экрана ПК: только привязанному устройству
  ['POST', /^\/api\/(config|tunnels\/test|servers\/speedtest)$/],
  ['GET', /^\/api\/collections(\/folder)?$/],
  ['POST', /^\/api\/collections(\/[^/]+\/(activate|duplicate|clear))?$/],
  ['PATCH', /^\/api\/collections\/[^/]+$/],
  ['DELETE', /^\/api\/collections\/[^/]+$/],
];
export const lanRoutePaired = (method, pathname) => PAIRED.some(([m, pattern]) => m === method && pattern.test(pathname));

// Из настроек телефон может менять только это.
const NETWORK_CONFIG = ['outputMode', 'activeServerId', 'tunnelProvider', 'quality', 'fps', 'mediaQuality', 'mediaFps', 'videoBitrate', 'encoderMode', 'applyLive'];
export const pickNetworkConfig = body => Object.fromEntries(NETWORK_CONFIG.filter(key => body && key in body).map(key => [key, body[key]]));

export const hashToken = token => crypto.createHash('sha256').update(String(token)).digest('hex');
export function sameSecret(a, b) {
  const x = Buffer.from(String(a)), y = Buffer.from(String(b));
  return x.length === y.length && crypto.timingSafeEqual(x, y);
}

// Что разрешено тем, кто пришёл не с самого компьютера. Остальное — только свой ПК.
export function lanRouteAllowed(method, pathname) {
  const verb = method === 'HEAD' ? 'GET' : method;
  return ALLOWED.some(([m, pattern]) => m === verb && pattern.test(pathname));
}
