//! Integration tests for `suyori-plugin-source-nntp` including a mock TCP NNTP server.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use http::Uri;
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::connectrpc::client::{ClientConfig, ServiceTransport};
use suyori_contracts::connectrpc::{ConnectRpcService, ErrorCode, Protocol};
use suyori_contracts::suyori::common::v1::DeliveryMode;
use suyori_contracts::suyori::plugin::v1::{
    AvailabilityState, CheckAvailabilityRequest, GetSourceCapabilitiesRequest, ReleaseCandidate,
    ReleaseProtocol, ReleaseSourceSessionRequest, ResolveStreamRequest, SourcePluginServiceClient,
};
use suyori_plugin_sdk::conformance::assert_plugin_conformance;
use suyori_plugin_source_nntp::{
    NntpCredentials, NntpServerConfig, NntpSourceConfig, NntpSourcePlugin, build_router,
    build_server_from_plugin,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const COMPLETE_NZB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="uploader@example.invalid" date="1700000000" subject="[1/2] &quot;Anime.01.1080p.HEVC.FLAC.mkv&quot; yEnc (1/2)">
    <groups><group>alt.binaries.example</group></groups>
    <segments>
      <segment bytes="1048576" number="1">seg1@example.invalid</segment>
      <segment bytes="2097152" number="2">seg2@example.invalid</segment>
    </segments>
  </file>
  <file poster="uploader@example.invalid" date="1700000000" subject="[2/2] &quot;Anime.01.par2&quot; yEnc (1/1)">
    <groups><group>alt.binaries.example</group></groups>
    <segments>
      <segment bytes="524288" number="1">par1@example.invalid</segment>
    </segments>
  </file>
</nzb>"#;

const MISSING_SEGMENT_NZB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="uploader@example.invalid" date="1700000000" subject="&quot;Broken.1080p.mkv&quot; yEnc (1/2)">
    <groups><group>alt.binaries.example</group></groups>
    <segments>
      <segment bytes="1048576" number="1">seg1@example.invalid</segment>
      <segment bytes="1048576" number="2">missing@example.invalid</segment>
    </segments>
  </file>
</nzb>"#;

async fn spawn_mock_nntp_server(
    expected_user: &'static str,
    expected_pass: &'static str,
    available_ids: HashSet<String>,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock NNTP server");
    let addr = listener.local_addr().expect("mock NNTP local_addr");
    let available = Arc::new(available_ids);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let available = Arc::clone(&available);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                if reader
                    .get_mut()
                    .write_all(b"200 Ready mock-nntp\r\n")
                    .await
                    .is_err()
                {
                    return;
                }

                let mut seen_user: Option<String> = None;
                let mut authed = false;

                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);

                    let reply = if let Some(user) = cmd.strip_prefix("AUTHINFO USER ") {
                        seen_user = Some(user.to_owned());
                        "381 Password required\r\n"
                    } else if let Some(pass) = cmd.strip_prefix("AUTHINFO PASS ") {
                        if seen_user.as_deref() == Some(expected_user) && pass == expected_pass {
                            authed = true;
                            "281 Authentication accepted\r\n"
                        } else {
                            "481 Authentication rejected\r\n"
                        }
                    } else if let Some(arg) = cmd.strip_prefix("STAT ") {
                        if !authed {
                            "480 Authentication required\r\n"
                        } else if available.contains(arg.trim()) {
                            "223 0 article retrieved\r\n"
                        } else {
                            "430 No article with that message-id\r\n"
                        }
                    } else if cmd.eq_ignore_ascii_case("QUIT") {
                        let _ = reader
                            .get_mut()
                            .write_all(b"205 Closing connection\r\n")
                            .await;
                        break;
                    } else {
                        "500 Unknown command\r\n"
                    };

                    if reader.get_mut().write_all(reply.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    addr
}

fn make_client(
    router: suyori_contracts::connectrpc::Router,
) -> SourcePluginServiceClient<
    ServiceTransport<ConnectRpcService<suyori_contracts::connectrpc::Router>>,
> {
    let transport = ServiceTransport::new(ConnectRpcService::new(router));
    let base_uri: Uri = "http://localhost".parse().expect("valid synthetic URI");
    let config = ClientConfig::new(base_uri).with_protocol(Protocol::Connect);
    SourcePluginServiceClient::new(transport, config)
}

#[tokio::test]
async fn plugin_conformance_passes() {
    let router = build_router(NntpSourceConfig::default());
    assert_plugin_conformance(router)
        .await
        .expect("base plugin conformance must pass");
}

#[tokio::test]
async fn capabilities_report_usenet_nzb_support() {
    let client = make_client(build_router(NntpSourceConfig::default()));
    let resp = client
        .get_source_capabilities(GetSourceCapabilitiesRequest::default())
        .await
        .expect("GetSourceCapabilities RPC")
        .into_view()
        .to_owned_message();
    let caps = resp.capabilities.into_option().expect("capabilities set");
    assert_eq!(
        caps.supported_protocols,
        vec![EnumValue::from(
            ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB
        )]
    );
    assert!(caps.supports_byte_range_stream);
    assert!(!caps.supports_direct_redirect);
}

#[tokio::test]
async fn mock_tcp_nntp_stat_availability_and_resolve_stream() {
    let mut available = HashSet::new();
    available.insert("<seg1@example.invalid>".to_owned());
    available.insert("<seg2@example.invalid>".to_owned());

    let addr = spawn_mock_nntp_server("nntp-reader", "test-nntp-password", available).await;

    let secret_dir = std::env::temp_dir().join(format!("suyori-nntp-test-{}", std::process::id()));
    std::fs::create_dir_all(&secret_dir).expect("mkdir");
    let user_file = secret_dir.join("user");
    let pass_file = secret_dir.join("pass");
    std::fs::write(&user_file, "nntp-reader\n").expect("write user");
    std::fs::write(&pass_file, "test-nntp-password\n").expect("write pass");

    let creds = NntpCredentials::from_files(
        &format!("file://{}", user_file.display()),
        &format!("file://{}", pass_file.display()),
    )
    .expect("load file:// credentials");

    let mut server = NntpServerConfig::plaintext("127.0.0.1", addr.port());
    server.credentials = Some(creds);

    let config = NntpSourceConfig {
        server: Some(server),
        stream_base_url: "http://127.0.0.1:8081/nntp-streams".into(),
        ..Default::default()
    };

    let plugin = NntpSourcePlugin::new(config);
    assert_plugin_conformance(build_server_from_plugin(plugin.clone()).into_router())
        .await
        .expect("conformance with live mock NNTP server");

    let client = make_client(build_server_from_plugin(plugin.clone()).into_router());

    // 1. CheckAvailability with both complete and missing-article NZBs.
    let mut complete_attrs = HashMap::new();
    complete_attrs.insert("nzb_xml".to_owned(), COMPLETE_NZB.to_owned());
    let mut missing_attrs = HashMap::new();
    missing_attrs.insert("nzb_xml".to_owned(), MISSING_SEGMENT_NZB.to_owned());

    let avail_resp = client
        .check_availability(CheckAvailabilityRequest {
            candidates: vec![
                ReleaseCandidate {
                    candidate_id: "c_complete".into(),
                    protocol: EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB),
                    attributes: complete_attrs.into_iter().collect(),
                    ..Default::default()
                },
                ReleaseCandidate {
                    candidate_id: "c_missing".into(),
                    protocol: EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB),
                    attributes: missing_attrs.into_iter().collect(),
                    ..Default::default()
                },
                ReleaseCandidate {
                    candidate_id: "c_wrong_proto".into(),
                    protocol: EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_HTTP_DIRECT),
                    payload_uri: "https://example.invalid/a.mkv".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
        .await
        .expect("CheckAvailability RPC")
        .into_view()
        .to_owned_message();

    let by_id: HashMap<String, _> = avail_resp
        .items
        .into_iter()
        .map(|i| (i.candidate_id.clone(), i))
        .collect();

    assert_eq!(
        by_id["c_complete"].state,
        EnumValue::from(AvailabilityState::AVAILABILITY_STATE_ON_DEMAND_STREAMABLE)
    );
    assert_eq!(
        by_id["c_complete"].matched_file_names,
        vec!["Anime.01.1080p.HEVC.FLAC.mkv"]
    );
    assert_eq!(by_id["c_complete"].matched_file_size_bytes, Some(3_145_728));

    assert_eq!(
        by_id["c_missing"].state,
        EnumValue::from(AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE)
    );
    assert_eq!(
        by_id["c_wrong_proto"].state,
        EnumValue::from(AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE)
    );

    // 2. ResolveStream succeeds for complete NZB and registers tracked session.
    let resolve_resp = client
        .resolve_stream(ResolveStreamRequest {
            candidate: MessageField::some(ReleaseCandidate {
                candidate_id: "c_complete".into(),
                title: "Anime 01 1080p HEVC FLAC".into(),
                protocol: EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB),
                ..Default::default()
            }),
            raw_payload: COMPLETE_NZB.as_bytes().to_vec(),
            ..Default::default()
        })
        .await
        .expect("ResolveStream complete NZB")
        .into_view()
        .to_owned_message();

    let stream = resolve_resp.stream.into_option().expect("stream set");
    assert!(!stream.session_id.is_empty());
    assert_eq!(
        stream.delivery_mode,
        EnumValue::from(DeliveryMode::DELIVERY_MODE_DIRECT_STREAM)
    );
    assert!(
        stream
            .stream_url
            .starts_with("http://127.0.0.1:8081/nntp-streams/")
    );
    assert_eq!(stream.container, "matroska");
    assert_eq!(stream.video_codec, "hevc");
    assert_eq!(stream.audio_codec, "flac");
    assert_eq!(stream.width, 1920);
    assert_eq!(stream.height, 1080);
    assert_eq!(stream.size_bytes, 3_145_728);
    assert!(stream.supports_byte_range);
    assert!(stream.expires_at.is_set());
    assert_eq!(plugin.active_session_count().await, 1);

    // 3. ResolveStream fails with NotFound when a segment returns 430.
    let err = client
        .resolve_stream(ResolveStreamRequest {
            candidate: MessageField::some(ReleaseCandidate {
                candidate_id: "c_missing".into(),
                protocol: EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB),
                ..Default::default()
            }),
            raw_payload: MISSING_SEGMENT_NZB.as_bytes().to_vec(),
            ..Default::default()
        })
        .await
        .expect_err("missing segment must fail");
    assert_eq!(err.code, ErrorCode::NotFound);

    // 4. ReleaseSourceSession cleans up session handle.
    client
        .release_source_session(ReleaseSourceSessionRequest {
            session_id: stream.session_id,
            ..Default::default()
        })
        .await
        .expect("release NNTP session");
    assert_eq!(plugin.active_session_count().await, 0);

    let _ = std::fs::remove_dir_all(&secret_dir);
}
