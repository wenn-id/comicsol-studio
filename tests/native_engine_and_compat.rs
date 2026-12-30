//! Native engine lifecycle, protocol fault-injection, PR review regressions,
//! Python SQLite database compatibility, and golden API contract parity tests.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regex::Regex;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use tempfile::TempDir;

use comicsol_studio::auth::{AUTH_COOKIE, CsrfTokens, Login};
use comicsol_studio::config::StudioConfig;
use comicsol_studio::database::Store;
use comicsol_studio::engine::{self, NativeClient};
use comicsol_studio::providers::Providers;
use comicsol_studio::tooling::landing::copy_dir_recursive;
use common::{TestServer, assessments_for, checks_for, png_bytes};

#[tokio::test]
async fn container_bridge_bind_opt_in_preserves_host_and_login_guards() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();

    let mut env = HashMap::new();
    env.insert(
        "COMICSOL_STUDIO_DATA_ROOT".to_string(),
        root.to_string_lossy().into_owned(),
    );
    env.insert("COMICSOL_STUDIO_HOST".to_string(), "0.0.0.0".to_string());
    assert!(StudioConfig::from_env_map(&env, None, None).is_err());

    env.insert(
        "COMICSOL_STUDIO_ALLOW_BRIDGE_BIND".to_string(),
        "1".to_string(),
    );
    env.insert("COMICSOL_STUDIO_PORT".to_string(), "8799".to_string());
    let cfg = StudioConfig::from_env_map(&env, None, None).unwrap();
    assert_eq!("0.0.0.0", cfg.host);
    assert_eq!(8799, cfg.port);
    assert!(cfg.allowed_hosts().contains("127.0.0.1:8799"));

    Login::open(&root)
        .unwrap()
        .set_credentials("owner", "bridge-container-password-123")
        .unwrap();
    let srv =
        TestServer::start_at_root(Some(temp), root, Providers::default(), None, true, false).await;

    let bare = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .cookie_store(true)
        .build()
        .unwrap();

    assert_eq!(
        200,
        bare.get(srv.url("/healthz"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );

    // Spoofed forwarded headers cannot bypass LoginGuard.
    let spoofed = bare
        .get(srv.url("/api/session"))
        .header("x-forwarded-for", "127.0.0.1")
        .header("forwarded", "for=127.0.0.1")
        .send()
        .await
        .unwrap();
    assert_eq!(401, spoofed.status().as_u16());

    // Foreign Host header rejected even with bridge bind enabled.
    let foreign = bare
        .get(srv.url("/api/session"))
        .header("host", format!("other-container:{}", srv.port))
        .send()
        .await
        .unwrap();
    assert_eq!(400, foreign.status().as_u16());

    // Legitimate sign-in works and establishes session.
    let login_page = bare.get(srv.url("/login")).send().await.unwrap();
    assert_eq!(200, login_page.status().as_u16());
    let html = login_page.text().await.unwrap();
    let csrf = Regex::new(r#"name="csrf" value="([^"]+)""#)
        .unwrap()
        .captures(&html)
        .unwrap()[1]
        .to_string();
    let signed = bare
        .post(srv.url("/login"))
        .header("origin", &srv.base_url)
        .form(&[
            ("username", "owner"),
            ("password", "bridge-container-password-123"),
            ("csrf", &csrf),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(303, signed.status().as_u16());
    let sess: Value = bare
        .get(srv.url("/api/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let created = bare
        .post(srv.url("/api/projects"))
        .header("x-csrf-token", sess["csrfToken"].as_str().unwrap())
        .header("origin", &srv.base_url)
        .json(&json!({ "starter": "minimal-one-page" }))
        .send()
        .await
        .unwrap();
    assert_eq!(201, created.status().as_u16());
}

#[tokio::test]
async fn png_with_ancillary_text_chunk_sanitizes_and_completes_review() {
    let srv = TestServer::start().await;
    let mut project: Value = srv
        .post_json(
            "/api/projects",
            None,
            json!({ "starter": "minimal-one-page" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let pid = project["id"].as_str().unwrap().to_string();
    project = srv
        .post_empty(
            &format!("/api/projects/{pid}/render/prepare"),
            project["revision"].as_i64(),
        )
        .await
        .json()
        .await
        .unwrap();

    // Upload reference image.
    let ref_job = project["generation"]["jobs"][0]["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    let ref_form = Form::new().part(
        "image",
        Part::bytes(png_bytes(1024, 1024, 5))
            .file_name("ref.png")
            .mime_str("image/png")
            .unwrap(),
    );
    project = srv
        .client
        .post(srv.url(&format!("/api/projects/{pid}/render/jobs/{ref_job}/upload")))
        .headers(srv.write_headers(project["revision"].as_i64()))
        .multipart(ref_form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    project = srv
        .post_empty(
            &format!("/api/projects/{pid}/render/prepare"),
            project["revision"].as_i64(),
        )
        .await
        .json()
        .await
        .unwrap();
    let panel_job = project["generation"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["kind"] == "panel")
        .unwrap();
    let w = panel_job["width"].as_u64().unwrap() as u32;
    let h = panel_job["height"].as_u64().unwrap() as u32;
    let pjid = panel_job["jobId"].as_str().unwrap().to_string();

    // Build an opaque PNG containing an ancillary tEXt chunk using the `png` crate.
    let raw_img = image::load_from_memory(&png_bytes(w, h, 7))
        .unwrap()
        .to_rgb8();
    let mut annotated = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut annotated, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.add_text_chunk(
            "Comment".to_string(),
            "ancillary metadata chunk that native sanitization strips".to_string(),
        )
        .unwrap();
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(raw_img.as_raw()).unwrap();
    }
    assert!(annotated.windows(4).any(|w| w == b"tEXt"));

    let panel_form = Form::new().part(
        "image",
        Part::bytes(annotated)
            .file_name("panel.png")
            .mime_str("image/png")
            .unwrap(),
    );
    let uploaded = srv
        .client
        .post(srv.url(&format!("/api/projects/{pid}/render/jobs/{pjid}/upload")))
        .headers(srv.write_headers(project["revision"].as_i64()))
        .multipart(panel_form)
        .send()
        .await
        .unwrap();
    assert_eq!(200, uploaded.status().as_u16());
    project = uploaded.json().await.unwrap();
    let panel_id = project["panels"][0]["id"].as_str().unwrap().to_string();

    let ctx: Value = srv
        .get(&format!("/api/projects/{pid}/panels/{panel_id}/review"))
        .await
        .json()
        .await
        .unwrap();
    let cids: Vec<String> = ctx["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let reviewed = srv
        .post_json(
            &format!("/api/projects/{pid}/panels/{panel_id}/review"),
            project["revision"].as_i64(),
            json!({
                "checks": checks_for(&cids, &panel_id),
                "assessments": assessments_for(&ctx),
            }),
        )
        .await;
    assert_eq!(200, reviewed.status().as_u16());
    assert_eq!(
        "QA_READY",
        reviewed.json::<Value>().await.unwrap()["status"]
    );
}

#[test]
fn oversized_ndjson_response_discards_transport_and_next_request_succeeds() {
    // Use Node.js (zero Python!) as a tiny fake NDJSON child process emitting a >2 MiB frame.
    let node_script = r#"
const readline = require('node:readline');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.op === 'oversized') {
    const pad = 'x'.repeat(2 * 1024 * 1024 + 128);
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, data: { p: pad } }) + '\n');
  } else {
    process.stdout.write(JSON.stringify({ id: req.id, ok: true, data: { echo: req.op, id: req.id } }) + '\n');
  }
});
"#;
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let script = node_script.to_string();
    let client = NativeClient::with_custom_spawner(PathBuf::from("node"), root, move |_, _| {
        Command::new("node")
            .args(["-e", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    });

    assert!(!client.has_live_process());
    let err = client.call("oversized", json!({}), false).unwrap_err();
    assert!(err.is_resource_limit(), "expected CS-SEC-002, got {err:?}");
    assert!(
        !client.has_live_process(),
        "broken child must be discarded immediately"
    );

    let reply = client.call("ping", json!({}), true).unwrap();
    assert_eq!(json!({ "echo": "ping", "id": 2 }), reply);
    client.close();
    assert!(!client.has_live_process());
}

#[test]
fn lazy_spawn_canonical_lf_bytes_and_validation() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let client = engine::client_for(&root).unwrap();
    assert!(!client.has_live_process(), "client must spawn lazily");
    let meta = client.call("studio.meta", json!({}), true).unwrap();
    assert_eq!("2.0.0rc6", meta["engine_version"]);
    assert!(client.has_live_process());
    engine::close_data_root(&root);
    assert!(!client.has_live_process());

    // Canonical bytes are LF-only and round-trip cleanly.
    let docs = engine::starter_documents("minimal-one-page").unwrap();
    let raw = engine::canonical_bytes(&docs["storyPlan"]).unwrap();
    assert!(!raw.windows(2).any(|w| w == b"\r\n"));
    assert!(raw.ends_with(b"\n"));
    assert_eq!(
        docs["storyPlan"],
        serde_json::from_slice::<Value>(&raw).unwrap()
    );

    // Invalid plan surfaces issues cleanly.
    let issues = engine::validate_plan(
        &json!({ "storyPlan": "bad", "characterBible": {}, "storyboard": {} }),
        4,
    )
    .unwrap();
    assert!(issues.iter().any(|i| i.contains("story-plan.json")));
}

#[tokio::test]
async fn python_created_sqlite_databases_and_projects_are_fully_compatible() {
    // Copy the committed real Python-created fixture into a disposable tempdir.
    let fixture_src =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python_compat");
    let meta: Value =
        serde_json::from_str(&fs::read_to_string(fixture_src.join("fixture_meta.json")).unwrap())
            .unwrap();

    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    copy_dir_recursive(&fixture_src, &root).unwrap();

    // 1. Existing Python login.sqlite3: PBKDF2 password + active session token work in Rust.
    let login = Login::open(&root).unwrap();
    assert!(login.enabled());
    let existing_token = meta["session_token"].as_str().unwrap();
    assert!(
        login.valid(existing_token),
        "Rust must accept Python-issued session cookie"
    );
    let fresh_token = login
        .authenticate(
            meta["username"].as_str().unwrap(),
            meta["password"].as_str().unwrap(),
        )
        .unwrap();
    assert!(
        fresh_token.is_some(),
        "Rust must verify Python PBKDF2-HMAC-SHA256 password hash"
    );

    // 2. Existing Python studio.sqlite3: schema version 1, CSRF token survival, stale run recovery.
    {
        let store = Store::open(root.join("studio.sqlite3")).unwrap();
        assert_eq!(Some("1".to_string()), store.meta("schema").unwrap());
        let csrf = CsrfTokens::from_store(&store).unwrap();
        assert!(
            csrf.valid(meta["csrf_token"].as_str().unwrap()),
            "Rust must validate Python-signed CSRF token"
        );
        // Inject a stale 'running' run and reopen Store to verify startup recovery.
        store
            .create_run(
                "deadbeef0011223344556677",
                meta["project_id"].as_str().unwrap(),
                "render",
                "p01-01",
                "fake",
            )
            .unwrap();
        let reopened = Store::open(root.join("studio.sqlite3")).unwrap();
        let recovered = reopened.run("deadbeef0011223344556677").unwrap().unwrap();
        assert_eq!("failed", recovered.status);
        assert_eq!(
            Some("Studio stopped before this finished.".to_string()),
            recovered.message
        );
    }

    // 3. Boot full Rust HTTP server directly on the Python-created data root.
    let srv = TestServer::start_at_root(
        Some(temp),
        root.clone(),
        Providers::default(),
        None,
        false,
        false,
    )
    .await;
    let bare = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let cookie = format!("{AUTH_COOKIE}={existing_token}");

    let pid = meta["project_id"].as_str().unwrap();
    let proj_resp = bare
        .get(srv.url(&format!("/api/projects/{pid}")))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(200, proj_resp.status().as_u16());
    let proj: Value = proj_resp.json().await.unwrap();
    assert_eq!(meta["project_title"], proj["title"]);
    assert_eq!("STORYBOARDED", proj["status"]);

    // Existing Python run record is readable through API.
    let rid = meta["run_id"].as_str().unwrap();
    let run_resp = bare
        .get(srv.url(&format!("/api/projects/{pid}/runs/{rid}")))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(200, run_resp.status().as_u16());
    assert_eq!(
        "succeeded",
        run_resp.json::<Value>().await.unwrap()["status"]
    );

    // Existing Python idempotency key deduplicates project creation.
    let sess: Value = bare
        .get(srv.url("/api/session"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let csrf = sess["csrfToken"].as_str().unwrap();
    let dup = bare
        .post(srv.url("/api/projects"))
        .header("cookie", format!("{cookie}; comicsol_studio_csrf={csrf}"))
        .header("x-csrf-token", csrf)
        .header("idempotency-key", meta["idempotency_key"].as_str().unwrap())
        .json(&json!({ "starter": "minimal-one-page" }))
        .send()
        .await
        .unwrap();
    assert_eq!(201, dup.status().as_u16());
    assert_eq!(pid, dup.json::<Value>().await.unwrap()["id"]);

    // Schema version stays at 1 (rollback-compatible).
    assert_eq!(
        Some("1".to_string()),
        srv.state.studio.store.meta("schema").unwrap()
    );

    // Future schema version fails closed without corrupting DB.
    let bad_dir = TempDir::new().unwrap();
    let bad_db = bad_dir.path().join("studio.sqlite3");
    let _ = Store::open(&bad_db).unwrap();
    {
        let conn = rusqlite::Connection::open(&bad_db).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema', '99')",
            [],
        )
        .unwrap();
    }
    assert!(Store::open(&bad_db).is_err());
}

#[tokio::test]
async fn differential_golden_contracts_match_python_baseline() {
    let golden_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden_contracts.json");
    let golden: Value = serde_json::from_str(&fs::read_to_string(&golden_path).unwrap()).unwrap();

    let srv = TestServer::start().await;

    // /healthz
    let health = srv.get("/healthz").await;
    assert_eq!(
        golden["healthz"]["status"].as_u64().unwrap() as u16,
        health.status().as_u16()
    );
    assert_eq!(
        golden["healthz"]["body"],
        health.json::<Value>().await.unwrap()
    );

    // /api/session keys & static fields
    let mut sess_keys: Vec<String> = srv.session.as_object().unwrap().keys().cloned().collect();
    sess_keys.sort();
    assert_eq!(golden["session"]["keys"], json!(sess_keys));
    for field in [
        "engine",
        "upload",
        "page",
        "layouts",
        "checks",
        "archiveSuffix",
        "limits",
        "loginEnabled",
        "providers",
    ] {
        assert_eq!(
            golden["session"][field], srv.session[field],
            "session field {field} diverged from Python baseline"
        );
    }

    // /api/engine & /api/starters
    assert_eq!(
        golden["engine"]["body"],
        srv.get("/api/engine").await.json::<Value>().await.unwrap()
    );
    assert_eq!(
        golden["starters"]["body"],
        srv.get("/api/starters")
            .await
            .json::<Value>()
            .await
            .unwrap()
    );

    // Error envelopes match Python byte-for-byte.
    let bad_host = srv
        .client
        .get(srv.url("/api/session"))
        .header("host", "evil.example:8766")
        .send()
        .await
        .unwrap();
    assert_eq!(
        golden["error_invalid_host"]["status"].as_u64().unwrap() as u16,
        bad_host.status().as_u16()
    );
    assert_eq!(
        golden["error_invalid_host"]["body"],
        bad_host.json::<Value>().await.unwrap()
    );

    let no_csrf = srv
        .post_with_raw_cookie(
            "/api/projects",
            "",
            "",
            json!({ "starter": "minimal-one-page" }),
        )
        .await;
    assert_eq!(
        golden["error_csrf"]["status"].as_u64().unwrap() as u16,
        no_csrf.status().as_u16()
    );
    assert_eq!(
        golden["error_csrf"]["body"],
        no_csrf.json::<Value>().await.unwrap()
    );

    let nf = srv.get("/api/projects/000000000000000000000000").await;
    assert_eq!(
        golden["error_not_found"]["status"].as_u64().unwrap() as u16,
        nf.status().as_u16()
    );
    assert_eq!(
        golden["error_not_found"]["body"],
        nf.json::<Value>().await.unwrap()
    );

    // Project snapshot & list item key parity.
    let created: Value = srv
        .post_json(
            "/api/projects",
            None,
            json!({ "starter": "minimal-one-page" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let mut proj_keys: Vec<String> = created.as_object().unwrap().keys().cloned().collect();
    proj_keys.sort();
    assert_eq!(golden["project_keys"], json!(proj_keys));
    assert_eq!(golden["project_status"], created["status"]);

    let mut sum_keys: Vec<String> = created["summary"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    sum_keys.sort();
    assert_eq!(golden["project_summary_keys"], json!(sum_keys));

    let mut gen_keys: Vec<String> = created["generation"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    gen_keys.sort();
    assert_eq!(golden["project_generation_keys"], json!(gen_keys));

    let list: Value = srv.get("/api/projects").await.json().await.unwrap();
    let mut item_keys: Vec<String> = list[0].as_object().unwrap().keys().cloned().collect();
    item_keys.sort();
    assert_eq!(golden["project_list_item_keys"], json!(item_keys));

    let stale = srv
        .patch_json(
            &format!("/api/projects/{}", created["id"].as_str().unwrap()),
            Some(999),
            json!({ "title": "Renamed" }),
        )
        .await;
    assert_eq!(
        golden["error_stale_revision"]["status"].as_u64().unwrap() as u16,
        stale.status().as_u16()
    );
    assert_eq!(
        golden["error_stale_revision"]["body"],
        stale.json::<Value>().await.unwrap()
    );
}

#[tokio::test]
async fn concurrent_reads_and_writes_and_post_commit_sqlite_recovery() {
    let srv = TestServer::start().await;
    let created: Value = srv
        .post_json(
            "/api/projects",
            None,
            json!({ "starter": "minimal-one-page" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let pid = created["id"].as_str().unwrap().to_string();
    let initial_rev = created["revision"].as_i64().unwrap();

    let studio_read = srv.studio();
    let studio_write = srv.studio();
    let pid_r = pid.clone();
    let pid_w = pid.clone();
    let r_task = tokio::task::spawn_blocking(move || studio_read.project(&pid_r).unwrap());
    let w_task =
        tokio::task::spawn_blocking(move || studio_write.prepare(&pid_w, initial_rev).unwrap());
    let (r_snap, w_snap) = tokio::join!(r_task, w_task);
    let r_rev = r_snap.unwrap()["revision"].as_i64().unwrap();
    let w_rev = w_snap.unwrap()["revision"].as_i64().unwrap();
    assert!(r_rev == initial_rev || r_rev == initial_rev + 1);
    assert_eq!(initial_rev + 1, w_rev);

    // Simulate post-commit SQLite failure: disk already changed, SQLite still has stale revision/fp.
    {
        let conn = srv.state.studio.store.connect().unwrap();
        conn.execute(
            "UPDATE projects SET revision = ?1, fingerprint = 'stale-fp' WHERE id = ?2",
            rusqlite::params![initial_rev, &pid],
        )
        .unwrap();
    }

    let retry = srv
        .post_empty(
            &format!("/api/projects/{pid}/render/prepare"),
            Some(initial_rev),
        )
        .await;
    assert_eq!(409, retry.status().as_u16());
    assert_eq!(
        "stale_revision",
        retry.json::<Value>().await.unwrap()["error"]["code"]
    );
    let recovered = srv.state.studio.store.get_project(&pid).unwrap().unwrap();
    assert_eq!(initial_rev + 1, recovered.revision);

    // Second stale retry must NOT double-bump.
    let retry2 = srv
        .post_empty(
            &format!("/api/projects/{pid}/render/prepare"),
            Some(initial_rev),
        )
        .await;
    assert_eq!(409, retry2.status().as_u16());
    let after2 = srv.state.studio.store.get_project(&pid).unwrap().unwrap();
    assert_eq!(initial_rev + 1, after2.revision);
}

#[test]
fn repository_contains_zero_python_implementation_files() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("pyproject.toml").exists());
    assert!(!root.join("comicsol_studio").exists());
    for entry in walkdir::WalkDir::new(&root)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(name.as_ref(), ".git" | "target" | "node_modules" | ".venv")
        })
        .filter_map(Result::ok)
    {
        if entry.file_type().is_file() {
            assert_ne!(
                Some("py"),
                entry.path().extension().and_then(|s| s.to_str()),
                "unexpected Python file: {}",
                entry.path().display()
            );
        }
    }
}
