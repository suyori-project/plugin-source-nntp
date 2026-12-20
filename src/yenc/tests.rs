use super::*;

const FIRST: &[u8] = b"=ybegin part=1 total=2 line=128 size=9 name=Movie clip.mp4\r\n=ypart begin=1 end=4\r\n[\\]^\r\n=yend size=4 part=1 pcrc32=9be3e0a3\r\n";
const LAST: &[u8] = b"=ybegin part=2 line=128 size=9 name=Movie clip.mp4\r\n=ypart begin=5 end=9\r\n_\x60abc\r\n=yend size=5 part=2 pcrc32=131da070 crc32=cbf43926\r\n";

#[test]
fn validates_variable_chunks_and_file_crc() {
    let a = decode(FIRST, 0, 2).unwrap();
    let b = decode(LAST, 1, 2).unwrap();
    assert_eq!(a.name, "Movie clip.mp4");
    assert_eq!(a.end(), b.start);
    assert_eq!(b.total, 9);
    assert_eq!(b.file_crc, Some(0xcbf43926));
    assert_eq!([a.data.as_ref(), b.data.as_ref()].concat(), b"123456789");
}

#[test]
fn escapes_and_wraparound_round_trip_all_bytes() {
    let source: Vec<u8> = (0..=255).collect();
    let mut wire = b"intro\r\n=ybegin line=512 size=256 name=all.mkv\r\n".to_vec();
    for b in &source {
        let v = b.wrapping_add(42);
        if matches!(v, 0 | b'\r' | b'\n' | b'=') {
            wire.extend_from_slice(&[b'=', v.wrapping_add(64)]);
        } else {
            wire.push(v);
        }
    }
    wire.extend_from_slice(b"\r\n=yend size=256 crc32=29058c73\r\n");
    assert_eq!(decode(&wire, 0, 1).unwrap().data, source);
}

#[test]
fn rejects_invalid_parts_and_missing_integrity() {
    let first = std::str::from_utf8(FIRST).unwrap();
    for (from, to) in [
        ("part=1", "part=2"),
        ("begin=1", "begin=0"),
        ("end=4", "end=3"),
        ("size=9", "size=0"),
        ("size=4", "size=3"),
        ("line=128", "line=0"),
        ("total=2", "total=3"),
        ("pcrc32=", "crc32="),
        ("9be3e0a3", "00000000"),
        ("name=Movie", "size=9 name=Movie"),
        ("^", "="),
        ("^", ""),
        ("=yend", "truncated"),
    ] {
        assert!(
            decode(first.replace(from, to).as_bytes(), 0, 2).is_err(),
            "{from}"
        );
    }
    assert!(decode(FIRST, 1, 2).is_err());
    assert!(decode(FIRST, 0, 1).is_err());
    assert!(decode(b"\r\n", 0, 1).is_err());
}
