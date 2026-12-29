//! A single channel decision for the authenticated delegate.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header::CACHE_CONTROL, HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
};
use nostr::PublicKey;
use serde::Deserialize;
use uuid::Uuid;

use crate::{access::AccessSlot, state::AppState};

pub(crate) const PATH: &str = "/channels/delegated-access";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegatedChannelAccess {
    owner: PublicKey,
    channel: Uuid,
    request: Uuid,
}

pub(crate) async fn authorize(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // [FI-TRACE-HTTP-INGRESS]
    let (tenant, delegate) =
        match super::bridge::authenticate_member_post(&state, &slot, &headers, PATH, &body).await {
            Ok(member) => member,
            Err(response) => return response,
        };
    // Serde also accepts positional arrays for structs. Keep the original
    // bytes for deserialization so duplicate fields remain visible.
    if !body.trim_ascii_start().starts_with(b"{") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(DelegatedChannelAccess {
        owner,
        channel,
        request,
    }) = serde_json::from_slice(&body)
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match state
        .db
        .authorize_delegated_channel_access(tenant.community(), owner, delegate, channel)
        .await
    {
        Ok(()) => (
            [(CACHE_CONTROL, "no-store")],
            Json(
                serde_json::json!({"owner":owner,"gateway":delegate,"channel":channel,
                "request":request,"allowed":true}),
            ),
        )
            .into_response(),
        Err(buzz_db::DbError::AccessDenied(_) | buzz_db::DbError::ChannelNotFound(_)) => {
            StatusCode::FORBIDDEN.into_response()
        }
        Err(error) => super::db_read_error("delegated channel access", &error).into_response(),
    }
}
