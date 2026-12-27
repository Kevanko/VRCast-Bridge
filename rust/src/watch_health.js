// The media loader already requests the live playlist. Probing that URL
// independently can fail even while the viewer sees uninterrupted video.
// In that case the old latch recreated a healthy MediaSource ten seconds
// later. Keep the existing retry interval for startup and failed players.
let lastPosition = -1;
setInterval(() => {
  const at = video.currentTime;
  const advancing = at > lastPosition + .05;
  lastPosition = at;
  if (playing && !video.error && !video.ended && video.readyState >= 2 &&
      (advancing || video.paused || video.seeking)) return;
  refresh();
}, 10000);
