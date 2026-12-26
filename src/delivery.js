// Авто-выбор доставки: свой сервер (если добавлен и жив) → лучший публичный
// туннель → только локально. Чистые функции, состояние приходит аргументами.

// servers: [{id, reachable: true|false|null}]
// Возвращает { mode: 'remote'|'tunnel'|'local'|null, serverId, friendsCanSee, pending, reason }
export function chooseDelivery({ servers = [], activeServerId = '', tunnelAvailable = false, tunnelServes = null, tunnelState = 'idle' } = {}) {
  const alive = servers.filter(s => s.reachable === true);
  const unknown = servers.some(s => s.reachable == null);
  if (alive.length) {
    const s = alive.find(x => x.id === activeServerId) || alive[0];
    return { mode: 'remote', serverId: s.id, friendsCanSee: true, pending: false, reason: 'Свой сервер отвечает — ссылка для друзей идёт через него.' };
  }
  // Пока не проверили все серверы, не прыгаем на туннель и обратно.
  if (unknown) return { mode: null, serverId: '', friendsCanSee: false, pending: true, reason: 'Проверяю свой сервер…' };
  const serverNote = servers.length ? 'Свой сервер не отвечает. ' : '';
  if (tunnelAvailable) {
    const seen = tunnelServes === true;
    return { mode: 'tunnel', serverId: '', friendsCanSee: seen, pending: false,
      reason: seen ? `${serverNote}Публичная ссылка работает — друзья видят эфир.`
        : tunnelState === 'error' || tunnelServes === false ? `${serverNote}Публичная ссылка пока не поднялась, пробую другие сервисы.`
        : `${serverNote}Поднимаю публичную ссылку для друзей…` };
  }
  return { mode: 'local', serverId: '', friendsCanSee: false, pending: false,
    reason: `${serverNote}Публичную ссылку поднять нечем (нет компонентов туннеля) — эфир виден только на этом ПК.` };
}

// Авто включено, если не отключено явно. Старые настройки: сохранённый явный
// выбор «туннель/сервер» без флага остаётся ручным.
export function isAutoDelivery(config = {}) {
  if (typeof config.deliveryAuto === 'boolean') return config.deliveryAuto;
  return !config.outputMode || config.outputMode === 'local';
}

// Отдельная HTTPS HLS-ссылка для Quest (ExoPlayer не понимает rtspt://).
export function questLink({ mode, tunnelUrl = '', tunnelServes = null } = {}) {
  if (mode === 'tunnel' && /^https:\/\//i.test(tunnelUrl)) {
    return { available: true, url: `${tunnelUrl}/stream/live.m3u8`, https: true, verified: tunnelServes === true,
      note: 'Для Quest: HTTPS HLS (ExoPlayer не понимает rtspt://).', reason: '' };
  }
  const reason = mode === 'remote' ? 'Свой сервер отдаёт rtspt:// — для Quest включите быструю ссылку (туннель).'
    : mode === 'tunnel' ? 'Публичная ссылка ещё поднимается.' : 'Режим «только я» — публичной HTTPS-ссылки нет.';
  return { available: false, url: '', https: false, verified: false, note: 'Для Quest нужна HTTPS HLS-ссылка.', reason };
}

// Что показать в состоянии: friendsCanSee и причина — по фактическому режиму.
export function describeDelivery({ config = {}, decision = null, tunnelUrl = '', tunnelServes = null, remoteLive = false } = {}) {
  const auto = isAutoDelivery(config);
  const mode = config.outputMode || 'local';
  const friendsCanSee = mode === 'remote' ? remoteLive === true
    : mode === 'tunnel' ? Boolean(tunnelUrl) && tunnelServes === true : false;
  const reason = auto && decision ? decision.reason
    : mode === 'local' ? 'Режим «только я» — друзья эфир не увидят.'
    : friendsCanSee ? 'Выбрано вручную, ссылка для друзей работает.' : 'Выбрано вручную, ссылка для друзей ещё не готова.';
  return { auto, friendsCanSee, friendsReason: reason, quest: questLink({ mode, tunnelUrl, tunnelServes }) };
}
