//! Source RPCs and article probing.
use crate::{ArticleStatus, NntpSourcePlugin, nzb, parse_nzb};
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::connectrpc::{
    ConnectError, Encodable, RequestContext, Response, ServiceRequest, ServiceResult,
};
use suyori_contracts::suyori::plugin::v1::{
    AvailabilityState, CandidateAvailability, CheckAvailabilityRequest, CheckAvailabilityResponse,
    GetSourceCapabilitiesRequest, GetSourceCapabilitiesResponse, PrewarmCandidateRequest,
    PrewarmCandidateResponse, ReleaseCandidate, ReleaseProtocol, ReleaseSourceSessionRequest,
    ReleaseSourceSessionResponse, ResolveStreamRequest, ResolveStreamResponse, SourceCapabilities,
    SourcePluginService,
};

impl NntpSourcePlugin {
    async fn check_single_candidate(
        &self,
        candidate: &ReleaseCandidate,
        episode: Option<&suyori_contracts::suyori::common::v1::EpisodeRef>,
    ) -> CandidateAvailability {
        if candidate.protocol != EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB) {
            return unavailable_candidate(&candidate.candidate_id);
        }

        // Inspect embedded NZB metadata when supplied via candidate attributes.
        let mut matched_file_names = Vec::new();
        let mut matched_file_size_bytes = None;
        let mut message_ids_to_probe = Vec::new();

        if let Some(raw_nzb) = candidate.attributes.get("nzb_xml") {
            let Ok(doc) = parse_nzb(raw_nzb.as_bytes()) else {
                return unavailable_candidate(&candidate.candidate_id);
            };
            let Some(primary) = doc.select_primary_video_file(episode) else {
                return unavailable_candidate(&candidate.candidate_id);
            };
            matched_file_names.push(primary.filename.clone());
            matched_file_size_bytes = Some(primary.total_bytes);
            message_ids_to_probe =
                nzb::sample_file_segments(primary, self.inner.config.probe_sample_segments);
        } else if let Some(ids) = candidate
            .attributes
            .get("sample_message_ids")
            .or_else(|| candidate.attributes.get("message_id"))
        {
            message_ids_to_probe = ids
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if candidate.size_bytes > 0 {
                matched_file_size_bytes = Some(candidate.size_bytes);
            }
        } else if candidate.payload_uri.trim().is_empty() {
            return unavailable_candidate(&candidate.candidate_id);
        } else if candidate.size_bytes > 0 {
            matched_file_size_bytes = Some(candidate.size_bytes);
        }

        let Some(prober) = &self.inner.prober else {
            return unavailable_candidate(&candidate.candidate_id);
        };
        if message_ids_to_probe.is_empty() {
            return unavailable_candidate(&candidate.candidate_id);
        }
        let Ok(results) = prober.probe_articles(&message_ids_to_probe).await else {
            return unavailable_candidate(&candidate.candidate_id);
        };
        if results.len() != message_ids_to_probe.len()
            || !results
                .iter()
                .all(|(_, status)| *status == ArticleStatus::Available)
        {
            return unavailable_candidate(&candidate.candidate_id);
        }
        // STAT can verify article metadata but cannot provide playable bytes.
        CandidateAvailability {
            matched_file_names,
            matched_file_size_bytes,
            ..unavailable_candidate(&candidate.candidate_id)
        }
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
                supports_instant_cache_check: false,
                supports_direct_redirect: false,
                supports_byte_range_stream: false,
                supports_uncached_acquisition: false,
                supports_prewarm: false,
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
        let episode = req.episode.into_option();
        let mut items = Vec::with_capacity(req.candidates.len());

        for candidate in &req.candidates {
            items.push(
                self.check_single_candidate(candidate, episode.as_ref())
                    .await,
            );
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
            .into_option()
            .ok_or_else(|| ConnectError::invalid_argument("candidate is required"))?;

        if candidate.protocol != EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_USENET_NZB) {
            return Err(ConnectError::invalid_argument(
                "only RELEASE_PROTOCOL_USENET_NZB candidates are supported",
            ));
        }

        if req.raw_payload.is_empty() {
            return Err(ConnectError::invalid_argument(
                "raw_payload containing NZB XML bytes is required",
            ));
        }

        let _doc = parse_nzb(&req.raw_payload)
            .map_err(|err| ConnectError::invalid_argument(format!("invalid NZB payload: {err}")))?;

        Err::<Response<ResolveStreamResponse>, ConnectError>(ConnectError::unimplemented(
            "NNTP article body retrieval, yEnc decoding, and HTTP byte-range streaming are not yet implemented",
        ))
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

        if let Some(session) = self.inner.sessions.write().await.remove(session_id) {
            tracing::info!(
                session_id = %session_id,
                candidate_id = %session.candidate_id,
                "released NNTP stream session"
            );
        }

        Ok(Response::new(ReleaseSourceSessionResponse::default()))
    }
}

fn unavailable_candidate(candidate_id: &str) -> CandidateAvailability {
    CandidateAvailability {
        candidate_id: candidate_id.to_owned(),
        state: EnumValue::from(AvailabilityState::AVAILABILITY_STATE_UNAVAILABLE),
        ..Default::default()
    }
}
