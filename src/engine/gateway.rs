//! The single boundary between Studio and the native Comic Sol Rust+Blood engine.
//!
//! All engine validation, transitions, handoff preparation, raster intake,
//! lettering, composition, review recording, export, and finalization run in the
//! pinned `comic-sol` native binary via `NativeClient` (NDJSON gateway) or `run_cli`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rand::RngCore;
use rand::rngs::OsRng;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::engine::client::{NativeClient, client_for, probe_binary, resolve_binary, run_cli};
use crate::engine::protocol::{EngineError, NativeGatewayError, canonical_bytes};

pub const PLAN_FILES: &[(&str, &str)] = &[
    ("storyPlan", "plan/story-plan.json"),
    ("characterBible", "plan/character-bible.json"),
    ("storyboard", "plan/storyboard.json"),
];
pub const IDENTITY_PACK_FILE: &str = "plan/character-identity-pack.json";
pub const DEFAULT_STYLE: &str = "original high-contrast manga/anime with expressive ink-like linework and restrained color accents";
pub const PANEL_REVIEW_METHOD: &str = "creator-visual-review";
pub const PAGE_REVIEW_METHOD: &str = "creator-visual-review";

pub const PAGE_WIDTH: u32 = 1600;
pub const PAGE_HEIGHT: u32 = 2400;
const MARGIN: u32 = 64;
const GUTTER: u32 = 32;
const HERO_HEIGHT: u32 = 1176;
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_READ_BYTES: u64 = 128 * 1024 * 1024;

const CHARACTER_TRAITS: &[&str] = &[
    "face",
    "hair",
    "age-appearance",
    "clothing",
    "accessories",
    "proportions",
    "immutable-traits",
];

const RESUME_STAGES: &[&str] = &[
    "planning",
    "storyboard",
    "generation",
    "lettering",
    "composition",
    "export",
];

fn panel_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^p\d{2}-\d{2}$").expect("valid regex"))
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "COMPLETE" | "COMPLETE_WITH_WARNINGS")
}

fn is_accepted_decision(decision: &str) -> bool {
    matches!(decision, "accept" | "accept-warning")
}

pub fn utc_now() -> String {
    let now = OffsetDateTime::now_utc();
    let truncated = now.replace_nanosecond(0).unwrap_or(now);
    truncated
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

pub const SUPPORTED_PROTOCOL_VERSION: &str = "1.0";
pub const SUPPORTED_ENGINE_VERSION_PREFIX: &str = "2.0.";
pub const META_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

fn studio_meta_cache() -> &'static Mutex<HashMap<PathBuf, Value>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Value>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn validate_studio_meta(data: &Value) -> Result<(), EngineError> {
    let Some(obj) = data.as_object() else {
        return Err(EngineError::Unavailable(
            "native comic-sol studio.meta payload is invalid".to_string(),
        ));
    };
    let protocol = obj
        .get("protocol_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    if protocol != SUPPORTED_PROTOCOL_VERSION {
        return Err(EngineError::Unavailable(format!(
            "unsupported native comic-sol studio protocol version {protocol:?} (expected {SUPPORTED_PROTOCOL_VERSION:?})"
        )));
    }
    let version = obj
        .get("engine_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !version.starts_with(SUPPORTED_ENGINE_VERSION_PREFIX) {
        return Err(EngineError::Unavailable(format!(
            "unsupported native comic-sol engine version {version:?} (expected {SUPPORTED_ENGINE_VERSION_PREFIX}*)"
        )));
    }
    let has_panel_checks = obj
        .get("panel_check_ids")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_page_checks = obj
        .get("page_check_ids")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_archive_suffix = obj
        .get("archive_suffix")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !has_panel_checks || !has_page_checks || !has_archive_suffix {
        return Err(EngineError::Unavailable(
            "native comic-sol studio.meta response is missing required capabilities".to_string(),
        ));
    }
    Ok(())
}

/// Perform a bounded `studio.meta` handshake against `binary` and verify protocol & engine version.
pub fn verify_engine_binary(binary: &Path, timeout: Duration) -> Result<Value, EngineError> {
    let resolved = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    probe_binary(&resolved).map_err(|e| EngineError::Unavailable(e.message.clone()))?;
    let temp = TempDir::with_prefix("comicsol-meta-")?;
    let root = temp.path().canonicalize()?;
    let client = NativeClient::new(resolved.clone(), root);
    let result = client.call_with_timeout("studio.meta", json!({}), timeout, false);
    client.close();
    let data = result.map_err(|e| {
        EngineError::Unavailable(format!(
            "native comic-sol studio gateway handshake failed: {}",
            e.message
        ))
    })?;
    validate_studio_meta(&data)?;
    let mut guard = studio_meta_cache().lock().expect("meta lock");
    guard.insert(resolved, data.clone());
    Ok(data)
}

/// Verify the configured `comic-sol` binary supports the required Studio gateway protocol & version.
pub fn verify_engine_ready() -> Result<Value, EngineError> {
    let binary = resolve_binary().map_err(|e| EngineError::Unavailable(e.message.clone()))?;
    verify_engine_binary(&binary, META_HANDSHAKE_TIMEOUT)
}

/// Query `studio.meta` once per resolved binary via the bounded NDJSON protocol and cache it.
fn studio_meta() -> Result<Value, EngineError> {
    let binary = resolve_binary().map_err(|e| EngineError::Unavailable(e.message.clone()))?;
    let resolved = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    {
        let guard = studio_meta_cache().lock().expect("meta lock");
        if let Some(meta) = guard.get(&resolved) {
            return Ok(meta.clone());
        }
    }
    verify_engine_binary(&resolved, META_HANDSHAKE_TIMEOUT)
}

pub fn engine_version() -> Result<String, EngineError> {
    let meta = studio_meta()?;
    Ok(meta
        .get("engine_version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string())
}

pub fn archive_suffix() -> Result<String, EngineError> {
    let meta = studio_meta()?;
    Ok(meta
        .get("archive_suffix")
        .and_then(Value::as_str)
        .unwrap_or(".comic-sol-handoff")
        .to_string())
}

pub fn page_size() -> (u32, u32) {
    (PAGE_WIDTH, PAGE_HEIGHT)
}

pub fn layouts() -> BTreeMap<String, Vec<Value>> {
    let inner_width = PAGE_WIDTH - 2 * MARGIN;
    let inner_height = PAGE_HEIGHT - 2 * MARGIN;
    let half_width = (inner_width - GUTTER) / 2;
    let half_height = (inner_height - GUTTER) / 2;
    let third_height = (inner_height - 2 * GUTTER) / 3;
    let support_height = inner_height - GUTTER - HERO_HEIGHT;

    let rect = |x: u32, y: u32, width: u32, height: u32| json!({ "x": x, "y": y, "width": width, "height": height });

    let mut map = BTreeMap::new();
    map.insert(
        "full-page".to_string(),
        vec![rect(MARGIN, MARGIN, inner_width, inner_height)],
    );
    map.insert(
        "two-horizontal".to_string(),
        (0..2)
            .map(|i| {
                rect(
                    MARGIN,
                    MARGIN + i * (half_height + GUTTER),
                    inner_width,
                    half_height,
                )
            })
            .collect(),
    );
    map.insert(
        "three-horizontal".to_string(),
        (0..3)
            .map(|i| {
                rect(
                    MARGIN,
                    MARGIN + i * (third_height + GUTTER),
                    inner_width,
                    third_height,
                )
            })
            .collect(),
    );
    map.insert(
        "hero-top-two-bottom".to_string(),
        vec![
            rect(MARGIN, MARGIN, inner_width, HERO_HEIGHT),
            rect(
                MARGIN,
                MARGIN + HERO_HEIGHT + GUTTER,
                half_width,
                support_height,
            ),
            rect(
                MARGIN + half_width + GUTTER,
                MARGIN + HERO_HEIGHT + GUTTER,
                half_width,
                support_height,
            ),
        ],
    );
    map.insert(
        "two-top-hero-bottom".to_string(),
        vec![
            rect(MARGIN, MARGIN, half_width, support_height),
            rect(
                MARGIN + half_width + GUTTER,
                MARGIN,
                half_width,
                support_height,
            ),
            rect(
                MARGIN,
                MARGIN + support_height + GUTTER,
                inner_width,
                HERO_HEIGHT,
            ),
        ],
    );
    map
}

pub fn check_catalog() -> Result<Value, EngineError> {
    let meta = studio_meta()?;
    Ok(json!({
        "panel": meta.get("panel_check_ids").cloned().unwrap_or_else(|| json!([])),
        "page": meta.get("subjective_page_check_ids").cloned().unwrap_or_else(|| json!([])),
        "traits": CHARACTER_TRAITS,
    }))
}

fn studio_binding(project_root: &Path) -> Result<Option<(Arc<NativeClient>, String)>, EngineError> {
    let resolved = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let Some(container) = resolved.parent() else {
        return Ok(None);
    };
    let Some(projects_root) = container.parent() else {
        return Ok(None);
    };
    if projects_root.file_name().and_then(|n| n.to_str()) != Some("projects") {
        return Ok(None);
    }
    let Some(data_root) = projects_root.parent() else {
        return Ok(None);
    };
    if !data_root.is_dir() {
        return Ok(None);
    }
    let container_name = container
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let project_name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let client = client_for(data_root).map_err(|e| EngineError::Unavailable(e.message.clone()))?;
    Ok(Some((client, format!("{container_name}/{project_name}"))))
}

fn container_binding(container: &Path) -> Result<Option<(Arc<NativeClient>, String)>, EngineError> {
    let resolved = container
        .canonicalize()
        .unwrap_or_else(|_| container.to_path_buf());
    let Some(projects_root) = resolved.parent() else {
        return Ok(None);
    };
    if projects_root.file_name().and_then(|n| n.to_str()) != Some("projects") {
        return Ok(None);
    }
    let Some(data_root) = projects_root.parent() else {
        return Ok(None);
    };
    if !data_root.is_dir() {
        return Ok(None);
    }
    let container_name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let client = client_for(data_root).map_err(|e| EngineError::Unavailable(e.message.clone()))?;
    Ok(Some((client, container_name)))
}

fn atomic_write_bytes(path: &Path, payload: &[u8]) -> Result<(), EngineError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut rnd = [0u8; 6];
    OsRng.fill_bytes(&mut rnd);
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    let temp_path = path.with_file_name(format!(".{fname}.{}.tmp", hex::encode(rnd)));
    fs::write(&temp_path, payload)?;
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(err.into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reading (symlink/reparse-safe, contained within project root)
// ---------------------------------------------------------------------------

fn is_link_or_reparse(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub fn contained(root: &Path, relative: &str, must_exist: bool) -> Result<PathBuf, EngineError> {
    if relative.is_empty() || relative.contains('\\') || relative.starts_with('/') {
        return Err(EngineError::input(
            "relative project path is invalid",
            vec![],
        ));
    }
    if relative.len() > 1 && relative.as_bytes()[1] == b':' {
        return Err(EngineError::input(
            "relative project path must not contain a drive letter",
            vec![],
        ));
    }
    let parts: Vec<&str> = relative.split('/').collect();
    if parts.iter().any(|&p| p.is_empty() || p == "." || p == "..") {
        return Err(EngineError::input(
            "relative project path must stay inside the project",
            vec![],
        ));
    }
    let base = root.canonicalize()?;
    let mut current = base.clone();
    for part in parts {
        current.push(part);
        if is_link_or_reparse(&current) {
            return Err(EngineError::input(
                "project path must not traverse symlinks",
                vec![],
            ));
        }
    }
    let resolved = if current.exists() {
        current.canonicalize()?
    } else {
        current.clone()
    };
    if !resolved.starts_with(&base) {
        return Err(EngineError::input(
            "project path escaped project root",
            vec![],
        ));
    }
    if must_exist && !current.exists() {
        return Err(EngineError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            relative,
        )));
    }
    Ok(current)
}

pub fn read_bytes(
    root: &Path,
    relative: &str,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>, EngineError> {
    let limit = max_bytes.unwrap_or(MAX_READ_BYTES);
    let path = contained(root, relative, true)?;
    let meta = fs::symlink_metadata(&path)?;
    if !meta.file_type().is_file() {
        return Err(EngineError::input(
            "project path is not a regular file",
            vec![],
        ));
    }
    if meta.len() > limit {
        return Err(EngineError::input(
            format!("file exceeds limit of {limit} bytes"),
            vec![],
        ));
    }
    let mut file = File::open(&path)?;
    let mut buf = Vec::with_capacity(meta.len().min(limit) as usize);
    file.by_ref().take(limit + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(EngineError::input(
            format!("file exceeds limit of {limit} bytes"),
            vec![],
        ));
    }
    Ok(buf)
}

pub fn read_json(root: &Path, relative: &str) -> Result<Value, EngineError> {
    let bytes = read_bytes(root, relative, Some(MAX_JSON_BYTES))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| EngineError::input(format!("invalid JSON in {relative}: {e}"), vec![]))
}

pub fn exists(root: &Path, relative: &str) -> bool {
    match contained(root, relative, false) {
        Ok(path) => path.is_file() && !is_link_or_reparse(&path),
        Err(_) => false,
    }
}

pub fn manifest(root: &Path) -> Result<Value, EngineError> {
    let data = read_json(root, "project.json")?;
    if !data.is_object() {
        return Err(EngineError::input(
            "project manifest must be a JSON object",
            vec![],
        ));
    }
    Ok(data)
}

pub fn plan_documents(root: &Path) -> Result<Value, EngineError> {
    let mut map = Map::new();
    for (key, rel) in PLAN_FILES {
        let val = if exists(root, rel) {
            read_json(root, rel)?
        } else {
            Value::Null
        };
        map.insert((*key).to_string(), val);
    }
    Ok(Value::Object(map))
}

pub fn identity_pack(root: &Path) -> Result<Option<Value>, EngineError> {
    if exists(root, IDENTITY_PACK_FILE) {
        Ok(Some(read_json(root, IDENTITY_PACK_FILE)?))
    } else {
        Ok(None)
    }
}

pub fn storyboard_panels(storyboard: Option<&Value>) -> Vec<Value> {
    let Some(pages) = storyboard
        .and_then(|s| s.get("pages"))
        .and_then(Value::as_array)
    else {
        return vec![];
    };
    let mut panels = Vec::new();
    for page in pages {
        if let Some(arr) = page.get("panels").and_then(Value::as_array) {
            for panel in arr {
                if panel.is_object() && panel.get("id").and_then(Value::as_str).is_some() {
                    panels.push(panel.clone());
                }
            }
        }
    }
    panels
}

/// Content digest of the project's regular files, ignoring lock/transaction internals.
///
/// Matches Python's `os.walk` traversal order verbatim: in each directory, sorted regular
/// files are hashed before descending into sorted child directories, preserving exact
/// fingerprints across Python <-> Rust upgrades and rollbacks.
pub fn fingerprint(root: &Path) -> Result<String, EngineError> {
    let mut digest = Sha256::new();
    let mut buf = [0u8; 65536];
    walk_fingerprint(root, root, &mut digest, &mut buf)?;
    Ok(hex::encode(digest.finalize()))
}

fn walk_fingerprint(
    base: &Path,
    dir: &Path,
    digest: &mut Sha256,
    buf: &mut [u8],
) -> Result<(), EngineError> {
    let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf, u64)> = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            subdirs.push((name, path));
        } else if meta.file_type().is_file() {
            files.push((name, path, meta.len()));
        }
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, path, size) in files {
        let rel = path
            .strip_prefix(base)
            .map_err(|e| EngineError::Io(std::io::Error::other(e.to_string())))?;
        let rel_posix = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if rel_posix.starts_with(".comic-sol.lock") || rel_posix.starts_with("logs/transactions/") {
            continue;
        }
        digest.update(format!("{rel_posix}\0{size}\0").as_bytes());
        let mut handle = File::open(&path)?;
        loop {
            let n = handle.read(buf)?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
        }
        digest.update(b"\0");
    }

    subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, subdir) in subdirs {
        walk_fingerprint(base, &subdir, digest, buf)?;
    }
    Ok(())
}

fn panel_review_counts(root: &Path, current_manifest: &Value) -> Value {
    let mut accepted = 0u64;
    let mut failed = 0u64;
    let mut pending = 0u64;
    let mut unreadable = 0u64;

    let mut expected: HashSet<String> = HashSet::new();
    if let Some(arr) = current_manifest.get("panels").and_then(Value::as_array) {
        for pid in arr.iter().filter_map(Value::as_str) {
            if panel_id_regex().is_match(pid) {
                expected.insert(pid.to_string());
            }
        }
    }
    if exists(root, "plan/storyboard.json")
        && let Ok(sb) = read_json(root, "plan/storyboard.json")
    {
        for panel in storyboard_panels(Some(&sb)) {
            if let Some(pid) = panel.get("id").and_then(Value::as_str)
                && panel_id_regex().is_match(pid)
            {
                expected.insert(pid.to_string());
            }
        }
    }

    let mut reviewed: HashSet<String> = HashSet::new();
    if let Ok(qa_dir) = contained(root, "qa/panels", false)
        && qa_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&qa_dir)
    {
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        paths.sort();
        for p in paths {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                reviewed.insert(stem.to_string());
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            match read_json(root, &format!("qa/panels/{name}")) {
                Ok(record) => match record.get("decision").and_then(Value::as_str) {
                    Some(d) if is_accepted_decision(d) => accepted += 1,
                    Some("regenerate") => failed += 1,
                    _ => pending += 1,
                },
                Err(_) => unreadable += 1,
            }
        }
    }

    for pid in expected {
        if !reviewed.contains(&pid) {
            pending += 1;
        }
    }

    json!({
        "accepted": accepted,
        "failed": failed,
        "pending": pending,
        "unreadable": unreadable,
    })
}

pub fn status_summary(root: &Path) -> Result<Value, EngineError> {
    let resolved = root.canonicalize()?;
    let current = manifest(&resolved)?;
    let status = current
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let resolved_str = resolved.to_string_lossy().into_owned();
    let env = run_cli(&["skill", "resume-plan", &resolved_str], false)
        .map_err(|e| EngineError::from_gateway(None, e))?;
    let actions = env
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut stage_actions: HashMap<String, Value> = HashMap::new();
    let mut has_panel_regen = false;
    for action in &actions {
        let artifact = action.get("artifact").and_then(Value::as_str);
        let stage = action.get("stage").and_then(Value::as_str);
        let act_name = action.get("action").and_then(Value::as_str);
        if artifact == Some("stage") {
            if let Some(st) = stage {
                stage_actions.insert(st.to_string(), action.clone());
            }
        } else if stage == Some("generation") && act_name == Some("regenerate") {
            has_panel_regen = true;
        }
    }

    let mut preserved: HashSet<&str> = HashSet::new();
    let mut stale_stage: Option<&str> = None;
    for &stage in RESUME_STAGES {
        let act_name = stage_actions
            .get(stage)
            .and_then(|a| a.get("action"))
            .and_then(Value::as_str);
        if stale_stage.is_none()
            && stage == "generation"
            && has_panel_regen
            && act_name == Some("reuse")
        {
            stale_stage = Some(stage);
        } else if stale_stage.is_none() && act_name == Some("reuse") {
            preserved.insert(stage);
        } else if stale_stage.is_none() {
            stale_stage = Some(stage);
        }
    }

    let mut stages = Vec::with_capacity(RESUME_STAGES.len());
    let mut reached_stale = false;
    for &stage in RESUME_STAGES {
        let state = if preserved.contains(stage) && !reached_stale {
            "complete"
        } else if Some(stage) == stale_stage {
            reached_stale = true;
            if status == "BLOCKED" {
                "blocked"
            } else {
                "stale"
            }
        } else {
            reached_stale = true;
            "pending"
        };
        stages.push(json!({ "stage": stage, "state": state }));
    }

    let next_action = if status == "BLOCKED" {
        let reason = current.get("blocked_reason").and_then(Value::as_str);
        if reason == Some("image-capability-unavailable") {
            json!({ "required": "image capability available" })
        } else {
            let label = reason.filter(|r| !r.is_empty()).unwrap_or("blocked");
            json!({ "resume": label })
        }
    } else if stale_stage.is_none() && is_terminal(&status) {
        json!({ "done": "project is complete" })
    } else if matches!(stale_stage, Some("planning" | "storyboard" | "generation")) {
        json!({ "agent_required": stale_stage.unwrap() })
    } else if let Some(st) = stale_stage {
        json!({ "command": format!("comic-sol skill {st} {resolved_str}") })
    } else {
        Value::Null
    };

    let warnings = current
        .get("warnings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    Ok(json!({
        "project_id": current.get("project_id").cloned().unwrap_or(Value::Null),
        "status": status,
        "stages": stages,
        "panels": panel_review_counts(&resolved, &current),
        "warnings": warnings,
        "blocked_reason": current.get("blocked_reason").cloned().unwrap_or(Value::Null),
        "next_action": next_action,
    }))
}

// ---------------------------------------------------------------------------
// Catalogs (starters)
// ---------------------------------------------------------------------------

type StarterBundle = (Value, Value, Value);

fn starter_cache() -> &'static Mutex<HashMap<String, StarterBundle>> {
    static CACHE: OnceLock<Mutex<HashMap<String, StarterBundle>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_starter_bundle(starter_id: &str) -> Result<(Value, Value, Value), EngineError> {
    {
        let guard = starter_cache().lock().expect("starter cache lock");
        if let Some(bundle) = guard.get(starter_id) {
            return Ok(bundle.clone());
        }
    }
    let temp = TempDir::with_prefix("comicsol-starter-")?;
    let out_root = temp.path().canonicalize()?;
    let out_str = out_root.to_string_lossy().into_owned();
    run_cli(
        &[
            "init",
            "--output-root",
            &out_str,
            "--title",
            starter_id,
            "--starter",
            starter_id,
        ],
        false,
    )
    .map_err(|e| EngineError::from_gateway(None, e))?;

    let mut children: Vec<PathBuf> = fs::read_dir(&out_root)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    if children.len() != 1 {
        return Err(EngineError::Unavailable(format!(
            "native starter {starter_id:?} did not initialize"
        )));
    }
    let project = children.remove(0);
    let story = read_json(&project, "plan/story-plan.json")?;
    let bible = read_json(&project, "plan/character-bible.json")?;
    let storyboard = read_json(&project, "plan/storyboard.json")?;
    let mut guard = starter_cache().lock().expect("starter cache lock");
    guard.insert(
        starter_id.to_string(),
        (story.clone(), bible.clone(), storyboard.clone()),
    );
    Ok((story, bible, storyboard))
}

pub fn starter_documents(starter_id: &str) -> Result<Value, EngineError> {
    let (story, bible, storyboard) = load_starter_bundle(starter_id)?;
    Ok(json!({
        "storyPlan": story,
        "characterBible": bible,
        "storyboard": storyboard,
    }))
}

pub fn starters() -> Result<Vec<Value>, EngineError> {
    let meta = studio_meta()?;
    let names = meta
        .get("starter_names")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut catalog = Vec::new();
    for entry in names {
        let Some(starter_id) = entry.as_str() else {
            continue;
        };
        let (story, bible, storyboard) = load_starter_bundle(starter_id)?;
        let pages = storyboard
            .get("pages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let panel_count: usize = pages
            .iter()
            .filter_map(|p| p.get("panels").and_then(Value::as_array))
            .map(Vec::len)
            .sum();
        let characters: Vec<Value> = bible
            .get("characters")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|c| c.is_object())
                    .map(|c| c.get("name").cloned().unwrap_or(Value::Null))
                    .collect()
            })
            .unwrap_or_default();
        let page_layouts: Vec<Value> = pages
            .iter()
            .filter(|p| p.is_object())
            .map(|p| p.get("layout").cloned().unwrap_or(Value::Null))
            .collect();
        catalog.push(json!({
            "id": starter_id,
            "title": story.get("title").cloned().unwrap_or(Value::Null),
            "logline": story.get("logline").cloned().unwrap_or(Value::Null),
            "tone": story.get("tone").cloned().unwrap_or_else(|| json!([])),
            "pages": pages.len(),
            "panels": panel_count,
            "characters": characters,
            "layouts": page_layouts,
        }));
    }
    Ok(catalog)
}

fn starter_title(starter_id: &str) -> Result<String, EngineError> {
    for entry in starters()? {
        if entry.get("id").and_then(Value::as_str) == Some(starter_id) {
            return Ok(entry
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(starter_id)
                .to_string());
        }
    }
    Err(EngineError::input(
        "That starter is not in the engine catalog.",
        vec![],
    ))
}

// ---------------------------------------------------------------------------
// Creation and archives
// ---------------------------------------------------------------------------

pub fn init_project(
    container: &Path,
    title: &str,
    source: &str,
    language: &str,
    mode: &str,
    page_count: u64,
) -> Result<PathBuf, EngineError> {
    if let Some((client, container_name)) = container_binding(container)? {
        let data = client
            .call(
                "project.create",
                json!({
                    "container": container_name,
                    "title": title,
                    "source_text": source,
                    "request_settings": { "language": language, "mode": mode },
                    "page_count": page_count,
                }),
                false,
            )
            .map_err(|e| EngineError::from_gateway(None, e))?;
        let storage_name = data
            .get("storage_name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                EngineError::Unavailable("missing storage_name from engine".to_string())
            })?;
        return Ok(client
            .data_root()
            .join("projects")
            .join(storage_name)
            .canonicalize()?);
    }

    let resolved_container = container.canonicalize()?;
    let temp = TempDir::with_prefix("comicsol-init-")?;
    let tmp = temp.path().canonicalize()?;
    let source_path = tmp.join("source.txt");
    fs::write(&source_path, source.as_bytes())?;
    let request_path = tmp.join("request.json");
    fs::write(
        &request_path,
        canonical_bytes(&json!({ "language": language, "mode": mode }))?,
    )?;
    let out_str = resolved_container.to_string_lossy().into_owned();
    let src_str = source_path.to_string_lossy().into_owned();
    let req_str = request_path.to_string_lossy().into_owned();
    let pc_str = page_count.to_string();
    let env = run_cli(
        &[
            "init",
            "--output-root",
            &out_str,
            "--title",
            title,
            "--source",
            &src_str,
            "--request-json",
            &req_str,
            "--page-count",
            &pc_str,
        ],
        false,
    )
    .map_err(|e| EngineError::from_gateway(None, e))?;
    let pid = env
        .get("data")
        .and_then(|d| d.get("project_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| EngineError::Unavailable("missing project_id from init".to_string()))?;
    Ok(resolved_container.join(pid).canonicalize()?)
}

pub fn init_starter(container: &Path, starter_id: &str) -> Result<PathBuf, EngineError> {
    let title = starter_title(starter_id)?;
    let root = if let Some((client, container_name)) = container_binding(container)? {
        let data = client
            .call(
                "project.create",
                json!({
                    "container": container_name,
                    "title": title,
                    "starter": starter_id,
                }),
                false,
            )
            .map_err(|e| EngineError::from_gateway(None, e))?;
        let storage_name = data
            .get("storage_name")
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::Unavailable("missing storage_name".to_string()))?;
        client
            .data_root()
            .join("projects")
            .join(storage_name)
            .canonicalize()?
    } else {
        let resolved_container = container.canonicalize()?;
        let out_str = resolved_container.to_string_lossy().into_owned();
        let env = run_cli(
            &[
                "init",
                "--output-root",
                &out_str,
                "--title",
                &title,
                "--starter",
                starter_id,
            ],
            false,
        )
        .map_err(|e| EngineError::from_gateway(None, e))?;
        let pid = env
            .get("data")
            .and_then(|d| d.get("project_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::Unavailable("missing project_id".to_string()))?;
        resolved_container.join(pid).canonicalize()?
    };

    let docs = plan_documents(&root)?;
    publish_prompts_and_identity(&root, &docs)?;
    Ok(root)
}

pub fn import_archive(archive: &Path, container: &Path) -> Result<PathBuf, EngineError> {
    let suffix = archive_suffix()?;
    let archive_name = archive.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !archive_name.ends_with(&suffix) {
        return Err(EngineError::input(
            format!("Archives must use the {suffix} suffix."),
            vec![],
        ));
    }
    if let Some((client, container_name)) = container_binding(container)? {
        let staging_root = client.data_root().join("staging");
        fs::create_dir_all(&staging_root)?;
        let resolved_archive = archive.canonicalize()?;
        let resolved_staging = staging_root.canonicalize()?;
        let (staged_name, cleanup_path) =
            if resolved_archive.parent() == Some(resolved_staging.as_path()) {
                (
                    resolved_archive
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_string(),
                    None,
                )
            } else {
                let name = client.staging_name(&suffix);
                let dst = staging_root.join(&name);
                fs::copy(&resolved_archive, &dst)?;
                (name, Some(dst))
            };
        let call_res = client.call(
            "project.import",
            json!({
                "container": container_name,
                "staging_archive": staged_name,
            }),
            false,
        );
        if let Some(p) = cleanup_path {
            let _ = fs::remove_file(p);
        }
        let data = call_res
            .map_err(|e| EngineError::from_gateway(Some("The engine refused this archive."), e))?;
        let storage_name = data
            .get("storage_name")
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::Unavailable("missing storage_name".to_string()))?;
        return Ok(client
            .data_root()
            .join("projects")
            .join(storage_name)
            .canonicalize()?);
    }

    let arch_str = archive.canonicalize()?.to_string_lossy().into_owned();
    let cont_str = container.canonicalize()?.to_string_lossy().into_owned();
    let env = run_cli(
        &["handoff", "import", &arch_str, "--output-root", &cont_str],
        false,
    )
    .map_err(|e| EngineError::from_gateway(Some("The engine refused this archive."), e))?;
    let dir = env
        .get("data")
        .and_then(|d| d.get("project_dir"))
        .and_then(Value::as_str)
        .ok_or_else(|| EngineError::Unavailable("missing project_dir".to_string()))?;
    Ok(PathBuf::from(dir).canonicalize()?)
}

pub fn export_archive(root: &Path, destination: &Path) -> Result<PathBuf, EngineError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some((client, storage_name)) = studio_binding(root)? {
        let mut rnd = [0u8; 8];
        OsRng.fill_bytes(&mut rnd);
        let export_dir_name = format!("studio-{}", hex::encode(rnd));
        let data = client
            .call(
                "project.export",
                json!({
                    "storage_name": storage_name,
                    "formats": ["archive"],
                    "export_dir_name": export_dir_name,
                    "revision": 1,
                }),
                false,
            )
            .map_err(|e| {
                EngineError::from_gateway(Some("The engine could not export this archive."), e)
            })?;
        let rel = data
            .get("outputs")
            .and_then(|o| o.get("archive"))
            .and_then(|a| a.get("export_relative_path"))
            .and_then(Value::as_str)
            .ok_or_else(|| EngineError::Unavailable("missing archive export path".to_string()))?;
        let produced = client.data_root().join("project-exports").join(rel);
        let copy_res = fs::copy(&produced, destination);
        let _ = fs::remove_dir_all(
            client
                .data_root()
                .join("project-exports")
                .join(&export_dir_name),
        );
        copy_res?;
        return Ok(destination
            .canonicalize()
            .unwrap_or_else(|_| destination.to_path_buf()));
    }

    let root_str = root.canonicalize()?.to_string_lossy().into_owned();
    let dest_str = destination.to_string_lossy().into_owned();
    run_cli(
        &["handoff", "export", &root_str, "--output", &dest_str],
        false,
    )
    .map_err(|e| EngineError::from_gateway(Some("The engine could not export this archive."), e))?;
    Ok(destination
        .canonicalize()
        .unwrap_or_else(|_| destination.to_path_buf()))
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

fn issue_text(issue: &Value) -> String {
    if let Some(obj) = issue.as_object() {
        let path = obj.get("path").and_then(Value::as_str).unwrap_or("");
        let field = obj.get("field").and_then(Value::as_str).unwrap_or("");
        let message = obj.get("message").and_then(Value::as_str).unwrap_or("");
        let location = [path, field]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(".");
        if location.is_empty() {
            message.to_string()
        } else {
            format!("{location}: {message}")
        }
    } else if let Some(s) = issue.as_str() {
        s.to_string()
    } else {
        issue.to_string()
    }
}

pub fn validate_plan(documents: &Value, max_pages: usize) -> Result<Vec<String>, EngineError> {
    let story = documents.get("storyPlan");
    let bible = documents.get("characterBible");
    let storyboard = documents.get("storyboard");

    let mut issues = Vec::new();
    for (key, rel) in PLAN_FILES {
        if !documents.get(*key).is_some_and(Value::is_object) {
            issues.push(format!("{rel}: must be a JSON object"));
        }
    }
    let (Some(story), Some(bible), Some(storyboard)) = (
        story.filter(|v| v.is_object()),
        bible.filter(|v| v.is_object()),
        storyboard.filter(|v| v.is_object()),
    ) else {
        return Ok(issues);
    };

    let pages = storyboard.get("pages").and_then(Value::as_array);
    if let Some(pages_arr) = pages
        && (pages_arr.is_empty() || pages_arr.len() > max_pages)
    {
        issues.push(format!(
            "storyboard.pages: a comic has 1 to {max_pages} pages"
        ));
    }

    let known: HashSet<&str> = bible
        .get("characters")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("id").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();

    if let Some(scenes) = story.get("scenes").and_then(Value::as_array) {
        for scene in scenes {
            let scene_id = scene.get("id").and_then(Value::as_str).unwrap_or("");
            if let Some(chars) = scene.get("characters").and_then(Value::as_array) {
                for cid in chars {
                    if let Some(cid_str) = cid.as_str() {
                        if !known.contains(cid_str) {
                            issues.push(format!(
                                "story-plan.scenes.{scene_id}: unknown character '{cid_str}'"
                            ));
                        }
                    } else {
                        issues.push(format!(
                            "story-plan.scenes.{scene_id}: unknown character {cid}"
                        ));
                    }
                }
            }
        }
    }

    let page_count = pages
        .filter(|arr| (1..=4).contains(&arr.len()))
        .map(Vec::len)
        .unwrap_or(1);

    let temp = TempDir::with_prefix("comicsol-validate-")?;
    let tmp = temp.path().canonicalize()?;
    let source_path = tmp.join("source.txt");
    fs::write(&source_path, b"Validation probe source.")?;
    let request_path = tmp.join("request.json");
    fs::write(
        &request_path,
        canonical_bytes(&json!({ "language": "en", "mode": "short_prompt" }))?,
    )?;
    let out_root = tmp.join("out");
    fs::create_dir_all(&out_root)?;

    let out_str = out_root.to_string_lossy().into_owned();
    let src_str = source_path.to_string_lossy().into_owned();
    let req_str = request_path.to_string_lossy().into_owned();
    let pc_str = page_count.to_string();

    let init_env = run_cli(
        &[
            "init",
            "--output-root",
            &out_str,
            "--title",
            "Plan Validation",
            "--source",
            &src_str,
            "--request-json",
            &req_str,
            "--page-count",
            &pc_str,
        ],
        false,
    )
    .map_err(|e| EngineError::from_gateway(None, e))?;

    let pid = init_env
        .get("data")
        .and_then(|d| d.get("project_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            EngineError::Unavailable("missing project_id in validate probe".to_string())
        })?;
    let project = out_root.join(pid);
    for (key, rel) in PLAN_FILES {
        atomic_write_bytes(&project.join(rel), &canonical_bytes(&documents[*key])?)?;
    }

    let proj_str = project.to_string_lossy().into_owned();
    let val_env = run_cli(&["validate", "--stage", "storyboard", &proj_str], true)
        .map_err(|e| EngineError::from_gateway(None, e))?;
    if let Some(raw_issues) = val_env.get("data").and_then(Value::as_array) {
        for item in raw_issues {
            if item.get("path").and_then(Value::as_str) == Some("project.json") {
                continue;
            }
            issues.push(issue_text(item));
        }
    }

    if issues.is_empty()
        && let Err(err) = run_cli(
            &[
                "skill",
                "character-identity",
                &proj_str,
                "--derive",
                "--allow-missing-references",
            ],
            false,
        )
    {
        issues.push(format!("character-identity-pack: {}", err.message));
    }

    Ok(dedup_preserve_order(issues))
}

pub fn publish_plan(root: &Path, documents: &Value) -> Result<(), EngineError> {
    let issues = validate_plan(documents, 4)?;
    if !issues.is_empty() {
        return Err(EngineError::input(
            "The plan does not pass the engine's validation.",
            issues,
        ));
    }
    let resolved = root.canonicalize()?;
    let resolved_str = resolved.to_string_lossy().into_owned();
    let mut status = manifest(&resolved)?
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if status == "BLOCKED" {
        run_cli(&["resume", &resolved_str], false)
            .map_err(|e| EngineError::from_gateway(None, e))?;
        status = manifest(&resolved)?
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }
    if status != "INIT" {
        run_cli(
            &["skill", "invalidate", &resolved_str, "--from", "planning"],
            false,
        )
        .map_err(|e| EngineError::from_gateway(None, e))?;
    }
    for (key, rel) in PLAN_FILES {
        atomic_write_bytes(&resolved.join(rel), &canonical_bytes(&documents[*key])?)?;
    }
    run_cli(&["bind-plan", &resolved_str], false)
        .map_err(|e| EngineError::from_gateway(None, e))?;
    publish_prompts_and_identity(&resolved, documents)?;

    let plan_check = run_cli(&["validate", "--stage", "plan", &resolved_str], true)
        .map_err(|e| EngineError::from_gateway(None, e))?;
    if plan_check.get("ok").and_then(Value::as_bool) != Some(true) {
        let found = plan_check
            .get("data")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(issue_text).collect())
            .unwrap_or_default();
        return Err(EngineError::input(
            "The plan does not pass the engine's validation.",
            found,
        ));
    }

    let mut status = manifest(&resolved)?
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if status == "INIT" {
        run_cli(&["skill", "record-stage", &resolved_str, "planning"], false)
            .map_err(|e| EngineError::from_gateway(None, e))?;
        run_cli(&["skill", "transition", &resolved_str, "PLANNED"], false)
            .map_err(|e| EngineError::from_gateway(None, e))?;
        status = "PLANNED".to_string();
    }
    if status == "PLANNED" {
        run_cli(&["skill", "transition", &resolved_str, "SCRIPTED"], false)
            .map_err(|e| EngineError::from_gateway(None, e))?;
        status = "SCRIPTED".to_string();
    }

    let board_check = run_cli(&["validate", "--stage", "storyboard", &resolved_str], true)
        .map_err(|e| EngineError::from_gateway(None, e))?;
    if board_check.get("ok").and_then(Value::as_bool) != Some(true) {
        let found = board_check
            .get("data")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(issue_text).collect())
            .unwrap_or_default();
        return Err(EngineError::input(
            "The storyboard does not pass the engine's validation.",
            found,
        ));
    }

    run_cli(
        &["skill", "record-stage", &resolved_str, "storyboard"],
        false,
    )
    .map_err(|e| EngineError::from_gateway(None, e))?;
    if status == "SCRIPTED" {
        run_cli(
            &["skill", "transition", &resolved_str, "STORYBOARDED"],
            false,
        )
        .map_err(|e| EngineError::from_gateway(None, e))?;
    }
    Ok(())
}

fn identity_prompt_block(pack: &Value, character_ids: &[String]) -> Result<String, EngineError> {
    let seen = dedup_preserve_order(character_ids.to_vec());
    let chars_arr = pack
        .get("characters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut entries: HashMap<&str, &Value> = HashMap::new();
    for entry in &chars_arr {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            entries.insert(id, entry);
        }
    }
    let mut missing: Vec<String> = seen
        .iter()
        .filter(|cid| !entries.contains_key(cid.as_str()))
        .cloned()
        .collect();
    missing.sort();
    if !missing.is_empty() {
        return Err(EngineError::input(
            format!("identity pack has no entry for: {}", missing.join(", ")),
            vec![],
        ));
    }

    let mut lines = vec!["IDENTITY LOCK (character-identity-pack 1.0)".to_string()];
    for entry in &chars_arr {
        let Some(entry_id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !seen.iter().any(|s| s == entry_id) {
            continue;
        }
        let traits = entry.get("immutable_traits");
        let wardrobe = entry.get("wardrobe");
        let proportions = entry.get("proportions");

        let str_field = |obj: Option<&Value>, key: &str| -> String {
            obj.and_then(|o| o.get(key))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let str_list = |obj: Option<&Value>, key: &str| -> Vec<String> {
            obj.and_then(|o| o.get(key))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| {
                            v.as_str()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        let mut build_parts = vec![str_field(proportions, "build")];
        build_parts.extend(str_list(proportions, "notes"));

        lines.push(format!("- {entry_id}"));
        lines.push(format!(
            "  immutable: {}; {}; {}",
            str_field(traits, "silhouette"),
            str_field(traits, "face"),
            str_field(traits, "hair"),
        ));
        lines.push(format!(
            "  invariants: {}",
            str_list(traits, "invariants").join("; ")
        ));
        lines.push(format!("  proportions: {}", build_parts.join("; ")));
        lines.push(format!("  wardrobe: {}", str_field(wardrobe, "base")));

        let accessories = str_list(wardrobe, "accessories");
        if !accessories.is_empty() {
            lines.push(format!("  accessories: {}", accessories.join("; ")));
        }
        lines.push(format!(
            "  palette: {}",
            str_list(wardrobe, "palette").join("; ")
        ));
        let avoid = str_list(Some(entry), "avoid");
        if !avoid.is_empty() {
            lines.push(format!("  avoid: {}", avoid.join("; ")));
        }
        let views: Vec<String> = entry
            .get("reference_views")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|v| v.is_object())
                    .map(|v| {
                        format!(
                            "{}={}",
                            v.get("view").and_then(Value::as_str).unwrap_or(""),
                            v.get("path").and_then(Value::as_str).unwrap_or("")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        lines.push(format!("  reference views: {}", views.join("; ")));
    }
    Ok(lines.join("\n"))
}

fn publish_prompts_and_identity(root: &Path, documents: &Value) -> Result<(), EngineError> {
    let resolved = root.canonicalize()?;
    let resolved_str = resolved.to_string_lossy().into_owned();
    run_cli(
        &[
            "skill",
            "character-identity",
            &resolved_str,
            "--derive",
            "--allow-missing-references",
        ],
        false,
    )
    .map_err(|e| {
        EngineError::from_gateway(Some("The engine could not derive the identity pack."), e)
    })?;
    let pack = identity_pack(&resolved)?
        .filter(Value::is_object)
        .ok_or_else(|| {
            EngineError::input("The engine could not derive the identity pack.", vec![])
        })?;
    let prompts = authored_prompts(
        &documents["storyPlan"],
        &documents["characterBible"],
        &documents["storyboard"],
        &pack,
        DEFAULT_STYLE,
    )?;
    for (relative, text) in prompts {
        let target = contained(&resolved, &relative, false)?;
        atomic_write_bytes(&target, text.as_bytes())?;
    }
    Ok(())
}

pub fn authored_prompts(
    story: &Value,
    bible: &Value,
    storyboard: &Value,
    pack: &Value,
    style: &str,
) -> Result<BTreeMap<String, String>, EngineError> {
    let title = story
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Untitled");
    let mut scenes: HashMap<&str, &Value> = HashMap::new();
    if let Some(arr) = story.get("scenes").and_then(Value::as_array) {
        for scene in arr {
            if let Some(id) = scene.get("id").and_then(Value::as_str) {
                scenes.insert(id, scene);
            }
        }
    }

    let get_str = |v: &Value, k: &str| -> String {
        match v.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => "None".to_string(),
            Some(other) => other.to_string(),
        }
    };
    let get_str_list = |v: &Value, k: &str| -> Vec<String> {
        v.get(k)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|x| {
                        x.as_str()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| x.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default()
    };

    let mut prompts = BTreeMap::new();
    if let Some(chars) = bible.get("characters").and_then(Value::as_array) {
        for character in chars {
            let cid = character
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let fp = character
                .get("visual_fingerprint")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut lines = vec![
                format!("Character reference for the comic \"{title}\"."),
                format!("Style: {style}."),
                format!(
                    "Draw {} ({}, {}) as one clean, full-figure, front three-quarter canonical view on a plain light neutral background, evenly lit, nothing cropped.",
                    get_str(character, "name"),
                    get_str(character, "role"),
                    get_str(character, "age_band")
                ),
                format!("Silhouette: {}.", get_str(&fp, "silhouette")),
                format!("Face: {}.", get_str(&fp, "face")),
                format!("Hair: {}.", get_str(&fp, "hair")),
                format!("Wardrobe: {}.", get_str(&fp, "wardrobe")),
                format!("Palette: {}.", get_str_list(&fp, "palette").join(", ")),
            ];
            let props = get_str_list(&fp, "signature_props");
            if !props.is_empty() {
                lines.push(format!("Signature props: {}.", props.join(", ")));
            }
            lines.push(format!(
                "Always visible: {}.",
                get_str_list(&fp, "invariants").join("; ")
            ));
            let mut avoid = get_str_list(&fp, "avoid");
            avoid.extend(
                ["text", "lettering", "logos", "watermarks"]
                    .into_iter()
                    .map(ToString::to_string),
            );
            let avoid = dedup_preserve_order(avoid);
            lines.push(format!("Do not draw: {}.", avoid.join(", ")));
            prompts.insert(
                format!("prompts/references/{cid}.txt"),
                format!("{}\n", lines.join("\n")),
            );
        }
    }

    if let Some(pages) = storyboard.get("pages").and_then(Value::as_array) {
        for page in pages {
            let page_num = page
                .get("number")
                .map(ToString::to_string)
                .unwrap_or_else(|| "None".to_string());
            let Some(panels) = page.get("panels").and_then(Value::as_array) else {
                continue;
            };
            for panel in panels {
                let pid = panel.get("id").and_then(Value::as_str).unwrap_or_default();
                let scene = panel
                    .get("scene_id")
                    .and_then(Value::as_str)
                    .and_then(|id| scenes.get(id).copied())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let character_ids: Vec<String> = panel
                    .get("characters")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let texts: Vec<&Value> = panel
                    .get("text")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter(|t| t.is_object()).collect())
                    .unwrap_or_default();
                let generated_sfx: Vec<String> = texts
                    .iter()
                    .filter(|t| {
                        t.get("kind").and_then(Value::as_str) == Some("sfx")
                            && t.get("render_mode")
                                .and_then(Value::as_str)
                                .unwrap_or("generated-visual")
                                == "generated-visual"
                    })
                    .map(|t| get_str(t, "content"))
                    .collect();
                let mut anchors_set: Vec<String> = texts
                    .iter()
                    .filter(|t| {
                        !(t.get("kind").and_then(Value::as_str) == Some("sfx")
                            && t.get("render_mode")
                                .and_then(Value::as_str)
                                .unwrap_or("generated-visual")
                                == "generated-visual")
                    })
                    .map(|t| get_str(t, "anchor"))
                    .collect();
                anchors_set.sort();
                anchors_set.dedup();

                let mut lines = vec![
                    format!(
                        "Comic panel {pid} for \"{title}\", page {page_num}, panel {}.",
                        get_str(panel, "order")
                    ),
                    format!("Style: {style}."),
                    format!(
                        "Scene: {}, {}. Continuity anchor: {}.",
                        get_str(&scene, "location"),
                        get_str(&scene, "time"),
                        get_str(&scene, "continuity_anchor")
                    ),
                    format!("Beat: {}", get_str(panel, "beat")),
                    format!("Shot: {}.", get_str(panel, "shot")),
                    format!("Composition: {}.", get_str(panel, "composition")),
                    format!("Action: {}", get_str(panel, "action")),
                    format!("Expression: {}.", get_str(panel, "expression")),
                    format!("Lighting: {}.", get_str(panel, "lighting")),
                ];
                let continuity = get_str_list(panel, "continuity");
                if !continuity.is_empty() {
                    lines.push(format!("Keep exactly: {}.", continuity.join("; ")));
                }
                if !character_ids.is_empty() {
                    lines.push(identity_prompt_block(pack, &character_ids)?);
                }
                if !generated_sfx.is_empty() {
                    let quoted: Vec<String> =
                        generated_sfx.iter().map(|c| format!("\"{c}\"")).collect();
                    lines.push(format!(
                        "Integrate each of these sound effects exactly once, spelled exactly: {}.",
                        quoted.join(", ")
                    ));
                } else {
                    lines.push("Draw no sound effects.".to_string());
                }
                if !anchors_set.is_empty() {
                    lines.push(format!(
                        "Keep calm, uncluttered space for lettering near: {}.",
                        anchors_set.join(", ")
                    ));
                }
                let mut negative: Vec<String> = [
                    "speech bubbles",
                    "dialogue",
                    "captions",
                    "lettering",
                    "logos",
                    "signatures",
                    "watermarks",
                ]
                .into_iter()
                .map(ToString::to_string)
                .collect();
                negative.extend(get_str_list(panel, "negative"));
                let negative = dedup_preserve_order(negative);
                lines.push(format!("Do not draw: {}.", negative.join(", ")));
                prompts.insert(
                    format!("prompts/panels/{pid}.txt"),
                    format!("{}\n", lines.join("\n")),
                );
            }
        }
    }

    Ok(prompts)
}

// ---------------------------------------------------------------------------
// Generation handoff
// ---------------------------------------------------------------------------

pub fn prepare_generation(root: &Path) -> Result<Value, EngineError> {
    let status = manifest(root)?
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if matches!(status.as_str(), "INIT" | "PLANNED" | "SCRIPTED") {
        return Err(EngineError::input(
            "Save a complete plan before rendering.",
            vec![],
        ));
    }
    if let Some((client, storage_name)) = studio_binding(root)? {
        let data = client
            .call(
                "handoff.prepare",
                json!({ "storage_name": storage_name }),
                false,
            )
            .map_err(|e| {
                EngineError::from_gateway(Some("The engine could not prepare render jobs."), e)
            })?;
        return Ok(data.get("prepared").cloned().unwrap_or_else(|| json!({})));
    }
    let root_str = root.canonicalize()?.to_string_lossy().into_owned();
    let env = run_cli(&["handoff", "prepare", &root_str], false).map_err(|e| {
        EngineError::from_gateway(Some("The engine could not prepare render jobs."), e)
    })?;
    Ok(env.get("data").cloned().unwrap_or_else(|| json!({})))
}

pub fn inspect_generation(root: &Path) -> Result<Value, EngineError> {
    if !exists(root, "handoff/manifest.json") {
        return Ok(json!({
            "prepared": false,
            "jobs": [],
            "phase": Value::Null,
            "next_action": Value::Null,
        }));
    }
    let mut inspection = if let Some((client, storage_name)) = studio_binding(root)? {
        let data = client
            .call(
                "handoff.inspect",
                json!({ "storage_name": storage_name }),
                true,
            )
            .map_err(|e| EngineError::from_gateway(None, e))?;
        data.get("inspection").cloned().unwrap_or_else(|| json!({}))
    } else {
        let root_str = root.canonicalize()?.to_string_lossy().into_owned();
        let env = run_cli(&["handoff", "inspect", &root_str], false)
            .map_err(|e| EngineError::from_gateway(None, e))?;
        env.get("data").cloned().unwrap_or_else(|| json!({}))
    };
    if let Some(obj) = inspection.as_object_mut() {
        obj.entry("prepared".to_string())
            .or_insert(Value::Bool(true));
    }
    Ok(inspection)
}

#[derive(Debug, Clone)]
pub struct JobBrief {
    pub job_id: String,
    pub subject_kind: String,
    pub subject_id: String,
    pub status: String,
    pub attempt: u64,
    pub prompt: String,
    pub width: u32,
    pub height: u32,
    pub exact_dimensions: bool,
    pub aspect_ratio: Option<String>,
    pub references: Vec<String>,
}

pub fn job_briefs(root: &Path, inspection: Option<&Value>) -> Result<Vec<JobBrief>, EngineError> {
    let owned_insp;
    let insp = match inspection {
        Some(v) => v,
        None => {
            owned_insp = inspect_generation(root)?;
            &owned_insp
        }
    };
    let mut briefs = Vec::new();
    let Some(jobs) = insp.get("jobs").and_then(Value::as_array) else {
        return Ok(briefs);
    };
    for state in jobs {
        let Some(job_path) = state.get("path").and_then(Value::as_str) else {
            continue;
        };
        let job = read_json(root, job_path)?;
        let dims = job.get("requested_dimensions").and_then(Value::as_object);
        let exact = dims.is_some();
        let width = dims
            .and_then(|d| d.get("width"))
            .and_then(Value::as_u64)
            .unwrap_or(1024) as u32;
        let height = dims
            .and_then(|d| d.get("height"))
            .and_then(Value::as_u64)
            .unwrap_or(1024) as u32;
        let attempt = state
            .get("next_attempt")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| {
                state
                    .get("attempts_used")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1)
            });
        let prompt_path = job.get("prompt_path").and_then(Value::as_str).unwrap_or("");
        let prompt = String::from_utf8(read_bytes(root, prompt_path, None)?)
            .map_err(|e| EngineError::input(format!("invalid UTF-8 in prompt: {e}"), vec![]))?;
        let references = job
            .get("references")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| r.get("path").and_then(Value::as_str))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        briefs.push(JobBrief {
            job_id: state
                .get("job_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            subject_kind: state
                .get("subject_kind")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            subject_id: state
                .get("subject_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            status: state
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            attempt,
            prompt,
            width,
            height,
            exact_dimensions: exact,
            aspect_ratio: job
                .get("requested_aspect_ratio")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            references,
        });
    }
    Ok(briefs)
}

pub fn job_brief(root: &Path, job_id: &str) -> Result<JobBrief, EngineError> {
    for brief in job_briefs(root, None)? {
        if brief.job_id == job_id {
            return Ok(brief);
        }
    }
    Err(EngineError::input(
        "That render job is not part of the current handoff.",
        vec![],
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn accept_raster(
    root: &Path,
    job_id: &str,
    raster: &Path,
    executor_id: &str,
    provider: Option<&str>,
    model: Option<&str>,
    used_references: bool,
) -> Result<Value, EngineError> {
    let brief = job_brief(root, job_id)?;
    if brief.status != "ready" {
        return Err(EngineError::input(
            format!("This job is {}, not ready for a new image.", brief.status),
            vec![],
        ));
    }

    if let Some((client, storage_name)) = studio_binding(root)? {
        let staging_root = client.data_root().join("staging");
        fs::create_dir_all(&staging_root)?;
        let staged_name = client.staging_name(".png");
        let staged_path = staging_root.join(&staged_name);
        fs::copy(raster.canonicalize()?, &staged_path)?;

        let mut params = Map::new();
        params.insert("storage_name".to_string(), json!(storage_name));
        params.insert("job_id".to_string(), json!(job_id));
        params.insert("attempt".to_string(), json!(brief.attempt));
        params.insert("staging_raster".to_string(), json!(staged_name));
        params.insert("media_type".to_string(), json!("image/png"));
        params.insert("executor_kind".to_string(), json!("external-tool"));
        params.insert("executor_id".to_string(), json!(executor_id));
        params.insert(
            "capabilities_used".to_string(),
            json!({
                "dimensions": true,
                "localized_edit": false,
                "reference_images": used_references,
            }),
        );
        if let Some(p) = provider {
            params.insert("provider".to_string(), json!(p));
        }
        if let Some(m) = model {
            params.insert("model".to_string(), json!(m));
        }

        let res = client.call("handoff.submit_raster", Value::Object(params), false);
        let _ = fs::remove_file(&staged_path);
        let data =
            res.map_err(|e| EngineError::from_gateway(Some("The engine refused this image."), e))?;

        // Fail closed unless the native engine confirmed canonical panel promotion.
        if brief.subject_kind == "panel" {
            let promoted = data
                .get("promoted_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if promoted.is_none() {
                return Err(EngineError::input(
                    "The engine accepted the attempt but did not confirm panel promotion.",
                    vec![],
                ));
            }
        }
        return Ok(data.get("accepted").cloned().unwrap_or_else(|| json!({})));
    }

    let root_str = root.canonicalize()?.to_string_lossy().into_owned();
    let raster_str = raster.canonicalize()?.to_string_lossy().into_owned();
    let attempt_str = brief.attempt.to_string();
    let mut args = vec![
        "handoff",
        "accept-result",
        &root_str,
        "--job-id",
        job_id,
        "--attempt",
        &attempt_str,
        "--raster",
        &raster_str,
        "--executor-kind",
        "external-tool",
        "--executor-id",
        executor_id,
        "--used-dimensions",
    ];
    if used_references {
        args.push("--used-reference-images");
    }
    if let Some(p) = provider {
        args.extend(["--provider", p]);
    }
    if let Some(m) = model {
        args.extend(["--model", m]);
    }
    if brief.subject_kind == "reference" {
        args.push("--approve-reference");
    }
    let env = run_cli(&args, false)
        .map_err(|e| EngineError::from_gateway(Some("The engine refused this image."), e))?;
    let accepted = env.get("data").cloned().unwrap_or_else(|| json!({}));
    if brief.subject_kind == "panel"
        && accepted.get("duplicate").and_then(Value::as_bool) != Some(true)
    {
        let raster_path = accepted
            .get("raster_path")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                EngineError::input(
                    "The engine accepted the attempt but did not confirm panel promotion.",
                    vec![],
                )
            })?;
        run_cli(
            &[
                "skill",
                "promote-attempt",
                &root_str,
                &brief.subject_id,
                raster_path,
            ],
            false,
        )
        .map_err(|e| EngineError::from_gateway(Some("The engine refused this image."), e))?;
    }
    Ok(accepted)
}

// ---------------------------------------------------------------------------
// Panel review
// ---------------------------------------------------------------------------

fn find_panel(root: &Path, panel_id: &str) -> Result<Value, EngineError> {
    if !panel_id_regex().is_match(panel_id) {
        return Err(EngineError::input("That panel ID is not valid.", vec![]));
    }
    let sb = read_json(root, "plan/storyboard.json")?;
    for panel in storyboard_panels(Some(&sb)) {
        if panel.get("id").and_then(Value::as_str) == Some(panel_id) {
            return Ok(panel);
        }
    }
    Err(EngineError::input(
        "That panel is not in the current storyboard.",
        vec![],
    ))
}

pub fn panel_review_context(root: &Path, panel_id: &str) -> Result<Value, EngineError> {
    let panel = find_panel(root, panel_id)?;
    let raw_rel = format!("panels/raw/{panel_id}.png");
    if !exists(root, &raw_rel) {
        return Err(EngineError::input(
            "This panel has no accepted image to review yet.",
            vec![],
        ));
    }

    let (context, raw_sha256, checks) = if let Some((client, storage_name)) = studio_binding(root)?
    {
        let data = client
            .call(
                "review.panel_input",
                json!({ "storage_name": storage_name, "panel_id": panel_id }),
                true,
            )
            .map_err(|e| EngineError::from_gateway(None, e))?;
        (
            data.get("context").cloned().unwrap_or_else(|| json!({})),
            data.get("raw_sha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            data.get("check_ids").cloned().unwrap_or_else(|| json!([])),
        )
    } else {
        let root_str = root.canonicalize()?.to_string_lossy().into_owned();
        let env = run_cli(
            &[
                "skill",
                "character-quality",
                &root_str,
                "--context",
                panel_id,
            ],
            false,
        )
        .map_err(|e| EngineError::from_gateway(None, e))?;
        let raw_bytes = read_bytes(root, &raw_rel, None)?;
        let sha = hex::encode(Sha256::digest(&raw_bytes));
        let meta = studio_meta()?;
        (
            env.get("data").cloned().unwrap_or_else(|| json!({})),
            sha,
            meta.get("panel_check_ids")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )
    };

    let qa_rel = format!("qa/panels/{panel_id}.json");
    let record = if exists(root, &qa_rel) {
        read_json(root, &qa_rel)?
    } else {
        Value::Null
    };

    let characters: Vec<Value> = context
        .get("characters")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    let traits: Vec<Value> = c
                        .get("traits")
                        .and_then(Value::as_array)
                        .map(|ts| {
                            ts.iter()
                                .map(|t| {
                                    json!({
                                        "trait": t.get("trait").cloned().unwrap_or(Value::Null),
                                        "expected": t.get("expected").cloned().unwrap_or(Value::Null),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    json!({
                        "characterId": c.get("character_id").cloned().unwrap_or(Value::Null),
                        "traits": traits,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(json!({
        "panel": panel,
        "rawSha256": raw_sha256,
        "checks": checks,
        "characters": characters,
        "record": record,
    }))
}

pub fn stale_panel_ids(root: &Path) -> Result<HashSet<String>, EngineError> {
    let issues: Vec<Value> = if let Some((client, storage_name)) = studio_binding(root)? {
        let data = client
            .call(
                "project.run_qa",
                json!({ "storage_name": storage_name, "stage": "panels" }),
                true,
            )
            .map_err(|e| EngineError::from_gateway(None, e))?;
        data.get("qa")
            .and_then(|q| q.get("issues"))
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                EngineError::Unavailable(
                    "native project.run_qa returned an unexpected payload".to_string(),
                )
            })?
    } else {
        let root_str = root.canonicalize()?.to_string_lossy().into_owned();
        let env = run_cli(&["validate", "--stage", "panels", &root_str], true)
            .map_err(|e| EngineError::from_gateway(None, e))?;
        if let Some(arr) = env.get("data").and_then(Value::as_array) {
            arr.clone()
        } else if env.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(EngineError::from_gateway(
                None,
                NativeGatewayError::from_envelope(env),
            ));
        } else {
            return Err(EngineError::Unavailable(
                "native validate returned an unexpected payload".to_string(),
            ));
        }
    };

    let mut stale = HashSet::new();
    for issue in issues {
        if let Some(path) = issue.get("path").and_then(Value::as_str)
            && let Some(rest) = path.strip_prefix("qa/panels/")
            && let Some(pid) = rest.strip_suffix(".json")
        {
            stale.insert(pid.to_string());
        }
    }
    Ok(stale)
}

pub fn panel_decision_with_stale(
    root: &Path,
    panel_id: &str,
    stale: &HashSet<String>,
) -> Option<String> {
    let rel = format!("qa/panels/{panel_id}.json");
    if !exists(root, &rel) {
        return None;
    }
    let Ok(record) = read_json(root, &rel) else {
        return Some("stale".to_string());
    };
    let Some(decision) = record.get("decision").and_then(Value::as_str) else {
        return Some("stale".to_string());
    };
    if !matches!(decision, "accept" | "accept-warning" | "regenerate") {
        return Some("stale".to_string());
    }
    if stale.contains(panel_id) {
        return Some("stale".to_string());
    }
    Some(decision.to_string())
}

pub fn panel_decision(root: &Path, panel_id: &str) -> Result<Option<String>, EngineError> {
    let rel = format!("qa/panels/{panel_id}.json");
    if !exists(root, &rel) {
        return Ok(None);
    }
    let stale = stale_panel_ids(root)?;
    Ok(panel_decision_with_stale(root, panel_id, &stale))
}

pub fn panels_accepted(root: &Path) -> Result<bool, EngineError> {
    let sb = read_json(root, "plan/storyboard.json")?;
    let panels = storyboard_panels(Some(&sb));
    if panels.is_empty() {
        return Ok(false);
    }
    let stale = stale_panel_ids(root)?;
    for panel in panels {
        let Some(pid) = panel.get("id").and_then(Value::as_str) else {
            return Ok(false);
        };
        let rel = format!("qa/panels/{pid}.json");
        if stale.contains(pid) || !exists(root, &rel) {
            return Ok(false);
        }
        let record = read_json(root, &rel)?;
        let Some(dec) = record.get("decision").and_then(Value::as_str) else {
            return Ok(false);
        };
        if !is_accepted_decision(dec) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn publish_panel_review(
    root: &Path,
    panel_id: &str,
    checks: &[Value],
    assessments: &[Value],
    method: &str,
    reviewer: &str,
) -> Result<Value, EngineError> {
    find_panel(root, panel_id)?;
    if !exists(root, &format!("panels/raw/{panel_id}.png")) {
        return Err(EngineError::input(
            "This panel has no accepted image to review yet.",
            vec![],
        ));
    }
    let meta = studio_meta()?;
    let expected_ids: Vec<String> = meta
        .get("panel_check_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let supplied_ids: Vec<Option<&str>> = checks
        .iter()
        .map(|c| c.get("id").and_then(Value::as_str))
        .collect();
    let expected_opts: Vec<Option<&str>> = expected_ids.iter().map(|s| Some(s.as_str())).collect();
    if supplied_ids != expected_opts {
        return Err(EngineError::input(
            format!(
                "A panel review lists these checks in order: {}.",
                expected_ids.join(", ")
            ),
            vec![],
        ));
    }
    if !assessments.iter().all(Value::is_object) {
        return Err(EngineError::input(
            "Character assessments must be objects.",
            vec![],
        ));
    }

    let normalized_checks: Vec<Value> = checks
        .iter()
        .map(|c| {
            let evidence_raw = c.get("evidence").and_then(Value::as_str).unwrap_or("");
            let evidence = evidence_raw
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let regions = c
                .get("regions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            json!({
                "id": c.get("id").cloned().unwrap_or(Value::Null),
                "result": c.get("result").cloned().unwrap_or(Value::Null),
                "severity": c.get("severity").cloned().unwrap_or(Value::Null),
                "evidence": evidence,
                "method": method,
                "reviewer": reviewer,
                "regions": regions,
            })
        })
        .collect();

    let Some((client, storage_name)) = studio_binding(root)? else {
        return Err(EngineError::input(
            "Panel reviews require a Studio-managed project data root.",
            vec![],
        ));
    };
    let data = client
        .call(
            "review.publish_panel",
            json!({
                "storage_name": storage_name,
                "panel_id": panel_id,
                "checks": normalized_checks,
                "character_assessments": assessments,
                "reviewed_at": utc_now(),
            }),
            false,
        )
        .map_err(|e| EngineError::from_gateway(Some("The engine refused this review."), e))?;
    Ok(data.get("record").cloned().unwrap_or_else(|| json!({})))
}

// ---------------------------------------------------------------------------
// Pages: letter, compose, review, finalize
// ---------------------------------------------------------------------------

pub fn compose_pages(root: &Path) -> Result<Vec<String>, EngineError> {
    if !panels_accepted(root)? {
        return Err(EngineError::input(
            "Accept every panel before composing pages.",
            vec![],
        ));
    }
    let m = manifest(root)?;
    let status = m.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "QA_READY" | "LETTERED" | "COMPOSED") {
        return Err(EngineError::input(
            "This project is not ready to compose pages.",
            vec![],
        ));
    }
    let Some((client, storage_name)) = studio_binding(root)? else {
        return Err(EngineError::input(
            "Page composition requires a Studio-managed project data root.",
            vec![],
        ));
    };
    client
        .call(
            "pages.prepare",
            json!({ "storage_name": storage_name }),
            false,
        )
        .map_err(|e| EngineError::from_gateway(Some("Lettering or composition failed."), e))?;
    let page_count = manifest(root)?
        .get("settings")
        .and_then(|s| s.get("page_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok((1..=page_count)
        .map(|n| format!("pages/page-{n:03}.png"))
        .collect())
}

fn find_page(root: &Path, number: u64) -> Result<Value, EngineError> {
    let sb = read_json(root, "plan/storyboard.json")?;
    if let Some(pages) = sb.get("pages").and_then(Value::as_array) {
        for page in pages {
            if page.get("number").and_then(Value::as_u64) == Some(number) {
                return Ok(page.clone());
            }
        }
    }
    Err(EngineError::input(
        "That page is not in the current storyboard.",
        vec![],
    ))
}

pub fn page_review_context(root: &Path, number: u64) -> Result<Value, EngineError> {
    let page = find_page(root, number)?;
    let status = manifest(root)?
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !matches!(status.as_str(), "COMPOSED" | "EXPORTED") && !is_terminal(&status) {
        return Err(EngineError::input(
            "Compose the pages before reviewing them.",
            vec![],
        ));
    }

    let data = if let Some((client, storage_name)) = studio_binding(root)? {
        client
            .call(
                "review.page_input",
                json!({ "storage_name": storage_name, "page_number": number }),
                true,
            )
            .map_err(|e| EngineError::from_gateway(None, e))?
    } else {
        let root_str = root.canonicalize()?.to_string_lossy().into_owned();
        let num_str = number.to_string();
        run_cli(
            &[
                "skill",
                "page-quality",
                &root_str,
                "--page",
                &num_str,
                "--context",
            ],
            false,
        )
        .map_err(|e| EngineError::from_gateway(None, e))?
        .get("data")
        .cloned()
        .unwrap_or_else(|| json!({}))
    };

    let mut content_map: HashMap<(String, String), Value> = HashMap::new();
    if let Some(panels) = page.get("panels").and_then(Value::as_array) {
        for panel in panels {
            let pid = panel
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if let Some(items) = panel.get("text").and_then(Value::as_array) {
                for item in items {
                    if item.get("kind").and_then(Value::as_str) == Some("dialogue") {
                        let tid = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        content_map.insert(
                            (pid.clone(), tid),
                            item.get("content").cloned().unwrap_or(Value::Null),
                        );
                    }
                }
            }
        }
    }

    let balloons: Vec<Value> = data
        .get("dialogue_targets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|target| {
                    let pid = target
                        .get("panel_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let tid = target
                        .get("text_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let content = content_map
                        .get(&(pid.clone(), tid.clone()))
                        .cloned()
                        .unwrap_or(Value::Null);
                    json!({
                        "panelId": pid,
                        "textId": tid,
                        "speaker": target.get("speaker").cloned().unwrap_or(Value::Null),
                        "content": content,
                        "voiceSource": target.get("voice_source").cloned().unwrap_or(Value::Null),
                        "speakerAnchor": target.get("speaker_anchor").cloned().unwrap_or(Value::Null),
                        "tip": target.get("tip").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let record = data.get("existing_record").cloned().unwrap_or(Value::Null);
    let stale: Value = if !record.is_null() {
        let qa_path = format!("qa/pages/page-{number:03}.json");
        let issues = validate(root, "all")?;
        Value::Bool(issues.iter().any(|i| i.starts_with(&qa_path)))
    } else {
        Value::Null
    };

    let page_png = format!("pages/page-{number:03}.png");
    let page_sha = if exists(root, &page_png) {
        let bytes = read_bytes(root, &page_png, None)?;
        Value::String(hex::encode(Sha256::digest(&bytes)))
    } else {
        Value::Null
    };

    let checks = data
        .get("subjective_check_ids")
        .cloned()
        .unwrap_or_else(|| {
            studio_meta()
                .ok()
                .and_then(|m| m.get("subjective_page_check_ids").cloned())
                .unwrap_or_else(|| json!([]))
        });

    Ok(json!({
        "number": number,
        "pageSha256": page_sha,
        "page": page,
        "checks": checks,
        "balloons": balloons,
        "record": record,
        "recordStale": stale,
    }))
}

pub fn publish_page_review(
    root: &Path,
    number: u64,
    checks: &[Value],
    balloon_results: &Map<String, Value>,
    method: &str,
    reviewer: &str,
) -> Result<Value, EngineError> {
    let context = page_review_context(root, number)?;
    let mut regions = Vec::new();
    if let Some(balloons) = context.get("balloons").and_then(Value::as_array) {
        for balloon in balloons {
            let pid = balloon.get("panelId").and_then(Value::as_str).unwrap_or("");
            let tid = balloon.get("textId").and_then(Value::as_str).unwrap_or("");
            let key = format!("{pid}/{tid}");
            let result = balloon_results.get(&key).and_then(Value::as_str);
            if !matches!(result, Some("pass" | "fail")) {
                return Err(EngineError::input(
                    "Mark every balloon tail as pass or fail.",
                    vec![key],
                ));
            }
            regions.push(json!({
                "panel_id": pid,
                "text_id": tid,
                "speaker": balloon.get("speaker").cloned().unwrap_or(Value::Null),
                "voice_source": balloon.get("voiceSource").cloned().unwrap_or(Value::Null),
                "speaker_anchor": balloon.get("speakerAnchor").cloned().unwrap_or(Value::Null),
                "tip": balloon.get("tip").cloned().unwrap_or(Value::Null),
                "result": result.unwrap(),
            }));
        }
    }

    let visual: Vec<Value> = checks
        .iter()
        .map(|c| {
            let check_id = c.get("id").and_then(Value::as_str);
            let evidence_raw = c.get("evidence").and_then(Value::as_str).unwrap_or("");
            let evidence = evidence_raw
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let reg = if check_id == Some("bubble-tail-direction") {
                regions.clone()
            } else {
                vec![]
            };
            json!({
                "id": c.get("id").cloned().unwrap_or(Value::Null),
                "result": c.get("result").cloned().unwrap_or(Value::Null),
                "severity": c.get("severity").cloned().unwrap_or(Value::Null),
                "evidence": evidence,
                "method": method,
                "reviewer": reviewer,
                "regions": reg,
            })
        })
        .collect();

    let Some((client, storage_name)) = studio_binding(root)? else {
        return Err(EngineError::input(
            "Page reviews require a Studio-managed project data root.",
            vec![],
        ));
    };
    let data = client
        .call(
            "review.publish_page",
            json!({
                "storage_name": storage_name,
                "page_number": number,
                "checks": visual,
                "reviewer": reviewer,
                "reviewed_at": utc_now(),
            }),
            false,
        )
        .map_err(|e| EngineError::from_gateway(Some("The engine refused this page review."), e))?;
    Ok(data.get("record").cloned().unwrap_or_else(|| json!({})))
}

pub fn pages_reviewed(root: &Path) -> Result<bool, EngineError> {
    let page_count = manifest(root)?
        .get("settings")
        .and_then(|s| s.get("page_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if page_count == 0 {
        return Ok(false);
    }
    let issues = validate(root, "all")?;
    for number in 1..=page_count {
        let rel = format!("qa/pages/page-{number:03}.json");
        if !exists(root, &rel) {
            return Ok(false);
        }
        if issues.iter().any(|i| i.starts_with(&rel)) {
            return Ok(false);
        }
        let rec = read_json(root, &rel)?;
        let Some(dec) = rec.get("decision").and_then(Value::as_str) else {
            return Ok(false);
        };
        if !is_accepted_decision(dec) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn finalize(root: &Path) -> Result<Value, EngineError> {
    if !panels_accepted(root)? {
        return Err(EngineError::input(
            "Accept every panel before finishing the comic.",
            vec![],
        ));
    }
    if !pages_reviewed(root)? {
        return Err(EngineError::input(
            "Review and accept every composed page before finishing.",
            vec![],
        ));
    }
    let Some((client, storage_name)) = studio_binding(root)? else {
        return Err(EngineError::input(
            "Finalization requires a Studio-managed project data root.",
            vec![],
        ));
    };
    let data = client
        .call(
            "project.finalize",
            json!({ "storage_name": storage_name }),
            false,
        )
        .map_err(|e| {
            EngineError::from_gateway(Some("The engine could not finish the comic."), e)
        })?;
    Ok(data.get("result").cloned().unwrap_or_else(|| json!({})))
}

pub fn validate(root: &Path, stage: &str) -> Result<Vec<String>, EngineError> {
    let raw_issues = if let Some((client, storage_name)) = studio_binding(root)? {
        let data = client
            .call(
                "project.run_qa",
                json!({ "storage_name": storage_name, "stage": stage }),
                true,
            )
            .map_err(|e| EngineError::from_gateway(None, e))?;
        data.get("qa")
            .and_then(|q| q.get("issues"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        let root_str = root.canonicalize()?.to_string_lossy().into_owned();
        let env = run_cli(&["validate", "--stage", stage, &root_str], true)
            .map_err(|e| EngineError::from_gateway(None, e))?;
        env.get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    Ok(raw_issues.iter().map(issue_text).collect())
}

pub fn engine_events(root: &Path, limit: usize) -> Vec<Value> {
    if !exists(root, "logs/events.jsonl") {
        return vec![];
    }
    let Ok(bytes) = read_bytes(root, "logs/events.jsonl", None) else {
        return vec![];
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return vec![];
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..]
        .iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}
