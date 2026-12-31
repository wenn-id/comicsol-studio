pub mod client;
pub mod gateway;
pub mod protocol;

pub use client::{
    DEFAULT_CLI_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, MAX_FRAME_BYTES, NativeClient, client_for,
    close_all_clients, close_data_root, probe_binary, resolve_binary, run_cli,
};
pub use gateway::{
    DEFAULT_STYLE, IDENTITY_PACK_FILE, JobBrief, META_HANDSHAKE_TIMEOUT, PAGE_HEIGHT,
    PAGE_REVIEW_METHOD, PAGE_WIDTH, PANEL_REVIEW_METHOD, PLAN_FILES,
    SUPPORTED_ENGINE_VERSION_PREFIX, SUPPORTED_PROTOCOL_VERSION, accept_raster, archive_suffix,
    authored_prompts, check_catalog, compose_pages, contained, engine_events, engine_version,
    exists, export_archive, finalize, fingerprint, identity_pack, import_archive, init_project,
    init_starter, inspect_generation, job_brief, job_briefs, layouts, manifest,
    page_review_context, page_size, pages_reviewed, panel_decision, panel_decision_with_stale,
    panel_review_context, panels_accepted, plan_documents, prepare_generation, publish_page_review,
    publish_panel_review, publish_plan, read_bytes, read_json, stale_panel_ids, starter_documents,
    starters, status_summary, storyboard_panels, utc_now, validate, validate_plan,
    verify_engine_binary, verify_engine_ready,
};
pub use protocol::{EngineError, NativeGatewayError, canonical_bytes};
