//! Source procedures. Only the indexer supplies the selected release payload.

mod descriptor;

use crate::{NntpError, NntpSourcePlugin, media, nntp, nzb, upstream::Reader};
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::connectrpc::{
    ConnectError, Encodable, RequestContext, Response, ServiceRequest, ServiceResult,
};
use suyori_contracts::suyori::common::v1::EpisodeRef;
use suyori_contracts::suyori::plugin::v1::{
    AvailabilityState, CandidateAvailability, CheckAvailabilityRequest, CheckAvailabilityResponse,
    GetSourceCapabilitiesRequest, GetSourceCapabilitiesResponse, PrewarmCandidateRequest,
    PrewarmCandidateResponse, ReleaseCandidate, ReleaseProtocol, ReleaseSourceSessionRequest,
    ReleaseSourceSessionResponse, ResolveStreamRequest, ResolveStreamResponse, SourceCapabilities,
    SourcePluginService,
};

fn supported(candidate: &ReleaseCandidate) -> bool {
    candidate.protocol == ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB
        && !candidate.candidate_id.trim().is_empty()
        && candidate.candidate_id.len() <= 2048
}

fn rpc_error(error: NntpError) -> ConnectError {
    match error {
        NntpError::InvalidInput => {
            ConnectError::invalid_argument("invalid NNTP configuration or argument")
        }
        NntpError::InvalidArticle => {
            ConnectError::failed_precondition("unsupported or corrupt media article")
        }
        NntpError::Missing => ConnectError::not_found("article unavailable"),
        NntpError::Busy => ConnectError::resource_exhausted("NNTP upstream temporarily busy"),
        _ => ConnectError::unavailable("NNTP upstream unavailable"),
    }
}

impl NntpSourcePlugin {
    async fn probe(
        &self,
        reader: &mut Reader,
        candidate: &ReleaseCandidate,
        episode: Option<&EpisodeRef>,
        item: &mut CandidateAvailability,
    ) -> Result<(), ConnectError> {
        let max = self.inner.config.probe_sample_segments;
        let mounted = self.inner.sessions.is_some();
        let mut direct = false;
        let mut name = None;
        let ids = if let Some(xml) = candidate.attributes.get("nzb_xml") {
            let Ok(doc) = nzb::parse_nzb(xml.as_bytes()) else {
                return Ok(());
            };
            let Ok(files) = media::select(&doc, episode) else {
                return Ok(());
            };
            let Some(file) = files.first() else {
                return Ok(());
            };
            direct = nzb::playable(&file.filename, episode);
            if direct {
                name = Some(file.filename.clone());
            }
            nzb::sample_file_segments(file, max)
        } else if let Some(ids) = candidate
            .attributes
            .get("sample_message_ids")
            .or_else(|| candidate.attributes.get("message_id"))
        {
            let Ok(ids) = ids
                .split(',')
                .map(str::trim)
                .take(max)
                .map(|id| nntp::normalize_id(id).map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()
            else {
                return Ok(());
            };
            ids
        } else {
            // No article IDs are available until Core materializes the selected NZB.
            // An authenticated upstream is not proof that this release is cached.
            if mounted {
                item.state =
                    AvailabilityState::AVAILABILITY_STATE_UNCACHED_DOWNLOAD_REQUIRED.into();
            }
            return Ok(());
        };
        if reader.probe(&ids).await.map_err(rpc_error)? {
            item.matched_file_names = name.into_iter().collect();
            if mounted {
                item.state = if direct {
                    AvailabilityState::AVAILABILITY_STATE_ON_DEMAND_STREAMABLE
                } else {
                    AvailabilityState::AVAILABILITY_STATE_UNCACHED_DOWNLOAD_REQUIRED
                }
                .into();
            }
        }
        Ok(())
    }
}

impl SourcePluginService for NntpSourcePlugin {
    async fn get_source_capabilities<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, GetSourceCapabilitiesRequest>,
    ) -> ServiceResult<impl Encodable<GetSourceCapabilitiesResponse> + Send + use<'a>> {
        Ok(Response::new(GetSourceCapabilitiesResponse {
            capabilities: MessageField::some(SourceCapabilities {
                supported_protocols: vec![EnumValue::from(
                    ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB,
                )],
                supports_byte_range_stream: self.inner.sessions.is_some(),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn check_availability<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, CheckAvailabilityRequest>,
    ) -> ServiceResult<impl Encodable<CheckAvailabilityResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        if req.candidates.len() > 100 {
            return Err(ConnectError::invalid_argument(
                "at most 100 candidates per request",
            ));
        }
        let mut items = Vec::with_capacity(req.candidates.len());
        let mut reader = match &self.inner.upstream {
            Some(upstream) if req.candidates.iter().any(supported) => {
                Some(upstream.open().await.map_err(rpc_error)?)
            }
            _ => None,
        };
        for candidate in &req.candidates {
            let mut item = CandidateAvailability {
                candidate_id: candidate.candidate_id.clone(),
                state: AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE.into(),
                ..Default::default()
            };
            if supported(candidate)
                && let Some(client) = &mut reader
            {
                self.probe(client, candidate, req.episode.as_option(), &mut item)
                    .await?;
            }
            items.push(item);
        }
        if let Some(conn) = reader {
            conn.close().await;
        }
        Ok(Response::new(CheckAvailabilityResponse {
            items,
            ..Default::default()
        }))
    }

    async fn prewarm_candidate<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, PrewarmCandidateRequest>,
    ) -> ServiceResult<impl Encodable<PrewarmCandidateResponse> + Send + use<'a>> {
        Err::<Response<PrewarmCandidateResponse>, _>(ConnectError::unimplemented(
            "NNTP sources do not support prewarming",
        ))
    }

    async fn resolve_stream<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, ResolveStreamRequest>,
    ) -> ServiceResult<impl Encodable<ResolveStreamResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let candidate = req
            .candidate
            .as_option()
            .filter(|c| supported(c))
            .ok_or_else(|| {
                ConnectError::invalid_argument("a named Usenet NZB candidate is required")
            })?;
        let doc = nzb::parse_nzb(&req.raw_payload).map_err(|_| {
            ConnectError::invalid_argument("valid NZB XML is required in raw_payload")
        })?;
        let (Some(upstream), Some(sessions)) = (&self.inner.upstream, &self.inner.sessions) else {
            return Err(ConnectError::failed_precondition(
                "NNTP HTTP streaming route is not mounted",
            ));
        };
        let config = &self.inner.config;
        let mut reader = upstream.open().await.map_err(rpc_error)?;
        let media = media::Media::open(
            &mut reader,
            &doc,
            req.episode.as_option(),
            config.probe_sample_segments,
        )
        .await
        .map_err(rpc_error)?;
        reader.close().await;
        let mut stream = descriptor::describe(&media, candidate);
        let ticket = sessions
            .issue(&config.stream_base_url, config.session_ttl, media)
            .await?;
        descriptor::complete(&mut stream, ticket);
        Ok(Response::new(ResolveStreamResponse {
            stream: MessageField::some(stream),
            ..Default::default()
        }))
    }

    async fn release_source_session<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, ReleaseSourceSessionRequest>,
    ) -> ServiceResult<impl Encodable<ReleaseSourceSessionResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let session_id = req.session_id.trim();
        if session_id.is_empty() {
            return Err(ConnectError::invalid_argument("session_id is required"));
        }
        if let Some(sessions) = &self.inner.sessions {
            sessions.release(session_id).await;
        }
        Ok(Response::new(ReleaseSourceSessionResponse::default()))
    }
}
