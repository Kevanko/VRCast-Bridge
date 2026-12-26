/** Сначала штатный путь (включая TUN и системные фильтры). Привязка
 * к IPv4 допустима только в режиме «Авто» или по явному выбору. */
export function routeCandidates({ auto, pinned, adapters, health, now = Date.now() }) {
  if (pinned) return [pinned];
  if (!auto) return [''];
  const rank = address => {
    const sample = health.get(address);
    if (!sample || now - sample.at > 60000) return Infinity;
    return sample.online ? sample.rttMs : Infinity;
  };
  const direct = adapters.filter(a => !a.vpn).map(a => a.address)
    .sort((a, b) => rank(a) - rank(b));
  // Недоступность стороннего узла проверки не исключает доступ к серверу.
  return ['', ...new Set(direct)];
}

export function nextRoute(routes, previous) {
  return routes[(routes.indexOf(previous) + 1) % routes.length];
}

// Только при старте. Установленный туннель может терять отдельные соединения
// с узлами Cloudflare, не прерывая показ.
export function retryCloudflareRoute(routes, entry, diagnostic, timedOut = false) {
  if (entry.bind || routes.length < 2 || entry.retriedRoute) return false;
  // После регистрации пробуем другой путь лишь при подтверждённом
  // провале обеих проверок новой ссылки, до передачи адреса зрителям.
  if (entry.state === 'verifying') return timedOut && !entry.проверена;
  if (entry.state !== 'starting') return false;
  if (timedOut) return true;
  return /Unable to establish connection with Cloudflare edge[^\r\n]*(?:TLS handshake with edge error: (?:unexpected )?EOF|TLS handshake timeout|i\/o timeout|connection reset by peer|forcibly closed by the remote host|connectex: A connection attempt failed|network is unreachable)/i.test(diagnostic);
}

// Не гоняем параллельные пробы. Один запасной путь за цикл, рабочий сохраняем.
export async function probeRoutes(routes, previous, probe) {
  const first = routes.includes(previous) ? previous : routes[0];
  if (await probe(first)) return { address: first, ok: true };
  const second = nextRoute(routes, first);
  if (second !== first && await probe(second)) return { address: second, ok: true };
  return { address: nextRoute(routes, second), ok: false };
}

export function edgeArgs(address, edges) {
  return address ? ['--edge-bind-address', address, ...edges.flatMap(ip => ['--edge', ip])] : [];
}
