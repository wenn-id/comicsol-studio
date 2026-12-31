//! Record a real Studio session for the GitHub Pages preview (`comicsol-studio pages-record`).
//! Replaces `pages/record.py` by driving the real Rust Studio server + native engine through
//! the complete Rooftop Stories sample workflow.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use reqwest::header::{COOKIE, HeaderMap, HeaderValue};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpListener;
use uuid::Uuid;

use crate::api::build_app;
use crate::config::{ProviderKeys, StudioConfig};
use crate::providers::Providers;
use crate::services::rasters;

fn stage_of(path: &str) -> &'static str {
    if path.ends_with("/finalize") {
        "finish"
    } else if path.contains("/review") || path.ends_with("/pages/compose") {
        "review"
    } else if path.contains("/render/") {
        "render"
    } else {
        "plan"
    }
}

fn default_page_evidence(check_id: &str, number: u64) -> String {
    match check_id {
        "reading-order" => format!(
            "Panels read left to right, top to bottom in storyboard order on page {number}."
        ),
        "lettering" => format!(
            "Lettering sits in protected space on page {number} and does not cover important artwork."
        ),
        "balloon-tails" => {
            format!("Every balloon tail on page {number} points at the speaking character.")
        }
        "layout" => {
            format!("Page {number} uses the planned layout with even gutters and no clipped panel.")
        }
        "continuity" => format!(
            "Character appearance and the planned setting stay consistent across page {number}."
        ),
        _ => format!("{check_id} on page {number} matches the storyboard."),
    }
}

fn extension_for_content_type(ct: &str) -> &'static str {
    match ct {
        "image/webp" => ".webp",
        "image/png" => ".png",
        "application/pdf" => ".pdf",
        "text/markdown" => ".md",
        _ => ".bin",
    }
}

pub async fn record_pages_session(sample: &Path, out: &Path) -> Result<(usize, usize), String> {
    let temp = TempDir::with_prefix("comicsol-pages-record-")
        .map_err(|e| format!("failed to create temp data root: {e}"))?;
    let data_root = temp
        .path()
        .canonicalize()
        .map_err(|e| format!("failed to canonicalize temp dir: {e}"))?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("failed to bind ephemeral loopback port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed to read local addr: {e}"))?
        .port();

    let config = StudioConfig::build(
        data_root,
        "127.0.0.1".to_string(),
        port,
        ProviderKeys::default(),
        None,
        false,
        None,
    )
    .map_err(|e| e.to_string())?;

    let (router, state) =
        build_app(config, Some(Providers::default())).map_err(|e| e.to_string())?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    let base_url = format!("http://127.0.0.1:{port}");
    let res = run_recorder(sample, out, &base_url).await;

    let _ = shutdown_tx.send(());
    let _ = server.await;
    state.studio.close();
    res
}

/// Deduplicate recorded file conversion by `(content_type, input_sha256)` within a recording
/// so revision-bumped URLs pointing to unchanged PNGs do not re-encode WebP repeatedly.
pub struct RecordedFileCache {
    files_dir: PathBuf,
    by_input: HashMap<(String, String), String>,
}

impl RecordedFileCache {
    pub fn new(files_dir: PathBuf) -> Self {
        Self {
            files_dir,
            by_input: HashMap::new(),
        }
    }

    pub fn store_with_encoder<F>(
        &mut self,
        content_type: &str,
        raw_bytes: &[u8],
        mut encode_png_to_webp: F,
    ) -> Result<String, String>
    where
        F: FnMut(&[u8]) -> Result<Vec<u8>, String>,
    {
        let input_digest = hex::encode(Sha256::digest(raw_bytes));
        let cache_key = (content_type.to_string(), input_digest);
        if let Some(existing) = self.by_input.get(&cache_key) {
            return Ok(existing.clone());
        }

        let (kind, out_bytes) = if content_type == "image/png" {
            ("image/webp", encode_png_to_webp(raw_bytes)?)
        } else {
            (content_type, raw_bytes.to_vec())
        };
        let ext = extension_for_content_type(kind);
        let out_hash = hex::encode(Sha256::digest(&out_bytes));
        let name = format!("{}{ext}", &out_hash[..16]);
        let target = self.files_dir.join(&name);
        if !target.exists() {
            fs::write(&target, &out_bytes)
                .map_err(|e| format!("failed writing {}: {e}", target.display()))?;
        }
        let rel = format!("files/{name}");
        self.by_input.insert(cache_key, rel.clone());
        Ok(rel)
    }
}

struct Recorder {
    sample: PathBuf,
    out: PathBuf,
    base_url: String,
    http: reqwest::Client,
    csrf: String,
    cookie_header: String,
    art: HashMap<String, String>,
    page_evidence: HashMap<String, String>,
    panel_qa: HashMap<String, Value>,
    responses: BTreeMap<String, Value>,
    files: BTreeMap<String, String>,
    file_cache: RecordedFileCache,
    steps: Vec<Value>,
    project: Option<Value>,
    file_url_re: Regex,
}

impl Recorder {
    async fn init(sample: &Path, out: &Path, base_url: &str) -> Result<Self, String> {
        if out.exists() {
            fs::remove_dir_all(out).map_err(|e| format!("failed to clear output dir: {e}"))?;
        }
        fs::create_dir_all(out.join("files"))
            .map_err(|e| format!("failed to create files dir: {e}"))?;

        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;

        let resp = http
            .get(format!("{base_url}/api/session"))
            .send()
            .await
            .map_err(|e| format!("session request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("GET /api/session failed: {}", resp.status()));
        }
        let cookie_header = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|s| s.split(';').next())
            .collect::<Vec<_>>()
            .join("; ");
        let sess: Value = resp
            .json()
            .await
            .map_err(|e| format!("invalid session json: {e}"))?;
        let csrf = sess
            .get("csrfToken")
            .and_then(Value::as_str)
            .ok_or("missing csrfToken")?
            .to_string();

        let page_ev_path = sample.join("qa").join("pages.json");
        let page_evidence: HashMap<String, String> = if page_ev_path.is_file() {
            serde_json::from_str(
                &fs::read_to_string(&page_ev_path)
                    .map_err(|e| format!("failed to read pages.json: {e}"))?,
            )
            .map_err(|e| format!("invalid pages.json: {e}"))?
        } else {
            HashMap::new()
        };

        let mut panel_qa = HashMap::new();
        let panels_qa_dir = sample.join("qa").join("panels");
        if panels_qa_dir.is_dir() {
            let mut entries: Vec<PathBuf> = fs::read_dir(&panels_qa_dir)
                .map_err(|e| format!("failed to read qa/panels: {e}"))?
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            entries.sort();
            for p in entries {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    let val: Value = serde_json::from_str(
                        &fs::read_to_string(&p)
                            .map_err(|e| format!("failed to read {}: {e}", p.display()))?,
                    )
                    .map_err(|e| format!("invalid json in {}: {e}", p.display()))?;
                    panel_qa.insert(stem.to_string(), val);
                }
            }
        }

        Ok(Self {
            sample: sample.to_path_buf(),
            out: out.to_path_buf(),
            base_url: base_url.to_string(),
            http,
            csrf,
            cookie_header,
            art: HashMap::new(),
            page_evidence,
            panel_qa,
            responses: BTreeMap::new(),
            files: BTreeMap::new(),
            file_cache: RecordedFileCache::new(out.join("files")),
            steps: Vec::new(),
            project: None,
            file_url_re: Regex::new(r#"/api/projects/[a-f0-9]{24}/(?:files|thumb)/[^"\s]+"#)
                .expect("valid regex"),
        })
    }

    fn write_headers(&self, revision: Option<i64>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            "x-csrf-token",
            HeaderValue::from_str(&self.csrf).expect("valid header"),
        );
        h.insert(
            "idempotency-key",
            HeaderValue::from_str(&Uuid::new_v4().to_string()).expect("valid header"),
        );
        if !self.cookie_header.is_empty() {
            h.insert(
                COOKIE,
                HeaderValue::from_str(&self.cookie_header).expect("valid cookie"),
            );
        }
        if let Some(rev) = revision {
            h.insert(
                "x-revision",
                HeaderValue::from_str(&rev.to_string()).expect("valid rev"),
            );
        }
        h
    }

    async fn keep(&mut self, status: u16, body: Value) -> Result<String, String> {
        let entry = json!({ "status": status, "body": body });
        let blob = serde_json::to_string(&entry)
            .map_err(|e| format!("failed to serialize recording entry: {e}"))?;
        let digest = hex::encode(Sha256::digest(blob.as_bytes()));
        let key = digest[..16].to_string();
        self.responses.insert(key.clone(), entry);

        let urls: Vec<String> = self
            .file_url_re
            .find_iter(&blob)
            .map(|m| m.as_str().to_string())
            .collect();
        for url in urls {
            self.keep_file(&url).await?;
        }
        Ok(key)
    }

    async fn keep_file(&mut self, url: &str) -> Result<(), String> {
        if self.files.contains_key(url) {
            return Ok(());
        }
        let resp = self
            .http
            .get(format!("{}{url}", self.base_url))
            .send()
            .await
            .map_err(|e| format!("GET {url} failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("GET {url} returned {}", resp.status()));
        }
        let kind = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .split(';')
            .next()
            .unwrap_or("application/octet-stream")
            .to_string();
        let content = resp
            .bytes()
            .await
            .map_err(|e| format!("failed reading {url}: {e}"))?;
        let rel = self.file_cache.store_with_encoder(&kind, &content, |raw| {
            rasters::png_to_webp(raw).map_err(|e| format!("failed converting {url} to webp: {e}"))
        })?;
        self.files.insert(url.to_string(), rel);
        Ok(())
    }

    async fn read_endpoint(&mut self, path: &str) -> Result<String, String> {
        let resp = self
            .http
            .get(format!("{}{path}", self.base_url))
            .send()
            .await
            .map_err(|e| format!("GET {path} failed: {e}"))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("reading GET {path}: {e}"))?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid JSON on GET {path}: {e}"))?
        };
        self.keep(status, body).await
    }

    async fn reads(&mut self) -> Result<Value, String> {
        let mut map = BTreeMap::new();
        map.insert(
            "/api/projects".to_string(),
            Value::String(self.read_endpoint("/api/projects").await?),
        );
        let Some(proj) = self.project.clone() else {
            return Ok(serde_json::to_value(map).unwrap());
        };
        let pid = proj.get("id").and_then(Value::as_str).unwrap_or("");
        let base = format!("/api/projects/{pid}");
        for path in [
            base.clone(),
            format!("{base}/activity"),
            format!("{base}/validation"),
        ] {
            map.insert(
                path.clone(),
                Value::String(self.read_endpoint(&path).await?),
            );
        }
        if let Some(panels) = proj.get("panels").and_then(Value::as_array) {
            for panel in panels {
                if !panel.get("image").unwrap_or(&Value::Null).is_null()
                    && let Some(panel_id) = panel.get("id").and_then(Value::as_str)
                {
                    let path = format!("{base}/panels/{panel_id}/review");
                    map.insert(
                        path.clone(),
                        Value::String(self.read_endpoint(&path).await?),
                    );
                }
            }
        }
        if let Some(pages) = proj.get("pages").and_then(Value::as_array) {
            for page in pages {
                if !page.get("image").unwrap_or(&Value::Null).is_null()
                    && let Some(num) = page.get("number").and_then(Value::as_u64)
                {
                    let path = format!("{base}/pages/{num}/review");
                    map.insert(
                        path.clone(),
                        Value::String(self.read_endpoint(&path).await?),
                    );
                }
            }
        }
        Ok(serde_json::to_value(map).unwrap())
    }

    async fn step_json(
        &mut self,
        label: &str,
        method: &str,
        path: &str,
        with_revision: bool,
        body: Option<Value>,
    ) -> Result<(), String> {
        let rev = if with_revision {
            self.project
                .as_ref()
                .and_then(|p| p.get("revision"))
                .and_then(Value::as_i64)
        } else {
            None
        };
        let req_method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| format!("invalid method {method}: {e}"))?;
        let mut req = self
            .http
            .request(req_method, format!("{}{path}", self.base_url))
            .headers(self.write_headers(rev));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("{label}: {method} {path} failed: {e}"))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("{label}: failed reading body: {e}"))?;
        if status >= 400 {
            return Err(format!(
                "{label}: {method} {path} returned {status}: {}",
                String::from_utf8_lossy(&bytes)
            ));
        }
        let parsed = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .map_err(|e| format!("{label}: invalid json response: {e}"))?
        };
        if parsed.is_object() && parsed.get("revision").is_some() {
            self.project = Some(parsed.clone());
        }
        let resp_ref = self.keep(status, parsed).await?;
        let reads = self.reads().await?;
        self.steps.push(json!({
            "label": label,
            "stage": stage_of(path),
            "write": { "method": method, "path": path, "response": resp_ref },
            "reads": reads,
        }));
        Ok(())
    }

    async fn step_upload(
        &mut self,
        label: &str,
        path: &str,
        file_path: &Path,
    ) -> Result<(), String> {
        let rev = self
            .project
            .as_ref()
            .and_then(|p| p.get("revision"))
            .and_then(Value::as_i64);
        let bytes = fs::read(file_path)
            .map_err(|e| format!("{label}: failed reading {}: {e}", file_path.display()))?;
        let fname = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("art.png")
            .to_string();
        let mime = mime_guess::from_path(file_path)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        let part = Part::bytes(bytes)
            .file_name(fname)
            .mime_str(&mime)
            .map_err(|e| format!("invalid mime: {e}"))?;
        let form = Form::new().part("image", part);
        let resp = self
            .http
            .post(format!("{}{path}", self.base_url))
            .headers(self.write_headers(rev))
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("{label}: upload failed: {e}"))?;
        let status = resp.status().as_u16();
        let resp_bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("{label}: reading response failed: {e}"))?;
        if status >= 400 {
            return Err(format!(
                "{label}: POST {path} returned {status}: {}",
                String::from_utf8_lossy(&resp_bytes)
            ));
        }
        let parsed: Value = serde_json::from_slice(&resp_bytes)
            .map_err(|e| format!("{label}: invalid json: {e}"))?;
        if parsed.is_object() && parsed.get("revision").is_some() {
            self.project = Some(parsed.clone());
        }
        let resp_ref = self.keep(status, parsed).await?;
        let reads = self.reads().await?;
        self.steps.push(json!({
            "label": label,
            "stage": stage_of(path),
            "write": { "method": "POST", "path": path, "response": resp_ref },
            "reads": reads,
        }));
        Ok(())
    }

    fn read_plan_doc(&self, name: &str) -> Result<Value, String> {
        let p = self.sample.join("plan").join(name);
        let raw =
            fs::read_to_string(&p).map_err(|e| format!("failed reading {}: {e}", p.display()))?;
        serde_json::from_str(&raw).map_err(|e| format!("invalid json in {}: {e}", p.display()))
    }

    async fn upload_ready(&mut self) -> Result<(), String> {
        let proj = self.project.clone().ok_or("no project")?;
        let pid = proj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let project_path = format!("/api/projects/{pid}");
        let mut jobs: Vec<Value> = proj
            .get("generation")
            .and_then(|g| g.get("jobs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        jobs.sort_by(|a, b| {
            let ka = a.get("kind").and_then(Value::as_str) != Some("reference");
            let kb = b.get("kind").and_then(Value::as_str) != Some("reference");
            let sa = a.get("subjectId").and_then(Value::as_str).unwrap_or("");
            let sb = b.get("subjectId").and_then(Value::as_str).unwrap_or("");
            (ka, sa).cmp(&(kb, sb))
        });

        for job in jobs {
            if job.get("status").and_then(Value::as_str) != Some("ready") {
                continue;
            }
            let subject_id = job
                .get("subjectId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let job_id = job
                .get("jobId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let kind = job.get("kind").and_then(Value::as_str).unwrap_or("");
            let art_path = if let Some(rel) = self.art.get(&subject_id) {
                self.sample.join("source").join(rel)
            } else if kind == "reference" {
                self.sample
                    .join("references")
                    .join("characters")
                    .join(format!("{subject_id}.png"))
            } else {
                self.sample
                    .join("panels")
                    .join(&subject_id)
                    .join("clean.png")
            };
            self.step_upload(
                &format!("Upload art for {subject_id}"),
                &format!("{project_path}/render/jobs/{job_id}/upload"),
                &art_path,
            )
            .await?;
        }
        Ok(())
    }

    async fn review_panel(&mut self, panel_id: &str) -> Result<(), String> {
        let pid = self
            .project
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let project_path = format!("/api/projects/{pid}");
        let ctx: Value = self
            .http
            .get(format!(
                "{}{project_path}/panels/{panel_id}/review",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| format!("panel review context failed: {e}"))?
            .json()
            .await
            .map_err(|e| format!("panel review context json failed: {e}"))?;

        let mut evidence_map: HashMap<String, String> = HashMap::new();
        if let Some(qa) = self.panel_qa.get(panel_id)
            && let Some(arr) = qa.get("checks").and_then(Value::as_array)
        {
            for item in arr {
                if let (Some(id), Some(ev)) = (
                    item.get("id").and_then(Value::as_str),
                    item.get("evidence").and_then(Value::as_str),
                ) {
                    evidence_map.insert(id.to_string(), ev.to_string());
                }
            }
        }

        let checks: Vec<Value> = ctx
            .get("checks")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|cid| {
                        let ev = evidence_map.get(cid).cloned().unwrap_or_else(|| {
                            format!("{cid} on {panel_id} matches the storyboard description.")
                        });
                        json!({
                            "id": cid,
                            "result": "pass",
                            "severity": "error",
                            "evidence": ev,
                            "regions": [],
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut assessments = Vec::new();
        if let Some(chars) = ctx.get("characters").and_then(Value::as_array) {
            for character in chars {
                let cid = character
                    .get("characterId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = character.get("name").and_then(Value::as_str).unwrap_or(cid);
                if let Some(traits) = character.get("traits").and_then(Value::as_array) {
                    for tr in traits {
                        let tname = tr.get("trait").and_then(Value::as_str).unwrap_or("");
                        let expected =
                            serde_json::to_string(tr.get("expected").unwrap_or(&Value::Null))
                                .unwrap_or_else(|_| "null".to_string());
                        assessments.push(json!({
                            "character_id": cid,
                            "trait": tname,
                            "result": "pass",
                            "severity": "error",
                            "evidence": format!("{name}'s {tname} is consistent with the retained reference and plan: {expected}."),
                        }));
                    }
                }
            }
        }

        self.step_json(
            &format!("Review panel {panel_id}"),
            "POST",
            &format!("{project_path}/panels/{panel_id}/review"),
            true,
            Some(json!({ "checks": checks, "assessments": assessments })),
        )
        .await
    }

    async fn review_page(&mut self, number: u64) -> Result<(), String> {
        let pid = self
            .project
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let project_path = format!("/api/projects/{pid}");
        let ctx: Value = self
            .http
            .get(format!(
                "{}{project_path}/pages/{number}/review",
                self.base_url
            ))
            .send()
            .await
            .map_err(|e| format!("page review context failed: {e}"))?
            .json()
            .await
            .map_err(|e| format!("page review context json failed: {e}"))?;

        let checks: Vec<Value> = ctx
            .get("checks")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|cid| {
                        let ev = self
                            .page_evidence
                            .get(cid)
                            .map(|tpl| tpl.replace("{n}", &number.to_string()).replace("{id}", cid))
                            .unwrap_or_else(|| default_page_evidence(cid, number));
                        json!({
                            "id": cid,
                            "result": "pass",
                            "severity": "error",
                            "evidence": ev,
                            "regions": [],
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut balloons = serde_json::Map::new();
        if let Some(arr) = ctx.get("balloons").and_then(Value::as_array) {
            for b in arr {
                let pid = b.get("panelId").and_then(Value::as_str).unwrap_or("");
                let tid = b.get("textId").and_then(Value::as_str).unwrap_or("");
                balloons.insert(format!("{pid}/{tid}"), Value::String("pass".to_string()));
            }
        }

        self.step_json(
            &format!("Review page {number}"),
            "POST",
            &format!("{project_path}/pages/{number}/review"),
            true,
            Some(json!({ "checks": checks, "balloons": balloons })),
        )
        .await
    }

    async fn run(&mut self) -> Result<(), String> {
        let req_raw = fs::read_to_string(self.sample.join("source").join("request.json"))
            .map_err(|e| format!("failed reading sample request.json: {e}"))?;
        let request: Value =
            serde_json::from_str(&req_raw).map_err(|e| format!("invalid request.json: {e}"))?;
        if let Some(art_obj) = request.get("art").and_then(Value::as_object) {
            for (k, v) in art_obj {
                if let Some(s) = v.as_str() {
                    self.art.insert(k.clone(), s.to_string());
                }
            }
        }
        let prompt = fs::read_to_string(self.sample.join("source").join("input.txt"))
            .map_err(|e| format!("failed reading sample input.txt: {e}"))?
            .trim()
            .to_string();

        let initial_reads = self.reads().await?;
        self.steps.push(json!({
            "label": "Library",
            "stage": "library",
            "write": Value::Null,
            "reads": initial_reads,
        }));

        self.step_json(
            "Create the project",
            "POST",
            "/api/projects",
            false,
            Some(json!({
                "title": request.get("title").and_then(Value::as_str).unwrap_or("Rooftop Stories"),
                "prompt": prompt,
                "language": request.get("language").and_then(Value::as_str).unwrap_or("en"),
                "mode": request.get("mode").and_then(Value::as_str).unwrap_or("short_prompt"),
                "pageCount": request.get("page_count").and_then(Value::as_u64).unwrap_or(2),
            })),
        )
        .await?;

        let plan = json!({
            "storyPlan": self.read_plan_doc("story-plan.json")?,
            "characterBible": self.read_plan_doc("character-bible.json")?,
            "storyboard": self.read_plan_doc("storyboard.json")?,
        });
        let pid = self
            .project
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .ok_or("missing project id")?
            .to_string();
        let project_path = format!("/api/projects/{pid}");

        self.step_json(
            "Save the plan",
            "PUT",
            &format!("{project_path}/plan"),
            true,
            Some(json!({ "plan": plan })),
        )
        .await?;
        self.step_json(
            "Prepare references",
            "POST",
            &format!("{project_path}/render/prepare"),
            true,
            None,
        )
        .await?;
        self.upload_ready().await?;
        self.step_json(
            "Prepare panels",
            "POST",
            &format!("{project_path}/render/prepare"),
            true,
            None,
        )
        .await?;
        self.upload_ready().await?;

        let panel_ids: Vec<String> = self
            .project
            .as_ref()
            .and_then(|p| p.get("panels"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.get("id").and_then(Value::as_str).map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        for panel_id in panel_ids {
            self.review_panel(&panel_id).await?;
        }

        self.step_json(
            "Letter and compose the pages",
            "POST",
            &format!("{project_path}/pages/compose"),
            true,
            None,
        )
        .await?;

        let page_numbers: Vec<u64> = self
            .project
            .as_ref()
            .and_then(|p| p.get("pages"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.get("number").and_then(Value::as_u64))
                    .collect()
            })
            .unwrap_or_default();
        for num in page_numbers {
            self.review_page(num).await?;
        }

        self.step_json(
            "Finish: export the verified PDF",
            "POST",
            &format!("{project_path}/finalize"),
            true,
            None,
        )
        .await?;

        if let Some(pdf_url) = self
            .project
            .as_ref()
            .and_then(|p| p.get("exports"))
            .and_then(|e| e.get("pdf"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
        {
            self.keep_file(&pdf_url).await?;
        }
        Ok(())
    }

    async fn save(&self) -> Result<(usize, usize), String> {
        let mut session: Value = self
            .http
            .get(format!("{}/api/session", self.base_url))
            .send()
            .await
            .map_err(|e| format!("GET /api/session failed: {e}"))?
            .json()
            .await
            .map_err(|e| format!("session json failed: {e}"))?;
        if let Some(obj) = session.as_object_mut() {
            obj.insert("csrfToken".to_string(), Value::String("demo".to_string()));
        }
        let engine_info: Value = self
            .http
            .get(format!("{}/api/engine", self.base_url))
            .send()
            .await
            .map_err(|e| format!("GET /api/engine failed: {e}"))?
            .json()
            .await
            .map_err(|e| format!("engine json failed: {e}"))?;
        let starters: Value = self
            .http
            .get(format!("{}/api/starters", self.base_url))
            .send()
            .await
            .map_err(|e| format!("GET /api/starters failed: {e}"))?
            .json()
            .await
            .map_err(|e| format!("starters json failed: {e}"))?;

        let project_id = self
            .project
            .as_ref()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let recording = json!({
            "engine": engine_info,
            "session": session,
            "starters": starters,
            "projectId": project_id,
            "steps": self.steps,
            "responses": self.responses,
            "files": self.files,
        });
        let text = serde_json::to_string(&recording)
            .map_err(|e| format!("failed serializing recording.json: {e}"))?;
        fs::write(self.out.join("recording.json"), text)
            .map_err(|e| format!("failed writing recording.json: {e}"))?;
        let unique_files: HashSet<&String> = self.files.values().collect();
        Ok((self.steps.len(), unique_files.len()))
    }
}

async fn run_recorder(sample: &Path, out: &Path, base_url: &str) -> Result<(usize, usize), String> {
    let mut rec = Recorder::init(sample, out, base_url).await?;
    rec.run().await?;
    rec.save().await
}
