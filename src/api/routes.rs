//! Axum router composition, middleware layering, and static/auth/API routes.

use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use tower_http::trace::TraceLayer;

use crate::api::handlers;
use crate::auth::{CsrfTokens, Login};
use crate::config::{ConfigError, StudioConfig};
use crate::error::StudioError;
use crate::middleware::security::{
    HostGuardState, LoginGuardState, host_guard_middleware, login_guard_middleware, require_writer,
};
use crate::providers::Providers;
use crate::services::Studio;

pub const CONSOLE_PATH: &str = "/studio";

#[derive(Clone)]
pub struct AppState {
    pub config: StudioConfig,
    pub studio: Arc<Studio>,
    pub csrf: CsrfTokens,
    pub login: Login,
}

async fn api_writer_guard(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if let Err(err) = require_writer(
        request.method(),
        request.headers(),
        &state.config,
        &state.csrf,
    ) {
        return err.into_response();
    }
    next.run(request).await
}

/// Build the complete Studio Axum router + shared state.
pub fn build_app(
    config: StudioConfig,
    providers: Option<Providers>,
) -> Result<(Router, AppState), ConfigError> {
    let login = Login::open(&config.data_root).map_err(|e| ConfigError::new(e.to_string()))?;
    let login_enabled = login
        .enabled()
        .map_err(|e| ConfigError::new(e.to_string()))?;
    if config.public_origin.is_some() && !login_enabled {
        return Err(ConfigError::new(
            "Set the Studio login with --set-login before enabling a public origin.",
        ));
    }
    let studio = Studio::new(config.clone(), providers)
        .map_err(|e: StudioError| ConfigError::new(e.message))?;
    let csrf = CsrfTokens::from_store(&studio.store)
        .map_err(|e: StudioError| ConfigError::new(e.message))?;

    let state = AppState {
        config: config.clone(),
        studio,
        csrf,
        login: login.clone(),
    };

    let api_router = Router::new()
        .route("/session", get(handlers::session))
        .route("/engine", get(handlers::engine_info))
        .route("/starters", get(handlers::starters))
        .route(
            "/projects",
            get(handlers::list_projects).post(handlers::create_project),
        )
        .route(
            "/projects/import",
            post(handlers::import_project).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/projects/{project_id}",
            get(handlers::get_project)
                .patch(handlers::rename_project)
                .delete(handlers::delete_project),
        )
        // plan
        .route(
            "/projects/{project_id}/plan/validate",
            post(handlers::validate_plan),
        )
        .route("/projects/{project_id}/plan", put(handlers::save_plan))
        .route(
            "/projects/{project_id}/plan/draft",
            post(handlers::draft_plan),
        )
        // render
        .route(
            "/projects/{project_id}/render/prepare",
            post(handlers::prepare),
        )
        .route(
            "/projects/{project_id}/render/jobs/{job_id}/upload",
            post(handlers::upload_raster).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/projects/{project_id}/render/jobs/{job_id}/render",
            post(handlers::render_job),
        )
        .route(
            "/projects/{project_id}/render/ready",
            post(handlers::render_ready),
        )
        .route(
            "/projects/{project_id}/render/jobs/{job_id}/candidate/approve",
            post(handlers::approve_candidate),
        )
        .route(
            "/projects/{project_id}/render/jobs/{job_id}/candidate",
            delete(handlers::discard_candidate),
        )
        .route(
            "/projects/{project_id}/render/jobs/{job_id}/candidate.png",
            get(handlers::candidate_png),
        )
        // review
        .route(
            "/projects/{project_id}/panels/{panel_id}/review",
            get(handlers::panel_review_context).post(handlers::review_panel),
        )
        .route(
            "/projects/{project_id}/panels/{panel_id}/review/auto",
            post(handlers::auto_review_panel),
        )
        .route(
            "/projects/{project_id}/pages/compose",
            post(handlers::compose),
        )
        .route(
            "/projects/{project_id}/pages/{number}/review",
            get(handlers::page_review_context).post(handlers::review_page),
        )
        .route(
            "/projects/{project_id}/pages/{number}/review/auto",
            post(handlers::auto_review_page),
        )
        .route("/projects/{project_id}/finalize", post(handlers::finalize))
        .route(
            "/projects/{project_id}/exports/archive",
            post(handlers::export_archive),
        )
        // files, thumbs, runs, activity, validation
        .route(
            "/projects/{project_id}/files/{*relative}",
            get(handlers::project_file),
        )
        .route(
            "/projects/{project_id}/thumb/{*relative}",
            get(handlers::thumbnail),
        )
        .route(
            "/projects/{project_id}/runs/{run_id}",
            get(handlers::get_run),
        )
        .route("/projects/{project_id}/activity", get(handlers::activity))
        .route(
            "/projects/{project_id}/validation",
            get(handlers::validation),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api_writer_guard,
        ));

    let host_guard = HostGuardState {
        allowed_hosts: config.allowed_hosts(),
    };
    let login_guard = LoginGuardState {
        login,
        require_session: config.public_origin.is_some(),
    };

    let login_router = Router::new()
        .route("/login", get(handlers::show_login).post(handlers::sign_in))
        .layer(DefaultBodyLimit::max(handlers::MAX_LOGIN_BODY_BYTES));

    let router = Router::new()
        .route("/healthz", get(handlers::healthz))
        .merge(login_router)
        .route("/logout", post(handlers::sign_out))
        .route("/", get(handlers::landing))
        .route(CONSOLE_PATH, get(handlers::console_redirect))
        .route("/studio/", get(handlers::console_root))
        .route("/studio/{*route}", get(handlers::console_deep))
        .route("/assets/{*path}", get(handlers::static_asset))
        .nest("/api", api_router)
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(
            login_guard,
            login_guard_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            host_guard,
            host_guard_middleware,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());

    Ok((router, state))
}
