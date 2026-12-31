//! Native engine lifecycle, protocol fault-injection, PR review regressions,
//! Python SQLite database compatibility, and golden API contract parity tests.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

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

    // 1. Existing Python login.sqlite3: refresh the committed session's expiry relative to now
    // (preserving its Python-issued token_hash verbatim so CI never rots after 2027-01-06),
    // and separately verify expired sessions are rejected.
    let login = Login::open(&root).unwrap();
    assert!(login.enabled().unwrap());
    let existing_token = meta["session_token"].as_str().unwrap();
    {
        let conn = rusqlite::Connection::open(login.path()).unwrap();
        // Force the session into the past first to confirm expired sessions are rejected.
        conn.execute(
            "UPDATE sessions SET expires = ?1",
            rusqlite::params![login.now() - 60.0],
        )
        .unwrap();
        assert!(
            !login.valid(existing_token).unwrap(),
            "expired Python session must be rejected"
        );
        // Now refresh expiry relative to test startup while preserving the Python token hash.
        conn.execute(
            "UPDATE sessions SET expires = ?1",
            rusqlite::params![login.now() + 3600.0],
        )
        .unwrap();
    }
    assert!(
        login.valid(existing_token).unwrap(),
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

    // 2. Existing Python studio.sqlite3: schema version 1, CSRF token survival, stale run recovery,
    // and exact fingerprint parity with Python's os.walk traversal.
    let pid = meta["project_id"].as_str().unwrap();
    let (stored_fp, stored_rev, stored_updated_at) = {
        let store = Store::open(root.join("studio.sqlite3")).unwrap();
        assert_eq!(Some("1".to_string()), store.meta("schema").unwrap());
        let row = store.get_project(pid).unwrap().unwrap();
        let computed_fp =
            engine::fingerprint(&root.join("projects").join(&row.storage_name)).unwrap();
        assert_eq!(
            row.fingerprint, computed_fp,
            "Rust project fingerprint must match Python's os.walk digest verbatim"
        );
        assert_eq!(1, row.revision);

        let csrf = CsrfTokens::from_store(&store).unwrap();
        assert!(
            csrf.valid(meta["csrf_token"].as_str().unwrap()),
            "Rust must validate Python-signed CSRF token"
        );
        // Inject a stale 'running' run and reopen Store to verify startup recovery.
        store
            .create_run("deadbeef0011223344556677", pid, "render", "p01-01", "fake")
            .unwrap();
        let reopened = Store::open(root.join("studio.sqlite3")).unwrap();
        let recovered = reopened.run("deadbeef0011223344556677").unwrap().unwrap();
        assert_eq!("failed", recovered.status);
        assert_eq!(
            Some("Studio stopped before this finished.".to_string()),
            recovered.message
        );
        (row.fingerprint, row.revision, row.updated_at)
    };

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

    // Library listing and detail read must NOT bump revision or timestamp on untouched files.
    let list_resp = bare
        .get(srv.url("/api/projects"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(200, list_resp.status().as_u16());
    let listed: Value = list_resp.json().await.unwrap();
    assert_eq!(stored_rev, listed[0]["revision"].as_i64().unwrap());
    assert_eq!(stored_updated_at, listed[0]["updatedAt"].as_f64().unwrap());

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
    assert_eq!(
        stored_rev,
        proj["revision"].as_i64().unwrap(),
        "reading a migrated Python project must preserve revision 1"
    );
    assert_eq!(
        stored_updated_at,
        proj["updatedAt"].as_f64().unwrap(),
        "reading a migrated Python project must preserve updatedAt"
    );
    let after_read_row = srv.state.studio.store.get_project(pid).unwrap().unwrap();
    assert_eq!(stored_fp, after_read_row.fingerprint);
    assert_eq!(stored_rev, after_read_row.revision);
    assert_eq!(stored_updated_at, after_read_row.updated_at);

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
fn engine_startup_handshake_rejects_missing_or_incompatible_binary() {
    let temp = TempDir::new().unwrap();
    let data_root = temp.path().join("data");
    fs::create_dir_all(&data_root).unwrap();
    let studio_bin = env!("CARGO_BIN_EXE_comicsol-studio");

    // 1. Absent executable fails server startup cleanly before serving traffic.
    let missing_bin = temp.path().join("does-not-exist-comic-sol");
    let out = Command::new(studio_bin)
        .args(["--data-root"])
        .arg(&data_root)
        .env("COMIC_SOL_BIN", &missing_bin)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "server startup must fail when COMIC_SOL_BIN is missing"
    );

    // 2. Executable that prints `comic-sol 2.0.0rc6` on --version but lacks `studio` gateway fails.
    #[cfg(unix)]
    let fake_bin = {
        use std::os::unix::fs::PermissionsExt;
        let p = temp.path().join("fake-comic-sol");
        fs::write(
            &p,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'comic-sol 2.0.0rc6'; exit 0; fi\necho 'unrecognized subcommand studio' >&2\nexit 2\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_bin = {
        let p = temp.path().join("fake-comic-sol.cmd");
        fs::write(
            &p,
            "@echo off\r\nif \"%1\"==\"--version\" (echo comic-sol 2.0.0rc6 & exit /b 0)\r\necho unrecognized subcommand studio 1>&2\r\nexit /b 2\r\n",
        )
        .unwrap();
        p
    };

    let handshake_err =
        engine::verify_engine_binary(&fake_bin, Duration::from_secs(5)).unwrap_err();
    assert!(
        handshake_err.to_string().contains("handshake")
            || handshake_err.to_string().contains("unavailable"),
        "expected gateway handshake failure, got: {handshake_err}"
    );

    let startup_out = Command::new(studio_bin)
        .args(["--data-root"])
        .arg(&data_root)
        .env("COMIC_SOL_BIN", &fake_bin)
        .output()
        .unwrap();
    assert!(
        !startup_out.status.success(),
        "server startup must fail when engine lacks the studio gateway"
    );

    // 3. Static-site build-landing command stays independent of engine presence.
    let landing_out = temp.path().join("landing_site");
    let build_out = Command::new(studio_bin)
        .args(["build-landing", "--out"])
        .arg(&landing_out)
        .env("COMIC_SOL_BIN", &missing_bin)
        .output()
        .unwrap();
    assert!(
        build_out.status.success(),
        "build-landing must not require comic-sol: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(landing_out.join("index.html").is_file());
}

#[test]
fn native_client_times_out_on_stalled_read_and_stalled_write_and_recovers() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let spawns = Arc::new(AtomicUsize::new(0));
    let spawns_clone = Arc::clone(&spawns);

    // Spawn 1: hangs forever without reading stdin (tests bounded write deadline on large frame).
    // Spawn 2: hangs forever without answering stdout (tests bounded read deadline).
    // Spawn 3: real native `comic-sol studio --root` (tests recovery on next safe request).
    let real_bin = engine::resolve_binary().unwrap();
    let client =
        NativeClient::with_custom_spawner(real_bin.clone(), root, move |bin, data_root| {
            let idx = spawns_clone.fetch_add(1, Ordering::SeqCst);
            if idx < 2 {
                #[cfg(unix)]
                {
                    Command::new("sh")
                        .args(["-c", "exec sleep 30"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                }
                #[cfg(windows)]
                {
                    Command::new("powershell")
                        .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                }
            } else {
                Command::new(bin)
                    .args(["studio", "--root"])
                    .arg(data_root)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
            }
        });

    // 1. Large payload (>512 KiB, exceeding OS pipe buffer) against a child that never reads stdin.
    let big_blob = "x".repeat(512 * 1024);
    let t0 = std::time::Instant::now();
    let err1 = client
        .call_with_timeout(
            "studio.meta",
            json!({ "pad": big_blob }),
            Duration::from_millis(400),
            false,
        )
        .unwrap_err();
    assert_eq!("timeout", err1.category);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "stalled write must time out promptly, took {:?}",
        t0.elapsed()
    );
    assert!(!client.has_live_process());

    // 2. Small payload against a child that never responds on stdout.
    let t1 = std::time::Instant::now();
    let err2 = client
        .call_with_timeout("studio.meta", json!({}), Duration::from_millis(400), false)
        .unwrap_err();
    assert_eq!("timeout", err2.category);
    assert!(
        t1.elapsed() < Duration::from_secs(5),
        "stalled read must time out promptly, took {:?}",
        t1.elapsed()
    );
    assert!(!client.has_live_process());

    // 3. Next safe request spawns a fresh healthy native child and succeeds.
    let meta = client
        .call_with_timeout("studio.meta", json!({}), Duration::from_secs(10), true)
        .unwrap();
    assert!(meta.get("engine_version").and_then(Value::as_str).is_some());
    client.close();
}

#[test]
fn panel_decision_propagates_qa_validation_error_instead_of_claiming_accepted() {
    let temp = TempDir::new().unwrap();
    // Studio gateway path (`<data_root>/projects/<pid>/<slug>`): when native `project.run_qa`
    // fails (e.g. corrupted project.json or engine error), `panel_decision` must propagate the
    // error instead of swallowing it and returning `Some("accept")`.
    let studio_root = temp.path().join("studio-data");
    let proj_root = studio_root.join("projects/0123456789abcdef01234567/broken");
    fs::create_dir_all(proj_root.join("qa/panels")).unwrap();
    fs::write(
        proj_root.join("qa/panels/p01-01.json"),
        serde_json::to_vec(&json!({ "decision": "accept" })).unwrap(),
    )
    .unwrap();
    fs::write(proj_root.join("project.json"), b"{broken json").unwrap();

    let gw_res = engine::panel_decision(&proj_root, "p01-01");
    engine::close_data_root(&studio_root);
    assert!(
        gw_res.is_err(),
        "studio gateway panel_decision must propagate QA failure instead of returning accept: {gw_res:?}"
    );

    // Also verify `panel_decision_with_stale` marks stale panels as "stale" while keeping
    // current accepted panels as "accept".
    let mut stale = std::collections::HashSet::new();
    stale.insert("p01-01".to_string());
    assert_eq!(
        Some("stale".to_string()),
        engine::panel_decision_with_stale(&proj_root, "p01-01", &stale)
    );
    stale.clear();
    assert_eq!(
        Some("accept".to_string()),
        engine::panel_decision_with_stale(&proj_root, "p01-01", &stale)
    );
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
