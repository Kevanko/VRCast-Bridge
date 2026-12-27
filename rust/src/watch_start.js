// Browser-only /watch startup. The native GPUI window never evaluates this.
// A live offset can land in the last fraction of a segment. Playing that
// fraction before the next request can finish causes a stall on the first cut.
const player = hls;
// This page plays a live link. Retaining an entire unattended session in
// MSE makes the tab grow long after all those segments left the server.
player.config.backBufferLength = 30;
video.autoplay = false;
const pendingStart = new AbortController();
const { signal } = pendingStart;
let timer, deadline, fallback, clock, extended = false;
// Use the playlist request already made by Hls.js. Only the publisher's
// clock and the browser's monotonic clock are compared. A proxy may remove
// the header or serve a stale playlist, in which case retain normal startup.
player.once(Hls.Events.LEVEL_LOADED, (_, { stats, details, networkDetails }) => {
  const stamp = Number(networkDetails?.getResponseHeader?.('x-vrcast-clock-ms')
    ?? networkDetails?.headers?.get?.('x-vrcast-clock-ms'));
  const { start, first } = stats?.loading ?? {};
  const rtt = first - start;
  const offset = -details?.startTimeOffset * 1000;
  if (!(stamp > 0 && rtt >= 0 && rtt < 1500 && offset >= 1000 && offset <= 4000)) return;
  clock = {
    delta: stamp - (start + first) / 2,
    target: Math.max(offset + 750, rtt < 25 ? 2200 : 2800),
    received: first,
  };
});
function cancelStart() {
  pendingStart.abort();
  clearTimeout(timer);
  clearTimeout(fallback);
  player.off(Hls.Events.FRAG_BUFFERED, checkStart);
}
function begin(skip = 0) {
  if (signal.aborted || hls !== player) return;
  cancelStart();
  if (skip > 50) video.currentTime += skip / 1000;
  video.play().catch(() => {});
}
function expire() {
  // Timers can fire a fraction early. Consume all available skip even
  // on timeout. A seek or lost range must not block startup forever.
  deadline = 0;
  checkStart();
  if (!deadline) begin();
}
function checkStart() {
  if (signal.aborted || hls !== player || video.seeking || video.readyState < 2) return;
  const at = video.currentTime;
  const buffered = video.buffered;
  for (let i = 0; i < buffered.length; ++i) {
    if (at + .03 < buffered.start(i) || at >= buffered.end(i)) continue;
    // Allow a 1 s segment to arrive while the first one plays. Extra wait
    // ends immediately on append. Never turn this into a recurring delay.
    const ahead = 1000 * (buffered.end(i) - at);
    const now = performance.now();
    const lag = clock && now + clock.delta - player.playingDate?.getTime();
    if (lag > 0 && lag < 8000) {
      // Align once, before the first play. Never correct a running player
      // with periodic jumps or pitch/rate changes. Leave about a segment of
      // reserve and bound extra startup time even if a request is stalled.
      if (deadline === undefined) {
        // A tiny last standby fragment can arrive several hundred ms
        // sooner than real video. Budget the next requests from playlist
        // receipt so that fast initial append doesn't shorten their time.
        const budget = Math.min(2100, Math.max(1000, clock.received + 2250 - now));
        deadline = now + budget;
        fallback = setTimeout(expire, budget);
      }
      const error = lag - clock.target;
      const skip = Math.min(error, Math.max(0, ahead - 940));
      const behind = error - skip;
      if (error >= -25 && ahead >= 910 && behind <= 60) return begin(skip);
      if (now >= deadline) {
        // A late join can start on a small standby tail followed by full
        // video segments. If data has arrived but the next segment is
        // still in flight, allow one final append before locking in skew.
        // Never eat the playout reserve or keep delaying a stalled link.
        if (extended || ahead < 1800 || behind <= 60 || behind > 850) return begin(skip);
        extended = true;
        clearTimeout(fallback);
        deadline = now + 1050;
        fallback = setTimeout(expire, 1050);
      }
      clearTimeout(timer);
      timer = error < -25 ? setTimeout(checkStart, -error) : undefined;
      return;
    }
    const wait = 1000 - ahead;
    if (wait <= 30) begin();
    else if (timer === undefined) timer = setTimeout(begin, wait);
    return;
  }
}
video.addEventListener('play', cancelStart, { signal });
video.addEventListener('canplay', checkStart, { signal });
video.addEventListener('seeked', checkStart, { signal });
player.on(Hls.Events.FRAG_BUFFERED, checkStart);
player.once(Hls.Events.DESTROYING, cancelStart);
