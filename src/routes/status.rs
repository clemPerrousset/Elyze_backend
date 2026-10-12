use std::sync::Arc;

use axum::{
    extract::{Json, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::Utc;
use serde::Deserialize;

use crate::{
    auth::check_admin,
    blackout::{BlackoutStatus, MANUAL_SETTING_KEY},
    db,
    state::AppState,
};

/// Toujours accessible (y compris pendant une coupure) : permet aux apps
/// d'afficher un message clair plutôt qu'une erreur réseau.
pub async fn get_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (blackout, until) = match state.blackout.status_at(Utc::now()) {
        BlackoutStatus::Inactive => (false, None),
        BlackoutStatus::Active { until } => (true, until.map(|u| u.timestamp())),
    };
    Json(serde_json::json!({
        "blackout": blackout,
        "until": until,
        "manual": state.blackout.manual(),
    }))
}

#[derive(Deserialize)]
pub struct SetBlackoutRequest {
    pub enabled: bool,
}

/// Interrupteur manuel, persisté en base (survit aux redémarrages).
pub async fn set_blackout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SetBlackoutRequest>,
) -> impl IntoResponse {
    if !check_admin(&headers, &state.admin_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }

    let value = if req.enabled { "1" } else { "0" };
    if let Err(e) = db::set_setting(&state.db, MANUAL_SETTING_KEY, value).await {
        tracing::error!("DB error saving blackout switch: {}", e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "db error"})),
        )
            .into_response();
    }
    state.blackout.set_manual(req.enabled);
    tracing::warn!("Coupure manuelle {}", if req.enabled { "ACTIVÉE" } else { "désactivée" });

    (
        StatusCode::OK,
        Json(serde_json::json!({"status": "ok", "manual": req.enabled})),
    )
        .into_response()
}
