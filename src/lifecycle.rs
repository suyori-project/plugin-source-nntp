//! Lifecycle and upstream connectivity.

use crate::{NntpError, NntpServerConfig, NntpSourcePlugin, config::valid_stream_base};
use suyori_contracts::buffa_types::google::protobuf::{Struct, value::Kind};
use suyori_contracts::suyori::plugin::v1::PluginManifest;
use suyori_plugin_sdk::{ConfigValidation, HealthReport, PluginLifecycle};

impl PluginLifecycle for NntpSourcePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.inner.manifest
    }

    async fn health_check(&self) -> HealthReport {
        let active = self.active_session_count().await;
        let Some(upstream) = &self.inner.upstream else {
            return HealthReport::unhealthy("no NNTP upstream configured")
                .with_detail("active_sessions", active.to_string());
        };
        let report = match upstream.check().await {
            Ok(()) if self.inner.sessions.is_some() => {
                HealthReport::healthy("NNTP connected and media route enabled")
            }
            Ok(()) => HealthReport::degraded("NNTP connected without a media route"),
            Err(NntpError::Busy) => HealthReport::degraded("NNTP connection limit reached"),
            Err(err) => HealthReport::unhealthy(format!("NNTP probe failed: {err}")),
        };
        let tls = self.inner.config.server.as_ref().is_some_and(|s| s.tls);
        let retained = self
            .inner
            .sessions
            .as_ref()
            .map_or(0, |s| s.retained_bytes());
        report
            .with_detail("index_bytes", retained.to_string())
            .with_detail("active_sessions", active.to_string())
            .with_detail("tls", tls.to_string())
    }

    async fn validate_config(&self, config: Option<&Struct>) -> ConfigValidation {
        let mut result = ConfigValidation::ok();
        let Some(cfg) = config else {
            if self.inner.config.server.is_none() {
                return result.with_warning("no upstream NNTP server configured");
            }
            return result;
        };
        let mut server = self
            .inner
            .config
            .server
            .clone()
            .unwrap_or_else(|| NntpServerConfig::tls(""));
        let mut credentials = 0;
        let mut ca = false;
        for (k, v) in &cfg.fields {
            match (k.as_str(), &v.kind) {
                ("host", Some(Kind::StringValue(host))) => server.host = host.clone(),
                ("tls", Some(Kind::BoolValue(tls))) => server.tls = *tls,
                ("port", Some(Kind::NumberValue(n))) if valid_number(*n, 65535.) => {}
                ("timeout_secs", Some(Kind::NumberValue(n))) if valid_number(*n, 120.) => {}
                ("session_ttl_secs", Some(Kind::NumberValue(n))) if valid_number(*n, 86400.) => {}
                ("probe_sample_segments", Some(Kind::NumberValue(n))) if valid_number(*n, 3.) => {}
                ("stream_base_url", Some(Kind::StringValue(url))) if valid_stream_base(url) => {}
                ("user_file" | "password_file", Some(Kind::StringValue(uri)))
                    if uri.starts_with("file:///") =>
                {
                    credentials += 1
                }
                ("ca_file", Some(Kind::StringValue(uri))) if uri.starts_with("file:///") => {
                    ca = true
                }
                _ => result = result.with_error("unknown or invalid NNTP setting"),
            }
        }
        if credentials == 1 || !server.tls && (credentials > 0 || ca) {
            result = result.with_error("both credential files and TLS are required for AUTHINFO");
        }
        if (cfg.fields.contains_key("host") || cfg.fields.contains_key("tls"))
            && server.validate().is_err()
        {
            result = result.with_error("invalid NNTP endpoint or unsafe transport");
        }
        result
    }
}

fn valid_number(n: f64, max: f64) -> bool {
    (1.0..=max).contains(&n) && n.fract() == 0.
}
