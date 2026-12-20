//! A stored RAR member is a sequence of byte windows, one per volume.
//! Discover the windows from actual headers, then seek without unpacking to disk.

mod header;

use self::header::{Format, Header, Member};
use crate::NntpError::{self, InvalidArticle as Invalid};
use crate::media::{Chunk, Media, Piece, Volume};
use crate::nzb::{NzbDocument, NzbFile, playable};
use crate::upstream::Reader;
use suyori_contracts::suyori::common::v1::EpisodeRef;

const MAX_VOLUMES: usize = 64;

pub(crate) fn volumes(doc: &NzbDocument) -> Result<Vec<&NzbFile>, NntpError> {
    let mut result = Vec::new();
    let mut group = None;
    for file in &doc.files {
        let lower = file.filename.to_ascii_lowercase();
        let Some((stem, ext)) = lower.rsplit_once('.') else {
            continue;
        };
        let (name, modern, index) = if ext == "rar" {
            match stem.rsplit_once(".part") {
                Some((name, digits)) if digits.bytes().all(|b| b.is_ascii_digit()) => {
                    (name, true, digits.parse::<usize>().map_err(|_| Invalid)?)
                }
                _ => (stem, false, 1),
            }
        } else if let Some(digits) = ext
            .strip_prefix('r')
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()))
        {
            (
                stem,
                false,
                digits.parse::<usize>().map_err(|_| Invalid)? + 2,
            )
        } else {
            continue;
        };
        let key = (name.to_owned(), modern);
        if group.get_or_insert(key.clone()) != &key || result.len() == MAX_VOLUMES {
            return Err(Invalid);
        }
        result.push((index, file));
    }
    result.sort_unstable_by_key(|(index, _)| *index);
    if result.is_empty() || result.iter().enumerate().any(|(i, (n, _))| *n != i + 1) {
        return Err(Invalid);
    }
    Ok(result.into_iter().map(|(_, f)| f).collect())
}

pub(crate) async fn open(
    reader: &mut Reader,
    files: &[&NzbFile],
    episode: Option<&EpisodeRef>,
) -> Result<Media, NntpError> {
    let mut pieces = Vec::new();
    let mut size = 0u64;
    let mut identity = None;
    let mut name = String::new();
    let mut crc = None;
    for (i, file) in files.iter().enumerate() {
        let (volume, first) = Volume::open(file, reader).await?;
        let mut input = Input {
            volume: &volume,
            reader,
            chunk: first,
            remaining: 32,
        };
        let (format, start, member) = input.member(episode).await?;
        let end = start
            .checked_add(member.packed)
            .filter(|n| *n <= volume.size)
            .ok_or(Invalid)?;
        let key = (format, member.unpacked);
        if identity.get_or_insert(key) != &key
            || member.packed == 0
            || member.from_previous != (i != 0)
            || member.continues != (i + 1 < files.len())
            || i > 0 && name != member.name
        {
            return Err(Invalid);
        }
        size = size.checked_add(member.packed).ok_or(Invalid)?;
        if size > member.unpacked || !member.continues && size != member.unpacked {
            return Err(Invalid);
        }
        name = member.name;
        crc = member.crc;
        pieces.push(Piece {
            volume,
            data: start..end,
        });
    }
    if pieces.is_empty() {
        return Err(Invalid);
    }
    Ok(Media {
        name,
        size,
        pieces,
        crc,
    })
}

struct Input<'a> {
    volume: &'a Volume,
    reader: &'a mut Reader,
    chunk: Chunk,
    remaining: usize,
}

impl Input<'_> {
    async fn member(
        &mut self,
        episode: Option<&EpisodeRef>,
    ) -> Result<(Format, u64, Member), NntpError> {
        let (format, mut pos) = Format::signature(&self.bytes(0, 8).await?)?;
        for i in 0..32 {
            let mut header = self.bytes(pos, 7).await?;
            let length = format.length(&header)?;
            header.extend(self.bytes(pos + 7, length - 7).await?);
            pos += length as u64;
            let skipped = match format.parse(&header)? {
                Header::Main if i == 0 => continue,
                Header::File(member) if i > 0 => {
                    if playable(&member.name, episode) {
                        return Ok((format, pos, member));
                    }
                    member.packed
                }
                Header::Skip(bytes) if i > 0 => bytes,
                _ => return Err(Invalid),
            };
            pos = pos
                .checked_add(skipped)
                .filter(|n| *n < self.volume.size)
                .ok_or(Invalid)?;
        }
        Err(Invalid)
    }

    async fn bytes(&mut self, mut pos: u64, n: usize) -> Result<Vec<u8>, NntpError> {
        let mut bytes = Vec::with_capacity(n);
        while bytes.len() < n {
            if pos >= self.volume.size {
                return Err(Invalid);
            }
            let chunk = &self.chunk;
            if !(chunk.part.start..chunk.part.end()).contains(&pos) {
                self.remaining = self.remaining.checked_sub(1).ok_or(Invalid)?;
                let next = (pos == chunk.part.end()).then_some(chunk.index + 1);
                self.chunk = self.volume.at(self.reader, pos, next).await?;
            }
            let part = &self.chunk.part;
            let start = (pos - part.start) as usize;
            let count = (part.data.len() - start).min(n - bytes.len());
            bytes.extend_from_slice(&part.data[start..start + count]);
            pos += count as u64;
        }
        Ok(bytes)
    }
}
