//! Router assembly: binds the REST API, SSE endpoint, and the frontend to
//! the shared state.

use axum::middleware;
use axum::routing::{delete, get, post};
use axum::Router;

use crate::api::{agent_api, agents, auth, events, models, source, status, tasks};
use crate::state::AppState;

/// Build the axum router for the ims service.
pub fn router(state: AppState) -> Router {
    // Agent data plane, token-gated by its own middleware
    let agent_api = Router::new()
        .route("/api/agent/claim", post(agent_api::claim))
        .route("/api/agent/tasks/{id}/report", post(agent_api::report))
        .route("/api/agent/catalog", post(agent_api::catalog))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            agent_api::require_agent_token,
        ))
        .with_state(state.clone());

    Router::new()
        .route("/", get(crate::frontend::serve))
        .route("/api/login", post(auth::login))
        .route("/api/logout", post(auth::logout))
        .route("/api/me", get(auth::me))
        .route("/api/me/password", post(auth::change_password))
        .route("/api/users", get(auth::list_users).post(auth::create_user))
        .route("/api/users/{id}", delete(auth::delete_user))
        .route("/api/users/{id}/role", post(auth::change_role))
        .route("/api/models", get(models::list_models))
        .route("/api/agents", get(agents::list_agents))
        .route("/api/agent-tokens", get(agents::list_agent_tokens).post(agents::create_agent_token))
        .route("/api/agent-tokens/{id}/revoke", post(agents::revoke_agent_token))
        .route("/api/status", get(status::status))
        .route(
            "/api/source-credential",
            get(source::get_source_credential).post(source::save_source_credential),
        )
        .route("/api/source-credential/test", post(source::test_source_credential))
        .route("/api/tasks", get(tasks::list_tasks).post(tasks::create_task))
        .route("/api/tasks/{id}", get(tasks::get_task))
        .route("/api/tasks/{id}/cancel", post(tasks::cancel_task))
        .route("/api/events", get(events::events))
        .merge(agent_api)
        .with_state(state)
}
