use std::sync::Arc;

use axum::{
    extract::{Json, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::Deserialize;

use crate::{
    auth::check_admin,
    db,
    state::{AppState, PendingOp},
};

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

/// `POST /candidates/:from/merge-into/:to` — le candidat `from` se rallie à `to` :
/// ses votes sont transférés à `to` (aucun vote perdu), puis `from` est supprimé.
///
/// Exige que la coupure manuelle soit active (`POST /admin/blackout {"enabled": true}`) :
/// aucun vote ne peut alors arriver pendant l'opération, ce qui évite de recréer
/// `from` par une écriture concurrente. À lever ensuite.
pub async fn merge_candidate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((from, to)): Path<(String, String)>,
) -> impl IntoResponse {
    if !check_admin(&headers, &state.admin_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }

    if from == to {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "from and to must differ"})),
        )
            .into_response();
    }

    if !state.counts.contains_key(&from) || !state.counts.contains_key(&to) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "candidate not found"})),
        )
            .into_response();
    }

    if !state.blackout.manual() {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "blackout required",
                "hint": "activer la coupure (POST /admin/blackout {\"enabled\": true}) avant la fusion, puis la lever",
            })),
        )
            .into_response();
    }

    // Sérialise avec le flush périodique pendant toute l'opération.
    let _flush_guard = state.flush_lock.lock().await;

    // 1. Persiste d'abord les écritures en attente, en redirigeant celles qui visent `from`
    //    (sinon un Upsert tardif recréerait `from` en base).
    let ops: Vec<PendingOp> = std::mem::take(&mut *state.pending.lock().await)
        .into_iter()
        .map(|op| match op {
            PendingOp::Upsert(phone, c) if c == from => PendingOp::Upsert(phone, to.clone()),
            other => other,
        })
        .collect();
    if let Err(e) = db::flush(&state.db, &ops).await {
        tracing::error!("Fusion annulée, flush impossible : {}", e);
        let mut pending = state.pending.lock().await;
        let newer = std::mem::take(&mut *pending);
        *pending = ops;
        pending.extend(newer);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": "db error"})),
        )
            .into_response();
    }

    // 2. Transfert en base (transaction unique).
    let moved_db = match db::merge_candidate(&state.db, &from, &to).await {
        Ok(n) => n,
        Err(e) => {
            tracing::error!("DB error merging candidate: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "db error"})),
            )
                .into_response();
        }
    };

    // 3. Aligne la RAM (source de vérité pour les lectures).
    let mut moved: i64 = 0;
    for mut entry in state.votes.iter_mut() {
        if entry.value() == &from {
            *entry.value_mut() = to.clone();
            moved += 1;
        }
    }
    state.counts.entry(to.clone()).and_modify(|v| *v += moved).or_insert(moved);
    state.counts.remove(&from);

    if moved as u64 != moved_db {
        tracing::error!("Fusion {} → {} : {} votes en RAM, {} en base", from, to, moved, moved_db);
    }
    tracing::warn!("Candidat {} fusionné dans {} ({} vote(s) transféré(s))", from, to, moved);

    (
        StatusCode::OK,
        Json(serde_json::json!({"status": "merged", "from": from, "to": to, "votes_moved": moved})),
    )
        .into_response()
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
