//! Real loopback NNTP and SDK ConnectRPC traffic under a nested runner prefix.

use http::Uri;
use std::net::SocketAddr;
use suyori_contracts::connectrpc::client::ClientConfig;
use suyori_contracts::connectrpc::{ErrorCode, Protocol};
use suyori_contracts::suyori::plugin::v1::{
    AvailabilityState, CheckAvailabilityRequest, GetSourceCapabilitiesRequest, HealthCheckRequest,
    PluginServiceClient, PrewarmCandidateRequest, ReleaseCandidate, ReleaseProtocol,
    ReleaseSourceSessionRequest, ResolveStreamRequest, SourcePluginServiceClient,
};
use suyori_plugin_sdk::axum::{self, Router};
use suyori_plugin_sdk::build_http_client;
use suyori_plugin_sdk::conformance::{assert_plugin_conformance, assert_plugin_conformance_uri};
use suyori_plugin_source_nntp::{
    NntpServerConfig, NntpSourceConfig, build_router, try_build_axum_router,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const NZB: &str = r#"<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file subject="&quot;clip.mkv&quot; yEnc (1/1)">
    <segments><segment bytes="124" number="1">one@invalid</segment></segments>
  </file>
  <file subject="&quot;clip.par2&quot; yEnc (1/1)">
    <segments><segment bytes="999" number="1">par@invalid</segment></segments>
  </file>
</nzb>"#;

async fn news() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut reader = BufReader::new(socket);
                reader.get_mut().write_all(b"201 ready\r\n").await?;
                loop {
                    let mut command = String::new();
                    if reader.read_line(&mut command).await? == 0 {
                        break;
                    }
                    let response = match command.as_str() {
                        "QUIT\r\n" => "205 closed\r\n",
                        "STAT <one@invalid>\r\n" => "223 0 <one@invalid>\r\n",
                        "BODY <one@invalid>\r\n" => {
                            "222 0 <one@invalid>\r\n=ybegin line=128 size=9 name=clip.mkv\r\n[\\]^_\x60abc\r\n=yend size=9 crc32=cbf43926\r\n.\r\n"
                        }
                        _ => "430 not found\r\n",
                    };
                    reader.get_mut().write_all(response.as_bytes()).await?;
                }
                Ok::<_, std::io::Error>(())
            });
        }
    });
    addr
}

async fn mount(server: SocketAddr) -> (SocketAddr, Uri) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let prefix = "/plugins/news";
    let base = format!("http://{addr}{prefix}");
    let config = NntpSourceConfig {
        server: Some(NntpServerConfig::plaintext("127.0.0.1", server.port())),
        stream_base_url: format!("{base}/streams"),
        ..Default::default()
    };
    let router = Router::new().nest(prefix, try_build_axum_router(config).unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (addr, base.parse().unwrap())
}

async fn get(addr: SocketAddr, url: &str) -> String {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let uri: Uri = url.parse().unwrap();
    let path = uri.path_and_query().unwrap().as_str();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nRange: bytes=2-4\r\nConnection: close\r\n\r\n"
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    response
}

fn candidate(id: &str) -> ReleaseCandidate {
    ReleaseCandidate {
        candidate_id: id.into(),
        protocol: ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn no_route_never_advertises_playback() {
    use suyori_contracts::connectrpc::ConnectRpcService;
    use suyori_contracts::connectrpc::client::ServiceTransport;
    let cfg = NntpSourceConfig::default();
    assert_plugin_conformance(build_router(cfg.clone()))
        .await
        .unwrap();
    assert!(try_build_axum_router(cfg.clone()).is_err());
    let transport = ServiceTransport::new(ConnectRpcService::new(build_router(cfg)));
    let client = SourcePluginServiceClient::new(
        transport,
        ClientConfig::new("http://localhost".parse().unwrap()),
    );
    let response = client
        .get_source_capabilities(GetSourceCapabilitiesRequest::default())
        .await
        .unwrap()
        .into_view()
        .to_owned_message();
    assert!(!response.capabilities.supports_byte_range_stream);
    let err = client
        .resolve_stream(ResolveStreamRequest {
            candidate: Some(candidate("one")).into(),
            raw_payload: NZB.as_bytes().to_vec(),
            ..Default::default()
        })
        .await
        .expect_err("unmounted endpoint");
    assert_eq!(err.code, ErrorCode::FailedPrecondition);
}

#[tokio::test]
async fn mounted_stream_authorization_and_release() {
    let (addr, base) = mount(news().await).await;
    assert_plugin_conformance_uri(&base).await.unwrap();
    let transport = build_http_client(&base).unwrap();
    let config = ClientConfig::new(base).with_protocol(Protocol::Connect);
    let lifecycle = PluginServiceClient::new(transport.clone(), config.clone());
    let client = SourcePluginServiceClient::new(transport, config);
    let response = client
        .get_source_capabilities(GetSourceCapabilitiesRequest::default())
        .await
        .unwrap()
        .into_view()
        .to_owned_message();
    let caps = response.capabilities.into_option().unwrap();
    assert!(caps.supports_byte_range_stream);
    assert!(!caps.supports_prewarm);
    assert!(!caps.supports_direct_redirect);
    assert_eq!(
        client
            .prewarm_candidate(PrewarmCandidateRequest::default())
            .await
            .expect_err("prewarming not supported")
            .code,
        ErrorCode::Unimplemented
    );

    let mut ready = candidate("ready");
    ready.attributes.insert("nzb_xml".into(), NZB.into());
    let mut missing = candidate("missing");
    missing
        .attributes
        .insert("nzb_xml".into(), NZB.replace("one@", "missing@"));
    let mut wrong = candidate("wrong");
    wrong.protocol = ReleaseProtocol::RELEASE_PROTOCOL_HTTP_DIRECT.into();
    let availability = client
        .check_availability(CheckAvailabilityRequest {
            candidates: vec![ready, missing, wrong, candidate("pending")],
            ..Default::default()
        })
        .await
        .unwrap()
        .into_view()
        .to_owned_message()
        .items;
    assert_eq!(
        availability[0].state,
        AvailabilityState::AVAILABILITY_STATE_ON_DEMAND_STREAMABLE
    );
    assert_eq!(availability[0].matched_file_names, vec!["clip.mkv"]);
    assert_eq!(
        availability[1].state,
        AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE
    );
    assert_eq!(
        availability[2].state,
        AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE
    );
    assert_eq!(
        availability[3].state,
        AvailabilityState::AVAILABILITY_STATE_UNCACHED_DOWNLOAD_REQUIRED
    );

    let request = ResolveStreamRequest {
        candidate: Some(candidate("pending")).into(),
        raw_payload: NZB.as_bytes().to_vec(),
        allow_uncached: true,
        ..Default::default()
    };
    let stream = client
        .resolve_stream(request)
        .await
        .unwrap()
        .into_view()
        .to_owned_message()
        .stream
        .into_option()
        .unwrap();
    assert_eq!(stream.size_bytes, 9);
    assert_eq!(stream.container, "mkv");
    assert!(stream.supports_byte_range);
    let res = get(addr, &stream.stream_url).await;
    assert!(res.starts_with("HTTP/1.1 206"));
    assert!(res.ends_with("345"));
    assert!(
        get(addr, &format!("{}x", stream.stream_url))
            .await
            .starts_with("HTTP/1.1 403")
    );
    for _ in 0..2 {
        client
            .release_source_session(ReleaseSourceSessionRequest {
                session_id: stream.session_id.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    assert!(
        get(addr, &stream.stream_url)
            .await
            .starts_with("HTTP/1.1 403")
    );
    let health = lifecycle
        .health_check(HealthCheckRequest::default())
        .await
        .unwrap()
        .into_view()
        .to_owned_message();
    assert_eq!(
        health.details.get("active_sessions").map(String::as_str),
        Some("0")
    );
}
