use std::sync::Arc;

use axum::{
    middleware::from_fn_with_state,
    routing::{delete, get, post},
    Router,
};

use crate::{blackout, rate_limit, state::AppState};

mod candidates;
mod status;
mod vote;

pub fn create_router(state: Arc<AppState>) -> Router {
    let vote_routes = Router::new()
        .route("/vote", post(vote::post_vote))
        .route_layer(from_fn_with_state(state.clone(), rate_limit::limit_vote));

    let public_routes = Router::new()
        .route("/votes", get(vote::get_votes))
        .route("/votes/history", get(vote::get_history))
        .route("/votes/:phone_id", get(vote::get_my_vote));

    // Coupées pendant les scrutins (503) — voir src/blackout.rs.
    let blackout_guarded = vote_routes
        .merge(public_routes)
        .route_layer(from_fn_with_state(state.clone(), blackout::guard));

    // Admin et /status restent accessibles pendant une coupure.
    let admin_routes = Router::new()
        .route("/candidates", post(candidates::add_candidate))
        .route("/candidates/:id", delete(candidates::delete_candidate))
        .route("/candidates/:from/merge-into/:to", post(candidates::merge_candidate))
        .route("/admin/blackout", post(status::set_blackout))
        .route_layer(from_fn_with_state(state.clone(), rate_limit::limit_admin));

    let status_routes = Router::new().route("/status", get(status::get_status));

    blackout_guarded
        .merge(admin_routes)
        .merge(status_routes)
        .with_state(state)
}
