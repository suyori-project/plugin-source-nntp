//! Standalone ConnectRPC binary for `suyori-plugin-source-nntp`.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::process::ExitCode;

use suyori_plugin_source_nntp::{NntpSourceConfig, try_build_axum_router};

const DEFAULT_LISTEN_ADDR: &str = "0.0.0.0:8081";

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .json()
        .init();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "suyori-plugin-source-nntp exited with error");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let raw_addr =
        std::env::var("SUYORI_LISTEN_ADDR").unwrap_or_else(|_| DEFAULT_LISTEN_ADDR.to_owned());
    let addr: SocketAddr = raw_addr
        .parse()
        .map_err(|err| format!("invalid SUYORI_LISTEN_ADDR: {err}"))?;

    if std::env::var_os("SUYORI_NNTP_STREAM_BASE_URL").is_none()
        && (addr.port() != 8081
            || !matches!(addr.ip(), std::net::IpAddr::V4(ip) if ip.is_unspecified() || ip == std::net::Ipv4Addr::LOCALHOST))
    {
        return Err("custom listener requires SUYORI_NNTP_STREAM_BASE_URL".into());
    }
    let config = NntpSourceConfig::from_env().map_err(|err| err.to_string())?;

    let router = try_build_axum_router(config).map_err(|err| err.to_string())?;
    suyori_plugin_sdk::bind_axum(addr, router)
        .await
        .map_err(|err| err.to_string())?
        .serve_until_signal()
        .await
        .map_err(|err| err.to_string())
}
