//! End-to-end production over HTTP against the real native Comic Sol Rust+Blood engine.

mod common;

use std::collections::HashSet;
use std::fs;

use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use uuid::Uuid;

use comicsol_studio::engine;
use common::{TestServer, assessments_for, checks_for, png_bytes};

async fn create_prompt_project(srv: &TestServer) -> Value {
    let mut headers = srv.write_headers(None);
    headers.insert(
        "idempotency-key",
        Uuid::new_v4().to_string().parse().unwrap(),
    );
    let resp = srv
        .client
        .post(srv.url("/api/projects"))
        .headers(headers)
        .json(&json!({
            "title": "Between Trains",
            "prompt": "Two estranged friends meet on a night train platform.",
            "language": "en",
            "mode": "short_prompt",
            "pageCount": 2,
        }))
        .send()
        .await
        .expect("create project");
    assert_eq!(201, resp.status().as_u16());
    resp.json().await.expect("json")
}

async fn prepare(srv: &TestServer, project: &Value) -> Value {
    let pid = project["id"].as_str().unwrap();
    let rev = project["revision"].as_i64().unwrap();
    let resp = srv
        .post_empty(&format!("/api/projects/{pid}/render/prepare"), Some(rev))
        .await;
    assert_eq!(200, resp.status().as_u16());
    resp.json().await.unwrap()
}

async fn upload_ready_jobs(srv: &TestServer, mut project: Value) -> Value {
    let pid = project["id"].as_str().unwrap().to_string();
    let jobs = project["generation"]["jobs"].as_array().cloned().unwrap();
    for (index, job) in jobs.iter().enumerate() {
        if job["status"].as_str() != Some("ready") {
            continue;
        }
        let width = job["width"].as_u64().unwrap() as u32;
        let height = job["height"].as_u64().unwrap() as u32;
        let job_id = job["jobId"].as_str().unwrap();
        let rev = project["revision"].as_i64().unwrap();
        // Deliberately wrong aspect ratio to test center-crop + exact resize.
        let payload = png_bytes(width + 300, height + 40, (index + 3) as u32);
        let form = Form::new().part(
            "image",
            Part::bytes(payload)
                .file_name("art.png")
                .mime_str("image/png")
                .unwrap(),
        );
        let resp = srv
            .client
            .post(srv.url(&format!("/api/projects/{pid}/render/jobs/{job_id}/upload")))
            .headers(srv.write_headers(Some(rev)))
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(200, resp.status().as_u16());
        project = resp.json().await.unwrap();
    }
    project
}

#[tokio::test]
async fn prompt_to_finished_pdf_and_archive_round_trip() {
    let srv = TestServer::start().await;
    let project = create_prompt_project(&srv).await;
    assert_eq!("INIT", project["status"]);
    assert!(project["plan"]["storyboard"].is_null());
    let project_id = project["id"].as_str().unwrap().to_string();

    // Invalid plans are explained and never saved.
    let mut broken = engine::starter_documents("dialogue-two-page").unwrap();
    broken["storyPlan"]["scenes"] = json!([]);
    let val_resp = srv
        .post_json(
            &format!("/api/projects/{project_id}/plan/validate"),
            None,
            json!({ "plan": broken }),
        )
        .await;
    assert_eq!(200, val_resp.status().as_u16());
    let issues = val_resp.json::<Value>().await.unwrap()["issues"]
        .as_array()
        .cloned()
        .unwrap();
    assert!(
        issues
            .iter()
            .any(|i| i.as_str().unwrap_or("").contains("scenes"))
    );

    let refused = srv
        .put_json(
            &format!("/api/projects/{project_id}/plan"),
            project["revision"].as_i64(),
            json!({ "plan": broken }),
        )
        .await;
    assert_eq!(422, refused.status().as_u16());
    assert!(
        !refused.json::<Value>().await.unwrap()["error"]["details"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let saved = srv
        .put_json(
            &format!("/api/projects/{project_id}/plan"),
            project["revision"].as_i64(),
            json!({ "plan": engine::starter_documents("dialogue-two-page").unwrap() }),
        )
        .await;
    assert_eq!(200, saved.status().as_u16());
    let mut project: Value = saved.json().await.unwrap();
    assert_eq!("STORYBOARDED", project["status"]);
    assert_eq!(4, project["panels"].as_array().unwrap().len());

    // Stale revision write is refused with 409 stale_revision.
    let stale = srv
        .post_empty(
            &format!("/api/projects/{project_id}/render/prepare"),
            Some(1),
        )
        .await;
    assert_eq!(409, stale.status().as_u16());
    assert_eq!(
        "stale_revision",
        stale.json::<Value>().await.unwrap()["error"]["code"]
    );

    project = prepare(&srv, &project).await;
    assert_eq!("reference", project["generation"]["phase"]);
    project = upload_ready_jobs(&srv, project).await;
    assert!(
        project["references"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["image"].is_string())
    );

    project = prepare(&srv, &project).await;
    assert_eq!("panel", project["generation"]["phase"]);
    let panel_jobs: Vec<&Value> = project["generation"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["kind"] == "panel")
        .collect();
    assert_eq!(4, panel_jobs.len());
    assert!(panel_jobs.iter().all(|j| j["exactSize"] == true));
    project = upload_ready_jobs(&srv, project).await;
    assert!(
        project["panels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["image"].is_string())
    );

    // Generic evidence is refused by the engine's quality rules.
    let first = project["panels"][0]["id"].as_str().unwrap().to_string();
    let ctx: Value = srv
        .get(&format!("/api/projects/{project_id}/panels/{first}/review"))
        .await
        .json()
        .await
        .unwrap();
    let check_ids: Vec<String> = ctx["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let generic: Vec<Value> = checks_for(&check_ids, &first)
        .into_iter()
        .map(|mut c| {
            c["evidence"] = json!("ok");
            c
        })
        .collect();
    let refused_rev = srv
        .post_json(
            &format!("/api/projects/{project_id}/panels/{first}/review"),
            project["revision"].as_i64(),
            json!({ "checks": generic, "assessments": assessments_for(&ctx) }),
        )
        .await;
    assert_eq!(422, refused_rev.status().as_u16());

    let panel_ids: Vec<String> = project["panels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap().to_string())
        .collect();
    for panel_id in panel_ids {
        let ctx: Value = srv
            .get(&format!(
                "/api/projects/{project_id}/panels/{panel_id}/review"
            ))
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
        let resp = srv
            .post_json(
                &format!("/api/projects/{project_id}/panels/{panel_id}/review"),
                project["revision"].as_i64(),
                json!({
                    "checks": checks_for(&cids, &panel_id),
                    "assessments": assessments_for(&ctx),
                }),
            )
            .await;
        assert_eq!(200, resp.status().as_u16());
        project = resp.json().await.unwrap();
    }
    assert_eq!("QA_READY", project["status"]);
    assert!(
        project["panels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["decision"] == "accept")
    );

    let comp = srv
        .post_empty(
            &format!("/api/projects/{project_id}/pages/compose"),
            project["revision"].as_i64(),
        )
        .await;
    assert_eq!(200, comp.status().as_u16());
    project = comp.json().await.unwrap();
    assert_eq!("COMPOSED", project["status"]);
    assert!(
        project["pages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["image"].is_string())
    );

    // Finalize before page review must fail with 422.
    let early = srv
        .post_empty(
            &format!("/api/projects/{project_id}/finalize"),
            project["revision"].as_i64(),
        )
        .await;
    assert_eq!(422, early.status().as_u16());

    let page_nums: Vec<u64> = project["pages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["number"].as_u64().unwrap())
        .collect();
    for num in page_nums {
        let ctx: Value = srv
            .get(&format!("/api/projects/{project_id}/pages/{num}/review"))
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
        let mut balloons = serde_json::Map::new();
        for b in ctx["balloons"].as_array().unwrap() {
            let key = format!(
                "{}/{}",
                b["panelId"].as_str().unwrap(),
                b["textId"].as_str().unwrap()
            );
            balloons.insert(key, json!("pass"));
        }
        let resp = srv
            .post_json(
                &format!("/api/projects/{project_id}/pages/{num}/review"),
                project["revision"].as_i64(),
                json!({
                    "checks": checks_for(&cids, &format!("page {num}")),
                    "balloons": balloons,
                }),
            )
            .await;
        assert_eq!(200, resp.status().as_u16());
        project = resp.json().await.unwrap();
    }
    assert_eq!(true, project["pagesReviewed"]);

    let fin = srv
        .post_empty(
            &format!("/api/projects/{project_id}/finalize"),
            project["revision"].as_i64(),
        )
        .await;
    assert_eq!(200, fin.status().as_u16());
    project = fin.json().await.unwrap();
    assert_eq!("COMPLETE", project["status"]);

    let pdf_resp = srv.get(project["exports"]["pdf"].as_str().unwrap()).await;
    assert_eq!(200, pdf_resp.status().as_u16());
    let cc = pdf_resp
        .headers()
        .get("cache-control")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(cc.contains("immutable"), "got cache-control: {cc}");
    let pdf_bytes = pdf_resp.bytes().await.unwrap();
    assert!(pdf_bytes.starts_with(b"%PDF-"));

    let thumb_resp = srv.get(project["thumbnail"].as_str().unwrap()).await;
    assert_eq!(200, thumb_resp.status().as_u16());
    assert_eq!(
        "image/webp",
        thumb_resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
    );

    let archive_resp = srv
        .post_empty(&format!("/api/projects/{project_id}/exports/archive"), None)
        .await;
    assert_eq!(200, archive_resp.status().as_u16());
    let archive_bytes = archive_resp.bytes().await.unwrap().to_vec();
    let suffix = srv.session["archiveSuffix"].as_str().unwrap();
    let form = Form::new().part(
        "archive",
        Part::bytes(archive_bytes)
            .file_name(format!("between-trains{suffix}"))
            .mime_str("application/octet-stream")
            .unwrap(),
    );
    let imported = srv
        .client
        .post(srv.url("/api/projects/import"))
        .headers(srv.write_headers(None))
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(201, imported.status().as_u16());
    assert_eq!(
        "COMPLETE",
        imported.json::<Value>().await.unwrap()["status"]
    );

    let activity: Value = srv
        .get(&format!("/api/projects/{project_id}/activity"))
        .await
        .json()
        .await
        .unwrap();
    let kinds: HashSet<&str> = activity["studio"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    for expected in [
        "plan.saved",
        "render.uploaded",
        "pages.composed",
        "project.finished",
    ] {
        assert!(kinds.contains(expected), "missing {expected} in {kinds:?}");
    }
    assert!(!activity["engine"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn failed_review_sends_panel_back_to_render() {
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
    project = prepare(&srv, &project).await;
    project = upload_ready_jobs(&srv, project).await;
    project = prepare(&srv, &project).await;
    let first_jobs: HashSet<String> = project["generation"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["jobId"].as_str().unwrap().to_string())
        .collect();
    project = upload_ready_jobs(&srv, project).await;

    let pid = project["id"].as_str().unwrap().to_string();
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
    let mut checks = checks_for(&cids, &panel_id);
    checks[1]["result"] = json!("fail");
    checks[1]["evidence"] = json!("The left hand has six fingers near the cup");

    let resp = srv
        .post_json(
            &format!("/api/projects/{pid}/panels/{panel_id}/review"),
            project["revision"].as_i64(),
            json!({ "checks": checks, "assessments": assessments_for(&ctx) }),
        )
        .await;
    assert_eq!(200, resp.status().as_u16());
    project = resp.json().await.unwrap();
    assert_eq!("regenerate", project["panels"][0]["decision"]);

    project = prepare(&srv, &project).await;
    let retry: Vec<&Value> = project["generation"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["subjectId"] == panel_id && j["status"] == "ready")
        .collect();
    assert_eq!(1, retry.len());
    assert!(!first_jobs.contains(retry[0]["jobId"].as_str().unwrap()));
}

#[tokio::test]
async fn project_management_crud_and_validation() {
    let srv = TestServer::start().await;
    let key = Uuid::new_v4().to_string();
    let body = json!({ "title": "Kite", "prompt": "A kite escapes a storm.", "pageCount": 1 });
    let mut h = srv.write_headers(None);
    h.insert("idempotency-key", key.parse().unwrap());
    let first: Value = srv
        .client
        .post(srv.url("/api/projects"))
        .headers(h.clone())
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let again: Value = srv
        .client
        .post(srv.url("/api/projects"))
        .headers(h)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first["id"], again["id"]);
    assert_eq!(
        1,
        srv.get("/api/projects")
            .await
            .json::<Value>()
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len()
    );

    let pid = first["id"].as_str().unwrap();
    let rev = first["revision"].as_i64().unwrap();
    let renamed: Value = srv
        .patch_json(
            &format!("/api/projects/{pid}"),
            Some(rev),
            json!({ "title": "Kite Season" }),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!("Kite Season", renamed["title"]);
    assert_eq!(rev + 1, renamed["revision"].as_i64().unwrap());

    let stale = srv
        .patch_json(
            &format!("/api/projects/{pid}"),
            Some(rev),
            json!({ "title": "Old tab" }),
        )
        .await;
    assert_eq!(409, stale.status().as_u16());

    let bad_bodies = [
        json!({ "starter": [] }),
        json!({ "starter": {} }),
        json!({ "title": "", "prompt": "x" }),
        json!({ "title": "T", "prompt": "x", "pageCount": 5 }),
        json!({ "title": "T", "prompt": "x", "mode": "resume" }),
        json!({ "title": "T", "prompt": "x", "mode": [] }),
        json!({ "title": "T", "prompt": "x", "mode": {} }),
        json!({ "title": "T", "prompt": "x", "extra": 1 }),
    ];
    for bad in bad_bodies {
        let resp = srv.post_json("/api/projects", None, bad).await;
        assert_eq!(422, resp.status().as_u16());
        assert_eq!(
            "invalid_request",
            resp.json::<Value>().await.unwrap()["error"]["code"]
        );
    }

    assert_eq!(
        204,
        srv.delete(&format!("/api/projects/{pid}"))
            .await
            .status()
            .as_u16()
    );
    assert_eq!(
        404,
        srv.get(&format!("/api/projects/{pid}"))
            .await
            .status()
            .as_u16()
    );
    assert!(
        fs::read_dir(srv.data_root.join("trash"))
            .unwrap()
            .next()
            .is_some()
    );
}

#[tokio::test]
async fn outside_changes_advance_revision_and_files_stay_contained() {
    let srv = TestServer::start().await;
    let project: Value = srv
        .post_json(
            "/api/projects",
            None,
            json!({ "starter": "minimal-one-page" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let pid = project["id"].as_str().unwrap();
    let rev = project["revision"].as_i64().unwrap();

    // Outside edit directly on disk advances revision.
    let container = srv.data_root.join("projects").join(pid);
    let engine_dir = fs::read_dir(&container)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap();
    fs::write(
        engine_dir.join("source").join("input.txt"),
        "edited by an agent session\n",
    )
    .unwrap();
    let reread: Value = srv
        .get(&format!("/api/projects/{pid}"))
        .await
        .json()
        .await
        .unwrap();
    assert!(reread["revision"].as_i64().unwrap() > rev);

    // Job IDs never become paths.
    for job_id in ["..%5C..%5Cstudio", &"x".repeat(64)] {
        let status = srv
            .delete(&format!(
                "/api/projects/{pid}/render/jobs/{job_id}/candidate"
            ))
            .await
            .status()
            .as_u16();
        assert!(matches!(status, 404 | 405), "unexpected status {status}");
    }

    // Files stay inside the project.
    for rel in [
        "project.json",
        "plan/storyboard.json",
        "../studio.sqlite3",
        "pages/../project.json",
    ] {
        let status = srv
            .get(&format!("/api/projects/{pid}/files/{rel}"))
            .await
            .status()
            .as_u16();
        assert_eq!(404, status, "path {rel} should be 404");
    }
}

#[tokio::test]
async fn malformed_panel_review_is_refused_not_crashed() {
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
    project = prepare(&srv, &project).await;
    project = upload_ready_jobs(&srv, project).await;
    project = prepare(&srv, &project).await;
    project = upload_ready_jobs(&srv, project).await;
    let pid = project["id"].as_str().unwrap();
    let panel_id = project["panels"][0]["id"].as_str().unwrap();
    for body in [
        json!({ "checks": [], "assessments": [] }),
        json!({ "checks": [{ "id": "anatomy" }], "assessments": [1] }),
    ] {
        let resp = srv
            .post_json(
                &format!("/api/projects/{pid}/panels/{panel_id}/review"),
                project["revision"].as_i64(),
                body,
            )
            .await;
        assert_eq!(422, resp.status().as_u16());
    }
}

#[tokio::test]
async fn invalid_parameters_return_422_studio_error_envelope() {
    let srv = TestServer::start().await;
    let project: Value = srv
        .post_json(
            "/api/projects",
            None,
            json!({ "starter": "minimal-one-page" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let pid = project["id"].as_str().unwrap();

    // Malformed numeric path parameter (`pages/abc/review`).
    let bad_path = srv
        .get(&format!("/api/projects/{pid}/pages/abc/review"))
        .await;
    assert_eq!(422, bad_path.status().as_u16());
    assert!(
        bad_path
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json")
    );
    let bad_path_json: Value = bad_path.json().await.unwrap();
    assert_eq!("invalid_request", bad_path_json["error"]["code"]);

    // Malformed numeric query parameter (`?w=abc`).
    let bad_query = srv
        .get(&format!(
            "/api/projects/{pid}/thumb/pages/page-001.png?w=abc"
        ))
        .await;
    assert_eq!(422, bad_query.status().as_u16());
    assert!(
        bad_query
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json")
    );
    let bad_query_json: Value = bad_query.json().await.unwrap();
    assert_eq!("invalid_request", bad_query_json["error"]["code"]);

    // Malformed multipart upload (wrong Content-Type).
    let bad_multi = srv
        .post_json("/api/projects/import", None, json!({ "not": "multipart" }))
        .await;
    assert_eq!(422, bad_multi.status().as_u16());
    assert!(
        bad_multi
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json")
    );
    let bad_multi_json: Value = bad_multi.json().await.unwrap();
    assert_eq!("invalid_request", bad_multi_json["error"]["code"]);
}

#[tokio::test]
async fn file_delivery_supports_byte_ranges_and_unsatisfiable_416() {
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
    project = prepare(&srv, &project).await;
    project = upload_ready_jobs(&srv, project).await;
    project = prepare(&srv, &project).await;
    project = upload_ready_jobs(&srv, project).await;
    let pid = project["id"].as_str().unwrap().to_string();

    let panels = project["panels"].as_array().unwrap().clone();
    for panel in panels {
        let panel_id = panel["id"].as_str().unwrap();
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
        project = srv
            .post_json(
                &format!("/api/projects/{pid}/panels/{panel_id}/review"),
                project["revision"].as_i64(),
                json!({ "checks": checks_for(&cids, panel_id), "assessments": assessments_for(&ctx) }),
            )
            .await
            .json()
            .await
            .unwrap();
    }
    project = srv
        .post_empty(
            &format!("/api/projects/{pid}/pages/compose"),
            project["revision"].as_i64(),
        )
        .await
        .json()
        .await
        .unwrap();
    let pages = project["pages"].as_array().unwrap().clone();
    for pg in pages {
        let number = pg["number"].as_u64().unwrap();
        let ctx: Value = srv
            .get(&format!("/api/projects/{pid}/pages/{number}/review"))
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
        let balloons: serde_json::Map<String, Value> = ctx["balloons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                (
                    format!(
                        "{}/{}",
                        b["panelId"].as_str().unwrap(),
                        b["textId"].as_str().unwrap()
                    ),
                    json!("pass"),
                )
            })
            .collect();
        project = srv
            .post_json(
                &format!("/api/projects/{pid}/pages/{number}/review"),
                project["revision"].as_i64(),
                json!({ "checks": checks_for(&cids, &format!("page-{number}")), "balloons": balloons }),
            )
            .await
            .json()
            .await
            .unwrap();
    }
    project = srv
        .post_empty(
            &format!("/api/projects/{pid}/finalize"),
            project["revision"].as_i64(),
        )
        .await
        .json()
        .await
        .unwrap();

    let pdf_url = project["exports"]["pdf"].as_str().unwrap();
    let full_pdf = srv.get(pdf_url).await;
    assert_eq!(200, full_pdf.status().as_u16());
    assert_eq!("bytes", full_pdf.headers().get("accept-ranges").unwrap());
    let full_bytes = full_pdf.bytes().await.unwrap();
    let total = full_bytes.len();

    // 206 Partial Content for `bytes=0-7`.
    let partial = srv
        .client
        .get(srv.url(pdf_url))
        .header("range", "bytes=0-7")
        .send()
        .await
        .unwrap();
    assert_eq!(206, partial.status().as_u16());
    assert_eq!(
        format!("bytes 0-7/{total}"),
        partial
            .headers()
            .get("content-range")
            .unwrap()
            .to_str()
            .unwrap()
    );
    let partial_bytes = partial.bytes().await.unwrap();
    assert_eq!(8, partial_bytes.len());
    assert_eq!(&full_bytes[..8], &partial_bytes[..]);
    assert!(partial_bytes.starts_with(b"%PDF-"));

    // 206 suffix range (`bytes=-16`).
    let tail = srv
        .client
        .get(srv.url(pdf_url))
        .header("range", "bytes=-16")
        .send()
        .await
        .unwrap();
    assert_eq!(206, tail.status().as_u16());
    assert_eq!(&full_bytes[total - 16..], &tail.bytes().await.unwrap()[..]);

    // 416 Range Not Satisfiable for out-of-bounds range.
    let oob = srv
        .client
        .get(srv.url(pdf_url))
        .header("range", format!("bytes={total}-"))
        .send()
        .await
        .unwrap();
    assert_eq!(416, oob.status().as_u16());
    assert_eq!(
        format!("bytes */{total}"),
        oob.headers()
            .get("content-range")
            .unwrap()
            .to_str()
            .unwrap()
    );

    // Archive export streams cleanly and honors range requests + attachment header.
    let archive_partial = srv
        .client
        .post(srv.url(&format!("/api/projects/{pid}/exports/archive")))
        .headers(srv.write_headers(None))
        .header("range", "bytes=0-3")
        .send()
        .await
        .unwrap();
    assert_eq!(206, archive_partial.status().as_u16());
    assert!(
        archive_partial
            .headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=")
    );
    assert_eq!(4, archive_partial.bytes().await.unwrap().len());
}
