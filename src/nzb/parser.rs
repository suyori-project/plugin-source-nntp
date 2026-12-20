//! Parse a bounded NZB document. Never fetch DTDs or external entities.

use super::{NzbDocument, NzbError, NzbFile, NzbSegment, extract_filename_from_subject};
use crate::nntp::normalize_id;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use std::collections::HashMap;

const MAX_INPUT: usize = 16 * 1024 * 1024;
const MAX_SEGMENTS: usize = 100_000;

/// Parse NZB 1.1 XML into a bounded, ordered list of message IDs.
pub fn parse_nzb(xml: &[u8]) -> Result<NzbDocument, NzbError> {
    if xml.is_empty() || xml.len() > MAX_INPUT {
        return Err(invalid());
    }
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut document = NzbDocument {
        meta: HashMap::new(),
        files: Vec::new(),
        total_bytes: 0,
    };
    let mut stack: Vec<String> = Vec::new();
    let mut file = None::<NzbFile>;
    let mut segment = None;
    let mut meta_key = String::new();
    let mut text = String::new();
    let mut root = false;
    let mut count = 0;

    loop {
        match reader
            .read_event()
            .map_err(|_| NzbError::Xml("invalid syntax".into()))?
        {
            Event::Start(tag) => {
                let parent = stack.last().map(String::as_str);
                let name = tag.name();
                let field = local(name.as_ref());
                match (parent, field) {
                    (None, "nzb") if !root => root = true,
                    (Some("nzb"), "head") | (Some("file"), "groups" | "segments") => {}
                    (Some("head"), "meta") if document.meta.len() < 128 => {
                        meta_key = required(&tag, "type")?;
                    }
                    (Some("nzb"), "file") if document.files.len() < 1024 => {
                        let subject = required(&tag, "subject")?;
                        file = Some(NzbFile {
                            poster: attr(&tag, "poster")?.unwrap_or_default(),
                            date: attr(&tag, "date")?
                                .map(|v| v.parse().map_err(|_| invalid()))
                                .transpose()?,
                            filename: extract_filename_from_subject(&subject),
                            subject,
                            groups: Vec::new(),
                            segments: Vec::new(),
                            total_bytes: 0,
                        });
                    }
                    (Some("groups"), "group") => {}
                    (Some("segments"), "segment") if count < MAX_SEGMENTS => {
                        let number = required(&tag, "number")?
                            .parse::<u32>()
                            .map_err(|_| invalid())?;
                        let bytes = required(&tag, "bytes")?
                            .parse::<u64>()
                            .map_err(|_| invalid())?;
                        if number == 0 || bytes == 0 {
                            return Err(invalid());
                        }
                        segment = Some((number, bytes));
                        count += 1;
                    }
                    _ => return Err(invalid()),
                }
                if !text.trim().is_empty() {
                    return Err(invalid());
                }
                text.clear();
                stack.push(field.to_owned());
            }
            Event::Text(value) => text.push_str(&value.xml10_content()),
            Event::CData(value) => text.push_str(&value.xml10_content()),
            Event::GeneralRef(entity) => {
                if let Some(ch) = entity.resolve_char_ref().map_err(|_| invalid())? {
                    text.push(ch);
                } else {
                    text.push_str(resolve_xml_entity(entity.as_ref()).ok_or_else(invalid)?);
                }
            }
            Event::End(_) => {
                let value = text.trim();
                match stack.pop().ok_or_else(invalid)?.as_str() {
                    "meta" => {
                        document
                            .meta
                            .insert(std::mem::take(&mut meta_key), value.to_owned());
                    }
                    "group" => {
                        let f = file.as_mut().ok_or_else(invalid)?;
                        if f.groups.len() == 128 || value.is_empty() {
                            return Err(invalid());
                        }
                        f.groups.push(value.to_owned());
                    }
                    "segment" => {
                        let (number, bytes) = segment.take().ok_or_else(invalid)?;
                        let message_id = normalize_id(value)
                            .map_err(|_| NzbError::Segment("invalid message ID".into()))?;
                        let f = file.as_mut().ok_or_else(invalid)?;
                        f.segments.push(NzbSegment {
                            number,
                            bytes,
                            message_id: message_id.to_owned(),
                        });
                        f.total_bytes = f
                            .total_bytes
                            .checked_add(bytes)
                            .ok_or(NzbError::SizeOverflow)?;
                    }
                    "file" => {
                        let mut f = file.take().ok_or_else(invalid)?;
                        f.segments.sort_unstable_by_key(|seg| seg.number);
                        if f.segments.is_empty()
                            || f.segments
                                .iter()
                                .enumerate()
                                .any(|(i, segment)| segment.number as usize != i + 1)
                        {
                            return Err(NzbError::Segment(
                                "missing or duplicate segment number".into(),
                            ));
                        }
                        document.total_bytes = document
                            .total_bytes
                            .checked_add(f.total_bytes)
                            .ok_or(NzbError::SizeOverflow)?;
                        document.files.push(f);
                    }
                    _ if !value.is_empty() => return Err(invalid()),
                    _ => {}
                }
                text.clear();
            }
            Event::Eof => break,
            Event::Comment(_) => {}
            Event::DocType(_) | Event::Decl(_) if !root => {}
            _ => return Err(invalid()),
        }
        if text.len() > 16 * 1024 {
            return Err(invalid());
        }
    }
    if !stack.is_empty() || !text.trim().is_empty() || document.files.is_empty() {
        return Err(invalid());
    }
    Ok(document)
}

fn invalid() -> NzbError {
    NzbError::Structure("invalid NZB or exceeded document limits".into())
}

fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn required(tag: &BytesStart<'_>, key: &str) -> Result<String, NzbError> {
    attr(tag, key)?
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(invalid)
}

fn attr(tag: &BytesStart<'_>, key: &str) -> Result<Option<String>, NzbError> {
    let mut result = None;
    for attr in tag.attributes() {
        let attr = attr.map_err(|_| invalid())?;
        if local(attr.key.as_ref()) == key {
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|_| invalid())?;
            if result.is_some() || value.len() > 4096 {
                return Err(invalid());
            }
            result = Some(value.into_owned());
        }
    }
    Ok(result)
}
