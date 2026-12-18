//! Pure-Rust NZB 1.1 XML parser and primary video file selector.

use std::collections::{HashMap, HashSet};

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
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
    /// Select the primary playable video file from this NZB document.
    ///
    /// Ignores parity/metadata sidecar files (`.par2`, `.nfo`, `.sfv`, `.txt`, subtitles, images)
    /// and deprioritizes sample clips when full video files are present. When `episode` is
    /// provided, prefers a video file whose name matches the requested episode number.
    pub fn select_primary_video_file(&self, episode: Option<&EpisodeRef>) -> Option<&NzbFile> {
        let non_empty: Vec<&NzbFile> = self
            .files
            .iter()
            .filter(|f| !f.segments.is_empty() && f.total_bytes > 0)
            .collect();
        if non_empty.is_empty() {
            return None;
        }

        let video_files: Vec<&NzbFile> = non_empty
            .iter()
            .copied()
            .filter(|f| is_video_filename(&f.filename))
            .collect();

        let non_sample_videos: Vec<&NzbFile> = video_files
            .iter()
            .copied()
            .filter(|f| !is_sample_filename(&f.filename))
            .collect();

        let preferred_pool = if !non_sample_videos.is_empty() {
            &non_sample_videos
        } else if !video_files.is_empty() {
            &video_files
        } else {
            return None;
        };

        if let Some(ep) = episode {
            return preferred_pool
                .iter()
                .copied()
                .filter(|f| filename_matches_episode(&f.filename, ep))
                .max_by_key(|f| f.total_bytes);
        }

        preferred_pool.iter().copied().max_by_key(|f| f.total_bytes)
    }

    /// Collect representative sample message IDs (first, middle, last) from the selected file
    /// up to `max_samples` entries for lightweight `STAT` availability probing.
    pub fn sample_message_ids(
        &self,
        episode: Option<&EpisodeRef>,
        max_samples: usize,
    ) -> Vec<String> {
        if max_samples == 0 {
            return Vec::new();
        }
        let Some(file) = self.select_primary_video_file(episode) else {
            return Vec::new();
        };
        sample_file_segments(file, max_samples)
    }
}

/// Pick up to `max_samples` representative message IDs (first, middle, last) from an [`NzbFile`].
pub fn sample_file_segments(file: &NzbFile, max_samples: usize) -> Vec<String> {
    if max_samples == 0 || file.segments.is_empty() {
        return Vec::new();
    }
    let len = file.segments.len();
    if len <= max_samples {
        return file.segments.iter().map(|s| s.message_id.clone()).collect();
    }

    let mut indices = Vec::with_capacity(max_samples);
    indices.push(0);
    if max_samples >= 3 {
        indices.push(len / 2);
    }
    if max_samples >= 2 {
        indices.push(len - 1);
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for idx in indices {
        if seen.insert(idx) {
            out.push(file.segments[idx].message_id.clone());
        }
    }
    out
}

/// Parse raw NZB XML bytes into a validated [`NzbDocument`].
pub fn parse_nzb(xml: &[u8]) -> Result<NzbDocument, NzbError> {
    if xml.is_empty() {
        return Err(NzbError::Structure("NZB payload is empty".into()));
    }

    let mut reader = Reader::from_reader(xml);
    reader.config_mut().trim_text(false);

    let mut saw_root_nzb = false;
    let mut meta: HashMap<String, String> = HashMap::new();
    let mut files: Vec<NzbFile> = Vec::new();

    let mut active_meta_key: Option<String> = None;
    let mut active_meta_val = String::new();

    let mut active_file: Option<PendingFile> = None;
    let mut in_group = false;
    let mut active_group = String::new();

    let mut active_segment: Option<PendingSegment> = None;
    let mut active_segment_id = String::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = local_tag_name(e);
                match name.as_str() {
                    "nzb" => {
                        saw_root_nzb = true;
                    }
                    "meta" if saw_root_nzb => {
                        let key = attr_value(e, "type")?.unwrap_or_default();
                        if !key.trim().is_empty() {
                            active_meta_key = Some(key.trim().to_owned());
                            active_meta_val.clear();
                        }
                    }
                    "file" if saw_root_nzb => {
                        let poster = attr_value(e, "poster")?.unwrap_or_default();
                        let subject = attr_value(e, "subject")?.unwrap_or_default();
                        if subject.trim().is_empty() {
                            return Err(NzbError::Structure(
                                "<file> element is missing a non-empty subject attribute".into(),
                            ));
                        }
                        let date = match attr_value(e, "date")? {
                            Some(raw) if !raw.trim().is_empty() => {
                                Some(raw.trim().parse::<u64>().map_err(|_| {
                                    NzbError::Structure(format!("invalid <file> date `{raw}`"))
                                })?)
                            }
                            _ => None,
                        };
                        active_file = Some(PendingFile {
                            poster,
                            date,
                            subject,
                            groups: Vec::new(),
                            segments: Vec::new(),
                        });
                    }
                    "group" if active_file.is_some() => {
                        in_group = true;
                        active_group.clear();
                    }
                    "segment" if active_file.is_some() => {
                        let bytes_raw = attr_value(e, "bytes")?.ok_or_else(|| {
                            NzbError::Segment("<segment> missing `bytes` attribute".into())
                        })?;
                        let number_raw = attr_value(e, "number")?.ok_or_else(|| {
                            NzbError::Segment("<segment> missing `number` attribute".into())
                        })?;
                        let bytes = bytes_raw.trim().parse::<u64>().map_err(|_| {
                            NzbError::Segment(format!("invalid segment bytes `{bytes_raw}`"))
                        })?;
                        let number = number_raw.trim().parse::<u32>().map_err(|_| {
                            NzbError::Segment(format!("invalid segment number `{number_raw}`"))
                        })?;
                        if number == 0 {
                            return Err(NzbError::Segment(
                                "segment number must be greater than zero".into(),
                            ));
                        }
                        if bytes == 0 {
                            return Err(NzbError::Segment(format!(
                                "segment {number} bytes must be greater than zero"
                            )));
                        }
                        active_segment = Some(PendingSegment { number, bytes });
                        active_segment_id.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                if local_tag_name(e) == "nzb" {
                    saw_root_nzb = true;
                }
            }
            Ok(Event::Text(ref e)) => {
                let text = e.xml10_content();
                if active_segment.is_some() {
                    active_segment_id.push_str(&text);
                } else if in_group {
                    active_group.push_str(&text);
                } else if active_meta_key.is_some() {
                    active_meta_val.push_str(&text);
                }
            }
            Ok(Event::GeneralRef(ref e)) => {
                let resolved = if let Some(ch) = e
                    .resolve_char_ref()
                    .map_err(|err| NzbError::Xml(err.to_string()))?
                {
                    ch.to_string()
                } else if let Some(entity) = resolve_xml_entity(e.as_ref()) {
                    entity.to_owned()
                } else {
                    format!("&{};", e.as_ref())
                };
                if active_segment.is_some() {
                    active_segment_id.push_str(&resolved);
                } else if in_group {
                    active_group.push_str(&resolved);
                } else if active_meta_key.is_some() {
                    active_meta_val.push_str(&resolved);
                }
            }
            Ok(Event::CData(ref e)) => {
                let text = e.xml10_content();
                if active_segment.is_some() {
                    active_segment_id.push_str(&text);
                } else if in_group {
                    active_group.push_str(&text);
                } else if active_meta_key.is_some() {
                    active_meta_val.push_str(&text);
                }
            }
            Ok(Event::End(ref e)) => {
                let raw_name = e.name();
                let name = local_end_name(raw_name.as_ref());
                match name {
                    "meta" => {
                        if let Some(key) = active_meta_key.take() {
                            meta.insert(key, active_meta_val.trim().to_owned());
                            active_meta_val.clear();
                        }
                    }
                    "group" => {
                        if in_group {
                            let group = active_group.trim();
                            if !group.is_empty()
                                && let Some(file) = active_file.as_mut()
                            {
                                file.groups.push(group.to_owned());
                            }
                            in_group = false;
                            active_group.clear();
                        }
                    }
                    "segment" => {
                        if let Some(seg) = active_segment.take() {
                            let msg_id = normalize_message_id(&active_segment_id)?;
                            active_segment_id.clear();
                            if let Some(file) = active_file.as_mut() {
                                file.segments.push(NzbSegment {
                                    number: seg.number,
                                    bytes: seg.bytes,
                                    message_id: msg_id,
                                });
                            }
                        }
                    }
                    "file" => {
                        if let Some(pending) = active_file.take() {
                            files.push(pending.finalize()?);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(NzbError::Xml(err.to_string())),
            _ => {}
        }
        buf.clear();
    }

    if !saw_root_nzb {
        return Err(NzbError::Structure("missing root <nzb> element".into()));
    }
    if files.is_empty() {
        return Err(NzbError::Structure(
            "NZB document contains no <file> entries".into(),
        ));
    }

    let mut total_bytes: u64 = 0;
    for file in &files {
        total_bytes = total_bytes
            .checked_add(file.total_bytes)
            .ok_or(NzbError::SizeOverflow)?;
    }

    Ok(NzbDocument {
        meta,
        files,
        total_bytes,
    })
}

struct PendingSegment {
    number: u32,
    bytes: u64,
}

struct PendingFile {
    poster: String,
    date: Option<u64>,
    subject: String,
    groups: Vec<String>,
    segments: Vec<NzbSegment>,
}

impl PendingFile {
    fn finalize(mut self) -> Result<NzbFile, NzbError> {
        if self.segments.is_empty() {
            return Err(NzbError::Segment(format!(
                "file `{}` contains no segments",
                self.subject
            )));
        }

        self.segments.sort_by_key(|s| s.number);

        let mut seen_numbers = HashSet::with_capacity(self.segments.len());
        let mut total_bytes: u64 = 0;
        for seg in &self.segments {
            if !seen_numbers.insert(seg.number) {
                return Err(NzbError::Segment(format!(
                    "duplicate segment number {} in file `{}`",
                    seg.number, self.subject
                )));
            }
            total_bytes = total_bytes
                .checked_add(seg.bytes)
                .ok_or(NzbError::SizeOverflow)?;
        }

        let filename = extract_filename_from_subject(&self.subject);

        Ok(NzbFile {
            poster: self.poster,
            date: self.date,
            subject: self.subject,
            filename,
            groups: self.groups,
            segments: self.segments,
            total_bytes,
        })
    }
}

fn local_tag_name(e: &BytesStart<'_>) -> String {
    local_end_name(e.name().as_ref()).to_owned()
}

fn local_end_name(raw: &str) -> &str {
    match raw.rsplit_once(':') {
        Some((_, local)) => local,
        None => raw,
    }
}

fn attr_value(e: &BytesStart<'_>, target: &str) -> Result<Option<String>, NzbError> {
    for attr_res in e.attributes() {
        let attr = attr_res.map_err(|err| NzbError::Xml(err.to_string()))?;
        if local_end_name(attr.key.as_ref()) == target {
            let val = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|err| NzbError::Xml(err.to_string()))?;
            return Ok(Some(val.into_owned()));
        }
    }
    Ok(None)
}

fn normalize_message_id(raw: &str) -> Result<String, NzbError> {
    let trimmed = raw.trim().strip_prefix('<').unwrap_or(raw.trim());
    let cleaned = trimmed.strip_suffix('>').unwrap_or(trimmed).trim();
    if cleaned.is_empty() {
        return Err(NzbError::Segment("segment message-id is empty".into()));
    }
    if cleaned
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b.is_ascii_whitespace())
    {
        return Err(NzbError::Segment(
            "segment message-id contains illegal whitespace or control characters".into(),
        ));
    }
    Ok(cleaned.to_owned())
}

/// Extract the quoted filename from a Usenet `subject` string, falling back to the trimmed subject.
pub fn extract_filename_from_subject(subject: &str) -> String {
    let mut quoted_candidates = Vec::new();
    let mut rest = subject;
    while let Some(start) = rest.find('"') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('"') else {
            break;
        };
        let inner = after_start[..end].trim();
        if !inner.is_empty() {
            quoted_candidates.push(inner);
        }
        rest = &after_start[end + 1..];
    }

    if let Some(with_ext) = quoted_candidates
        .iter()
        .copied()
        .find(|cand| cand.contains('.'))
    {
        return with_ext.to_owned();
    }
    if let Some(first) = quoted_candidates.first() {
        return (*first).to_owned();
    }
    subject.trim().to_owned()
}

fn extension_lower(filename: &str) -> Option<String> {
    let (_, ext) = filename.rsplit_once('.')?;
    let trimmed = ext.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn is_video_filename(filename: &str) -> bool {
    matches!(
        extension_lower(filename).as_deref(),
        Some("mkv" | "mp4" | "m4v" | "webm" | "ts" | "m2ts" | "mts" | "mov" | "avi" | "wmv")
    )
}

fn is_sample_filename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    lower.contains(".sample.")
        || lower.contains("-sample.")
        || lower.contains("_sample.")
        || lower.contains(" sample.")
        || lower.starts_with("sample.")
        || lower.starts_with("sample-")
        || lower.starts_with("sample_")
}

fn filename_matches_episode(filename: &str, episode: &EpisodeRef) -> bool {
    let lower = filename.to_ascii_lowercase();
    let ep = episode.episode_number;
    if let Some(season) = episode.season_number {
        let s_e = format!("s{season:02}e{ep:02}");
        if lower.contains(&s_e) {
            return true;
        }
        let s_x_e = format!("{season}x{ep:02}");
        if lower.contains(&s_x_e) {
            return true;
        }
        // Reject files explicitly tagged with a different season (e.g. S02E01 when requesting S01E01).
        if has_explicit_season_marker(&lower) {
            return false;
        }
    }
    let e_pad = format!("e{ep:02}");
    let dash_pad = format!("- {ep:02}");
    let dot_pad = format!(".{ep:02}.");
    lower.contains(&e_pad) || lower.contains(&dash_pad) || lower.contains(&dot_pad)
}

fn has_explicit_season_marker(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b's'
            && i + 4 < bytes.len()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3] == b'e'
            && bytes[i + 4].is_ascii_digit()
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_NZB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <head>
    <meta type="title">Example Release</meta>
  </head>
  <file poster="poster@example.invalid" date="1700000000" subject="[1/3] - &quot;Show.S01E01.1080p.HEVC.mkv&quot; yEnc (1/2)">
    <groups>
      <group>alt.binaries.example</group>
    </groups>
    <segments>
      <segment bytes="500000" number="2">part2@example.invalid</segment>
      <segment bytes="750000" number="1">part1@example.invalid</segment>
    </segments>
  </file>
  <file poster="poster@example.invalid" date="1700000000" subject="[2/3] - &quot;Show.S01E01.sample.mkv&quot; yEnc (1/1)">
    <groups>
      <group>alt.binaries.example</group>
    </groups>
    <segments>
      <segment bytes="100000" number="1">sample@example.invalid</segment>
    </segments>
  </file>
  <file poster="poster@example.invalid" date="1700000000" subject="[3/3] - &quot;Show.S01E01.par2&quot; yEnc (1/1)">
    <groups>
      <group>alt.binaries.example</group>
    </groups>
    <segments>
      <segment bytes="2000000" number="1">par2@example.invalid</segment>
    </segments>
  </file>
</nzb>"#;

    #[test]
    fn parses_nzb_sorts_segments_and_selects_primary_video() {
        let doc = parse_nzb(SAMPLE_NZB.as_bytes()).expect("valid NZB");
        assert_eq!(
            doc.meta.get("title").map(String::as_str),
            Some("Example Release")
        );
        assert_eq!(doc.files.len(), 3);
        assert_eq!(doc.total_bytes, 3_350_000);

        let primary = doc
            .select_primary_video_file(None)
            .expect("primary video file");
        assert_eq!(primary.filename, "Show.S01E01.1080p.HEVC.mkv");
        assert_eq!(primary.total_bytes, 1_250_000);
        assert_eq!(primary.segments.len(), 2);
        assert_eq!(primary.segments[0].number, 1);
        assert_eq!(primary.segments[0].message_id, "part1@example.invalid");
        assert_eq!(primary.segments[1].number, 2);
        assert_eq!(primary.segments[1].message_id, "part2@example.invalid");
    }

    #[test]
    fn rejects_invalid_or_empty_nzb_documents() {
        assert!(parse_nzb(b"").is_err());
        assert!(parse_nzb(b"<notnzb/>").is_err());
        assert!(parse_nzb(b"<nzb></nzb>").is_err());
        assert!(
            parse_nzb(
                br#"<nzb><file subject="a.mkv"><segments><segment bytes="10" number="1">id1@a</segment><segment bytes="10" number="1">id2@a</segment></segments></file></nzb>"#
            )
            .is_err()
        );
    }

    #[test]
    fn selects_matching_episode_in_season_pack() {
        let xml = br#"<nzb>
          <file subject="&quot;Series.S01E01.1080p.mkv&quot;"><segments><segment bytes="1000" number="1">e1@example.invalid</segment></segments></file>
          <file subject="&quot;Series.S01E02.1080p.mkv&quot;"><segments><segment bytes="900" number="1">e2@example.invalid</segment></segments></file>
        </nzb>"#;
        let doc = parse_nzb(xml).expect("valid pack");
        let ep = EpisodeRef {
            season_number: Some(1),
            episode_number: 2,
            ..Default::default()
        };
        let selected = doc
            .select_primary_video_file(Some(&ep))
            .expect("episode 2 selected");
        assert_eq!(selected.filename, "Series.S01E02.1080p.mkv");

        // Unmatched episode must return None instead of falling back to largest file.
        let missing_ep = EpisodeRef {
            season_number: Some(1),
            episode_number: 9,
            ..Default::default()
        };
        assert!(doc.select_primary_video_file(Some(&missing_ep)).is_none());

        // Different season must not match via bare `e01`.
        let wrong_season = EpisodeRef {
            season_number: Some(2),
            episode_number: 1,
            ..Default::default()
        };
        assert!(doc.select_primary_video_file(Some(&wrong_season)).is_none());
    }

    #[test]
    fn rejects_par2_only_nzb_without_video_files() {
        let xml = br#"<nzb>
          <file subject="&quot;Release.vol00+10.par2&quot;"><segments><segment bytes="50000" number="1">p1@example.invalid</segment></segments></file>
        </nzb>"#;
        let doc = parse_nzb(xml).expect("valid par2-only NZB");
        assert!(doc.select_primary_video_file(None).is_none());
    }
}
