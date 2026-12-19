//! Lifecycle and upstream connectivity.
use crate::NntpSourcePlugin;
use suyori_contracts::buffa_types::google::protobuf::{Struct, value};
use suyori_contracts::suyori::plugin::v1::PluginManifest;
use suyori_plugin_sdk::{ConfigValidation, HealthReport, PluginLifecycle};
use url::Url;
impl PluginLifecycle for NntpSourcePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.inner.manifest
    }

    async fn health_check(&self) -> HealthReport {
        let active_sessions = self.inner.sessions.read().await.len();
        let Some(prober) = &self.inner.prober else {
            return HealthReport::unhealthy("no upstream NNTP server configured")
                .with_detail("active_sessions", active_sessions.to_string())
                .with_detail("server_configured", "false");
        };

        let tls_flag = self
            .inner
            .config
            .server
            .as_ref()
            .map(|s| s.tls.to_string())
            .unwrap_or_else(|| "custom".to_owned());

        match prober.check_reachability().await {
            Ok(()) => HealthReport::degraded("NNTP probing available, playback unavailable")
                .with_detail("active_sessions", active_sessions.to_string())
                .with_detail("server_configured", "true")
                .with_detail("tls", tls_flag),
            Err(err) => HealthReport::unhealthy(format!("nntp server unreachable: {err}"))
                .with_detail("active_sessions", active_sessions.to_string())
                .with_detail("server_configured", "true")
                .with_detail("tls", tls_flag),
        }
    }

    async fn validate_config(&self, config: Option<&Struct>) -> ConfigValidation {
        let mut validation = ConfigValidation::ok();
        let Some(cfg) = config else {
            if let Some(srv) = &self.inner.config.server {
                if !srv.tls {
                    validation = validation.with_warning(
                        "NNTP TLS is disabled; enable TLS on port 563 for production deployments",
                    );
                }
            } else {
                validation =
                    validation.with_warning("no upstream NNTP server configured (metadata-only)");
            }
            return validation;
        };

        if let Some(host_val) = cfg.fields.get("host") {
            match &host_val.kind {
                Some(value::Kind::StringValue(host)) if !host.trim().is_empty() => {}
                _ => {
                    validation = validation.with_error("`host` must be a non-empty hostname");
                }
            }
        }

        if let Some(port_val) = cfg.fields.get("port") {
            match &port_val.kind {
                Some(value::Kind::NumberValue(n))
                    if n.is_finite() && *n >= 1.0 && *n <= 65535.0 && n.fract() == 0.0 => {}
                _ => {
                    validation =
                        validation.with_error("`port` must be an integer between 1 and 65535");
                }
            }
        }

        if let Some(tls_val) = cfg.fields.get("tls") {
            match &tls_val.kind {
                Some(value::Kind::BoolValue(false)) => {
                    validation = validation.with_warning(
                        "NNTP TLS is disabled; enable TLS on port 563 for production deployments",
                    );
                }
                Some(value::Kind::BoolValue(true)) => {}
                _ => {
                    validation = validation.with_error("`tls` must be a boolean");
                }
            }
        }

        for secret_field in ["user_file", "password_file"] {
            if let Some(val) = cfg.fields.get(secret_field) {
                match &val.kind {
                    Some(value::Kind::StringValue(uri)) if uri.starts_with("file://") => {}
                    _ => {
                        validation = validation.with_error(format!(
                            "`{secret_field}` must be a file:// secret reference"
                        ));
                    }
                }
            }
        }

        if let Some(base_val) = cfg.fields.get("stream_base_url") {
            match &base_val.kind {
                Some(value::Kind::StringValue(raw)) if Url::parse(raw).is_ok() => {}
                _ => {
                    validation = validation.with_error("`stream_base_url` must be a valid URL");
                }
            }
        }

        validation
    }
}
