// Сторож публичной ссылки: чистая логика без сети и таймеров приложения.
// Всё внешнее (проверка, перезапуск, смена сервиса, часы, сон) приходит снаружи,
// поэтому поведение проверяется таблицей сценариев без интернета.
//
// Зачем он нужен. Процесс туннеля может быть «живым», а ссылка — мёртвой:
// Cloudflare отвечает 530/1033, Serveo и Pinggy молча теряют сессию, сервис
// подсовывает страницу-заглушку. Эфир при этом идёт локально, а друзья ничего
// не получают. Сторож раз в 15–20 с стучится в публичный адрес и, если ссылка
// не отвечает несколько раз подряд, поднимается по лестнице:
//   повторить → переподключить тот же сервис → сменить сервис → предложить свой сервер.
// Перезапускается только туннель: локальный эфир (RTSP/HLS) он не трогает.

// В первый ответ может попасть установка TLS. Для длинного эфира важнее
// задержка на открытом соединении. Скорость берём только с полного блока.
export async function measureTunnelSpeed(measure, signal) {
  const sample = await measure(false);
  let ttfbMs = sample.ttfbMs;
  if (!signal.aborted && sample.rawKbps > 0 && ttfbMs > 450) {
    const warm = await measure(true);
    if (warm.rawKbps > 0) ttfbMs = Math.min(ttfbMs, warm.ttfbMs);
  }
  return { ttfbMs, rawKbps: signal.aborted ? 0 : sample.rawKbps };
}

// Скорость замеряется после первого байта. У каждого секундного сегмента
// свой запрос. Две одновременные загрузки (плеер и проверка или второй
// зритель) делят канал. Оставляем запас на упаковку TS и вычитаем AAC.
export function tunnelVideoBudget(kbps, ttfbMs) {
  if (!Number.isFinite(kbps) || kbps <= 0) return 0;
  const wait = Number.isFinite(ttfbMs) ? Math.max(0, ttfbMs) : 0;
  const transferMs = Math.max(0, Math.min(400, (900 - wait) / 2));
  return Math.max(600, Math.min(8000, Math.round(kbps * transferMs / 1000 - 128)));
}

// На медленном маршруте короткая проба часто завышает устойчивую скорость.
// Оставляем место для первой проверки видео вместе с двумя плеерами.
// 4500 — порог формата 1080p. После старта меняется только битрейт.
export function initialTunnelBudget(kbps, ttfbMs) {
  const ceiling = tunnelVideoBudget(kbps, ttfbMs);
  if (ceiling <= 4500 || !(ttfbMs > 250)) return ceiling;
  const shared = Math.round(kbps * (900 - ttfbMs) / 3000 - 128);
  return Math.min(ceiling, Math.max(4500, shared));
}

// Запросы зрителей перемешаны. Проверяем расстояние до свежего сегмента
// только внутри окна, которое действительно выдаём плееру.
const PUBLIC_WINDOW = 12;
export function nearPlaylistExpiry(index, latest) {
  const behind = latest - index;
  return Number.isSafeInteger(index) && Number.isSafeInteger(latest) && behind >= 6 && behind < PUBLIC_WINDOW;
}

// Небольшой джиттер перепроверяем. При явном перегрузе не ждём второго
// полного сегмента. Измеряем весь TS вместе с AAC, заголовками и ожиданием.
export function adjustTunnelBudget({ streak, elapsedMs, durationSec, rate, budget, ceiling, bytes, timeout = false }) {
  const unchanged = { streak: 0, budget };
  if (!(durationSec > 0) || !Number.isFinite(durationSec) || !(elapsedMs > 0) || !Number.isFinite(elapsedMs)) return unchanged;
  const fraction = elapsedMs / (durationSec * 1000);
  if ((timeout || fraction >= 0.9) && rate > 600) {
    const slow = Math.max(0, streak) + 1;
    if (!timeout && fraction < 1.5 && slow < 2) return { streak: slow, budget };
    const capacity = bytes > 0 ? bytes * 8 / elapsedMs : (rate + 128) / Math.max(1, fraction);
    const safe = Math.min(rate * 0.7, capacity * 0.75 - 128);
    return { streak: 0, budget: Math.max(600, Math.round(safe)) };
  }
  // Если эфир стартовал раньше замера, не застреваем на начальном лимите.
  // Оцениваем полосу по видео с учётом времени ожидания ответа.
  const current = budget || rate;
  const limit = ceiling || tunnelVideoBudget(bytes * 8 / elapsedMs, 0);
  // Тишина и статичная картинка не доказывают, что канал снова свободен.
  if (fraction <= 0.55 && current > 0 && current < limit && (bytes == null || bytes * 8 >= rate * durationSec * 500)) {
    const fast = Math.min(0, streak) - 1;
    return fast > -3 ? { streak: fast, budget } : { streak: 0, budget: Math.min(limit, Math.round(current * 1.2)) };
  }
  return unchanged;
}

// По одному публичному запросу нельзя судить о полосе. Если плеер медленно
// забирает подряд уже готовые сегменты, это повод проверить саму ссылку.
export function tunnelFallingBehind(previous, index, now, latest, updatedAt) {
  if (!previous || index !== previous.index + 1 || !(latest >= index) || !(updatedAt > 0)) return false;
  const interval = now - previous.at;
  return interval >= 1250 && interval <= 6000 && (latest > index || now - updatedAt >= 500);
}

// Релей уже хранит 12 сегментов. Оставляем их для догрузки после задержки
// сети, не сдвигая точку старта и не уменьшая окно при смене битрейта.
export function segmentWindow(budgetKbps, ttfbMs) {
  let offset = 3;
  if (Number.isFinite(budgetKbps) && Number.isFinite(ttfbMs) && ttfbMs > 0) {
    if (budgetKbps >= 4500 && ttfbMs <= 250) offset = 2;
    else if (budgetKbps >= 1800 && ttfbMs <= 450) offset = 2.5;
  }
  return { limit: PUBLIC_WINDOW, offset };
}

// PROGRAM-DATE-TIME относится к началу сегмента. Отрицательный TIME-OFFSET
// отсчитывается от конца окна. В nowMs уже учтена загрузка последнего сегмента.
export function playlistTiming(lines, nowMs, fallbackOffset = 3) {
  let offset = -fallbackOffset, startMs = null, endMs = null;
  let durationSec = null, total = 0, date = NaN, duration = NaN;
  for (const raw of lines) {
    const line = raw.trim();
    if (line.startsWith('#EXT-X-START:')) {
      const value = line.match(/[:,]TIME-OFFSET=(-?\d+(?:\.\d+)?)(?:,|$)/)?.[1];
      if (Number.isFinite(Number(value))) offset = Number(value);
    } else if (line.startsWith('#EXT-X-PROGRAM-DATE-TIME:')) {
      date = Date.parse(line.slice(line.indexOf(':') + 1));
    } else if (line.startsWith('#EXTINF:')) {
      duration = Number(line.slice(8).split(',', 1)[0]);
    } else if (line && !line.startsWith('#')) {
      durationSec = Number.isFinite(duration) && duration > 0 ? duration : null;
      if (Number.isFinite(date)) {
        startMs ??= date - total * 1000;
        endMs = date;
      }
      if (durationSec !== null) {
        total += durationSec;
        if (endMs !== null) endMs += durationSec * 1000;
      }
      date = duration = NaN;
    }
  }
  if (startMs === null || durationSec === null || !Number.isFinite(nowMs)) {
    return { audienceLatencySec: null, audienceLatencyMaxSec: null, durationSec };
  }
  const from = (offset < 0 ? endMs : startMs) + offset * 1000;
  const selected = Math.max(startMs, Math.min(endMs, from));
  // В манифестах FFmpeg конец сегмента может опережать часы компьютера.
  // Это не уменьшает реальный отступ плеера от живого края.
  const age = ms => Math.round((Math.max(nowMs, endMs) - ms) / 100) / 10;
  return { audienceLatencySec: age(selected), audienceLatencyMaxSec: age(startMs), durationSec };
}

// Проверяем MPEG-TS по границам пакетов даже при разбиении ответа на произвольные блоки.
// Не собираем целый сегмент в памяти. HTML с HTTP 200 и оборванный поток не подходят.
export class InvalidSegment extends Error {}

// Ошибка загрузки после успешного m3u8 не должна превращаться в успех
// повторной проверки плейлиста. Отмена устаревшей пробы обрабатывается отдельно.
export async function fetchTransportStream(url, signal, request = fetch) {
  try {
    const response = await request(url, { redirect: 'follow', signal, headers: { 'User-Agent': 'LibVLC/3.0 VRCast' } });
    return await verifyTransportStream(response, signal);
  } catch (error) {
    if (error instanceof InvalidSegment || (signal.aborted && signal.reason?.name !== 'TimeoutError')) throw error;
    throw new InvalidSegment(signal.aborted ? 'сегмент не загрузился вовремя' : 'загрузка сегмента прервалась', { cause: error });
  }
}

export async function verifyTransportStream(response, signal) {
  const maxBytes = 16 * 1024 * 1024;
  if (!response.ok || !response.body || Number(response.headers.get('content-length')) > maxBytes) {
    await response.body?.cancel();
    throw new InvalidSegment(`сегмент не отдался (${response.status})`);
  }
  let bytes = 0;
  for await (const chunk of response.body) {
    signal.throwIfAborted();
    if (bytes + chunk.length > maxBytes) throw new InvalidSegment('слишком большой сегмент');
    for (let i = (188 - bytes % 188) % 188; i < chunk.length; i += 188) {
      if (chunk[i] !== 0x47) throw new InvalidSegment('вместо видео пришёл ответ другого формата');
    }
    bytes += chunk.length;
  }
  signal.throwIfAborted();
  if (!bytes || bytes % 188) throw new InvalidSegment('неполный сегмент MPEG-TS');
  return bytes;
}

// Причина провала простыми словами: в журнале и в интерфейсе вместо «network 23».
export function describeProbe(result) {
  const by = {
    network: 'нет ответа по сети',
    timeout: 'сервис не ответил вовремя',
    'edge-down': 'сервис сообщил, что туннеля нет',
    stub: 'вместо потока пришла страница-заглушка',
  };
  const text = by[result.kind] || (result.status ? `ответ сервиса ${result.status}` : String(result.kind || 'неизвестный сбой'));
  return result.kind === 'network' && result.detail ? `${text} (${result.detail})` : text;
}

// Что вернула проверка. status — HTTP-код, body — начало тела, error — ошибка сети.
// kind: ok | edge-down (сервис отвечает «туннеля нет») | stub (заглушка/HTML) |
//       timeout | network | http (прочий не-200).
// definitive — признак, достаточный для быстрого решения (хватает двух промахов).
export function classifyProbe({ status = 0, body = '', error = null, expect = 'vrcast' } = {}) {
  if (error) {
    const text = String(error.code || error.name || error.message || error);
    const timeout = /timeout|abort|ETIMEDOUT/i.test(text);
    return { ok: false, kind: timeout ? 'timeout' : 'network', status: 0, detail: text.slice(0, 80), definitive: false };
  }
  const head = String(body).slice(0, 300);
  if (status === 200 && head.trim() === expect) return { ok: true, kind: 'ok', status, detail: '', definitive: false };
  // Cloudflare: 530 + «error code: 1033» (туннель не подключён); 502/503/504 и 52x — край
  // не достучался до источника. Serveo/Pinggy при потере сессии отвечают 404/502/503.
  if ([502, 503, 504, 404, 421].includes(status) || (status >= 520 && status <= 530)) {
    const code = head.match(/error code:\s*(\d+)/i)?.[1];
    return { ok: false, kind: 'edge-down', status, detail: `${status}${code ? `/${code}` : ''}`, definitive: true };
  }
  if (/<!doctype|<html/i.test(head) || status === 200) {
    return { ok: false, kind: 'stub', status, detail: `${status} страница вместо потока`, definitive: true };
  }
  return { ok: false, kind: 'http', status, detail: String(status), definitive: false };
}

// Причина смены адреса простыми словами, для друзей и для владельца.
// Строки фиксированные (с подстановкой названий сервисов): так их переводит словарь интерфейса.
export function friendsReason({ reason = '', service = '', from = '' } = {}) {
  switch (reason) {
    case 'switched': return `Сервис «${from}» перестал пропускать трафик, ссылка переключена на «${service}» — адрес другой.`;
    case 'restarted': return `Ссылка «${service}» перестала открываться у друзей, я подключил её заново — адрес другой.`;
    case 'expired': return `Время ссылки «${from || service}» вышло, она обновилась — адрес другой.`;
    case 'dropped': return `Сервис «${from || service}» оборвал соединение, ссылка получила новый адрес.`;
    case 'failed': return 'Ссылка пока не открывается у друзей. Восстанавливаю автоматически.';
    default: return '';
  }
}

const DEFAULTS = {
  intervalMs: 15000,       // как часто проверять
  slowIntervalMs: 45000,   // реже, когда лестница исчерпана и идёт пауза
  failThreshold: 3,        // промахов подряд до действий (неясные: тайм-аут, сеть)
  definitiveThreshold: 2,  // то же для явных (530/1033/заглушка)
  retryDelayMs: 2000,      // пауза перед повторной проверкой на ступени «повторить»
  graceMs: 45000,          // после действия новой ссылке даём подняться
  windowMs: 10 * 60000,    // окно для квот
  maxActions: 6,           // действий в окне — потом пауза
  maxRestartsPerService: 2,
  cooldownMs: 2 * 60000,   // пауза, когда квота исчерпана
};

// deps:
//   probe(url) -> Promise<{ ok, kind, status, detail, definitive }>   (см. classifyProbe)
//   confirmOutside?(url) -> Promise<boolean>  зрители снаружи открывают ссылку (на «ложный» провал отсюда)
//   restart({ service, url }) -> Promise<boolean>              поднять тот же сервис заново (только туннель)
//   switchService({ service, exclude }) -> Promise<null | { service, url?, pending? }>   перейти на другой
//   offerOwnServer?() -> Promise<null | { name }>              есть ли свой сервер, который можно предложить
//   now(), wait(ms), onEvent(event), isOnAir?()
export function createTunnelWatchdog(deps, options = {}) {
  const cfg = { ...DEFAULTS, ...options };
  const now = deps.now || Date.now;
  const wait = deps.wait || (ms => new Promise(resolve => setTimeout(resolve, ms)));
  const emit = event => { try { deps.onEvent?.(event); } catch {} };

  let target = null, last = null;  // { service, url }: текущая и последняя известная
  let state = 'ok';                // ok | checking | recovering | failed
  let fails = 0, rung = 0;
  let graceUntil = 0, pausedUntil = 0, busy = false;
  let actions = [];                // { at, kind, service }
  let lastProbeAt = 0, lastError = '', since = 0;
  let changedAt = 0, previousUrl = '', reason = '', pendingReason = '';
  let timer = null, ownOffer = null, fromService = '';
  let soonTimer = null, generation = 0;
  const failures = new Map();
  function cancelSoon() {
    if (soonTimer !== null) (deps.clearTimer || clearTimeout)(soonTimer);
    soonTimer = null;
  }

  const setState = next => { if (state !== next) { const was = state; state = next; emit({ type: 'state', state, was, service: target?.service || '', url: target?.url || '' }); } };
  const recent = () => { const edge = now() - cfg.windowMs; actions = actions.filter(item => item.at > edge); return actions; };

  // Сервер сообщает, какая ссылка сейчас отдаётся друзьям (пустая — ссылки нет).
  function setTarget(next, why = '') {
    const service = next?.service || '', url = next?.url || '';
    if (why) pendingReason = why;
    if (target && target.url === url && target.service === service) return;
    cancelSoon();
    const was = target || last, old = was?.url || '', oldService = was?.service || '';
    target = url ? { service, url } : null;
    if (target) last = target;
    if (!url) { if (pendingReason || state === 'recovering') setState('recovering'); return; }
    since = now(); fails = 0; rung = 0; lastError = '';
    if (old && old !== url) {
      previousUrl = old; changedAt = now(); fromService = oldService;
      reason = pendingReason || 'dropped';
      if (reason === 'switched' && oldService === service) reason = 'restarted';
      else if (reason === 'restarted' && oldService !== service) reason = 'switched';
      emit({ type: 'url-changed', service, url, previousUrl: old, reason, changedAt });
    }
    pendingReason = '';
    // Новый адрес сервис выдал только что — он заведомо проверен, но дадим ему время.
    graceUntil = Math.max(graceUntil, now() + Math.min(cfg.graceMs, 15000));
    // Свежий адрес получает шанс сразу, даже после паузы; «ок» скажет первая удачная проверка.
    if (state !== 'ok') { pausedUntil = 0; setState('recovering'); }
    // Не ждём следующего оборота: новый адрес проверяем почти сразу, чтобы «Восстанавливаю…» не висело лишнего.
    if (!stopped) {
      soonTimer = (deps.setTimer || setTimeout)(() => {
        soonTimer = null;
        if (!stopped) tick().catch(() => {});
      }, 1500);
      soonTimer?.unref?.();
    }
  }

  const noteReason = code => { pendingReason = code; };
  // Туннель выключили совсем (не сбой): забываем прежний адрес, чтобы включение не считалось «сменой».
  function reset() {
    cancelSoon(); failures.clear(); actions = []; ownOffer = null;
    target = null; last = null; pendingReason = ''; fails = 0; rung = 0; pausedUntil = 0; graceUntil = 0; lastError = ''; setState('ok');
  }

  async function act(kind, run) {
    actions.push({ at: now(), kind, service: target?.service || '' });
    emit({ type: 'action', kind, service: target?.service || '', url: target?.url || '', rung });
    let result = null;
    try { result = await run(); } catch (error) { emit({ type: 'action-error', kind, message: String(error?.message || error) }); }
    graceUntil = now() + cfg.graceMs;
    fails = 0;
    return result;
  }

  // Следующая ступень лестницы. Возвращает true, если что-то сделали.
  async function escalate() {
    const log = recent();
    if (log.length >= cfg.maxActions) {
      pausedUntil = now() + cfg.cooldownMs; rung = 0;
      lastError = 'исчерпаны попытки восстановления, пауза';
      setState('failed');
      emit({ type: 'failed', reason: lastError, pausedUntil });
      return false;
    }
    const service = target?.service || '';
    const restarts = log.filter(item => item.kind === 'restart' && item.service === service).length;
    setState('recovering');
    // Ступень 1: переподключить тот же сервис (не больше двух раз за окно).
    if (rung <= 1 && restarts < cfg.maxRestartsPerService) {
      rung = 2; noteReason('restarted');
      await act('restart', () => deps.restart({ service, url: target?.url }));
      return true;
    }
    // Ступень 2: другой сервис, не те, что только что подводили.
    if (rung <= 2) {
      noteReason('switched');
      for (const [name, until] of failures) if (until <= now()) failures.delete(name);
      failures.set(service, now() + 120000);
      const current = target;
      const next = await act('switch', () => deps.switchService({ service, exclude: [...failures.keys()] }));
      if (next) { if (current === target) rung = 3; return true; }
      noteReason('');
    }
    // Ступень 3: свой сервер (предлагаем, режим сами не переключаем).
    rung = 3;
    if (deps.offerOwnServer && !ownOffer) {
      const offer = await deps.offerOwnServer().catch(() => null);
      if (offer) { ownOffer = offer; emit({ type: 'own-server-offer', name: offer.name || '' }); }
    }
    pausedUntil = now() + cfg.cooldownMs; rung = 0;
    lastError = lastError || 'ни один сервис не отвечает';
    setState('failed');
    emit({ type: 'failed', reason: lastError, pausedUntil });
    return false;
  }

  // Один оборот: проверка и, если нужно, шаг лестницы.
  async function tick() {
    if (busy || !target) return { skipped: true };
    busy = true;
    try {
      // Пока ждали ответ или повтор, ссылка могла смениться (даже на ту же
      // строку URL после переподключения). Результат относится к прежней цели.
      const current = target;
      const { url } = current;
      let result = await deps.probe(url);
      if (target !== current) return { skipped: true };
      lastProbeAt = now();
      if (result.ok) {
        fails = 0; rung = 0; lastError = ''; ownOffer = null;
        if (state !== 'ok') { emit({ type: 'recovered', service: target.service, url }); setState('ok'); }
        pausedUntil = 0;
        return { ok: true };
      }
      lastError = describeProbe(result);
      // Новая ссылка ещё поднимается: промахи не считаем.
      if (now() < graceUntil) { return { grace: true }; }
      // Пауза после исчерпанной лестницы: только наблюдаем.
      if (now() < pausedUntil) return { paused: true };
      fails++;
      const need = result.definitive ? cfg.definitiveThreshold : cfg.failThreshold;
      if (fails < need) { if (state === 'ok') setState('checking'); return { fails }; }
      // Порог достигнут. Сначала спросим снаружи: не «ложный» ли это провал только у нас.
      const outside = deps.confirmOutside && await deps.confirmOutside(url).catch(() => false);
      if (target !== current) return { skipped: true };
      if (outside) {
        fails = 0; lastError = ''; setState('ok'); emit({ type: 'false-alarm', url });
        return { falseAlarm: true };
      }
      // Ступень 0: повторить — одна быстрая перепроверка.
      if (rung === 0) {
        rung = 1;
        await wait(cfg.retryDelayMs);
        if (target !== current) return { skipped: true };
        result = await deps.probe(url);
        if (target !== current) return { skipped: true };
        lastProbeAt = now();
        if (result.ok) { fails = 0; rung = 0; lastError = ''; setState('ok'); emit({ type: 'recovered', service: target?.service, url, by: 'retry' }); return { ok: true, by: 'retry' }; }
      }
      const done = await escalate();
      return { escalated: done };
    } finally { busy = false; }
  }

  let stopped = true;
  function start() {
    stop(); stopped = false;
    const run = generation;
    const loop = async () => {
      timer = null;
      try { await tick(); } catch (error) { emit({ type: 'error', message: String(error?.message || error) }); }
      if (stopped || run !== generation) return;
      timer = (deps.setTimer || setTimeout)(loop, state === 'failed' ? cfg.slowIntervalMs : cfg.intervalMs);
      timer?.unref?.();
    };
    timer = (deps.setTimer || setTimeout)(loop, 1000);
    timer?.unref?.();
  }
  function stop() {
    stopped = true; generation++; cancelSoon();
    if (timer !== null) (deps.clearTimer || clearTimeout)(timer);
    timer = null;
  }

  const snapshot = () => ({
    service: target?.service || '', url: target?.url || '', since, state, lastProbeAt, lastError,
    changedAt, previousUrl, reason, friendsReason: friendsReason({ reason: state === 'failed' ? 'failed' : reason, service: target?.service || '', from: fromService }),
    ownServerOffer: ownOffer?.name || '',
  });

  return { start, stop, tick, setTarget, noteReason, reset, snapshot, get state() { return state; }, get fails() { return fails; } };
}
