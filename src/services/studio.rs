//! Studio's application layer: projects, revisions, background runs, and every creator action.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use parking_lot::{Mutex, ReentrantMutex};
use rand::RngCore;
use rand::rngs::OsRng;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::config::StudioConfig;
use crate::database::{ProjectRow, RunRecord, Store};
use crate::engine::{self, EngineError};
use crate::error::StudioError;
use crate::providers::planning::{PlanRequest, draft_plan};
use crate::providers::{ProviderError, Providers, review_page, review_panel};
use crate::services::rasters;

pub const LANGUAGE_MAX: usize = 35;
pub const TITLE_MAX: usize = 120;
pub const SOURCE_MAX_BYTES: usize = 200 * 1024;
pub const SERVABLE_PREFIXES: &[&str] = &[
    "panels/",
    "references/",
    "pages/",
    "exports/",
    "qa/report.md",
];
pub const SERVABLE_SUFFIXES: &[&str] = &[".png", ".pdf", ".md"];
pub const THUMB_WIDTHS: &[u32] = &[240, 480, 960];
pub const CREATOR: &str = "creator";
pub const UPLOAD_EXECUTOR: &str = "comicsol-studio-upload";

fn job_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").expect("valid regex"))
}

type SnapshotKey = (i64, String, u64);

pub struct Studio {
    pub config: StudioConfig,
    pub store: Store,
    pub providers: Providers,
    locks: Mutex<HashMap<String, Arc<ReentrantMutex<()>>>>,
    snapshots: Mutex<HashMap<String, (SnapshotKey, Value)>>,
    worker_slots: Arc<tokio::sync::Semaphore>,
}

impl Studio {
    pub fn new(
        config: StudioConfig,
        providers: Option<Providers>,
    ) -> Result<Arc<Self>, StudioError> {
        Self::with_store_and_workers(config, None, providers, 2)
    }

    pub fn with_store_and_workers(
        config: StudioConfig,
        store: Option<Store>,
        providers: Option<Providers>,
        workers: usize,
    ) -> Result<Arc<Self>, StudioError> {
        for dir in [
            config.data_root.clone(),
            config.projects_root(),
            config.staging_root(),
            config.exports_root(),
            config.trash_root(),
            config.cache_root(),
        ] {
            fs::create_dir_all(&dir).map_err(|e| {
                StudioError::internal(format!("failed to create Studio directory: {e}"))
            })?;
        }
        let store = match store {
            Some(s) => s,
            None => Store::open(config.database_path())?,
        };
        let providers = providers.unwrap_or_else(|| Providers::from_keys(&config.keys));
        Ok(Arc::new(Self {
            config,
            store,
            providers,
            locks: Mutex::new(HashMap::new()),
            snapshots: Mutex::new(HashMap::new()),
            worker_slots: Arc::new(tokio::sync::Semaphore::new(workers.max(1))),
        }))
    }

    pub fn close(&self) {
        engine::close_data_root(&self.config.data_root);
    }

    // ------------------------------------------------------------------
    // Registry and revisions
    // ------------------------------------------------------------------

    fn lock_for(&self, project_id: &str) -> Arc<ReentrantMutex<()>> {
        let mut guard = self.locks.lock();
        guard
            .entry(project_id.to_string())
            .or_insert_with(|| Arc::new(ReentrantMutex::new(())))
            .clone()
    }

    fn row(&self, project_id: &str) -> Result<ProjectRow, StudioError> {
        if project_id.len() != 24 || !project_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(StudioError::not_found("project"));
        }
        self.store
            .get_project(project_id)?
            .ok_or_else(|| StudioError::not_found("project"))
    }

    fn root_for(&self, row: &ProjectRow) -> Result<PathBuf, StudioError> {
        let root = self.config.projects_root().join(&row.storage_name);
        if !root.join("project.json").is_file() {
            return Err(StudioError::new(
                StatusCode::GONE,
                "project_missing",
                "This project's files are no longer on disk.",
                None::<String>,
                vec![],
            ));
        }
        Ok(root)
    }

    fn sync(&self, project_id: &str, root: &Path) -> Result<i64, StudioError> {
        let token = engine::fingerprint(root).map_err(map_engine_error)?;
        self.store.sync_fingerprint(project_id, &token)
    }

    fn with_project<T, F>(
        &self,
        project_id: &str,
        expected: Option<i64>,
        action: F,
    ) -> Result<T, StudioError>
    where
        F: FnOnce(&Path) -> Result<T, StudioError>,
    {
        let row = self.row(project_id)?;
        let lock = self.lock_for(project_id);
        let _guard = lock.lock();
        let root = self.root_for(&row)?;
        let revision = self.sync(project_id, &root)?;
        if let Some(exp) = expected
            && exp != revision
        {
            return Err(StudioError::stale_revision(exp, revision));
        }
        let outcome = action(&root);
        self.snapshots.lock().remove(project_id);
        let sync_res = self.sync(project_id, &root);
        match outcome {
            Ok(value) => {
                sync_res?;
                Ok(value)
            }
            Err(err) => {
                let _ = sync_res;
                Err(err)
            }
        }
    }

    fn register(
        &self,
        root: &Path,
        title: &str,
        project_id: &str,
        key: Option<&str>,
    ) -> Result<String, StudioError> {
        let resolved_root = root
            .canonicalize()
            .map_err(|e| StudioError::internal(format!("cannot resolve project root: {e}")))?;
        let resolved_projects = self
            .config
            .projects_root()
            .canonicalize()
            .map_err(|e| StudioError::internal(format!("cannot resolve projects root: {e}")))?;
        let rel = resolved_root
            .strip_prefix(&resolved_projects)
            .map_err(|e| StudioError::internal(format!("project outside projects root: {e}")))?;
        let storage_name = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let fp = engine::fingerprint(&resolved_root).map_err(map_engine_error)?;
        self.store
            .register_project(project_id, &storage_name, title, &fp, key)
    }

    fn parse_idempotency_key(value: Option<&str>) -> Result<Option<String>, StudioError> {
        let Some(raw) = value else {
            return Ok(None);
        };
        let parsed = Uuid::parse_str(raw.trim())
            .map_err(|_| StudioError::invalid("The Idempotency-Key header must be a UUID."))?;
        Ok(Some(parsed.hyphenated().to_string()))
    }

    fn create_internal<F>(
        &self,
        key: Option<&str>,
        title: &str,
        build: F,
        event: &str,
    ) -> Result<Value, StudioError>
    where
        F: FnOnce(&Path) -> Result<PathBuf, EngineError>,
    {
        let normalized_key = Self::parse_idempotency_key(key)?;
        if let Some(ref k) = normalized_key
            && let Some(existing) = self.store.existing_creation(k)?
        {
            return self.project(&existing);
        }
        let mut rnd = [0u8; 12];
        OsRng.fill_bytes(&mut rnd);
        let project_id = hex::encode(rnd);
        let container = self.config.projects_root().join(&project_id);
        fs::create_dir(&container).map_err(|e| {
            StudioError::internal(format!("failed to create project container: {e}"))
        })?;

        let winner = match build(&container) {
            Ok(root) => match self.register(&root, title, &project_id, normalized_key.as_deref()) {
                Ok(w) => w,
                Err(err) => {
                    let _ = fs::remove_dir_all(&container);
                    return Err(err);
                }
            },
            Err(err) => {
                let _ = fs::remove_dir_all(&container);
                return Err(map_engine_error(err));
            }
        };

        if winner != project_id {
            let _ = fs::remove_dir_all(&container);
            return self.project(&winner);
        }
        self.store
            .add_event(&project_id, "project.created", event, None)?;
        self.project(&project_id)
    }

    // ------------------------------------------------------------------
    // Session-level information
    // ------------------------------------------------------------------

    pub fn capabilities(&self) -> Result<Value, StudioError> {
        let (width, height) = engine::page_size();
        Ok(json!({
            "engine": {
                "name": "comic-sol",
                "version": engine::engine_version().map_err(map_engine_error)?,
            },
            "providers": self.providers.describe(),
            "upload": {
                "maxBytes": rasters::MAX_UPLOAD_BYTES,
                "formats": ["png", "jpeg", "webp"],
            },
            "page": { "width": width, "height": height },
            "layouts": engine::layouts(),
            "checks": engine::check_catalog().map_err(map_engine_error)?,
            "archiveSuffix": engine::archive_suffix().map_err(map_engine_error)?,
            "limits": {
                "pages": [1, 4],
                "panels": 12,
                "sourceBytes": SOURCE_MAX_BYTES,
            },
        }))
    }

    pub fn starters(&self) -> Result<Vec<Value>, StudioError> {
        engine::starters().map_err(map_engine_error)
    }

    // ------------------------------------------------------------------
    // Projects
    // ------------------------------------------------------------------

    pub fn create_project(
        &self,
        payload: &Value,
        idempotency_key: Option<&str>,
    ) -> Result<Value, StudioError> {
        let Some(obj) = payload.as_object() else {
            return Err(StudioError::invalid("Send a JSON object."));
        };

        if let Some(starter_val) = obj.get("starter")
            && !starter_val.is_null()
        {
            if obj.len() > 1 {
                return Err(StudioError::invalid(
                    "A starter project takes no other fields.",
                ));
            }
            let Some(starter_id) = starter_val.as_str() else {
                return Err(StudioError::invalid(
                    "That starter is not in the engine catalog.",
                ));
            };
            let catalog = engine::starters().map_err(map_engine_error)?;
            let found = catalog
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(starter_id));
            let Some(entry) = found else {
                return Err(StudioError::invalid(
                    "That starter is not in the engine catalog.",
                ));
            };
            let title = entry
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(starter_id)
                .to_string();
            let event = format!("Started from the engine's {starter_id} starter.");
            return self.create_internal(
                idempotency_key,
                &title,
                |container| engine::init_starter(container, starter_id),
                &event,
            );
        }

        let allowed: HashSet<&str> = ["title", "prompt", "language", "mode", "pageCount"]
            .into_iter()
            .collect();
        for key in obj.keys() {
            if key == "starter" && obj.get(key).is_some_and(Value::is_null) {
                continue;
            }
            if !allowed.contains(key.as_str()) {
                return Err(StudioError::invalid(
                    "The request has fields Studio does not accept.",
                ));
            }
        }

        let title = obj.get("title").and_then(Value::as_str);
        let Some(title) = title.filter(|t| !t.trim().is_empty() && t.chars().count() <= TITLE_MAX)
        else {
            return Err(StudioError::invalid(format!(
                "Give the comic a title of at most {TITLE_MAX} characters."
            )));
        };

        let prompt = obj.get("prompt").and_then(Value::as_str);
        let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) else {
            return Err(StudioError::invalid("Describe the comic you want to make."));
        };
        if prompt.len() > SOURCE_MAX_BYTES {
            return Err(StudioError::invalid(
                "The story is longer than the engine's 200 KB source limit.",
            ));
        }

        let language = match obj.get("language") {
            None => "en",
            Some(v) => v.as_str().unwrap_or(""),
        };
        if language.trim().is_empty() || language.chars().count() > LANGUAGE_MAX {
            return Err(StudioError::invalid(
                "Choose a language tag such as en or id.",
            ));
        }

        let mode = match obj.get("mode") {
            None => "short_prompt",
            Some(v) => v.as_str().unwrap_or(""),
        };
        if !matches!(mode, "short_prompt" | "pasted_story") {
            return Err(StudioError::invalid(
                "Mode must be a short prompt or a pasted story.",
            ));
        }

        let page_count: u64 = match obj.get("pageCount") {
            None => 2,
            Some(Value::Number(n)) if !n.is_f64() => {
                let v = n.as_u64().unwrap_or(0);
                if !(1..=4).contains(&v) {
                    return Err(StudioError::invalid("A comic has 1 to 4 pages."));
                }
                v
            }
            _ => return Err(StudioError::invalid("A comic has 1 to 4 pages.")),
        };

        let trimmed_title = title.trim().to_string();
        let trimmed_lang = language.trim().to_string();
        let event = if mode == "short_prompt" {
            "Created from a prompt."
        } else {
            "Created from a pasted story."
        };
        self.create_internal(
            idempotency_key,
            &trimmed_title,
            |container| {
                engine::init_project(
                    container,
                    &trimmed_title,
                    prompt,
                    &trimmed_lang,
                    mode,
                    page_count,
                )
            },
            event,
        )
    }

    pub fn import_project(
        &self,
        filename: &str,
        payload: &[u8],
        idempotency_key: Option<&str>,
    ) -> Result<Value, StudioError> {
        let suffix = engine::archive_suffix().map_err(map_engine_error)?;
        if !filename.ends_with(&suffix) {
            return Err(StudioError::invalid(format!(
                "Choose a Comic Sol archive ending in {suffix}."
            )));
        }
        let mut rnd = [0u8; 8];
        OsRng.fill_bytes(&mut rnd);
        let staging = self
            .config
            .staging_root()
            .join(format!("import-{}{suffix}", hex::encode(rnd)));
        fs::write(&staging, payload)
            .map_err(|e| StudioError::internal(format!("failed to stage archive: {e}")))?;

        let base_name = Path::new(filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(filename);
        let raw_title = base_name
            .strip_suffix(&suffix)
            .unwrap_or(base_name)
            .chars()
            .take(TITLE_MAX)
            .collect::<String>();
        let title = if raw_title.is_empty() {
            "Imported comic".to_string()
        } else {
            raw_title
        };
        let event = format!("Imported from {base_name}.");
        let res = self.create_internal(
            idempotency_key,
            &title,
            |container| engine::import_archive(&staging, container),
            &event,
        );
        let _ = fs::remove_file(&staging);
        res
    }

    pub fn list_projects(&self) -> Result<Vec<Value>, StudioError> {
        let rows = self.store.list_projects()?;
        let mut projects = Vec::with_capacity(rows.len());
        for row in rows {
            let lock = self.lock_for(&row.id);
            let read_res = {
                let _guard = lock.lock();
                self.root_for(&row).and_then(|root| {
                    let revision = self.sync(&row.id, &root)?;
                    let manifest = engine::manifest(&root).map_err(map_engine_error)?;
                    let summary = engine::status_summary(&root).map_err(map_engine_error)?;
                    let thumb = self.thumbnail_url(&root);
                    let updated_at = self
                        .row(&row.id)
                        .map(|r| r.updated_at)
                        .unwrap_or(row.updated_at);
                    Ok((revision, manifest, summary, thumb, updated_at))
                })
            };

            match read_res {
                Ok((revision, manifest, summary, thumb, updated_at)) => {
                    let settings = manifest.get("settings");
                    projects.push(json!({
                        "id": row.id,
                        "title": row.title,
                        "status": manifest.get("status").cloned().unwrap_or(Value::Null),
                        "revision": revision,
                        "createdAt": row.created_at,
                        "updatedAt": updated_at,
                        "pageCount": settings.and_then(|s| s.get("page_count")).cloned().unwrap_or(Value::Null),
                        "panelCount": settings.and_then(|s| s.get("panel_count")).cloned().unwrap_or(Value::Null),
                        "panels": summary.get("panels").cloned().unwrap_or(Value::Null),
                        "thumbnail": thumb,
                    }));
                }
                Err(_) => {
                    projects.push(json!({
                        "id": row.id,
                        "title": row.title,
                        "status": "UNREADABLE",
                        "revision": row.revision,
                    }));
                }
            }
        }
        Ok(projects)
    }

    pub fn project(&self, project_id: &str) -> Result<Value, StudioError> {
        let initial_row = self.row(project_id)?;
        let snapshot = {
            let lock = self.lock_for(project_id);
            let _guard = lock.lock();
            let root = self.root_for(&initial_row)?;
            let revision = self.sync(project_id, &root)?;
            let row = self.row(project_id)?;
            let key: SnapshotKey = (revision, row.title.clone(), row.updated_at.to_bits());
            let cached = self.snapshots.lock().get(project_id).cloned();
            match cached {
                Some((cached_key, snap)) if cached_key == key => snap,
                _ => {
                    let fresh = self.build_snapshot(&row, &root, revision)?;
                    self.snapshots
                        .lock()
                        .insert(project_id.to_string(), (key, fresh.clone()));
                    fresh
                }
            }
        };

        let mut out = snapshot;
        if let Some(obj) = out.as_object_mut() {
            if let Some(gen_obj) = obj.get_mut("generation").and_then(Value::as_object_mut)
                && let Some(jobs) = gen_obj.get_mut("jobs").and_then(Value::as_array_mut)
            {
                for job in jobs.iter_mut() {
                    if let Some(job_obj) = job.as_object_mut()
                        && let Some(jid) = job_obj.get("jobId").and_then(Value::as_str)
                    {
                        let (has_cand, stamp) = self.candidate_state(project_id, jid);
                        job_obj.insert("candidate".to_string(), Value::Bool(has_cand));
                        job_obj.insert(
                            "candidateStamp".to_string(),
                            stamp.map(Value::String).unwrap_or(Value::Null),
                        );
                    }
                }
            }
            let runs = self.store.runs(project_id, 40)?;
            obj.insert(
                "runs".to_string(),
                serde_json::to_value(runs).unwrap_or_else(|_| json!([])),
            );
        }
        Ok(out)
    }

    pub fn rename(
        &self,
        project_id: &str,
        revision: i64,
        title: Option<&str>,
    ) -> Result<Value, StudioError> {
        let Some(title) = title.filter(|t| !t.trim().is_empty() && t.chars().count() <= TITLE_MAX)
        else {
            return Err(StudioError::invalid(format!(
                "Give the comic a title of at most {TITLE_MAX} characters."
            )));
        };
        self.with_project(project_id, Some(revision), |_| {
            self.store.rename_project(project_id, title.trim())
        })?;
        self.project(project_id)
    }

    pub fn delete(&self, project_id: &str) -> Result<(), StudioError> {
        let row = self.row(project_id)?;
        let lock = self.lock_for(project_id);
        let _guard = lock.lock();
        let container = self.config.projects_root().join(project_id);
        if container.exists() {
            let now_secs = self.store.now() as u64;
            let destination = self
                .config
                .trash_root()
                .join(format!("{project_id}-{now_secs}"));
            if fs::rename(&container, &destination).is_err() {
                return Err(StudioError::conflict(
                    "project_busy",
                    "Studio could not move this project to the trash.",
                    Some("A file of the project is open somewhere. Close it and try again."),
                ));
            }
        }
        self.snapshots.lock().remove(project_id);
        self.store.delete_project(&row.id)?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Snapshot builder
    // ------------------------------------------------------------------

    fn file_url(project_id: &str, revision: i64, relative: &str) -> String {
        format!("/api/projects/{project_id}/files/{relative}?r={revision}")
    }

    fn thumbnail_url(&self, root: &Path) -> Option<String> {
        let project_id = root.parent()?.file_name()?.to_str()?;
        if engine::exists(root, "pages/page-001.png") {
            return Some(format!(
                "/api/projects/{project_id}/thumb/pages/page-001.png?w=480"
            ));
        }
        let raw_dir = root.join("panels").join("raw");
        if raw_dir.is_dir()
            && let Ok(entries) = fs::read_dir(&raw_dir)
        {
            let mut pngs: Vec<String> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("png"))
                .filter_map(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(ToString::to_string)
                })
                .collect();
            pngs.sort();
            if let Some(first) = pngs.first() {
                return Some(format!(
                    "/api/projects/{project_id}/thumb/panels/raw/{first}?w=480"
                ));
            }
        }
        None
    }

    fn build_snapshot(
        &self,
        row: &ProjectRow,
        root: &Path,
        revision: i64,
    ) -> Result<Value, StudioError> {
        let project_id = &row.id;
        let manifest = engine::manifest(root).map_err(map_engine_error)?;
        let summary = engine::status_summary(root).map_err(map_engine_error)?;
        let plan = engine::plan_documents(root).map_err(map_engine_error)?;
        let storyboard = plan.get("storyboard").filter(|v| !v.is_null());
        let request = if engine::exists(root, "source/request.json") {
            engine::read_json(root, "source/request.json").map_err(map_engine_error)?
        } else {
            json!({})
        };
        let source = if engine::exists(root, "source/input.txt") {
            let bytes =
                engine::read_bytes(root, "source/input.txt", None).map_err(map_engine_error)?;
            String::from_utf8(bytes)
                .map_err(|_| StudioError::invalid("source/input.txt is not valid UTF-8"))?
        } else {
            String::new()
        };

        let inspection = engine::inspect_generation(root).map_err(map_engine_error)?;
        let mut jobs = Vec::new();
        if inspection.get("prepared").and_then(Value::as_bool) == Some(true) {
            let mut states: HashMap<String, Value> = HashMap::new();
            if let Some(arr) = inspection.get("jobs").and_then(Value::as_array) {
                for st in arr {
                    if let Some(jid) = st.get("job_id").and_then(Value::as_str) {
                        states.insert(jid.to_string(), st.clone());
                    }
                }
            }
            for brief in engine::job_briefs(root, Some(&inspection)).map_err(map_engine_error)? {
                let state = states.get(&brief.job_id);
                let refs: Vec<String> = brief
                    .references
                    .iter()
                    .map(|p| Self::file_url(project_id, revision, p))
                    .collect();
                jobs.push(json!({
                    "jobId": brief.job_id,
                    "kind": brief.subject_kind,
                    "subjectId": brief.subject_id,
                    "status": brief.status,
                    "attempt": brief.attempt,
                    "attemptsUsed": state.and_then(|s| s.get("attempts_used")).cloned().unwrap_or(Value::Null),
                    "attemptsRemaining": state.and_then(|s| s.get("attempts_remaining")).cloned().unwrap_or(Value::Null),
                    "width": brief.width,
                    "height": brief.height,
                    "exactSize": brief.exact_dimensions,
                    "prompt": brief.prompt,
                    "references": refs,
                }));
            }
        }

        let mut panels = Vec::new();
        if let Some(pages_arr) = storyboard
            .and_then(|s| s.get("pages"))
            .and_then(Value::as_array)
        {
            // Fetch stale panel IDs at most once per snapshot (only if any raw panel has a QA record)
            // and propagate validation errors instead of displaying unverified panels as accepted.
            let mut cached_stale: Option<std::collections::HashSet<String>> = None;
            for page in pages_arr {
                if let Some(panel_arr) = page.get("panels").and_then(Value::as_array) {
                    for panel in panel_arr {
                        let Some(pid) = panel.get("id").and_then(Value::as_str) else {
                            continue;
                        };
                        let raw = format!("panels/raw/{pid}.png");
                        let lettered = format!("panels/{pid}/lettered.png");
                        let has_raw = engine::exists(root, &raw);
                        let decision =
                            if has_raw && engine::exists(root, &format!("qa/panels/{pid}.json")) {
                                let stale = match cached_stale.as_ref() {
                                    Some(set) => set,
                                    None => {
                                        let fetched = engine::stale_panel_ids(root)
                                            .map_err(map_engine_error)?;
                                        cached_stale.insert(fetched)
                                    }
                                };
                                engine::panel_decision_with_stale(root, pid, stale)
                                    .map(Value::String)
                                    .unwrap_or(Value::Null)
                            } else {
                                Value::Null
                            };
                        panels.push(json!({
                            "id": pid,
                            "page": page.get("number").cloned().unwrap_or(Value::Null),
                            "order": panel.get("order").cloned().unwrap_or(Value::Null),
                            "rect": panel.get("rect").cloned().unwrap_or(Value::Null),
                            "image": if has_raw { Value::String(Self::file_url(project_id, revision, &raw)) } else { Value::Null },
                            "lettered": if engine::exists(root, &lettered) { Value::String(Self::file_url(project_id, revision, &lettered)) } else { Value::Null },
                            "decision": decision,
                        }));
                    }
                }
            }
        }

        let mut references = Vec::new();
        if let Some(chars) = plan
            .get("characterBible")
            .and_then(|b| b.get("characters"))
            .and_then(Value::as_array)
        {
            for ch in chars {
                let cid = ch.get("id").and_then(Value::as_str).unwrap_or("");
                let path = format!("references/characters/{cid}.png");
                references.push(json!({
                    "characterId": ch.get("id").cloned().unwrap_or(Value::Null),
                    "name": ch.get("name").cloned().unwrap_or(Value::Null),
                    "image": if engine::exists(root, &path) { Value::String(Self::file_url(project_id, revision, &path)) } else { Value::Null },
                }));
            }
        }

        let page_count = manifest
            .get("settings")
            .and_then(|s| s.get("page_count"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut pages = Vec::new();
        for number in 1..=page_count {
            let image = format!("pages/page-{number:03}.png");
            let record_path = format!("qa/pages/page-{number:03}.json");
            let decision = if engine::exists(root, &record_path) {
                engine::read_json(root, &record_path)
                    .ok()
                    .and_then(|r| r.get("decision").cloned())
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            pages.push(json!({
                "number": number,
                "image": if engine::exists(root, &image) { Value::String(Self::file_url(project_id, revision, &image)) } else { Value::Null },
                "decision": decision,
            }));
        }

        let pages_reviewed = !pages.is_empty()
            && pages.iter().all(|p| {
                matches!(
                    p.get("decision").and_then(Value::as_str),
                    Some("accept" | "accept-warning")
                )
            });

        let engine_pid = manifest
            .get("project_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let pdf = format!("exports/{engine_pid}.pdf");

        Ok(json!({
            "id": project_id,
            "title": row.title,
            "revision": revision,
            "createdAt": row.created_at,
            "updatedAt": row.updated_at,
            "status": manifest.get("status").cloned().unwrap_or(Value::Null),
            "engineProjectId": manifest.get("project_id").cloned().unwrap_or(Value::Null),
            "engineTitle": manifest.get("title").cloned().unwrap_or(Value::Null),
            "settings": manifest.get("settings").cloned().unwrap_or(Value::Null),
            "warnings": manifest.get("warnings").cloned().unwrap_or_else(|| json!([])),
            "blockedReason": manifest.get("blocked_reason").cloned().unwrap_or(Value::Null),
            "summary": summary,
            "source": {
                "text": source,
                "mode": request.get("mode").cloned().unwrap_or(Value::Null),
                "language": request.get("language").cloned().unwrap_or(Value::Null),
            },
            "plan": plan,
            "generation": {
                "prepared": inspection.get("prepared").and_then(Value::as_bool).unwrap_or(false),
                "phase": inspection.get("phase").cloned().unwrap_or(Value::Null),
                "nextAction": inspection.get("next_action").cloned().unwrap_or(Value::Null),
                "scopeState": inspection.get("scope_state").cloned().unwrap_or(Value::Null),
                "jobs": jobs,
            },
            "panels": panels,
            "references": references,
            "pages": pages,
            "pagesReviewed": pages_reviewed,
            "exports": {
                "pdf": if engine::exists(root, &pdf) { Value::String(Self::file_url(project_id, revision, &pdf)) } else { Value::Null },
                "report": if engine::exists(root, "qa/report.md") { Value::String(Self::file_url(project_id, revision, "qa/report.md")) } else { Value::Null },
            },
            "thumbnail": self.thumbnail_url(root),
        }))
    }

    // ------------------------------------------------------------------
    // Files and thumbnails
    // ------------------------------------------------------------------

    pub fn file(&self, project_id: &str, relative: &str) -> Result<PathBuf, StudioError> {
        let row = self.row(project_id)?;
        let root = self.root_for(&row)?;
        if !SERVABLE_PREFIXES.iter().any(|p| relative.starts_with(p))
            || !SERVABLE_SUFFIXES.iter().any(|s| relative.ends_with(s))
        {
            return Err(StudioError::not_found("file"));
        }
        let path =
            engine::contained(&root, relative, true).map_err(|_| StudioError::not_found("file"))?;
        if !path.is_file() {
            return Err(StudioError::not_found("file"));
        }
        Ok(path)
    }

    pub fn thumbnail(
        &self,
        project_id: &str,
        relative: &str,
        width: u32,
    ) -> Result<PathBuf, StudioError> {
        if !THUMB_WIDTHS.contains(&width) {
            return Err(StudioError::invalid(
                "Thumbnail width must be 240, 480, or 960.",
            ));
        }
        let source = self.file(project_id, relative)?;
        if source.extension().and_then(|s| s.to_str()) != Some("png") {
            return Err(StudioError::not_found("file"));
        }
        let info = fs::metadata(&source).map_err(|_| StudioError::not_found("file"))?;
        let mtime_ns = info
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let key_input = format!(
            "{}\0{}\0{}\0{width}",
            source.display(),
            info.len(),
            mtime_ns
        );
        let key = hex::encode(Sha256::digest(key_input.as_bytes()));
        let target = self.config.cache_root().join(format!("{key}.webp"));
        if !target.is_file() {
            let source_bytes = fs::read(&source)
                .map_err(|e| StudioError::internal(format!("failed to read source image: {e}")))?;
            let webp_bytes = rasters::encode_webp_thumbnail(&source_bytes, width)
                .map_err(|e| StudioError::invalid(e.to_string()))?;
            let mut rnd = [0u8; 6];
            OsRng.fill_bytes(&mut rnd);
            let tmp = self
                .config
                .cache_root()
                .join(format!("{key}.{}.tmp", hex::encode(rnd)));
            fs::write(&tmp, &webp_bytes)
                .map_err(|e| StudioError::internal(format!("failed to write thumbnail: {e}")))?;
            if let Err(err) = fs::rename(&tmp, &target) {
                let _ = fs::remove_file(&tmp);
                if !target.is_file() {
                    return Err(StudioError::internal(format!(
                        "failed to publish thumbnail: {err}"
                    )));
                }
            }
        }
        Ok(target)
    }

    // ------------------------------------------------------------------
    // Plan
    // ------------------------------------------------------------------

    pub fn validate_plan(
        &self,
        project_id: &str,
        documents: &Value,
    ) -> Result<Vec<String>, StudioError> {
        self.row(project_id)?;
        engine::validate_plan(documents, 4).map_err(map_engine_error)
    }

    pub fn save_plan(
        &self,
        project_id: &str,
        revision: i64,
        documents: &Value,
    ) -> Result<Value, StudioError> {
        self.with_project(project_id, Some(revision), |root| {
            engine::publish_plan(root, documents).map_err(map_engine_error)
        })?;
        self.store.add_event(
            project_id,
            "plan.saved",
            "Saved the plan; the engine validated it.",
            None,
        )?;
        self.project(project_id)
    }

    pub fn start_plan_draft(
        self: &Arc<Self>,
        project_id: &str,
        revision: i64,
        provider_id: &str,
    ) -> Result<RunRecord, StudioError> {
        let model = self.require_text_model(provider_id)?;
        let title = self.row(project_id)?.title;
        let request = self.with_project(project_id, Some(revision), |root| {
            let manifest = engine::manifest(root).map_err(map_engine_error)?;
            let req_doc =
                engine::read_json(root, "source/request.json").map_err(map_engine_error)?;
            let source_bytes =
                engine::read_bytes(root, "source/input.txt", None).map_err(map_engine_error)?;
            let source = String::from_utf8(source_bytes)
                .map_err(|_| StudioError::invalid("source/input.txt is not valid UTF-8"))?;
            let language = req_doc
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or("en")
                .to_string();
            let page_count = manifest
                .get("settings")
                .and_then(|s| s.get("page_count"))
                .and_then(Value::as_u64)
                .unwrap_or(2) as usize;
            Ok(PlanRequest {
                title,
                source,
                language,
                page_count,
            })
        })?;

        let studio = Arc::clone(self);
        let pid = project_id.to_string();
        let prov = provider_id.to_string();
        self.submit(
            project_id,
            "plan-draft",
            "plan",
            provider_id,
            move |run_id| {
                let (documents, issues) = draft_plan(
                    &request,
                    |system, prompt, schema| {
                        model.complete_json(system, prompt, schema, None, "high")
                    },
                    |round_number, issues| {
                        if !issues.is_empty() && round_number < 2 {
                            let msg = format!(
                                "Repairing {} validation issues (round {}).",
                                issues.len(),
                                round_number + 1
                            );
                            let _ = studio
                                .store
                                .update_run(&run_id, "running", Some(&msg), None);
                        }
                    },
                )
                .map_err(RunFailure::Provider)?;

                let note = if issues.is_empty() {
                    String::new()
                } else {
                    format!(" with {} issues to fix", issues.len())
                };
                let _ = studio.store.add_event(
                    &pid,
                    "plan.drafted",
                    &format!("{prov} drafted a plan for review{note}."),
                    None,
                );
                Ok(json!({ "documents": documents, "issues": issues }))
            },
        )
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    pub fn prepare(&self, project_id: &str, revision: i64) -> Result<Value, StudioError> {
        let result = self.with_project(project_id, Some(revision), |root| {
            engine::prepare_generation(root).map_err(map_engine_error)
        })?;
        let phase = result
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("render");
        let ready = result
            .get("job_counts")
            .and_then(|c| c.get("ready"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.store.add_event(
            project_id,
            "render.prepared",
            &format!("The engine prepared {ready} {phase} jobs."),
            None,
        )?;
        self.project(project_id)
    }

    pub fn candidate_path(&self, project_id: &str, job_id: &str) -> Result<PathBuf, StudioError> {
        if !job_id_regex().is_match(job_id) {
            return Err(StudioError::not_found("job"));
        }
        Ok(self
            .config
            .staging_root()
            .join(project_id)
            .join(format!("{job_id}.png")))
    }

    fn candidate_state(&self, project_id: &str, job_id: &str) -> (bool, Option<String>) {
        let Ok(path) = self.candidate_path(project_id, job_id) else {
            return (false, None);
        };
        let Ok(meta) = fs::metadata(&path) else {
            return (false, None);
        };
        let stamp = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().to_string());
        (true, stamp)
    }

    pub fn write_candidate(
        &self,
        project_id: &str,
        job_id: &str,
        png: &[u8],
        provenance: &Value,
    ) -> Result<(), StudioError> {
        let path = self.candidate_path(project_id, job_id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                StudioError::internal(format!("failed to create candidate directory: {e}"))
            })?;
        }
        let meta_path = path.with_extension("json");
        let text = serde_json::to_string(provenance).unwrap_or_else(|_| "{}".to_string());
        fs::write(&meta_path, text.as_bytes()).map_err(|e| {
            StudioError::internal(format!("failed to write candidate metadata: {e}"))
        })?;
        fs::write(&path, png)
            .map_err(|e| StudioError::internal(format!("failed to write candidate image: {e}")))?;
        Ok(())
    }

    fn drop_candidate(&self, project_id: &str, job_id: &str) -> Result<(), StudioError> {
        let path = self.candidate_path(project_id, job_id)?;
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("json"));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_bytes(
        &self,
        project_id: &str,
        root: &Path,
        job_id: &str,
        png: &[u8],
        executor_id: &str,
        provider: Option<&str>,
        model: Option<&str>,
        used_references: bool,
    ) -> Result<Value, StudioError> {
        let staging = self.config.staging_root().join(project_id);
        fs::create_dir_all(&staging)
            .map_err(|e| StudioError::internal(format!("failed to create staging dir: {e}")))?;
        let mut rnd = [0u8; 8];
        OsRng.fill_bytes(&mut rnd);
        let raster = staging.join(format!("accept-{}.png", hex::encode(rnd)));
        fs::write(&raster, png)
            .map_err(|e| StudioError::internal(format!("failed to write staged raster: {e}")))?;
        let res = engine::accept_raster(
            root,
            job_id,
            &raster,
            executor_id,
            provider,
            model,
            used_references,
        );
        let _ = fs::remove_file(&raster);
        res.map_err(map_engine_error)
    }

    pub fn upload_raster(
        &self,
        project_id: &str,
        revision: i64,
        job_id: &str,
        payload: &[u8],
    ) -> Result<Value, StudioError> {
        let (subject_kind, subject_id, cropped) =
            self.with_project(project_id, Some(revision), |root| {
                let brief = engine::job_brief(root, job_id).map_err(map_engine_error)?;
                let conformed =
                    rasters::conform(payload, brief.width, brief.height, brief.exact_dimensions)
                        .map_err(|e| StudioError::invalid(e.to_string()))?;
                self.accept_bytes(
                    project_id,
                    root,
                    job_id,
                    &conformed.png,
                    UPLOAD_EXECUTOR,
                    None,
                    None,
                    false,
                )?;
                let _ = self.drop_candidate(project_id, job_id);
                Ok((brief.subject_kind, brief.subject_id, conformed.cropped))
            })?;

        let what = if subject_kind == "reference" {
            "reference"
        } else {
            "panel"
        };
        let note = if cropped {
            " (center-cropped to the panel's shape)"
        } else {
            ""
        };
        self.store.add_event(
            project_id,
            "render.uploaded",
            &format!("Uploaded the {what} image for {subject_id}{note}."),
            None,
        )?;
        self.project(project_id)
    }

    pub fn approve_candidate(
        &self,
        project_id: &str,
        revision: i64,
        job_id: &str,
    ) -> Result<Value, StudioError> {
        let candidate = self.candidate_path(project_id, job_id)?;
        if !candidate.is_file() {
            return Err(StudioError::not_found("candidate"));
        }
        let provenance: Value = fs::read_to_string(candidate.with_extension("json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        let provider = provenance.get("provider").and_then(Value::as_str);
        let model = provenance.get("model").and_then(Value::as_str);
        let used_refs = provenance
            .get("usedReferences")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let executor_id = format!("comicsol-studio-{}", provider.unwrap_or("model"));
        let png_bytes = fs::read(&candidate)
            .map_err(|e| StudioError::internal(format!("failed to read candidate: {e}")))?;

        let subject_id = self.with_project(project_id, Some(revision), |root| {
            let brief = engine::job_brief(root, job_id).map_err(map_engine_error)?;
            self.accept_bytes(
                project_id,
                root,
                job_id,
                &png_bytes,
                &executor_id,
                provider,
                model,
                used_refs,
            )?;
            let _ = self.drop_candidate(project_id, job_id);
            Ok(brief.subject_id)
        })?;

        self.store.add_event(
            project_id,
            "render.approved",
            &format!("Approved the reference for {subject_id}."),
            None,
        )?;
        self.project(project_id)
    }

    pub fn discard_candidate(&self, project_id: &str, job_id: &str) -> Result<Value, StudioError> {
        self.row(project_id)?;
        self.drop_candidate(project_id, job_id)?;
        self.project(project_id)
    }

    pub fn candidate_file(&self, project_id: &str, job_id: &str) -> Result<PathBuf, StudioError> {
        self.row(project_id)?;
        let path = self.candidate_path(project_id, job_id)?;
        if !path.is_file() {
            return Err(StudioError::not_found("candidate"));
        }
        Ok(path)
    }

    fn render_one(
        &self,
        project_id: &str,
        job_id: &str,
        provider_id: &str,
    ) -> Result<Value, RunFailure> {
        let model = self
            .providers
            .image_model(provider_id)
            .map_err(RunFailure::Provider)?;
        let row = self.row(project_id).map_err(RunFailure::Studio)?;
        let (brief, references) = {
            let lock = self.lock_for(project_id);
            let _guard = lock.lock();
            let root = self.root_for(&row).map_err(RunFailure::Studio)?;
            let brief = engine::job_brief(&root, job_id).map_err(|_| {
                RunFailure::Provider(ProviderError(format!(
                    "Job {} is no longer part of the render jobs.",
                    &job_id[..job_id.len().min(8)]
                )))
            })?;
            if brief.status != "ready" {
                return Err(RunFailure::Provider(ProviderError(format!(
                    "This job is {}; nothing to render.",
                    brief.status
                ))));
            }
            let mut refs = Vec::with_capacity(brief.references.len());
            for path in &brief.references {
                let bytes = engine::read_bytes(&root, path, None)
                    .map_err(|e| RunFailure::Studio(map_engine_error(e)))?;
                refs.push(bytes);
            }
            (brief, refs)
        };

        let payload = model
            .render(&brief.prompt, brief.width, brief.height, &references)
            .map_err(RunFailure::Provider)?;
        let conformed =
            rasters::conform(&payload, brief.width, brief.height, brief.exact_dimensions).map_err(
                |e| {
                    RunFailure::Provider(ProviderError(format!(
                        "The provider's image could not be used: {e}"
                    )))
                },
            )?;

        let result_base = json!({
            "provider": provider_id,
            "model": model.image_model(),
            "usedReferences": !references.is_empty(),
            "subjectKind": brief.subject_kind,
            "subjectId": brief.subject_id,
        });

        if brief.subject_kind == "reference" {
            self.write_candidate(project_id, job_id, &conformed.png, &result_base)
                .map_err(RunFailure::Studio)?;
            let _ = self.store.add_event(
                project_id,
                "render.candidate",
                &format!(
                    "{provider_id} drew a reference for {}; it waits for your approval.",
                    brief.subject_id
                ),
                None,
            );
            let mut out = result_base;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("candidate".to_string(), Value::Bool(true));
            }
            return Ok(out);
        }

        self.with_project(project_id, None, |root| {
            let current = engine::job_brief(root, job_id).map_err(map_engine_error)?;
            if current.status != "ready" || current.attempt != brief.attempt {
                return Err(StudioError::invalid(
                    "The job changed while it was rendering; nothing was accepted.",
                ));
            }
            self.accept_bytes(
                project_id,
                root,
                job_id,
                &conformed.png,
                &format!("comicsol-studio-{provider_id}"),
                Some(provider_id),
                Some(model.image_model()),
                !references.is_empty(),
            )?;
            Ok(())
        })
        .map_err(RunFailure::Studio)?;

        let _ = self.store.add_event(
            project_id,
            "render.accepted",
            &format!("{provider_id} rendered panel {}.", brief.subject_id),
            None,
        );
        let mut out = result_base;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("candidate".to_string(), Value::Bool(false));
        }
        Ok(out)
    }

    pub fn render_job(
        self: &Arc<Self>,
        project_id: &str,
        revision: i64,
        job_id: &str,
        provider_id: &str,
    ) -> Result<RunRecord, StudioError> {
        if !self.providers.images.contains_key(provider_id) {
            return Err(missing_provider(provider_id));
        }
        self.with_project(project_id, Some(revision), |root| {
            let brief = engine::job_brief(root, job_id).map_err(map_engine_error)?;
            if brief.status != "ready" {
                return Err(StudioError::invalid(format!(
                    "This job is {}; nothing to render.",
                    brief.status
                )));
            }
            Ok(())
        })?;
        let studio = Arc::clone(self);
        let pid = project_id.to_string();
        let jid = job_id.to_string();
        let prov = provider_id.to_string();
        self.submit(project_id, "render", job_id, provider_id, move |_| {
            studio.render_one(&pid, &jid, &prov)
        })
    }

    pub fn render_ready(
        self: &Arc<Self>,
        project_id: &str,
        revision: i64,
        provider_id: &str,
    ) -> Result<RunRecord, StudioError> {
        if !self.providers.images.contains_key(provider_id) {
            return Err(missing_provider(provider_id));
        }
        let ready: Vec<String> = self.with_project(project_id, Some(revision), |root| {
            let briefs = engine::job_briefs(root, None).map_err(map_engine_error)?;
            let mut ids = Vec::new();
            for brief in briefs {
                if brief.status == "ready"
                    && !self
                        .candidate_path(project_id, &brief.job_id)
                        .map(|p| p.is_file())
                        .unwrap_or(false)
                {
                    ids.push(brief.job_id);
                }
            }
            Ok(ids)
        })?;
        if ready.is_empty() {
            return Err(StudioError::invalid(
                "No render job is ready. Prepare jobs first.",
            ));
        }

        let studio = Arc::clone(self);
        let pid = project_id.to_string();
        let prov = provider_id.to_string();
        self.submit(
            project_id,
            "render-batch",
            "ready",
            provider_id,
            move |run_id| {
                let total = ready.len();
                let mut done = 0usize;
                let mut failed: Vec<String> = Vec::new();
                for (idx0, job_id) in ready.iter().enumerate() {
                    let msg = format!("Rendering {} of {total}.", idx0 + 1);
                    let _ = studio
                        .store
                        .update_run(&run_id, "running", Some(&msg), None);
                    match studio.render_one(&pid, job_id, &prov) {
                        Ok(_) => done += 1,
                        Err(err) => failed.push(err.message()),
                    }
                }
                if !failed.is_empty() && done == 0 {
                    return Err(RunFailure::Provider(ProviderError(failed[0].clone())));
                }
                let msgs: Vec<String> = failed.iter().take(5).cloned().collect();
                Ok(json!({
                    "rendered": done,
                    "failed": failed.len(),
                    "messages": msgs,
                }))
            },
        )
    }

    // ------------------------------------------------------------------
    // Review & compose & finalize
    // ------------------------------------------------------------------

    pub fn panel_review_context(
        &self,
        project_id: &str,
        panel_id: &str,
    ) -> Result<Value, StudioError> {
        self.with_project(project_id, None, |root| {
            engine::panel_review_context(root, panel_id).map_err(map_engine_error)
        })
    }

    pub fn review_panel(
        &self,
        project_id: &str,
        revision: i64,
        panel_id: &str,
        payload: &Value,
    ) -> Result<Value, StudioError> {
        let Some(checks) = payload.get("checks").and_then(Value::as_array) else {
            return Err(StudioError::invalid(
                "A panel review needs checks and character assessments.",
            ));
        };
        let assessments: Vec<Value> = match payload.get("assessments") {
            None => vec![],
            Some(Value::Array(arr)) => arr.clone(),
            _ => {
                return Err(StudioError::invalid(
                    "A panel review needs checks and character assessments.",
                ));
            }
        };
        let record = self.with_project(project_id, Some(revision), |root| {
            engine::publish_panel_review(
                root,
                panel_id,
                checks,
                &assessments,
                engine::PANEL_REVIEW_METHOD,
                CREATOR,
            )
            .map_err(map_engine_error)
        })?;
        let decision = record
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or("reviewed");
        self.record_review_event(project_id, panel_id, decision, CREATOR)?;
        self.project(project_id)
    }

    fn record_review_event(
        &self,
        project_id: &str,
        subject: &str,
        decision: &str,
        reviewer: &str,
    ) -> Result<(), StudioError> {
        let word = match decision {
            "accept" => "accepted",
            "accept-warning" => "accepted with warnings",
            "regenerate" => "sent back to render",
            other => other,
        };
        self.store.add_event(
            project_id,
            "review.recorded",
            &format!("{subject} {word} by {reviewer}."),
            None,
        )
    }

    pub fn auto_review_panel(
        self: &Arc<Self>,
        project_id: &str,
        revision: i64,
        panel_id: &str,
        provider_id: &str,
    ) -> Result<RunRecord, StudioError> {
        let model = self.require_text_model(provider_id)?;
        let (context, raster) = self.with_project(project_id, Some(revision), |root| {
            let ctx = engine::panel_review_context(root, panel_id).map_err(map_engine_error)?;
            let raw = engine::read_bytes(root, &format!("panels/raw/{panel_id}.png"), None)
                .map_err(map_engine_error)?;
            Ok((ctx, raw))
        })?;
        let reviewer = self.providers.reviewer_name(provider_id);
        let studio = Arc::clone(self);
        let pid = project_id.to_string();
        let panel = panel_id.to_string();
        self.submit(project_id, "panel-review", panel_id, provider_id, move |_| {
            let (checks, assessments) =
                review_panel(model.as_ref(), &context, &raster).map_err(RunFailure::Provider)?;
            let record = studio
                .with_project(&pid, None, |root| {
                    let current =
                        engine::panel_review_context(root, &panel).map_err(map_engine_error)?;
                    if current != context {
                        return Err(StudioError::invalid(
                            "The panel or its review context changed during review; nothing was recorded.",
                        ));
                    }
                    engine::publish_panel_review(
                        root,
                        &panel,
                        &checks,
                        &assessments,
                        "vision-model-review",
                        &reviewer,
                    )
                    .map_err(map_engine_error)
                })
                .map_err(RunFailure::Studio)?;
            let decision = record
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("accept")
                .to_string();
            let _ = studio.record_review_event(&pid, &panel, &decision, &reviewer);
            Ok(json!({ "decision": decision }))
        })
    }

    pub fn compose(&self, project_id: &str, revision: i64) -> Result<Value, StudioError> {
        let pages = self.with_project(project_id, Some(revision), |root| {
            engine::compose_pages(root).map_err(map_engine_error)
        })?;
        self.store.add_event(
            project_id,
            "pages.composed",
            &format!("Lettered panels and composed {} pages.", pages.len()),
            None,
        )?;
        self.project(project_id)
    }

    pub fn page_review_context(&self, project_id: &str, number: u64) -> Result<Value, StudioError> {
        self.with_project(project_id, None, |root| {
            engine::page_review_context(root, number).map_err(map_engine_error)
        })
    }

    pub fn review_page(
        &self,
        project_id: &str,
        revision: i64,
        number: u64,
        payload: &Value,
    ) -> Result<Value, StudioError> {
        let Some(checks) = payload.get("checks").and_then(Value::as_array) else {
            return Err(StudioError::invalid(
                "A page review needs checks and a result for every balloon tail.",
            ));
        };
        let balloons: Map<String, Value> = match payload.get("balloons") {
            None => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            _ => {
                return Err(StudioError::invalid(
                    "A page review needs checks and a result for every balloon tail.",
                ));
            }
        };
        let record = self.with_project(project_id, Some(revision), |root| {
            engine::publish_page_review(
                root,
                number,
                checks,
                &balloons,
                engine::PAGE_REVIEW_METHOD,
                CREATOR,
            )
            .map_err(map_engine_error)
        })?;
        let decision = record
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or("reviewed");
        self.record_review_event(project_id, &format!("Page {number}"), decision, CREATOR)?;
        self.project(project_id)
    }

    pub fn auto_review_page(
        self: &Arc<Self>,
        project_id: &str,
        revision: i64,
        number: u64,
        provider_id: &str,
    ) -> Result<RunRecord, StudioError> {
        let model = self.require_text_model(provider_id)?;
        let (context, page_png) = self.with_project(project_id, Some(revision), |root| {
            let ctx = engine::page_review_context(root, number).map_err(map_engine_error)?;
            let png = engine::read_bytes(root, &format!("pages/page-{number:03}.png"), None)
                .map_err(map_engine_error)?;
            Ok((ctx, png))
        })?;
        let reviewer = self.providers.reviewer_name(provider_id);
        let studio = Arc::clone(self);
        let pid = project_id.to_string();
        let num_str = number.to_string();
        self.submit(project_id, "page-review", &num_str, provider_id, move |_| {
            let (checks, balloons) =
                review_page(model.as_ref(), &context, &page_png).map_err(RunFailure::Provider)?;
            let record = studio
                .with_project(&pid, None, |root| {
                    let current =
                        engine::page_review_context(root, number).map_err(map_engine_error)?;
                    if current != context {
                        return Err(StudioError::invalid(
                            "The page or its review context changed during review; nothing was recorded.",
                        ));
                    }
                    engine::publish_page_review(
                        root,
                        number,
                        &checks,
                        &balloons,
                        "vision-model-review",
                        &reviewer,
                    )
                    .map_err(map_engine_error)
                })
                .map_err(RunFailure::Studio)?;
            let decision = record
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("accept")
                .to_string();
            let _ = studio.record_review_event(
                &pid,
                &format!("Page {number}"),
                &decision,
                &reviewer,
            );
            Ok(json!({ "decision": decision }))
        })
    }

    pub fn finalize(&self, project_id: &str, revision: i64) -> Result<Value, StudioError> {
        let result = self.with_project(project_id, Some(revision), |root| {
            engine::finalize(root).map_err(map_engine_error)
        })?;
        let suffix =
            if result.get("status").and_then(Value::as_str) == Some("COMPLETE_WITH_WARNINGS") {
                " with warnings"
            } else {
                ""
            };
        self.store.add_event(
            project_id,
            "project.finished",
            &format!("The engine exported the verified PDF{suffix}."),
            None,
        )?;
        self.project(project_id)
    }

    pub fn export_archive(&self, project_id: &str) -> Result<PathBuf, StudioError> {
        let row = self.row(project_id)?;
        let path = self.with_project(project_id, None, |root| {
            let dir = self.config.exports_root().join(project_id);
            fs::create_dir_all(&dir).map_err(|e| {
                StudioError::internal(format!("failed to create export directory: {e}"))
            })?;
            let current_rev = self.row(project_id)?.revision;
            let root_name = root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("project");
            let suffix = engine::archive_suffix().map_err(map_engine_error)?;
            let dest = dir.join(format!("{root_name}-r{current_rev}{suffix}"));
            if dest.exists() {
                let _ = fs::remove_file(&dest);
            }
            engine::export_archive(root, &dest).map_err(map_engine_error)
        })?;
        self.store.add_event(
            project_id,
            "export.archive",
            &format!("Exported a portable archive of {}.", row.title),
            None,
        )?;
        Ok(path)
    }

    pub fn validation(&self, project_id: &str) -> Result<Vec<String>, StudioError> {
        self.with_project(project_id, None, |root| {
            engine::validate(root, "all").map_err(map_engine_error)
        })
    }

    pub fn activity(&self, project_id: &str) -> Result<Value, StudioError> {
        self.with_project(project_id, None, |root| {
            let studio_events = self.store.events(project_id, 0, 200)?;
            let mut eng_events = engine::engine_events(root, 100);
            eng_events.reverse();
            Ok(json!({
                "studio": studio_events,
                "engine": eng_events,
            }))
        })
    }

    // ------------------------------------------------------------------
    // Background runs
    // ------------------------------------------------------------------

    fn require_text_model(
        &self,
        provider_id: &str,
    ) -> Result<Arc<dyn crate::providers::TextModel>, StudioError> {
        if !self.providers.text.contains_key(provider_id) {
            return Err(missing_provider(provider_id));
        }
        self.providers
            .text_model(provider_id)
            .map_err(|e| StudioError::invalid(e.0))
    }

    fn submit<F>(
        self: &Arc<Self>,
        project_id: &str,
        kind: &str,
        subject: &str,
        provider_id: &str,
        work: F,
    ) -> Result<RunRecord, StudioError>
    where
        F: FnOnce(String) -> Result<Value, RunFailure> + Send + 'static,
    {
        let mut rnd = [0u8; 12];
        OsRng.fill_bytes(&mut rnd);
        let run_id = hex::encode(rnd);
        let run = self
            .store
            .create_run(&run_id, project_id, kind, subject, provider_id)?;
        if run.id != run_id {
            return Ok(run);
        }

        let store = self.store.clone();
        let slots = Arc::clone(&self.worker_slots);
        let rid = run_id.clone();

        let execute = move |store: Store, rid: String| {
            let _ = store.update_run(&rid, "running", Some("Working."), None);
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(rid.clone())));
            match outcome {
                Ok(Ok(result)) => {
                    let _ = store.update_run(&rid, "succeeded", Some("Done."), Some(&result));
                }
                Ok(Err(failure)) => {
                    let msg = failure.message();
                    let _ = store.update_run(&rid, "failed", Some(&msg), None);
                }
                Err(_) => {
                    let _ = store.update_run(
                        &rid,
                        "failed",
                        Some("Unexpected error: worker panicked."),
                        None,
                    );
                }
            }
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _permit = slots.acquire_owned().await.ok();
                let _ = tokio::task::spawn_blocking(move || {
                    execute(store, rid);
                })
                .await;
            });
        } else {
            std::thread::spawn(move || {
                execute(store, rid);
            });
        }

        Ok(self.store.run(&run_id)?.unwrap_or(run))
    }

    pub fn run(&self, project_id: &str, run_id: &str) -> Result<RunRecord, StudioError> {
        let rec = self
            .store
            .run(run_id)?
            .ok_or_else(|| StudioError::not_found("run"))?;
        if rec.project_id != project_id {
            return Err(StudioError::not_found("run"));
        }
        Ok(rec)
    }
}

enum RunFailure {
    Provider(ProviderError),
    Studio(StudioError),
}

impl RunFailure {
    fn message(&self) -> String {
        match self {
            RunFailure::Provider(e) => e.0.clone(),
            RunFailure::Studio(e) => {
                if e.details.is_empty() {
                    e.message.clone()
                } else {
                    let extra = e
                        .details
                        .iter()
                        .take(2)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!("{} {extra}", e.message).trim().to_string()
                }
            }
        }
    }
}

fn missing_provider(provider_id: &str) -> StudioError {
    StudioError::invalid(format!(
        "No {provider_id} route is configured. Set its API key and restart Studio."
    ))
}

fn map_engine_error(err: EngineError) -> StudioError {
    match err {
        EngineError::Input { message, issues } => {
            StudioError::invalid_with_details(message, issues, None::<String>)
        }
        EngineError::Busy(_) => StudioError::conflict(
            "project_busy",
            "Another program is working on this project right now.",
            Some("Try again in a moment."),
        ),
        EngineError::Unavailable(msg) => StudioError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_unavailable",
            msg,
            None::<String>,
            vec![],
        ),
        EngineError::Io(e) => StudioError::invalid_with_details(
            "The engine refused this action.",
            vec![e.to_string()],
            None::<String>,
        ),
    }
}

#[allow(dead_code)]
fn _unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
