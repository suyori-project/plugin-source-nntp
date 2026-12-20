"""Generate a local test pattern, checked yEnc articles and stored RAR members."""

import itertools
import json
import struct
import subprocess
from xml.sax.saxutils import escape
from zlib import crc32

NAME = "Garden.S01E01.360p.H264.AAC.mp4"


def ffmpeg(*args):
    return subprocess.check_output(
        ["ffmpeg", "-nostdin", "-loglevel", "error", *args], timeout=30
    )


def make_movie(root):
    sub = root / "captions.srt"
    sub.write_text("1\n00:00:00,200 --> 00:00:03,900\nGarden\n\n")
    media = root / "garden.mp4"
    ffmpeg(
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=8:duration=4",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=175:duration=4",
        "-i",
        str(sub),
        "-c:v",
        "libx264",
        "-threads",
        "1",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        "-c:s",
        "mov_text",
        "-movflags",
        "+faststart",
        str(media),
    )
    return media.read_bytes()


def verify_video(root, data):
    path = root / "received.mp4"
    path.write_bytes(data)
    info = json.loads(
        subprocess.check_output(
            [
                "ffprobe",
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,width,height",
                "-of",
                "json",
                str(path),
            ],
            timeout=15,
        )
    )
    assert [s["codec_name"] for s in info["streams"]] == ["h264", "aac", "mov_text"]
    width = info["streams"][0]["width"]
    height = info["streams"][0]["height"]

    def frames(seek, *filters):
        return ffmpeg(
            "-ss",
            str(seek),
            "-i",
            str(path),
            "-frames:v",
            "2",
            *filters,
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "pipe:1",
        )

    first = frames(0)
    later = frames(2)
    assert len(first) == len(later) == 2 * width * height
    assert first[: width * height] != first[width * height :] and first != later
    # Render the received embedded subtitle, then compare luminance with the same frame.
    assert (
        frames(2, "-vf", f"setpts=PTS+2/TB,subtitles={path},setpts=PTS-2/TB") != later
    )
    print(
        "ffprobe H.264/AAC/mov_text, advancing frames, 2s seek and subtitle pixels verified"
    )


def yenc(name, content, start, stop, index, count):
    part = content[start:stop]
    lines = [
        f"=ybegin part={index} total={count} line=128 size={len(content)} name={name}".encode(),
        f"=ypart begin={start + 1} end={stop}".encode(),
    ]
    line = bytearray()
    for original in part:
        b = (original + 42) % 256
        line.extend((61, (b + 64) % 256) if b in (0, 9, 10, 13, 61) else (b,))
        if len(line) >= 128:
            lines.append(bytes(line))
            line.clear()
    if line:
        lines.append(bytes(line))
    footer = f"=yend size={len(part)} part={index} pcrc32={crc32(part):08x}"
    if count == index:
        footer += f" crc32={crc32(content):08x}"
    lines.append(footer.encode())
    return b"".join(
        (b"." if line.startswith(b".") else b"") + line + b"\r\n" for line in lines
    )


def post(articles, files, label):
    nodes = []
    for volume, (name, data) in enumerate(files, start=1):
        # Uneven chunks force the random-access reader to use decoded offsets.
        offsets = [
            0,
            len(data) // 8,
            len(data) // 5,
            len(data) // 2,
            len(data) * 4 // 5,
            len(data),
        ]
        tags = []
        for i, (a, b) in enumerate(itertools.pairwise(offsets), 1):
            key = f"{label}-{volume}-{i}@example.invalid"
            article = yenc(name, data, a, b, i, len(offsets) - 1)
            articles[f"<{key}>"] = article
            tags.append(f'<segment number="{i}" bytes="{len(article)}">{key}</segment>')
        subject = f"&quot;{escape(name)}&quot; yEnc (1/{len(tags)})"
        nodes.append(
            f'<file subject="{subject}"><segments>{"".join(reversed(tags))}</segments></file>'
        )
    return (
        '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">' + "".join(nodes) + "</nzb>"
    )


def vint(value):
    if value < 128:
        return bytes([value])
    return bytes([128 | (value & 127)]) + vint(value >> 7)


def rar5(data, name=NAME, method=0, extra=b""):
    def header(body):
        block = vint(len(body)) + body
        return struct.pack("<I", crc32(block)) + block

    flags = 2 + bool(extra)
    prefix = vint(flags) + (vint(len(extra)) if extra else b"")
    member = (
        b"\x02"
        + prefix
        + vint(len(data))
        + vint(4)
        + vint(len(data))
        + vint(0o100644)
        + struct.pack("<I", crc32(data))
        + vint(method << 7)
        + vint(1)
        + vint(len(name))
        + name.encode()
        + extra
    )
    return (
        b"Rar!\x1a\x07\x01\x00"
        + header(b"\x01\x00\x00")
        + header(member)
        + data
        + header(b"\x05\x00\x00")
    )


def rar4(data, split=False):
    def header(kind, flags, body=b""):
        block = struct.pack("<BHH", kind, flags, 7 + len(body)) + body
        return struct.pack("<H", crc32(block) & 65535) + block

    def volume(part, flags):
        main_flags = (0x11 if flags else 0) | (0x100 if flags == 2 else 0)
        primary = header(0x73, main_flags, bytes(6))
        checksum = crc32(part) if flags == 2 else crc32(data)
        fields = struct.pack(
            "<IIBIIBBHI",
            len(part),
            len(data),
            3,
            checksum,
            0,
            20,
            0x30,
            len(NAME),
            0o100644,
        )
        member = header(0x74, 0x8000 | flags, fields + NAME.encode())
        return (
            b"Rar!\x1a\x07\x00"
            + primary
            + member
            + part
            + header(0x7B, int(flags == 2))
        )

    if split:
        cut = len(data) // 2
        return [
            ("garden.part01.rar", volume(data[:cut], 2)),
            ("garden.part02.rar", volume(data[cut:], 1)),
        ]
    return [("garden.rar", volume(data, 0))]
