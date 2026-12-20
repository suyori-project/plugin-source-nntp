//! Normalized playback hints. Keep raw article names and posting metadata server-side.

use crate::{media::Media, session::Ticket};
use suyori_contracts::buffa_types::google::protobuf::Timestamp;
use suyori_contracts::suyori::common::v1::{DeliveryMode, HdrProfile};
use suyori_contracts::suyori::plugin::v1::{MediaStreamDescriptor, ReleaseCandidate};

pub(super) fn describe(media: &Media, candidate: &ReleaseCandidate) -> MediaStreamDescriptor {
    let ext = media
        .name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let container = match ext.as_str() {
        "m4v" => "mp4",
        "ts" | "mts" | "m2ts" => "mpegts",
        other => other,
    };
    let text = format!("{} {}", media.name, candidate.title)
        .to_ascii_lowercase()
        .replace("h.26", "h26");
    let words: Vec<_> = text.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    let has = |s| words.contains(&s);
    let codec = |key: &str, candidates: &[(&str, &str)]| {
        let explicit = candidate
            .attributes
            .get(key)
            .map(|s| s.to_ascii_lowercase());
        candidates
            .iter()
            .find(|(label, _)| explicit.as_deref() == Some(*label))
            .or_else(|| candidates.iter().find(|(label, _)| words.contains(label)))
            .map(|(_, name)| name.to_string())
            .unwrap_or_default()
    };
    let video = codec(
        "video_codec",
        &[
            ("av1", "av1"),
            ("h265", "hevc"),
            ("x265", "hevc"),
            ("hevc", "hevc"),
            ("h264", "h264"),
            ("x264", "h264"),
            ("avc", "h264"),
            ("vp9", "vp9"),
        ],
    );
    let audio = codec(
        "audio_codec",
        &[
            ("truehd", "truehd"),
            ("dts", "dts"),
            ("eac3", "eac3"),
            ("ac3", "ac3"),
            ("flac", "flac"),
            ("opus", "opus"),
            ("aac", "aac"),
            ("mp3", "mp3"),
        ],
    );
    let hdr = if has("dv") || has("dovi") || text.contains("dolby vision") {
        HdrProfile::HDR_PROFILE_DOLBY_VISION
    } else if text.contains("hdr10+") || has("hdr10plus") {
        HdrProfile::HDR_PROFILE_HDR10_PLUS
    } else if has("hdr10") || has("hdr") {
        HdrProfile::HDR_PROFILE_HDR10
    } else if has("hlg") {
        HdrProfile::HDR_PROFILE_HLG
    } else if has("sdr") {
        HdrProfile::HDR_PROFILE_SDR
    } else {
        HdrProfile::HDR_PROFILE_UNSPECIFIED
    };
    let height = [4320, 2160, 1440, 1080, 720, 576, 480, 360]
        .into_iter()
        .find(|h| words.contains(&format!("{h}p").as_str()))
        .unwrap_or(0);
    MediaStreamDescriptor {
        delivery_mode: DeliveryMode::DELIVERY_MODE_DIRECT_STREAM.into(),
        container: container.into(),
        video_codec: video,
        audio_codec: audio,
        hdr_profile: hdr.into(),
        height,
        size_bytes: media.size,
        supports_byte_range: true,
        ..Default::default()
    }
}

pub(super) fn complete(stream: &mut MediaStreamDescriptor, ticket: Ticket) {
    stream.stream_url = ticket.url;
    stream.session_id = ticket.id;
    stream.expires_at = Some(Timestamp {
        seconds: ticket.expires,
        nanos: 0,
        ..Default::default()
    })
    .into();
}
