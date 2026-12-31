//! Session and user-management API: login/logout/me, plus admin user CRUD.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use axum_extra::extract::cookie::{Cookie, PrivateCookieJar, SameSite};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth as pw;
use crate::state::AppState;

/// The current logged-in user, read from the `session` private cookie.
#[derive(Debug, Clone)]
pub struct Session {
    pub id: i64,
    pub name: String,
    pub role: String,
}

/// Extract the session cookie into a `Session`, or return a 401.
pub fn session_from(jar: &PrivateCookieJar) -> Result<Session, StatusCode> {
    let raw = jar.get("session").ok_or(StatusCode::UNAUTHORIZED)?;
    let v: Value = serde_json::from_str(raw.value()).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let id = v
        .get("id")
        .and_then(|x| x.as_i64())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_string();
    let role = v
        .get("role")
        .and_then(|x| x.as_str())
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_string();
    Ok(Session { id, name, role })
}

pub(crate) fn require_admin(s: &Session) -> Result<(), StatusCode> {
    if s.role == "admin" {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

/// Wrap a handler response so the (possibly mutated) cookie jar is committed
/// to the response. Handlers return `(PrivateCookieJar, Response)`.
pub fn commit(jar: PrivateCookieJar, resp: impl IntoResponse) -> Response {
    (jar, resp).into_response()
}

/// Session gate for the management plane: every route mounted with this
/// middleware rejects requests without a valid `session` cookie before
/// the handler runs. Handlers keep their own role checks (admin-only
/// endpoints); this layer only answers "is anyone logged in?".
///
/// The public routes (static frontend, `POST /api/login`) and the
/// token-gated `/api/agent/*` data plane are mounted outside it.
pub async fn require_session(
    State(st): State<AppState>,
    headers: axum::http::HeaderMap,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let jar = PrivateCookieJar::from_headers(&headers, st.cookie_key.clone());
    match session_from(&jar) {
        Ok(_) => next.run(req).await,
        Err(code) => (code, Json(json!({"error": "unauthorized"}))).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct Login {
    pub name: String,
    pub pass: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateUser {
    pub name: String,
    pub role: String,
    pub pass: String,
}

#[derive(Debug, Deserialize)]
pub struct ChangeRole {
    pub role: String,
}

#[derive(Debug, Deserialize)]
pub struct ChangePassword {
    pub old_pass: String,
    pub new_pass: String,
}

fn role_or_default(role: &str) -> String {
    if role == "admin" {
        "admin".to_string()
    } else {
        "user".to_string()
    }
}

/// `POST /api/login`
pub async fn login(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Json(body): Json<Login>,
) -> Response {
    let db = st.db.lock().unwrap();
    let Some((id, role, hash)) = db.get_user(&body.name) else {
        return commit(
            jar,
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "bad credentials"})),
            ),
        );
    };
    drop(db);
    if !pw::verify_password(&body.pass, &hash) {
        return commit(
            jar,
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "bad credentials"})),
            ),
        );
    }
    let payload = json!({"id": id, "name": body.name, "role": role});
    // HttpOnly keeps the signed session out of document.cookie (XSS
    // cannot exfiltrate it); SameSite=Lax still sends it on the
    // top-level navigation to the UI but not on cross-site POSTs.
    // Secure is intentionally omitted: the documented deployment is
    // plain HTTP; add it once the dispatcher is served over TLS.
    let cookie = Cookie::build(("session", payload.to_string()))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .build();
    let jar = jar.add(cookie);
    commit(
        jar,
        Json(json!({"name": payload["name"], "role": payload["role"]})),
    )
}

/// `POST /api/logout`
pub async fn logout(jar: PrivateCookieJar) -> Response {
    // The removal cookie must carry the same attributes login wrote —
    // above all Path=/: to the browser a cookie without Path is a
    // different cookie, so the stored session stays behind and a reload
    // restores the login state
    let jar = jar.remove(
        Cookie::build(("session", ""))
            .path("/")
            .http_only(true)
            .same_site(SameSite::Lax)
            .build(),
    );
    commit(jar, StatusCode::NO_CONTENT)
}

/// `GET /api/me`
pub async fn me(jar: PrivateCookieJar) -> Response {
    match session_from(&jar) {
        Ok(s) => commit(
            jar,
            Json(json!({"id": s.id, "name": s.name, "role": s.role})),
        ),
        Err(code) => commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    }
}

/// `GET /api/users` (admin only)
pub async fn list_users(State(st): State<AppState>, jar: PrivateCookieJar) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&s) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let db = st.db.lock().unwrap();
    let users: Vec<Value> = db
        .list_users()
        .into_iter()
        .map(|(id, name, role)| json!({"id": id, "name": name, "role": role}))
        .collect();
    commit(jar, Json(users))
}

/// `POST /api/users` (admin only)
pub async fn create_user(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Json(body): Json<CreateUser>,
) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&s) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let mut db = st.db.lock().unwrap();
    let role = role_or_default(&body.role);
    let hash = pw::hash_password(&body.pass);
    if db.insert_user(&body.name, &role, &hash) {
        commit(
            jar,
            (
                StatusCode::CREATED,
                Json(json!({"name": body.name, "role": role})),
            ),
        )
    } else {
        commit(
            jar,
            (StatusCode::CONFLICT, Json(json!({"error": "name taken"}))),
        )
    }
}

/// `DELETE /api/users/{id}` (admin only; last admin is protected)
pub async fn delete_user(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(id): Path<i64>,
) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&s) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let mut db = st.db.lock().unwrap();
    // Guard: cannot delete the last remaining admin.
    let admins = db
        .list_users()
        .into_iter()
        .filter(|(_, _, r)| r == "admin")
        .count();
    let Some((_, role, _)) = db.get_user_by_id(id) else {
        return commit(
            jar,
            (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))),
        );
    };
    if role == "admin" && admins <= 1 {
        return commit(
            jar,
            (
                StatusCode::CONFLICT,
                Json(json!({"error": "cannot delete last admin"})),
            ),
        );
    }
    if db.delete_user(id).is_ok() {
        commit(jar, StatusCode::NO_CONTENT)
    } else {
        commit(
            jar,
            (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))),
        )
    }
}

/// `POST /api/users/{id}/role` (admin only; last admin is protected)
pub async fn change_role(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Path(id): Path<i64>,
    Json(body): Json<ChangeRole>,
) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    if let Err(code) = require_admin(&s) {
        return commit(jar, (code, Json(json!({"error": "forbidden"}))));
    }
    let mut db = st.db.lock().unwrap();
    let role = role_or_default(&body.role);
    let Some((_, cur_role, _)) = db.get_user_by_id(id) else {
        return commit(
            jar,
            (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))),
        );
    };
    // Demoting the last admin is refused.
    if cur_role == "admin" && role != "admin" {
        let admins = db
            .list_users()
            .into_iter()
            .filter(|(_, _, r)| r == "admin")
            .count();
        if admins <= 1 {
            return commit(
                jar,
                (
                    StatusCode::CONFLICT,
                    Json(json!({"error": "cannot demote last admin"})),
                ),
            );
        }
    }
    if db.set_user_role(id, &role).is_ok() {
        commit(jar, StatusCode::NO_CONTENT)
    } else {
        commit(
            jar,
            (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))),
        )
    }
}

/// `POST /api/me/password` (any logged-in user)
pub async fn change_password(
    State(st): State<AppState>,
    jar: PrivateCookieJar,
    Json(body): Json<ChangePassword>,
) -> Response {
    let s = match session_from(&jar) {
        Ok(s) => s,
        Err(code) => return commit(jar, (code, Json(json!({"error": "unauthorized"})))),
    };
    let db = st.db.lock().unwrap();
    let Some((_, _, cur_hash)) = db.get_user(&s.name) else {
        return commit(
            jar,
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "unauthorized"})),
            ),
        );
    };
    drop(db);
    if !pw::verify_password(&body.old_pass, &cur_hash) {
        return commit(
            jar,
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "wrong old password"})),
            ),
        );
    }
    let mut db = st.db.lock().unwrap();
    let hash = pw::hash_password(&body.new_pass);
    let _ = db.set_user_password(s.id, &hash);
    commit(jar, StatusCode::NO_CONTENT)
}
