import { connect } from 'node:net';

// OPTIONS проверяет сервер, DESCRIBE — готовность конкретного канала.
// Общий предел включает DNS и частичные ответы: тайм-аут бездействия сокета
// сам по себе не сработает, если сервер по капле присылает незакрытый заголовок.
export function probeRtspResponse({ host, port, channel = '', localAddress = '', resolveAddress, timeoutMs = channel ? 2500 : 3000 }) {
  return new Promise(resolve => {
    let socket, done = false, response = '';
    const finish = ok => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      socket?.destroy();
      resolve(ok);
    };
    const fail = () => finish(false);
    const timer = setTimeout(fail, timeoutMs);
    async function start() {
      const target = localAddress ? await resolveAddress(host) : host;
      if (done) return;
      socket = connect({ host: target, port, ...(localAddress ? { localAddress } : {}) });
      socket.once('error', fail);
      socket.once('end', fail);
      socket.once('close', fail);
      socket.once('connect', () => {
        const method = channel ? 'DESCRIBE' : 'OPTIONS';
        const accept = channel ? 'Accept: application/sdp\r\n' : '';
        socket.write(`${method} rtsp://${host}:${port}/${channel} RTSP/1.0\r\nCSeq: 1\r\n${accept}\r\n`);
      });
      socket.on('data', chunk => {
        const from = Math.max(0, response.length - 3);
        response += chunk.toString('latin1');
        const end = response.indexOf('\r\n\r\n', from);
        if ((end < 0 ? response.length : end) > 16384) return fail();
        if (end < 0) return;
        const status = /^RTSP\/1\.0 (\d{3})(?: |\r\n)/.exec(response)?.[1];
        finish(channel ? status === '200' : Boolean(status));
      });
    }
    start().catch(fail);
  });
}
