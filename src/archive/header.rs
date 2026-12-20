//! Bounds-checked parsing for the stored-member subset of RAR4 and RAR5.
//! No decompression, decryption, filesystem extraction or link traversal.

use crate::NntpError::{self, InvalidArticle as Invalid};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Rar4,
    Rar5,
}

pub(super) struct Member {
    pub name: String,
    pub packed: u64,
    pub unpacked: u64,
    pub from_previous: bool,
    pub continues: bool,
    pub crc: Option<u32>,
}

pub(super) enum Header {
    Main,
    File(Member),
    Skip(u64),
    End,
}

impl Format {
    pub fn signature(data: &[u8]) -> Result<(Self, u64), NntpError> {
        if data.starts_with(b"Rar!\x1a\x07\x00") {
            Ok((Self::Rar4, 7))
        } else if data.starts_with(b"Rar!\x1a\x07\x01\x00") {
            Ok((Self::Rar5, 8))
        } else {
            Err(Invalid)
        }
    }

    pub fn length(self, prefix: &[u8]) -> Result<usize, NntpError> {
        let mut input = prefix.get(4..7).ok_or(Invalid)?;
        let len = match self {
            Self::Rar4 => usize::from(short(&mut &input[1..])?),
            Self::Rar5 => {
                let body = vint(&mut input)?;
                usize::try_from(body).map_err(|_| Invalid)? + 7 - input.len()
            }
        };
        if !(7..=65536).contains(&len) {
            return Err(Invalid);
        }
        Ok(len)
    }

    pub fn parse(self, header: &[u8]) -> Result<Header, NntpError> {
        match self {
            Self::Rar4 => rar4(header),
            Self::Rar5 => rar5(header),
        }
    }
}

fn rar4(mut data: &[u8]) -> Result<Header, NntpError> {
    if short(&mut data)? != crc32fast::hash(data) as u16 {
        return Err(Invalid);
    }
    let kind = take(&mut data, 1)?[0];
    let flags = short(&mut data)?;
    short(&mut data)?;
    match kind {
        0x73 if flags & 0x88 == 0 && data.len() >= 6 => return Ok(Header::Main),
        0x7b => return Ok(Header::End),
        0x74 if flags & 0x8000 != 0 && flags & 0x414 == 0 => {}
        _ => return Err(Invalid),
    }
    let mut packed = u64::from(word(&mut data)?);
    let mut unpacked = u64::from(word(&mut data)?);
    take(&mut data, 1)?; // host OS
    let crc = Some(word(&mut data)?);
    take(&mut data, 5)?; // time, minimum version
    if take(&mut data, 1)? != b"0" {
        return Err(Invalid);
    }
    let len = short(&mut data)?;
    word(&mut data)?; // attributes
    if flags & 0x100 != 0 {
        packed |= u64::from(word(&mut data)?) << 32;
        unpacked |= u64::from(word(&mut data)?) << 32;
    }
    let raw = take(&mut data, usize::from(len))?;
    if flags & 0xe0 == 0xe0 {
        return Ok(Header::Skip(packed));
    }
    // The legacy Unicode extension embeds an additional encoded name. Do not
    // select a different name from the one used by other decoders.
    let name = filename(raw)?;
    Ok(Header::File(Member {
        name,
        packed,
        unpacked,
        crc,
        from_previous: flags & 1 != 0,
        continues: flags & 2 != 0,
    }))
}

fn rar5(mut data: &[u8]) -> Result<Header, NntpError> {
    if word(&mut data)? != crc32fast::hash(data) || vint(&mut data)? != data.len() as u64 {
        return Err(Invalid);
    }
    let kind = vint(&mut data)?;
    let flags = vint(&mut data)?;
    let extra_size = if flags & 1 != 0 { vint(&mut data)? } else { 0 };
    let packed = if flags & 2 != 0 { vint(&mut data)? } else { 0 };
    let rest = data
        .len()
        .checked_sub(usize::try_from(extra_size).map_err(|_| Invalid)?)
        .ok_or(Invalid)?;
    let mut body = take(&mut data, rest)?;
    match kind {
        1 if packed == 0 && vint(&mut body)? & 4 == 0 => return Ok(Header::Main),
        3 => return Ok(Header::Skip(packed)),
        5 => return Ok(Header::End),
        2 => {}
        _ => return Err(Invalid),
    }
    let file_flags = vint(&mut body)?;
    if file_flags & 1 != 0 {
        return Ok(Header::Skip(packed));
    }
    if file_flags & 8 != 0 {
        return Err(Invalid);
    }
    let unpacked = vint(&mut body)?;
    vint(&mut body)?; // attributes
    if file_flags & 2 != 0 {
        word(&mut body)?;
    }
    let crc = if file_flags & 4 != 0 {
        Some(word(&mut body)?)
    } else {
        None
    };
    let compression = vint(&mut body)?;
    if compression & 0x3c0 != 0 || compression & 0x3f > 1 {
        return Err(Invalid);
    }
    vint(&mut body)?; // host OS
    let len = usize::try_from(vint(&mut body)?).map_err(|_| Invalid)?;
    let name = filename(take(&mut body, len)?)?;
    if !body.is_empty() {
        return Err(Invalid);
    }
    while !data.is_empty() {
        let n = usize::try_from(vint(&mut data)?).map_err(|_| Invalid)?;
        let mut record = take(&mut data, n)?;
        // Permit only file hash, time, version and Unix owner records.
        // In particular, reject encryption and redirection extensions.
        if !matches!(vint(&mut record)?, 2 | 3 | 4 | 6) {
            return Err(Invalid);
        }
    }
    Ok(Header::File(Member {
        name,
        packed,
        unpacked,
        crc,
        from_previous: flags & 8 != 0,
        continues: flags & 16 != 0,
    }))
}

fn filename(bytes: &[u8]) -> Result<String, NntpError> {
    let name = std::str::from_utf8(bytes).map_err(|_| Invalid)?;
    if name.len() > 1024
        || name.chars().any(char::is_control)
        || name.contains(':')
        || name
            .split(['/', '\\'])
            .any(|s| matches!(s, "" | ".." | "."))
    {
        return Err(Invalid);
    }
    Ok(name.to_owned())
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Result<&'a [u8], NntpError> {
    let (head, tail) = data.split_at_checked(n).ok_or(Invalid)?;
    *data = tail;
    Ok(head)
}

fn short(data: &mut &[u8]) -> Result<u16, NntpError> {
    Ok(u16::from_le_bytes(
        take(data, 2)?.try_into().map_err(|_| Invalid)?,
    ))
}

fn word(data: &mut &[u8]) -> Result<u32, NntpError> {
    Ok(u32::from_le_bytes(
        take(data, 4)?.try_into().map_err(|_| Invalid)?,
    ))
}

fn vint(data: &mut &[u8]) -> Result<u64, NntpError> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let b = take(data, 1)?[0];
        if shift == 63 && b > 1 {
            return Err(Invalid);
        }
        value |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_headers_and_unbounded_varints_are_rejected() {
        for len in 0..7 {
            let short = &[0u8; 7][..len];
            for format in [Format::Rar4, Format::Rar5] {
                assert!(format.length(short).is_err());
                assert!(format.parse(short).is_err());
            }
        }
        assert!(vint(&mut &[255u8; 11][..]).is_err());
        assert!(vint(&mut &[128u8; 10][..]).is_err());
    }
}
