use std::sync::Arc;

use axum::{
    extract::{Json, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;

use crate::{auth::check_admin, state::AppState};

#[derive(Deserialize)]
pub struct AddCandidateRequest {
    pub id: String,
}

pub async fn add_candidate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<AddCandidateRequest>,
) -> impl IntoResponse {
    if !check_admin(&headers, &state.admin_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }

    if req.id.is_empty() || req.id.len() > 64 {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "id must be 1-64 chars"})),
        )
            .into_response();
    }

    match sqlx::query("INSERT OR IGNORE INTO candidates (id) VALUES (?)")
        .bind(&req.id)
        .execute(&state.db)
        .await
    {
        Ok(result) if result.rows_affected() > 0 => {
            state.counts.insert(req.id, 0);
            (
                StatusCode::CREATED,
                Json(serde_json::json!({"status": "created"})),
            )
                .into_response()
        }
        Ok(_) => (
            StatusCode::OK,
            Json(serde_json::json!({"status": "already_exists"})),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("DB error adding candidate: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "db error"})),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct DeleteCandidateQuery {
    /// Obligatoire pour supprimer un candidat qui a encore des votes :
    /// la suppression efface aussi ces votes (ON DELETE CASCADE), sans retour possible.
    #[serde(default)]
    force: bool,
}

pub async fn delete_candidate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<DeleteCandidateQuery>,
) -> impl IntoResponse {
    if !check_admin(&headers, &state.admin_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }

    let votes = state.counts.get(&id).map(|v| *v).unwrap_or(0);
    if votes > 0 && !params.force {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "candidate has votes",
                "votes": votes,
                "hint": "ajouter ?force=true pour supprimer le candidat ET ses votes (irréversible)",
            })),
        )
            .into_response();
    }

    match sqlx::query("DELETE FROM candidates WHERE id = ?")
        .bind(&id)
        .execute(&state.db)
        .await
    {
        Ok(result) if result.rows_affected() > 0 => {
            state.counts.remove(&id);
            // Garde la RAM alignée sur la cascade SQLite.
            state.votes.retain(|_, candidate_id| candidate_id != &id);
            tracing::warn!("Candidat {} supprimé avec {} vote(s)", id, votes);
            (
                StatusCode::OK,
                Json(serde_json::json!({"status": "deleted", "votes_deleted": votes})),
            )
                .into_response()
        }
        Ok(_) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "candidate not found"})),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("DB error deleting candidate: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "db error"})),
            )
                .into_response()
        }
    }
}
