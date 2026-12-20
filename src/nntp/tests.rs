use super::*;
use suyori_plugin_sdk::SecretString;
use tokio::io::{DuplexStream, duplex};

async fn client(transcript: &[u8]) -> (NntpClient<DuplexStream>, DuplexStream) {
    let (socket, mut peer) = duplex(8192);
    peer.write_all(b"201 read-only\r\n").await.unwrap();
    peer.write_all(transcript).await.unwrap();
    let client = NntpClient::from_stream(socket, Duration::from_millis(500))
        .await
        .unwrap();
    (client, peer)
}

#[tokio::test]
async fn article_fallback_unstuffs_and_keeps_binary_data() {
    let (mut c, peer) = client(
        b"500 unknown command\r\n220 0 <item@invalid> article\r\nSubject: ignored\r\n\r\n..dot\r\n\xff\x80\r\n.\r\n205 done\r\n",
    ).await;
    assert_eq!(
        c.body("item@invalid").await.unwrap(),
        b".dot\r\n\xff\x80\r\n"
    );
    c.quit().await.unwrap();
    drop(c);
    let mut commands = BufReader::new(peer).lines();
    for wanted in ["BODY <item@invalid>", "ARTICLE <item@invalid>", "QUIT"] {
        assert_eq!(commands.next_line().await.unwrap().as_deref(), Some(wanted));
    }
}

#[tokio::test]
async fn enforces_codes_identity_limits_and_crlf() {
    for reply in [
        b"222 0 <other@invalid> body\r\n".as_slice(),
        b"222 0 <msg@invalid> body\r\ntruncated body",
        b"222 0 <msg@invalid> body\n",
        b"222 0 <msg@invalid> body\r\n.\r\n",
        b"22\xff missing status\r\n",
        b"220 0 <msg@invalid> wrong method\r\n",
    ] {
        let (mut c, mut peer) = client(reply).await;
        peer.shutdown().await.unwrap();
        assert!(c.body("msg@invalid").await.is_err());
    }
    let (mut c, _peer) = client(&[b'x'; 513]).await;
    assert!(matches!(c.stat("msg@invalid").await, Err(NntpError::Limit)));
    let mut oversized = b"222 0 <msg@invalid>\r\n".to_vec();
    oversized.extend([b'x'; 4097]);
    let (mut c, _peer) = client(&oversized).await;
    assert!(matches!(c.body("msg@invalid").await, Err(NntpError::Limit)));
}

#[tokio::test]
async fn missing_and_auth_failures_are_sanitized() {
    let (mut c, _peer) = client(b"430 not found\r\n430 not found\r\n").await;
    assert_eq!(
        c.stat("msg@invalid").await.unwrap(),
        ArticleStatus::NotFound
    );
    assert!(matches!(
        c.body("msg@invalid").await,
        Err(NntpError::Missing)
    ));
    let (mut c, _peer) = client(b"381 password required\r\n481 reflected text\r\n").await;
    let credentials = NntpCredentials {
        username: SecretString::new("reader"),
        password: SecretString::new("synthetic"),
    };
    let error = c.authenticate(&credentials).await.unwrap_err();
    assert!(matches!(error, NntpError::AuthFailed(481)));
    assert!(!format!("{error:?}").contains("reflected"));
    assert!(!format!("{credentials:?}").contains("reader"));

    let mut insecure = NntpServerConfig::plaintext("127.0.0.1", 119);
    insecure.credentials = Some(credentials);
    assert!(insecure.validate().is_err());
}

#[tokio::test]
async fn enforces_whole_response_timeout() {
    let (mut c, _peer) = client(b"222 0 <msg@invalid>\r\npartial").await;
    c.command_timeout = Duration::from_millis(10);
    assert!(matches!(
        c.body("msg@invalid").await,
        Err(NntpError::Timeout)
    ));
}

#[test]
fn validates_inputs_before_network_access() {
    assert!(build_tls_client_config().is_ok());
    assert!(
        NntpServerConfig::plaintext("127.0.0.1", 119)
            .validate()
            .is_ok()
    );
    for host in [
        "example.invalid",
        "localhost",
        "10.1.1.1",
        "127.1",
        "169.254.1.1",
    ] {
        assert!(NntpServerConfig::plaintext(host, 119).validate().is_err());
    }
    for id in [
        "",
        "id\r\nQUIT",
        "<x",
        "foo >",
        "<x><y>",
        "a\0b",
        &"a".repeat(249),
    ] {
        assert!(normalize_id(id).is_err());
    }
    assert_eq!(
        normalize_id("<id@example.invalid>").unwrap(),
        "id@example.invalid"
    );
    assert!(NntpCredentials::from_files("raw", "/relative").is_err());
}
