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
        episode_number: Some(2),
        ..Default::default()
    };
    let selected = doc
        .select_primary_video_file(Some(&ep))
        .expect("episode 2 selected");
    assert_eq!(selected.filename, "Series.S01E02.1080p.mkv");

    // Unmatched episode must return None instead of falling back to largest file.
    let missing_ep = EpisodeRef {
        season_number: Some(1),
        episode_number: Some(9),
        ..Default::default()
    };
    assert!(doc.select_primary_video_file(Some(&missing_ep)).is_none());

    // Different season must not match via bare `e01`.
    let wrong_season = EpisodeRef {
        season_number: Some(2),
        episode_number: Some(1),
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

#[test]
fn rejects_malformed_documents_and_unsafe_ids() {
    let input = r#"<nzb><file subject="a.mp4"><segments><segment bytes="12" number="1">one@test</segment></segments></file></nzb>"#;
    assert!(parse_nzb(input.as_bytes()).is_ok());
    for value in [
        input.replace("one@test", "&lt;one@test"),
        input.replace("one@test", "one&#13;&#10;QUIT"),
        input.replace("one@test", "&unknown;"),
        input.replace("</nzb>", ""),
        input.replace("<nzb>", "<outer><nzb>"),
        input.replace("number=\"1\"", "number=\"2\""),
        input.replace("bytes=\"12\"", "bytes=\"0\""),
        format!("{input}{input}"),
    ] {
        assert!(parse_nzb(value.as_bytes()).is_err());
    }
}

#[test]
fn episode_matching_uses_complete_numbers_and_rejects_samples() {
    let ep = EpisodeRef {
        episode_number: Some(1),
        season_number: Some(1),
        ..Default::default()
    };
    for name in [
        "Garden.S01E01.mkv",
        "Garden.1x01.mkv",
        "Garden.01.mp4",
        "Garden - 01.webm",
    ] {
        assert!(playable(name, Some(&ep)));
    }
    for name in [
        "Garden.S01E010.mkv",
        "Garden.11x01.mkv",
        "Sample.S01E01.mkv",
        "Garden.S02E01.01.mp4",
        "Garden.S01E01.mkv.par2",
    ] {
        assert!(!playable(name, Some(&ep)));
    }
}
