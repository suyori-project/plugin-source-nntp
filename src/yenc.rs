//! Strict, per-article yEnc decoding. All offsets here are decoded, zero-based,
//! half-open byte ranges. NZB byte counts describe encoded articles.

use crate::NntpError::{self, InvalidArticle};
use bytes::Bytes;

pub(crate) const MAX_PART: u64 = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Part {
    pub(crate) name: String,
    pub(crate) total: u64,
    pub(crate) start: u64,
    pub(crate) data: Bytes,
    pub(crate) file_crc: Option<u32>,
}

impl Part {
    pub(crate) fn end(&self) -> u64 {
        self.start + self.data.len() as u64
    }
}

pub(crate) fn decode(wire: &[u8], index: usize, count: usize) -> Result<Part, NntpError> {
    let mut lines = wire.split_inclusive(|b| *b == b'\n');
    let first = lines
        .find(|line| line.starts_with(b"=ybegin "))
        .ok_or(InvalidArticle)?;
    let begin = fields(first, "=ybegin ")?;
    let (info, name) = begin.split_once(" name=").ok_or(InvalidArticle)?;
    if name.is_empty() || name.len() > 1024 || name.chars().any(char::is_control) {
        return Err(InvalidArticle);
    }
    let line_size = number(info, "line")?;
    let total = number(info, "size")?;
    if !(1..=2048).contains(&line_size)
        || index >= count
        || total < count as u64
        || total > count as u64 * MAX_PART
    {
        return Err(InvalidArticle);
    }
    let multipart = value(info, "part")?.is_some();
    let (start, end) = if multipart {
        check_part(info, index, count)?;
        let bounds = fields(lines.next().ok_or(InvalidArticle)?, "=ypart ")?;
        (
            number(bounds, "begin")?
                .checked_sub(1)
                .ok_or(InvalidArticle)?,
            number(bounds, "end")?,
        )
    } else {
        if count != 1 || value(info, "total")?.is_some_and(|v| v != "1") {
            return Err(InvalidArticle);
        }
        (0, total)
    };
    if end <= start
        || end > total
        || end - start > MAX_PART
        || (index == 0) != (start == 0)
        || (index + 1 == count) != (end == total)
    {
        return Err(InvalidArticle);
    }
    let length = (end - start) as usize;
    let mut data = Vec::with_capacity(length);
    for line in lines.by_ref() {
        if line.starts_with(b"=yend ") {
            let footer = fields(line, "=yend ")?;
            if data.len() != length
                || number(footer, "size")? != length as u64
                || lines.any(|l| l.iter().any(|c| !c.is_ascii_whitespace()))
            {
                return Err(InvalidArticle);
            }
            if multipart {
                check_part(footer, index, count)?;
            } else if value(footer, "part")?.is_some() {
                return Err(InvalidArticle);
            }
            let file_crc = crc(footer, "crc32")?;
            let expected = if multipart {
                crc(footer, "pcrc32")?
            } else {
                file_crc
            };
            let computed = crc32fast::hash(&data);
            if expected != Some(computed) || count == 1 && file_crc.is_some_and(|v| v != computed) {
                return Err(InvalidArticle);
            }
            return Ok(Part {
                name: name.into(),
                total,
                start,
                data: data.into(),
                file_crc,
            });
        }
        let raw = line.strip_suffix(b"\r\n").ok_or(InvalidArticle)?;
        // Escaped bytes can extend a line by one character at the wrap boundary.
        if raw.is_empty() || raw.len() as u64 > line_size + 1 {
            return Err(InvalidArticle);
        }
        let mut encoded = raw.iter().copied();
        while let Some(b) = encoded.next() {
            if data.len() == length || matches!(b, 0 | b'\r' | b'\n') {
                return Err(InvalidArticle);
            }
            let shifted = if b == b'=' {
                encoded.next().ok_or(InvalidArticle)?.wrapping_sub(64)
            } else {
                b
            };
            data.push(shifted.wrapping_sub(42));
        }
    }
    Err(InvalidArticle)
}

fn fields<'a>(line: &'a [u8], prefix: &str) -> Result<&'a str, NntpError> {
    let text = std::str::from_utf8(line).map_err(|_| InvalidArticle)?;
    text.strip_prefix(prefix)
        .and_then(|s| s.strip_suffix("\r\n"))
        .ok_or(InvalidArticle)
}

fn value<'a>(fields: &'a str, name: &str) -> Result<Option<&'a str>, NntpError> {
    let mut matches = fields
        .split_ascii_whitespace()
        .filter_map(|f| f.split_once('='))
        .filter(|(key, _)| *key == name);
    let field = matches.next().map(|(_, v)| v);
    if matches.next().is_some() {
        return Err(InvalidArticle);
    }
    Ok(field)
}

fn number(fields: &str, key: &str) -> Result<u64, NntpError> {
    value(fields, key)?
        .ok_or(InvalidArticle)?
        .parse()
        .map_err(|_| InvalidArticle)
}

fn check_part(fields: &str, index: usize, count: usize) -> Result<(), NntpError> {
    if number(fields, "part")? != index as u64 + 1
        || value(fields, "total")?.is_some_and(|s| s.parse::<usize>().ok() != Some(count))
    {
        return Err(InvalidArticle);
    }
    Ok(())
}

fn crc(fields: &str, name: &str) -> Result<Option<u32>, NntpError> {
    value(fields, name)?
        .map(|s| {
            if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(InvalidArticle);
            }
            u32::from_str_radix(s, 16).map_err(|_| InvalidArticle)
        })
        .transpose()
}

#[cfg(test)]
mod tests;
