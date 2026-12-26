// Один формат у экрана и очереди. ПК и пульт показывают одну и ту же
// настройку, даже если в старом конфиге у источников разные значения.
window.vrcastQuality = (() => {
  function settings(config = {}) {
    const screen = config.quality || '720p', video = config.mediaQuality || '720p';
    return {
      quality: parseInt(screen, 10) > parseInt(video, 10) ? screen : video,
      fps: Math.max(Number(config.fps) || 30, Number(config.mediaFps) || 30),
      videoBitrate: Number(config.videoBitrate) || 0,
    };
  }

  // Не перезаписываем соседнее поле при смене битрейта или частоты кадров.
  function changes(values) {
    const patch = { ...values };
    if ('quality' in values) patch.mediaQuality = values.quality;
    if ('fps' in values) patch.mediaFps = patch.fps = Number(values.fps);
    if ('videoBitrate' in values) patch.videoBitrate = Number(values.videoBitrate);
    return patch;
  }

  const tr = text => window.vrcastLang?.t(text) ?? text;
  const decimal = value => window.vrcastLang?.current === 'en' ? String(value) : String(value).replace('.', ',');

  function status(state) {
    const perf = state.performance || {};
    const selected = settings(state.config);
    const onAir = Boolean(state.running && perf.outputProfile);
    const profile = onAir ? perf.outputProfile : perf.desiredProfile || selected;
    const target = onAir ? perf.targetBitrateKbps || profile.bitrateKbps : profile.bitrateKbps;
    const mbps = kbps => decimal(Math.round(kbps / 10) / 100);
    const caption = [onAir ? 'В эфире' : 'Следующий эфир', profile.quality, `${profile.fps} к/с`];
    if (target > 0) {
      // Применение нового битрейта и ответ на сохранение приходят не одновременно.
      const current = profile.bitrateKbps;
      caption.push(onAir && current > 0 && current !== target
        ? `${mbps(current)} → ${mbps(target)} Мбит/с`
        : `битрейт ${mbps(target)} Мбит/с`);
    }
    const notes = [];
    if (perf.pendingProfile) notes.push('Новый формат применится при следующем запуске эфира.');
    if (perf.bitrateLimited) notes.push('Битрейт снижен из-за скорости канала.');
    else if (!perf.pendingProfile && (profile.quality !== selected.quality || profile.fps !== selected.fps))
      notes.push('Программа снизила качество для стабильного эфира.');
    return { label: `${profile.quality} · ${profile.fps}`, caption: caption.map(tr).join(' · '), notice: notes.map(tr).join(' ') };
  }

  // Отступ в плейлисте, до буфера конкретного плеера. Без временных
  // меток сервер возвращает null, а не мгновенную доставку.
  function tunnelDelay(metrics) {
    const from = metrics?.audienceLatencySec, to = metrics?.audienceLatencyMaxSec;
    if (!Number.isFinite(from) || from < 0) return '';
    const range = Number.isFinite(to) && to > from ? `${decimal(from)}–${decimal(to)}` : decimal(from);
    return tr(`Задержка через туннель ≈ ${range} с`);
  }

  // Пока идёт сохранение, ответ опроса или SSE не должен затереть выбор.
  // Несколько быстрых нажатий объединяем, чтобы не перезапускать кодер на каждое.
  function createSaver(send, saved, failed) {
    let queued = null, sending = null, timer = null, pending = null;
    function edit(values) {
      queued = { ...queued, ...changes(values) };
      clearTimeout(timer);
      timer = setTimeout(flush, 250);
    }
    async function save() {
      while (queued) {
        clearTimeout(timer);
        const patch = sending = queued;
        queued = null;
        let state;
        try {
          state = await send({ ...patch, applyLive: true });
        } catch (error) {
          if (sending !== patch) return false;
          sending = null;
          if (queued) { queued = { ...patch, ...queued }; continue; }
          failed(error);
          return false;
        }
        if (sending !== patch) return false;
        sending = null;
        saved(state, patch, !queued);
      }
      return true;
    }
    function flush() {
      clearTimeout(timer);
      if (pending || !queued) return pending || true;
      const request = save().finally(() => { if (pending === request) pending = null; });
      return pending = request;
    }
    // Уже отправленный запрос может завершиться после отвязки телефона.
    // Его результат и оставшиеся команды не относятся к новой привязке.
    function cancel() {
      clearTimeout(timer);
      sending = queued = pending = null;
    }
    // В меню показываем весь выбор. В следующий запрос войдут только новые
    // правки, иначе они могут затереть то, что уже поменяли на втором пульте.
    return { edit, flush, cancel, get draft() { return sending ? { ...sending, ...queued } : queued; } };
  }
  return { settings, status, tunnelDelay, createSaver };
})();
