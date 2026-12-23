//! Pure-Rust NZB 1.1 XML parser and primary video file selector.

use std::collections::HashMap;

mod parser;
pub use parser::parse_nzb;
use suyori_contracts::suyori::common::v1::EpisodeRef;
use thiserror::Error;

/// Errors returned while parsing an NZB XML payload.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum NzbError {
    /// XML syntax or decoding error.
    #[error("invalid NZB XML: {0}")]
    Xml(String),

    /// Missing or invalid root `<nzb>` structure or empty file list.
    #[error("invalid NZB structure: {0}")]
    Structure(String),

    /// Missing or invalid attribute or segment payload.
    #[error("invalid NZB segment: {0}")]
    Segment(String),

    /// Arithmetic overflow computing total byte sizes.
    #[error("NZB byte size overflow")]
    SizeOverflow,
}

/// Parsed NZB document containing header metadata and ordered files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbDocument {
    /// Optional `<head><meta type="...">` entries.
    pub meta: HashMap<String, String>,
    /// Files listed in the NZB document.
    pub files: Vec<NzbFile>,
    /// Total summed size in bytes across all files.
    pub total_bytes: u64,
}

/// A single `<file>` entry inside an NZB document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbFile {
    /// Usenet poster header.
    pub poster: String,
    /// Optional Unix timestamp from the `date` attribute.
    pub date: Option<u64>,
    /// Raw Usenet `subject` attribute.
    pub subject: String,
    /// Extracted filename from `subject` (quoted filename if present, else trimmed subject).
    pub filename: String,
    /// Newsgroups listed under `<groups>`.
    pub groups: Vec<String>,
    /// Ordered article segments sorted ascending by `number`.
    pub segments: Vec<NzbSegment>,
    /// Total summed size in bytes across this file's segments.
    pub total_bytes: u64,
}

/// A single `<segment>` article reference inside an [`NzbFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NzbSegment {
    /// 1-based segment sequence number.
    pub number: u32,
    /// Encoded segment size in bytes as reported by the NZB.
    pub bytes: u64,
    /// Usenet article `Message-ID` (without surrounding `< >` angle brackets).
    pub message_id: String,
}

impl NzbDocument {
    /// Select a video belonging to the requested episode. Never use a sample or sidecar.
    pub fn select_primary_video_file(&self, episode: Option<&EpisodeRef>) -> Option<&NzbFile> {
        self.files
            .iter()
            .filter(|file| playable(&file.filename, episode))
            .max_by_key(|file| file.total_bytes)
    }

    /// Pick representative message IDs for availability checks.
    pub fn sample_message_ids(&self, episode: Option<&EpisodeRef>, max: usize) -> Vec<String> {
        self.select_primary_video_file(episode)
            .map(|file| sample_file_segments(file, max))
            .unwrap_or_default()
    }
}

/// Sample the first, middle and last article, up to the requested limit.
pub fn sample_file_segments(file: &NzbFile, max: usize) -> Vec<String> {
    let len = file.segments.len();
    let count = max.min(3).min(len);
    (0..count)
        .map(|i| {
            file.segments[i * (len - 1) / (count - 1).max(1)]
                .message_id
                .clone()
        })
        .collect()
}

/// Extract the quoted filename or a bare filename before the yEnc posting suffix.
pub fn extract_filename_from_subject(subject: &str) -> String {
    let bare = subject
        .split_once(" yEnc")
        .map_or(subject, |(name, _)| name);
    bare.split('"')
        .skip(1)
        .step_by(2)
        .find(|name| name.contains('.'))
        .unwrap_or(bare)
        .trim()
        .to_owned()
}

pub(crate) fn playable(name: &str, episode: Option<&EpisodeRef>) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    if !matches!(
        ext,
        "mkv" | "mp4" | "m4v" | "webm" | "ts" | "m2ts" | "mts" | "mov" | "avi" | "wmv"
    ) || stem
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|p| p == "sample")
    {
        return false;
    }
    episode.is_none_or(|episode| matches_episode(stem, episode))
}

fn matches_episode(stem: &str, episode: &EpisodeRef) -> bool {
    let mut bare_match = false;
    for token in stem
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
    {
        let explicit = token
            .strip_prefix('s')
            .and_then(|s| s.split_once('e'))
            .or_else(|| token.split_once('x'));
        if let Some((season, ep)) = explicit
            && let Ok(s) = season.parse::<u32>()
            && let Ok(n) = ep.parse::<u32>()
        {
            return episode.season_number.is_none_or(|requested| s == requested)
                && episode.episode_number == Some(n);
        }
        if let Some(number) = token.strip_prefix('e').and_then(|s| s.parse::<u32>().ok()) {
            return episode.episode_number == Some(number);
        }
        if let Ok(n) = token.parse::<u32>() {
            bare_match |= episode.episode_number == Some(n) || episode.absolute_number == Some(n);
        }
    }
    bare_match
}

#[cfg(test)]
mod tests;
