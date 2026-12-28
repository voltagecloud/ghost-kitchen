//! A single channel decision for the authenticated Paseo gateway.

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

pub(crate) const PATH: &str = "/paseo/linked-read";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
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
    let (tenant, gateway) =
        match super::bridge::authenticate_member_post(&state, &slot, &headers, PATH, &body).await {
            Ok(member) => member,
            Err(response) => return response,
        };
    let Ok(Check {
        owner,
        channel,
        request,
    }) = serde_json::from_slice(&body)
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match state
        .db
        .authorize_linked_read(tenant.community(), owner, gateway, channel)
        .await
    {
        Ok(()) => (
            [(CACHE_CONTROL, "no-store")],
            Json(
                serde_json::json!({"owner":owner,"gateway":gateway,"channel":channel,
                "request":request,"allowed":true}),
            ),
        )
            .into_response(),
        Err(buzz_db::DbError::AccessDenied(_) | buzz_db::DbError::ChannelNotFound(_)) => {
            StatusCode::FORBIDDEN.into_response()
        }
        Err(error) => super::db_read_error("linked read", &error).into_response(),
    }
}
