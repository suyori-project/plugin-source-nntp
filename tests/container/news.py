"""Test-only authenticated NNTP-over-TLS peer and private test authority."""

import secrets
import socket
import socketserver
import ssl
import subprocess
import threading
from contextlib import contextmanager


def certificates(root, mount):
    def openssl(*args):
        subprocess.run(
            ["openssl", *args], cwd=root, check=True, capture_output=True, timeout=15
        )

    openssl(
        "req",
        "-new",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-keyout",
        "issuer.key",
        "-out",
        "mount/ca.pem",
        "-days",
        "1",
        "-subj",
        "/CN=NNTP fixture CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
    )
    openssl(
        "req",
        "-new",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
        "-subj",
        "/CN=localhost",
    )
    (root / "extensions").write_text(
        "subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n"
    )
    openssl(
        "x509",
        "-req",
        "-in",
        "server.csr",
        "-days",
        "1",
        "-CA",
        str(mount / "ca.pem"),
        "-CAkey",
        "issuer.key",
        "-CAserial",
        "issuer.srl",
        "-CAcreateserial",
        "-extfile",
        "extensions",
        "-out",
        "server.pem",
    )
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(root / "server.pem", root / "server.key")
    return tls


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            self.request.settimeout(5)
            with self.server.tls.wrap_socket(self.request, server_side=True) as sock:
                self.serve(sock)
        except (OSError, TimeoutError):
            # Also exercised by clients rejecting an untrusted certificate.
            return

    def serve(self, sock):
        peer = self.server
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if peer.offline:
            peer.errors += 1
            sock.sendall(b"400 unavailable\r\n")
            return
        sock.sendall(b"201 reader service\r\n")
        username = False
        authed = False
        with sock.makefile("rb") as lines:
            while data := lines.readline(513):
                assert data.endswith(b"\r\n") and len(data) <= 512
                command = data[:-2].decode("ascii")
                if command == f"AUTHINFO USER {peer.user}":
                    username = True
                    sock.sendall(b"381 password required\r\n")
                elif (
                    username
                    and command == f"AUTHINFO PASS {peer.password}"
                    and not peer.reject
                ):
                    authed = True
                    peer.logins += 1
                    sock.sendall(b"281 accepted\r\n")
                elif command == "QUIT":
                    sock.sendall(b"205 closing\r\n")
                    return
                elif not authed:
                    sock.sendall(f"481 denied {peer.password}\r\n".encode())
                    return
                else:
                    kind, _, key = command.partition(" ")
                    if key not in peer.articles:
                        sock.sendall(b"430 missing\r\n")
                    elif kind == "STAT":
                        peer.stats.append(key)
                        sock.sendall(f"223 0 {key}\r\n".encode())
                    elif kind == "BODY":
                        peer.bodies.append(key)
                        if peer.wait_on_body:
                            peer.blocked.set()
                            if not sock.recv(1):
                                peer.cancelled.set()
                            return
                        sock.sendall(
                            f"222 0 {key}\r\n".encode() + peer.articles[key] + b".\r\n"
                        )
                    else:
                        sock.sendall(b"500 unsupported\r\n")


class News(socketserver.ThreadingTCPServer):
    daemon_threads = True
    offline = False
    reject = False
    logins = 0
    errors = 0

    def __init__(self, root):
        super().__init__(("127.0.0.1", 0), Handler)
        self.mount = root / "mount"
        self.mount.mkdir()
        self.tls = certificates(root, self.mount)
        self.user = secrets.token_hex(12)
        self.password = secrets.token_hex(16)
        for name, text in [("user", self.user), ("password", self.password)]:
            (self.mount / name).write_text(text + "\n")
        self.articles = {}
        self.wait_on_body = False
        self.blocked = threading.Event()
        self.cancelled = threading.Event()
        self.stats = []
        self.bodies = []

    def redacted(self, data):
        if self.user.encode() in data or self.password.encode() in data:
            raise AssertionError("credential disclosure")
        if b"@example.invalid" in data or b"?exp=" in data:
            raise AssertionError("article ID or signed media URL disclosed")


@contextmanager
def news_server(root):
    with News(root) as peer:
        thread = threading.Thread(target=peer.serve_forever, daemon=True)
        thread.start()
        try:
            yield peer
        finally:
            peer.shutdown()
            thread.join(timeout=5)
