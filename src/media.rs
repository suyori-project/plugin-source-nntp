//! Translate a media byte offset into one decoded article in a video or stored RAR volume.

use crate::NntpError::{self, InvalidArticle};
use crate::archive;
use crate::nzb::{self, NzbDocument, NzbFile};
use crate::upstream::Reader;
use crate::yenc::Part;
use bytes::Bytes;
use std::ops::Range;
use suyori_contracts::suyori::common::v1::EpisodeRef;

pub(crate) struct Volume {
    ids: Vec<String>,
    name: String,
    pub(crate) size: u64,
    stride: u64,
}

pub(crate) struct Piece {
    pub(crate) volume: Volume,
    pub(crate) data: Range<u64>,
}

pub(crate) struct Media {
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) pieces: Vec<Piece>,
    pub(crate) crc: Option<u32>,
}

pub(crate) struct Chunk {
    pub(crate) index: usize,
    pub(crate) part: Part,
}

impl Volume {
    pub(crate) async fn open(
        file: &NzbFile,
        reader: &mut Reader,
    ) -> Result<(Self, Chunk), NntpError> {
        let ids = file
            .segments
            .iter()
            .map(|s| s.message_id.clone())
            .collect::<Vec<_>>();
        let first = reader.fetch(&ids, 0).await?;
        if !first.name.eq_ignore_ascii_case(&file.filename) {
            return Err(InvalidArticle);
        }
        let volume = Self {
            ids,
            name: first.name.clone(),
            size: first.total,
            stride: first.end(),
        };
        Ok((
            volume,
            Chunk {
                index: 0,
                part: first,
            },
        ))
    }

    pub(crate) async fn at(
        &self,
        reader: &mut Reader,
        offset: u64,
        next: Option<usize>,
    ) -> Result<Chunk, NntpError> {
        // Most posts have a fixed stride. A shorter intermediate part must not
        // shift a seek, so use ypart bounds and binary search on a cache miss.
        let mut lo = 0;
        let mut hi = self.ids.len();
        let mut index = next.unwrap_or_else(|| (offset / self.stride).min(hi as u64 - 1) as usize);
        while lo < hi {
            let part = reader.fetch(&self.ids, index).await?;
            if part.total != self.size
                || part.name != self.name
                || next.is_some() && part.start != offset
            {
                return Err(InvalidArticle);
            }
            if offset < part.start {
                hi = index;
            } else if offset >= part.end() {
                lo = index + 1;
            } else {
                return Ok(Chunk { index, part });
            }
            index = lo + (hi - lo) / 2;
        }
        Err(InvalidArticle)
    }
}

pub(crate) fn select<'a>(
    doc: &'a NzbDocument,
    episode: Option<&EpisodeRef>,
) -> Result<Vec<&'a NzbFile>, NntpError> {
    if let Some(video) = doc.select_primary_video_file(episode) {
        return Ok(vec![video]);
    }
    archive::volumes(doc)
}

impl Media {
    pub(crate) fn index_bytes(&self) -> usize {
        self.pieces
            .iter()
            .map(|piece| {
                let ids = &piece.volume.ids;
                ids.len() * size_of::<String>() + ids.iter().map(String::len).sum::<usize>()
            })
            .sum()
    }

    pub(crate) async fn open(
        reader: &mut Reader,
        doc: &NzbDocument,
        episode: Option<&EpisodeRef>,
        samples: usize,
    ) -> Result<Self, NntpError> {
        let files = select(doc, episode)?;
        let primary = files.first().ok_or(InvalidArticle)?;
        if !reader
            .probe(&nzb::sample_file_segments(primary, samples))
            .await?
        {
            return Err(NntpError::Missing);
        }
        if nzb::playable(&primary.filename, episode) {
            let (volume, _) = Volume::open(primary, reader).await?;
            let size = volume.size;
            Ok(Self {
                name: primary.filename.clone(),
                size,
                crc: None,
                pieces: vec![Piece {
                    volume,
                    data: 0..size,
                }],
            })
        } else {
            archive::open(reader, &files, episode).await
        }
    }
}

/// Cursor state lives only as long as one response, so independent seeks never interfere.
pub(crate) struct Cursor {
    pub(crate) range: Range<u64>,
    piece: usize,
    base: u64,
    next: Option<usize>,
    hash: Option<crc32fast::Hasher>,
}

impl Cursor {
    pub(crate) fn new(range: Range<u64>) -> Self {
        Self {
            hash: (range.start == 0).then(crc32fast::Hasher::new),
            range,
            piece: 0,
            base: 0,
            next: None,
        }
    }

    pub(crate) async fn read(
        &mut self,
        media: &Media,
        reader: &mut Reader,
    ) -> Result<Bytes, NntpError> {
        for piece in &media.pieces[self.piece..] {
            let length = piece.data.end - piece.data.start;
            if self.range.start >= self.base + length {
                self.base += length;
                self.piece += 1;
                self.next = None;
                continue;
            }
            let offset = piece.data.start + (self.range.start - self.base);
            let chunk = piece.volume.at(reader, offset, self.next).await?;
            let part = chunk.part;
            let start = (offset - part.start) as usize;
            let count =
                (part.end().min(piece.data.end) - offset).min(self.range.end - self.range.start);
            if count == 0 {
                return Err(InvalidArticle);
            }
            let bytes = part.data.slice(start..start + count as usize);
            if let Some(hash) = &mut self.hash {
                hash.update(&bytes);
                let expected = if piece.data.start == 0 {
                    part.file_crc
                } else {
                    media.crc
                };
                if self.range.start + count == media.size
                    && expected.is_some_and(|crc| crc != hash.clone().finalize())
                {
                    return Err(InvalidArticle);
                }
            }
            self.next = Some(chunk.index + 1);
            self.range.start += count;
            return Ok(bytes);
        }
        Err(InvalidArticle)
    }
}
