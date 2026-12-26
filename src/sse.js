const MAX_BUFFER = 1024 * 1024;
const DRAIN_TIMEOUT = 30000;
const blocked = new WeakMap();

export function sendSse(res, text, { heartbeat = false } = {}) {
  if (res.destroyed || res.writableEnded) return;
  const state = blocked.get(res);
  if (Buffer.byteLength(text) > MAX_BUFFER || res.writableLength > MAX_BUFFER) {
    res.destroy();
    return;
  }
  if (state) {
    if (!heartbeat) state.latest = text;
    return;
  }
  if (res.write(text)) return;
  if (res.writableLength > MAX_BUFFER) {
    res.destroy();
    return;
  }

  // Пока сокет не освободился, хранится только последний снимок.
  const pending = { latest: null };
  const timer = setTimeout(() => res.destroy(), DRAIN_TIMEOUT).unref();
  const cleanup = () => {
    clearTimeout(timer);
    blocked.delete(res);
    res.off('close', cleanup);
    res.off('drain', drain);
  };
  const drain = () => {
    cleanup();
    if (pending.latest !== null) sendSse(res, pending.latest);
  };
  blocked.set(res, pending);
  res.once('close', cleanup);
  res.once('drain', drain);
}

export function closeSse(res) {
  if (blocked.has(res)) res.destroy();
  else res.end();
}
