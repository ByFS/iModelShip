//! Router assembly: binds the REST API, SSE endpoint, and the frontend to
//! the shared state.
//!
//! Three trees, three auth models:
//! - public: the static frontend and `POST /api/login`
//! - management: every session-cookie endpoint, behind `require_session`
//! - agent data plane: `/api/agent/*`, behind the Bearer-token middleware
//!
//! Keeping the login route outside the session layer is what makes the
//! first login possible; keeping the agent routes outside it keeps the
//! machine-to-machine data plane on its own credential.

use axum::middleware;
use axum::routing::{delete, get, post};
use axum::Router;

use crate::api::{agent_api, agents, auth, events, models, status, tasks};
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

    // Login and the static frontend must stay reachable without a session
    let public = Router::new()
        .route("/", get(crate::frontend::serve))
        .route("/api/login", post(auth::login))
        .with_state(state.clone());

    // Every other REST endpoint is management-plane: the session gate
    // runs before the handler, so a newly added route cannot silently
    // ship unauthenticated
    let management = Router::new()
        .route("/api/logout", post(auth::logout))
        .route("/api/me", get(auth::me))
        .route("/api/me/password", post(auth::change_password))
        .route("/api/users", get(auth::list_users).post(auth::create_user))
        .route("/api/users/{id}", delete(auth::delete_user))
        .route("/api/users/{id}/role", post(auth::change_role))
        .route("/api/models", get(models::list_models))
        .route(
            "/api/models/{author}/{name}/history",
            get(models::model_history),
        )
        .route("/api/agents", get(agents::list_agents))
        .route(
            "/api/agent-tokens",
            get(agents::list_agent_tokens).post(agents::create_agent_token),
        )
        .route(
            "/api/agent-tokens/{id}/revoke",
            post(agents::revoke_agent_token),
        )
        .route("/api/agent-tokens/{id}", delete(agents::delete_agent_token))
        .route("/api/status", get(status::status))
        .route(
            "/api/tasks",
            get(tasks::list_tasks).post(tasks::create_task),
        )
        .route(
            "/api/tasks/{id}",
            get(tasks::get_task).delete(tasks::delete_task),
        )
        .route("/api/tasks/{id}/cancel", post(tasks::cancel_task))
        .route("/api/tasks/prune", post(tasks::prune_tasks))
        .route("/api/events", get(events::events))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_session,
        ))
        .with_state(state);

    public.merge(management).merge(agent_api)
}
