"""Only used by disposable desktop fixtures."""
import secrets
import socket


def free_port():
    # Windows can hand out dozens of consecutive ephemeral ports above
    # the app's 65400 limit. Probe actual eligible HTTP + RTSP pairs.
    for _ in range(32):
        port = 12000 + 2 * secrets.randbelow(18000)
        with socket.socket() as http, socket.socket() as rtsp:
            try:
                http.bind(("127.0.0.1", port))
                rtsp.bind(("127.0.0.1", port + 1))
            except OSError:
                continue
            return port
    raise RuntimeError("No compatible loopback port pair")
