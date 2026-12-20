"""Production image exercise. All network peers are loopback and all media is generated."""

import argparse
import base64
import http.client
import json
import socket
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import urlsplit

from fixtures import NAME, make_movie, post, rar4, rar5, verify_video
from news import news_server

SOURCE = "/suyori.plugin.v1.SourcePluginService/"
CANDIDATE = {"candidateId": "garden", "protocol": "RELEASE_PROTOCOL_USENET_NZB"}


class Client:
    def __init__(self, peer):
        self.peer = peer
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        self.base = f"http://127.0.0.1:{self.port}"

    def request(self, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            conn.request(method, path, body, headers or {})
            response = conn.getresponse()
            return response.status, response.headers, response.read()
        finally:
            conn.close()

    def health(self, expected=200, count=0):
        code, _, data = self.request("GET", "/healthz")
        self.peer.redacted(data)
        assert code == expected, ("healthz", code)
        report = json.loads(data)
        assert report["state"] == ("healthy" if expected == 200 else "unhealthy")
        assert report["details"]["tls"] == "true"
        assert int(report["details"]["active_sessions"]) == count
        assert (int(report["details"]["index_bytes"]) > 0) == (count > 0)

    def rpc(self, method, body, error=None):
        code, _, data = self.request(
            "POST",
            SOURCE + method,
            json.dumps(body),
            {"Content-Type": "application/json", "Connect-Protocol-Version": "1"},
        )
        if method != "ResolveStream" or code != 200:
            self.peer.redacted(data)
        response = json.loads(data)
        if error:
            assert code >= 400 and response.get("code") == error, (
                method,
                code,
                response.get("code"),
            )
        else:
            assert code == 200, (method, code, response.get("code"))
        return response

    def resolve(self, xml, error=None):
        response = self.rpc(
            "ResolveStream",
            {
                "candidate": CANDIDATE,
                "episode": {"seasonNumber": 1, "episodeNumber": 1},
                "allowUncached": True,
                "rawPayload": base64.b64encode(xml.encode()).decode(),
            },
            error,
        )
        if error:
            return
        stream = response["stream"]
        assert stream["deliveryMode"] == "DELIVERY_MODE_DIRECT_STREAM"
        assert stream["container"] == "mp4" and stream["supportsByteRange"]
        assert stream["videoCodec"] == "h264" and stream["audioCodec"] == "aac"
        assert stream["height"] == 360 and stream["expiresAt"]
        assert stream["streamUrl"].startswith(self.base + "/streams/")
        url = urlsplit(stream.pop("streamUrl"))
        assert "sig=" in url.query and "exp=" in url.query
        self.peer.redacted(json.dumps(stream).encode())
        return stream["sessionId"], url.path + "?" + url.query, int(stream["sizeBytes"])

    def release(self, session):
        self.rpc("ReleaseSourceSession", {"sessionId": session})

    def get(self, path, rng=None, expected=206, method="GET"):
        status, headers, body = self.request(
            method, path, headers={"Range": rng} if rng else {}
        )
        assert status == expected, ("media response", status, expected)
        if status in (200, 206):
            assert headers["Content-Type"] == "video/mp4"
            assert headers["Accept-Ranges"] == "bytes"
            assert "no-store" in headers["Cache-Control"]
            if method == "GET":
                assert int(headers["Content-Length"]) == len(body)
        return headers, body


@contextmanager
def start(args, peer, trusted=True, ttl=120):
    client = Client(peer)
    options = [
        "--read-only",
        "--security-opt=no-new-privileges",
        "--cap-drop=ALL",
        "--network=host",
        "-v",
        f"{peer.mount}:/fixture:ro",
        "-e",
        f"SUYORI_LISTEN_ADDR=127.0.0.1:{client.port}",
        "-e",
        "SUYORI_NNTP_HOST=127.0.0.1",
        "-e",
        f"SUYORI_NNTP_PORT={peer.server_address[1]}",
        "-e",
        "SUYORI_NNTP_USER_FILE=file:///fixture/user",
        "-e",
        "SUYORI_NNTP_PASSWORD_FILE=file:///fixture/password",
        "-e",
        f"SUYORI_NNTP_STREAM_BASE_URL={client.base}/streams",
        "-e",
        f"SUYORI_NNTP_SESSION_TTL_SECS={ttl}",
        "-e",
        "SUYORI_NNTP_TIMEOUT_SECS=3",
    ]
    if trusted:
        options += ["-e", "SUYORI_NNTP_CA_FILE=file:///fixture/ca.pem"]
    cid = (
        subprocess.check_output(
            [args.engine, "run", "-d", *options, args.image], text=True, timeout=60
        )
        .strip()
        .splitlines()[-1]
    )
    try:
        for _ in range(100):
            try:
                client.health(200 if trusted else 503)
                break
            except OSError:
                time.sleep(0.1)
        else:
            raise AssertionError("production image did not start")
        yield client
    finally:
        try:
            logs = subprocess.check_output(
                [args.engine, "logs", cid], stderr=subprocess.STDOUT, timeout=15
            )
            peer.redacted(logs)
        finally:
            subprocess.run(
                [args.engine, "rm", "-f", cid],
                check=True,
                capture_output=True,
                timeout=30,
            )


def check_stream(client, root, movie, xml):
    peer = client.peer
    before = len(peer.bodies)
    session, path, total = client.resolve(xml)
    assert total == len(movie)
    assert peer.bodies[before:] == ["<direct-1-1@example.invalid>"]
    assert len(peer.stats) >= 3 and peer.logins > 0
    client.health(count=1)
    headers, data = client.get(path, "bytes=2-7", 200, "HEAD")
    assert int(headers["Content-Length"]) == total and data == b""
    client.get(path.split("?")[0], expected=403)
    client.get(path + "A", expected=403)
    client.get(path.replace("exp=", "exp=9"), expected=403)
    for value in [f"bytes={total}-", "bytes=4-3", "bytes=0-2,4-7", "bytes=-0"]:
        headers, data = client.get(path, value, expected=416)
        assert not data and headers["Content-Range"] == f"bytes */{total}"
    assert len(peer.bodies) == before + 1
    _, suffix = client.get(path, "bytes=-1024")
    assert suffix == movie[-1024:] and peer.bodies[-1] == "<direct-1-5@example.invalid>"
    cut = total // 8 + 29
    headers, first = client.get(path, f"bytes=0-{cut - 1}")
    assert headers["Content-Range"] == f"bytes 0-{cut - 1}/{total}"
    _, rest = client.get(path, f"bytes={cut}-")
    assert first + rest == movie
    verify_video(root, first + rest)
    assert client.get(path, expected=200)[1] == movie
    client.release(session)
    client.release(session)
    client.get(path, expected=403)
    client.health()
    print(
        "TLS AUTHINFO, lazy multipart reads, HTTP 200/206/403/416, HEAD, release and zero sessions verified"
    )


def check_archives(client, movie):
    peer = client.peer
    for label, files in [
        ("single", rar4(movie)),
        ("split", list(reversed(rar4(movie, True)))),
        ("modern", [("garden.rar", rar5(movie))]),
    ]:
        session, path, total = client.resolve(post(peer.articles, files, label))
        assert total == len(movie)
        start = total // 2 - 27
        _, data = client.get(path, f"bytes={start}-{start + 55}")
        assert data == movie[start : start + 56]
        assert client.get(path, expected=200)[1] == movie
        client.release(session)
    for label, archive in [
        ("method", rar5(movie, method=3)),
        ("encrypted", rar5(movie, extra=b"\x01\x01")),
        ("traversal", rar5(movie, "../" + NAME)),
        ("episode", rar5(movie, NAME.replace("S01E01", "S02E01"))),
    ]:
        xml = post(peer.articles, [("bad.rar", archive)], label)
        client.resolve(xml, "failed_precondition")
    client.health()
    print(
        "Stored RAR4/RAR5, cross-volume seek, unsupported archives and episode matching verified"
    )


def cleanup(client, xml):
    peer = client.peer
    session, path, _ = client.resolve(xml)
    peer.wait_on_body = True
    try:
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(client.get, path, "bytes=0-3", 502)
            assert peer.blocked.wait(5)
            client.release(session)
            assert peer.cancelled.wait(2), "release must close the pending BODY socket"
            pending.result(timeout=3)
    finally:
        peer.wait_on_body = False
    client.health()
    sessions = [client.resolve(xml)[0] for _ in range(16)]
    client.resolve(xml, "resource_exhausted")
    client.health(count=16)
    for sid in sessions:
        client.release(sid)
    client.health()
    print(
        "In-flight NNTP cancellation, session capacity and retained index cleanup verified"
    )


def failures(client, xml):
    peer = client.peer
    client.resolve(xml.replace("direct-", "gone-"), "not_found")
    client.resolve(xml.replace('number="1"', 'number="2"'), "invalid_argument")
    key = "<direct-1-1@example.invalid>"
    original = peer.articles[key]
    peer.articles[key] = original.replace(b"pcrc32=", b"invalid=")
    client.resolve(xml, "failed_precondition")
    peer.articles[key] = original
    peer.reject = True
    client.health(503)
    peer.reject = False
    client.health()
    peer.offline = True
    for _ in range(3):
        client.resolve(xml, "unavailable")
    errors = peer.errors
    client.resolve(xml, "resource_exhausted")
    assert peer.errors == errors
    peer.offline = False
    client.health()
    session, path, _ = client.resolve(xml)
    client.get(path, "bytes=0-3")
    client.release(session)
    client.health()
    print(
        "Missing and corrupt articles, rejected AUTHINFO, cooldown and upstream recovery verified"
    )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("image", nargs="?")
    parser.add_argument("--engine", choices=["docker", "podman"], default="docker")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work, news_server(Path(work)) as peer:
        root = Path(work)
        if args.image is None:
            iid = root / "image"
            subprocess.run(
                [args.engine, "build", "-f", "Dockerfile", "--iidfile", str(iid), "."],
                check=True,
                timeout=1200,
            )
            args.image = iid.read_text().strip()
            print("Tested Dockerfile image", args.image)
        movie = make_movie(root)
        xml = post(peer.articles, [(NAME, movie)], "direct")
        with start(args, peer, trusted=False):
            assert peer.logins == 0
        with start(args, peer) as client:
            check_stream(client, root, movie, xml)
            check_archives(client, movie)
            failures(client, xml)
            cleanup(client, xml)
            _, old_path, _ = client.resolve(xml)
        with start(args, peer, ttl=2) as client:
            client.get(old_path, expected=403)
            _, path, _ = client.resolve(xml)
            client.health(count=1)
            time.sleep(2.2)
            client.get(path, expected=403)
            client.health()
        print(
            "Untrusted issuer rejected, restart invalidation, timed expiry and log redaction verified"
        )


if __name__ == "__main__":
    main()
