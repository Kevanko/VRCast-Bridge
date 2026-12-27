// Browser-only /watch startup. The native GPUI window never evaluates this.
// A live offset can land in the last fraction of a segment. Playing that
// fraction before the next request can finish causes a stall on the first cut.
const player = hls;
video.autoplay = false;
const pendingStart = new AbortController();
const { signal } = pendingStart;
let timer;
function cancelStart() {
  pendingStart.abort();
  clearTimeout(timer);
  player.off(Hls.Events.FRAG_BUFFERED, checkStart);
}
function begin() {
  if (signal.aborted || hls !== player) return;
  cancelStart();
  video.play().catch(() => {});
}
function checkStart() {
  if (signal.aborted || hls !== player || video.seeking || video.readyState < 2) return;
  const at = video.currentTime;
  const buffered = video.buffered;
  for (let i = 0; i < buffered.length; ++i) {
    if (at + .03 < buffered.start(i) || at >= buffered.end(i)) continue;
    // Allow a 1 s segment to arrive while the first one plays. Extra wait
    // ends immediately on append. Never turn this into a recurring delay.
    const wait = 1000 - 1000 * (buffered.end(i) - at);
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
