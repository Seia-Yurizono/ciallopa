//! `/admin/v1/users*`: list (every role; root only sees itself) and root-only create, role
//! change, password reset and deletion of admin / viewer users.
// Guards return the ready-made HTTP error; it is built once per refused request.
#![allow(clippy::result_large_err)]
use crate::http::err;
use crate::session::{parse, AuthUser, Sessions};
use crate::users::{self, Role, UserError};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

type StateRef = Arc<Sessions>;

fn db_error(e: UserError) -> Response {
    match e {
        UserError::Conflict => err(StatusCode::CONFLICT, "username already exists"),
        UserError::NotFound => not_found(),
        e => {
            tracing::error!(error = %e, "users database write failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "users database unavailable",
            )
        }
    }
}

fn not_found() -> Response {
    err(StatusCode::NOT_FOUND, "unknown user")
}

fn audit(user: &AuthUser, action: &str, target: &str) {
    tracing::info!(target: "ciallopa::audit", action, actor = %user.username, user = %target, "management user changed");
}

/// `admin` or `viewer`; root is never created or assigned through the API.
fn assignable(role: Role) -> Result<Role, Response> {
    match role {
        Role::Root => Err(err(StatusCode::BAD_REQUEST, "role must be admin or viewer")),
        r => Ok(r),
    }
}

async fn list(State(s): State<StateRef>, Extension(user): Extension<AuthUser>) -> Response {
    let store = match s.users.get() {
        Ok(store) => store,
        Err(e) => return db_error(e),
    };
    match store.list(user.role == Role::Root) {
        Ok(users) => Json(json!({"users": users})).into_response(),
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewUser {
    username: String,
    role: Role,
}

async fn create(
    State(s): State<StateRef>,
    Extension(user): Extension<AuthUser>,
    body: Bytes,
) -> Response {
    let body: NewUser = match parse(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let role = match assignable(body.role) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let Some(name) = users::normalize_username(&body.username) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid username: 1-32 characters of a-z, 0-9, '.', '_' or '-'",
        );
    };
    let store = match s.users.get() {
        Ok(store) => store,
        Err(e) => return db_error(e),
    };
    let password = users::generate_password();
    let hash = users::hash_password(password.clone()).await;
    match store.insert(&name, role, &hash) {
        Ok((_, _, view)) => {
            audit(&user, "user-add", &name);
            (
                StatusCode::CREATED,
                Json(json!({"ok": true, "user": view, "generated_password": password})),
            )
                .into_response()
        }
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleChange {
    role: Role,
}

async fn change_role(
    State(s): State<StateRef>,
    Extension(user): Extension<AuthUser>,
    Path(target): Path<String>,
    body: Bytes,
) -> Response {
    let body: RoleChange = match parse(&body) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let role = match assignable(body.role) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let Some(name) = users::normalize_username(&target) else {
        return not_found();
    };
    let store = match s.users.get() {
        Ok(store) => store,
        Err(e) => return db_error(e),
    };
    // The epoch stays: open sessions follow the new role on their next request.
    match store.set_role(&name, role) {
        Ok(view) => {
            audit(&user, "user-role", &name);
            Json(json!({"ok": true, "user": view})).into_response()
        }
        Err(UserError::RootTarget) => err(StatusCode::BAD_REQUEST, "cannot modify root role"),
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    confirm: String,
}

/// Target name from the path, after `confirm` (trimmed, ASCII-lowercased) names it too.
fn confirmed(target: &str, body: &[u8]) -> Result<Option<String>, Response> {
    let body: Confirm = parse(body)?;
    let name = users::normalize_username(target);
    let confirm = body.confirm.trim().to_ascii_lowercase();
    match &name {
        Some(n) if *n == confirm => Ok(name),
        None if target.trim().to_ascii_lowercase() == confirm => Ok(None),
        _ => Err(err(
            StatusCode::BAD_REQUEST,
            "confirm must repeat the username",
        )),
    }
}

async fn reset_password(
    State(s): State<StateRef>,
    Extension(user): Extension<AuthUser>,
    Path(target): Path<String>,
    body: Bytes,
) -> Response {
    let name = match confirmed(&target, &body) {
        Ok(Some(name)) => name,
        Ok(None) => return not_found(),
        Err(r) => return r,
    };
    let store = match s.users.get() {
        Ok(store) => store,
        Err(e) => return db_error(e),
    };
    let password = users::generate_password();
    let hash = users::hash_password(password.clone()).await;
    match store.reset_password(&name, &hash) {
        Ok(id) => {
            s.evict_user(id, None);
            audit(&user, "user-reset-password", &name);
            Json(json!({"ok": true, "username": name, "generated_password": password}))
                .into_response()
        }
        Err(UserError::RootTarget) => err(
            StatusCode::BAD_REQUEST,
            "use /admin/v1/session/password or ciallopa root-password",
        ),
        Err(e) => db_error(e),
    }
}

async fn delete(
    State(s): State<StateRef>,
    Extension(user): Extension<AuthUser>,
    Path(target): Path<String>,
    body: Bytes,
) -> Response {
    let name = match confirmed(&target, &body) {
        Ok(Some(name)) => name,
        Ok(None) => return not_found(),
        Err(r) => return r,
    };
    let store = match s.users.get() {
        Ok(store) => store,
        Err(e) => return db_error(e),
    };
    match store.delete(&name) {
        Ok(id) => {
            s.evict_user(id, None);
            audit(&user, "user-delete", &name);
            Json(json!({"ok": true})).into_response()
        }
        Err(UserError::RootTarget) => err(StatusCode::BAD_REQUEST, "cannot delete root"),
        Err(e) => db_error(e),
    }
}

pub(crate) fn routes(s: StateRef) -> Router {
    Router::new()
        .route("/admin/v1/users", get(list).post(create))
        .route(
            "/admin/v1/users/{username}",
            patch(change_role).delete(delete),
        )
        .route(
            "/admin/v1/users/{username}/reset-password",
            post(reset_password),
        )
        .with_state(s)
}
