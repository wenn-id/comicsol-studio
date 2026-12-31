//! Provider adapters (OpenAI + Anthropic over local mock HTTP servers), planning repair loop,
//! and background run workflows (reference approval, batch render, AI auto-review, plan drafts).

mod common;

use std::collections::VecDeque;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use comicsol_studio::engine;
use comicsol_studio::providers::anthropic::{AnthropicText, FALLBACK_BETA};
use comicsol_studio::providers::openai::OpenAIClient;
use comicsol_studio::providers::planning::{
    PlanRequest, ProviderError, assemble, draft_plan, draft_schema,
};
use comicsol_studio::providers::{ImageModel, Providers, TextModel};
use common::{TestServer, decode_png_size, png_bytes};

fn draft_from(documents: &Value) -> Value {
    let mut pages = Vec::new();
    for page in documents["storyboard"]["pages"].as_array().unwrap() {
        let mut panels = Vec::new();
        for panel in page["panels"].as_array().unwrap() {
            let mut entry = serde_json::Map::new();
            for (k, v) in panel.as_object().unwrap() {
                if !matches!(k.as_str(), "id" | "order" | "rect" | "text") {
                    entry.insert(k.clone(), v.clone());
                }
            }
            let texts: Vec<Value> = panel["text"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| {
                    json!({
                        "kind": item["kind"],
                        "speaker": item.get("speaker").cloned().unwrap_or(Value::Null),
                        "voice_source": item.get("voice_source").cloned().unwrap_or(Value::Null),
                        "speaker_anchor": item.get("speaker_anchor").cloned().unwrap_or(Value::Null),
                        "content": item["content"],
                        "anchor": item["anchor"],
                        "render_mode": item.get("render_mode").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            entry.insert("text".to_string(), Value::Array(texts));
            panels.push(Value::Object(entry));
        }
        pages.push(json!({ "layout": page["layout"], "panels": panels }));
    }
    let mut story = documents["storyPlan"].as_object().unwrap().clone();
    story.remove("schema_version");
    story.remove("rating");
    let characters: Vec<Value> = documents["characterBible"]["characters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let mut m = c.as_object().unwrap().clone();
            m.remove("reference_path");
            Value::Object(m)
        })
        .collect();
    json!({
        "storyPlan": Value::Object(story),
        "characters": characters,
        "pages": pages,
    })
}

struct FakeText {
    responses: Mutex<VecDeque<Value>>,
    prompts: Mutex<Vec<String>>,
}

impl FakeText {
    fn new(responses: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into()),
            prompts: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, resp: Value) {
        self.responses.lock().unwrap().push_back(resp);
    }
}

impl TextModel for FakeText {
    fn provider_id(&self) -> &str {
        "fake"
    }

    fn complete_json(
        &self,
        _system: &str,
        prompt: &str,
        _schema: &Value,
        _image_png: Option<&[u8]>,
        _effort: &str,
    ) -> Result<Value, ProviderError> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ProviderError("no fake response queued".to_string()))
    }
}

type RenderGate = (
    std::sync::mpsc::Sender<()>,
    Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
);

struct FakeImages {
    calls: Mutex<Vec<(u32, u32, usize)>>,
    gate: Mutex<Option<RenderGate>>,
}

impl FakeImages {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            gate: Mutex::new(None),
        })
    }
}

impl ImageModel for FakeImages {
    fn provider_id(&self) -> &str {
        "fake"
    }

    fn image_model(&self) -> &str {
        "fake-image-1"
    }

    fn render(
        &self,
        _prompt: &str,
        width: u32,
        height: u32,
        references: &[Vec<u8>],
    ) -> Result<Vec<u8>, ProviderError> {
        let gate = self.gate.lock().unwrap().take();
        if let Some((started_tx, release_rx)) = gate {
            let _ = started_tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        }
        let seed = {
            let mut calls = self.calls.lock().unwrap();
            calls.push((width, height, references.len()));
            calls.len() as u32
        };
        Ok(png_bytes(
            1024,
            if height > width { 1536 } else { 1024 },
            seed,
        ))
    }
}

#[test]
fn draft_schema_is_strict_and_starters_assemble_cleanly() {
    fn walk(node: &Value) {
        if let Some(obj) = node.as_object() {
            if obj.get("type").and_then(Value::as_str) == Some("object") {
                assert_eq!(
                    Some(false),
                    obj.get("additionalProperties").and_then(Value::as_bool)
                );
                let mut req: Vec<&str> = obj["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .collect();
                let mut props: Vec<&str> = obj["properties"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect();
                req.sort();
                props.sort();
                assert_eq!(req, props);
            }
            for v in obj.values() {
                walk(v);
            }
        } else if let Some(arr) = node.as_array() {
            for v in arr {
                walk(v);
            }
        }
    }
    walk(&draft_schema());

    for starter in ["minimal-one-page", "dialogue-two-page", "action-focused"] {
        let docs = engine::starter_documents(starter).unwrap();
        let assembled = assemble(&draft_from(&docs));
        let issues = engine::validate_plan(&assembled, 4).unwrap();
        assert!(issues.is_empty(), "{starter} issues: {issues:?}");
        assert_eq!(docs["storyboard"], assembled["storyboard"]);
    }

    // Validation issues are sent back for repair.
    let good = draft_from(&engine::starter_documents("dialogue-two-page").unwrap());
    let mut bad = good.clone();
    bad["storyPlan"]["scenes"] = json!([good["storyPlan"]["scenes"][0].clone()]);
    let model = FakeText::new(vec![bad, good.clone()]);
    let req = PlanRequest {
        title: "Between Trains".to_string(),
        source: "Two friends.".to_string(),
        language: "en".to_string(),
        page_count: 2,
    };
    let (docs, issues) = draft_plan(
        &req,
        |s, p, sc| model.complete_json(s, p, sc, None, "high"),
        |_, _| {},
    )
    .unwrap();
    assert!(issues.is_empty());
    let prompts = model.prompts.lock().unwrap();
    assert_eq!(2, prompts.len());
    assert!(prompts[1].contains("failed the engine's validation"));
    assert_eq!(2, docs["storyboard"]["pages"].as_array().unwrap().len());

    // Wrong page count is flagged as an issue.
    let model2 = FakeText::new(vec![good.clone(), good.clone(), good]);
    let req1 = PlanRequest {
        title: "T".to_string(),
        source: "S".to_string(),
        language: "en".to_string(),
        page_count: 1,
    };
    let (_, issues1) = draft_plan(
        &req1,
        |s, p, sc| model2.complete_json(s, p, sc, None, "high"),
        |_, _| {},
    )
    .unwrap();
    assert!(issues1.iter().any(|i| i.contains("exactly 1 pages")));
}

#[tokio::test]
async fn openai_client_over_local_mock_http_server() {
    #[derive(Clone, Default)]
    struct MockState {
        seen_paths: Arc<Mutex<Vec<String>>>,
        last_auth: Arc<Mutex<String>>,
        last_body: Arc<Mutex<Value>>,
        forced_error: Arc<Mutex<Option<(u16, Value)>>>,
    }

    let state = MockState::default();
    let img_b64 = STANDARD.encode(png_bytes(1536, 1024, 9));
    let img_b64_gen = img_b64.clone();
    let img_b64_edit = img_b64;

    let app = Router::new()
        .route(
            "/v1/responses",
            post(|State(st): State<MockState>, headers: HeaderMap, Json(body): Json<Value>| async move {
                st.seen_paths.lock().unwrap().push("/v1/responses".to_string());
                *st.last_auth.lock().unwrap() = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                *st.last_body.lock().unwrap() = body;
                Json(json!({
                    "output": [{ "content": [{ "type": "output_text", "text": "{\"ok\": true}" }] }]
                }))
            }),
        )
        .route(
            "/v1/images/generations",
            post(move |State(st): State<MockState>, Json(body): Json<Value>| {
                let b64 = img_b64_gen.clone();
                async move {
                    if let Some((code, err_body)) = st.forced_error.lock().unwrap().clone() {
                        return (StatusCode::from_u16(code).unwrap(), Json(err_body)).into_response();
                    }
                    st.seen_paths
                        .lock()
                        .unwrap()
                        .push("/v1/images/generations".to_string());
                    assert_eq!("1536x1024", body["size"]);
                    Json(json!({ "data": [{ "b64_json": b64 }] })).into_response()
                }
            }),
        )
        .route(
            "/v1/images/edits",
            post(move |State(st): State<MockState>| {
                let b64 = img_b64_edit.clone();
                async move {
                    st.seen_paths
                        .lock()
                        .unwrap()
                        .push("/v1/images/edits".to_string());
                    Json(json!({ "data": [{ "b64_json": b64 }] })).into_response()
                }
            }),
        )
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = OpenAIClient::with_base_url(
        "sk-test".to_string(),
        format!("http://127.0.0.1:{port}/v1"),
        "text-model".to_string(),
        "image-model".to_string(),
    );

    let text_res = client
        .complete_json_async("sys", "prompt", &json!({ "type": "object" }), Some(b"png"))
        .await
        .unwrap();
    assert_eq!(json!({ "ok": true }), text_res);
    assert_eq!("Bearer sk-test", *state.last_auth.lock().unwrap());
    let seen_body = state.last_body.lock().unwrap().clone();
    assert_eq!(true, seen_body["text"]["format"]["strict"]);
    assert_eq!("input_image", seen_body["input"][0]["content"][1]["type"]);

    let generated = client.render_async("p", 1472, 1120, &[]).await.unwrap();
    assert!(generated.starts_with(b"\x89PNG"));
    let _edit = client
        .render_async("p", 1472, 1120, &[png_bytes(600, 600, 1)])
        .await
        .unwrap();
    assert_eq!(
        vec![
            "/v1/responses",
            "/v1/images/generations",
            "/v1/images/edits"
        ],
        *state.seen_paths.lock().unwrap()
    );

    for (code, body, expected_word) in [
        (401u16, json!({}), "API key"),
        (
            429,
            json!({ "error": { "code": "insufficient_quota" } }),
            "quota",
        ),
        (
            400,
            json!({ "error": { "code": "moderation_blocked" } }),
            "safety",
        ),
    ] {
        *state.forced_error.lock().unwrap() = Some((code, body));
        let err = client.render_async("p", 1024, 1024, &[]).await.unwrap_err();
        assert!(
            err.to_string().contains(expected_word),
            "status {code}: got {err}"
        );
    }
}

#[tokio::test]
async fn anthropic_client_sse_streaming_and_errors_over_mock_server() {
    #[derive(Clone, Default)]
    struct MockAnthropic {
        mode: Arc<Mutex<String>>,
        seen_beta: Arc<Mutex<String>>,
        seen_body: Arc<Mutex<Value>>,
    }

    let state = MockAnthropic {
        mode: Arc::new(Mutex::new("ok".to_string())),
        ..Default::default()
    };

    let app = Router::new()
        .route(
            "/v1/messages",
            post(|State(st): State<MockAnthropic>, headers: HeaderMap, Json(body): Json<Value>| async move {
                *st.seen_beta.lock().unwrap() = headers
                    .get("anthropic-beta")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                *st.seen_body.lock().unwrap() = body;
                let mode = st.mode.lock().unwrap().clone();
                match mode.as_str() {
                    "ok" => {
                        let sse = concat!(
                            "event: content_block_start\n",
                            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"{\\\"plan\\\": \"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"1}\"}}\n\n",
                            "event: message_delta\n",
                            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                        );
                        Response::builder()
                            .status(200)
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::from(sse))
                            .unwrap()
                    }
                    "refusal" => {
                        let sse = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n\n";
                        Response::builder()
                            .status(200)
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::from(sse))
                            .unwrap()
                    }
                    "auth" => (StatusCode::UNAUTHORIZED, Json(json!({ "error": { "message": "bad" } }))).into_response(),
                    _ => (StatusCode::TOO_MANY_REQUESTS, Json(json!({ "error": { "message": "slow" } }))).into_response(),
                }
            }),
        )
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let model = AnthropicText::with_base_url(
        "sk-ant-test".to_string(),
        format!("http://127.0.0.1:{port}"),
        "claude-opus-5-5".to_string(),
    );

    let out = model
        .complete_json_async(
            "sys",
            "go",
            &json!({ "type": "object" }),
            Some(b"x"),
            "high",
        )
        .await
        .unwrap();
    assert_eq!(json!({ "plan": 1 }), out);
    assert_eq!(FALLBACK_BETA, *state.seen_beta.lock().unwrap());
    let req = state.seen_body.lock().unwrap().clone();
    assert_eq!("claude-opus-5-5", req["model"]);
    assert_eq!("default", req["fallbacks"]);
    assert_eq!(json!({ "type": "adaptive" }), req["thinking"]);
    assert_eq!("json_schema", req["output_config"]["format"]["type"]);
    assert_eq!("image", req["messages"][0]["content"][0]["type"]);

    *state.mode.lock().unwrap() = "refusal".to_string();
    let err = model
        .complete_json_async("s", "p", &json!({}), None, "high")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("declined"));

    *state.mode.lock().unwrap() = "auth".to_string();
    let err = model
        .complete_json_async("s", "p", &json!({}), None, "high")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("API key"));

    *state.mode.lock().unwrap() = "rate".to_string();
    let err = model
        .complete_json_async("s", "p", &json!({}), None, "high")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("rate limit"));
}

#[tokio::test]
async fn anthropic_sse_preserves_multibyte_utf8_across_every_split_and_rejects_invalid_utf8() {
    let payload_json = json!({
        "cafe": "Café",
        "japanese": "日本語テスト",
        "emoji": "🎨✨",
    });
    let escaped_json = serde_json::to_string(&payload_json).unwrap();
    let sse = format!(
        "event: content_block_delta\n\
         data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{}}}}}\n\n\
         event: message_delta\n\
         data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}}}}\n\n",
        serde_json::to_string(&escaped_json).unwrap()
    );
    let sse_bytes = sse.into_bytes();

    #[derive(Clone)]
    struct SplitState {
        chunks: Arc<Mutex<Vec<Vec<u8>>>>,
    }
    let st = SplitState {
        chunks: Arc::new(Mutex::new(Vec::new())),
    };

    let app = Router::new()
        .route(
            "/v1/messages",
            post(|State(s): State<SplitState>| async move {
                let parts: Vec<Result<bytes::Bytes, std::io::Error>> = s
                    .chunks
                    .lock()
                    .unwrap()
                    .clone()
                    .into_iter()
                    .map(|v| Ok(bytes::Bytes::from(v)))
                    .collect();
                Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from_stream(futures_util::stream::iter(
                        parts,
                    )))
                    .unwrap()
            }),
        )
        .with_state(st.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let model = AnthropicText::with_base_url(
        "sk-ant-test".to_string(),
        format!("http://127.0.0.1:{port}"),
        "claude-opus-5-5".to_string(),
    );

    // Exercise every single byte split position across the entire SSE payload (including inside Café, 日本語, 🎨).
    for split in 1..sse_bytes.len() {
        *st.chunks.lock().unwrap() = vec![sse_bytes[..split].to_vec(), sse_bytes[split..].to_vec()];
        let out = model
            .complete_json_async("sys", "go", &json!({ "type": "object" }), None, "low")
            .await
            .unwrap_or_else(|e| panic!("split {split} failed: {e}"));
        assert_eq!(payload_json, out, "UTF-8 corrupted at byte split {split}");
    }

    // Reject malformed UTF-8 sequences instead of silently inserting replacement characters.
    *st.chunks.lock().unwrap() = vec![b"data: {\"bad\": \"\xff\xfe\"}\n\n".to_vec()];
    let bad = model
        .complete_json_async("sys", "go", &json!({ "type": "object" }), None, "low")
        .await;
    assert!(bad.is_err(), "invalid UTF-8 SSE line must be rejected");
}

async fn wait_run(srv: &TestServer, project_id: &str, run_id: &str) -> Value {
    for _ in 0..600 {
        let current: Value = srv
            .get(&format!("/api/projects/{project_id}/runs/{run_id}"))
            .await
            .json()
            .await
            .unwrap();
        let status = current["status"].as_str().unwrap_or("");
        if status != "queued" && status != "running" {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("run {run_id} did not finish");
}

#[tokio::test]
async fn background_runs_render_batch_reference_approval_auto_review_and_plan_drafts() {
    let fake_images = FakeImages::new();
    let fake_text = FakeText::new(vec![]);
    let mut providers = Providers::default();
    providers.text.insert("fake".to_string(), fake_text.clone());
    providers
        .text_models
        .insert("fake".to_string(), "fake-text".to_string());
    providers
        .images
        .insert("fake".to_string(), fake_images.clone());

    let srv = TestServer::start_with_providers(providers).await;

    // Capabilities list configured routes only and never expose keys.
    let prov_json = &srv.session["providers"];
    assert_eq!(
        json!([{ "id": "fake", "model": "fake-image-1" }]),
        prov_json["renderers"]
    );
    assert!(
        !serde_json::to_string(prov_json)
            .unwrap()
            .to_lowercase()
            .contains("key")
    );

    // Reference batch -> candidate preview -> approval -> receipts -> panel batch -> AI auto-review.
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

    // Test overlap guard (409 render_busy) while a single render is blocked in flight.
    let first_job_id = project["generation"]["jobs"][0]["jobId"]
        .as_str()
        .unwrap()
        .to_string();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *fake_images.gate.lock().unwrap() = Some((started_tx, Arc::new(Mutex::new(release_rx))));
    let run1: Value = srv
        .post_json(
            &format!("/api/projects/{pid}/render/jobs/{first_job_id}/render"),
            project["revision"].as_i64(),
            json!({ "provider": "fake" }),
        )
        .await
        .json()
        .await
        .unwrap();
    started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // Duplicate same job returns the existing active run.
    let repeat: Value = srv
        .post_json(
            &format!("/api/projects/{pid}/render/jobs/{first_job_id}/render"),
            project["revision"].as_i64(),
            json!({ "provider": "fake" }),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(run1["id"], repeat["id"]);
    // Overlapping batch returns 409 render_busy.
    let overlap = srv
        .post_json(
            &format!("/api/projects/{pid}/render/ready"),
            project["revision"].as_i64(),
            json!({ "provider": "fake" }),
        )
        .await;
    assert_eq!(409, overlap.status().as_u16());
    assert_eq!(
        "render_busy",
        overlap.json::<Value>().await.unwrap()["error"]["code"]
    );
    let _ = release_tx.send(());
    let done1 = wait_run(&srv, &pid, run1["id"].as_str().unwrap()).await;
    assert_eq!("succeeded", done1["status"]);

    // Reference candidate waits for approval and is previewable.
    project = srv
        .get(&format!("/api/projects/{pid}"))
        .await
        .json()
        .await
        .unwrap();
    let candidates: Vec<Value> = project["generation"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["candidate"] == true)
        .cloned()
        .collect();
    assert!(!candidates.is_empty());
    assert!(
        project["references"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["image"].is_null())
    );
    let cjid = candidates[0]["jobId"].as_str().unwrap();
    assert_eq!(
        200,
        srv.get(&format!(
            "/api/projects/{pid}/render/jobs/{cjid}/candidate.png"
        ))
        .await
        .status()
        .as_u16()
    );
    for job in &candidates {
        let jid = job["jobId"].as_str().unwrap();
        let resp = srv
            .post_empty(
                &format!("/api/projects/{pid}/render/jobs/{jid}/candidate/approve"),
                project["revision"].as_i64(),
            )
            .await;
        assert_eq!(200, resp.status().as_u16());
        project = resp.json().await.unwrap();
    }
    assert!(
        project["references"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["image"].is_string())
    );

    // Prepare panels and batch render with reference images attached.
    project = srv
        .post_empty(
            &format!("/api/projects/{pid}/render/prepare"),
            project["revision"].as_i64(),
        )
        .await
        .json()
        .await
        .unwrap();
    let batch_run: Value = srv
        .post_json(
            &format!("/api/projects/{pid}/render/ready"),
            project["revision"].as_i64(),
            json!({ "provider": "fake" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let finished = wait_run(&srv, &pid, batch_run["id"].as_str().unwrap()).await;
    assert_eq!("succeeded", finished["status"]);

    project = srv
        .get(&format!("/api/projects/{pid}"))
        .await
        .json()
        .await
        .unwrap();
    assert!(
        project["panels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["image"].is_string())
    );
    assert!(
        fake_images.calls.lock().unwrap().iter().any(|c| c.2 > 0),
        "panel renders must receive reference images"
    );
    let p0_id = project["panels"][0]["id"].as_str().unwrap().to_string();
    let p0_job = project["generation"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["subjectId"] == p0_id)
        .unwrap();
    let p0_bytes = srv
        .get(project["panels"][0]["image"].as_str().unwrap())
        .await
        .bytes()
        .await
        .unwrap();
    let (pw, ph, _) = decode_png_size(&p0_bytes);
    assert_eq!(
        (
            p0_job["width"].as_u64().unwrap() as u32,
            p0_job["height"].as_u64().unwrap() as u32
        ),
        (pw, ph)
    );

    // AI auto-review records vision-model-review with reviewer "fake:fake-text".
    let ctx: Value = srv
        .get(&format!("/api/projects/{pid}/panels/{p0_id}/review"))
        .await
        .json()
        .await
        .unwrap();
    let checks: Vec<Value> = ctx["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let id = c.as_str().unwrap();
            json!({ "id": id, "result": "pass", "severity": "error", "evidence": format!("Seen: {id} holds in {p0_id}") })
        })
        .collect();
    let mut assessments = Vec::new();
    for ch in ctx["characters"].as_array().unwrap() {
        let cid = ch["characterId"].as_str().unwrap();
        for tr in ch["traits"].as_array().unwrap() {
            let tn = tr["trait"].as_str().unwrap();
            assessments.push(json!({
                "character_id": cid,
                "trait": tn,
                "result": "pass",
                "severity": "error",
                "evidence": format!("{cid} shows the expected {tn}"),
            }));
        }
    }
    fake_text.push(json!({ "checks": checks, "assessments": assessments }));
    let rev_run: Value = srv
        .post_json(
            &format!("/api/projects/{pid}/panels/{p0_id}/review/auto"),
            project["revision"].as_i64(),
            json!({ "provider": "fake" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let rev_done = wait_run(&srv, &pid, rev_run["id"].as_str().unwrap()).await;
    assert_eq!("succeeded", rev_done["status"], "{rev_done}");
    let engine_root = fs::read_dir(srv.data_root.join("projects").join(&pid))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap();
    let qa_rec = engine::read_json(&engine_root, &format!("qa/panels/{p0_id}.json")).unwrap();
    assert_eq!("fake:fake-text", qa_rec["review"]["reviewer"]);
    assert_eq!("vision-model-review", qa_rec["review"]["method"]);

    // Plan draft run returns documents for review without saving them.
    let p_draft: Value = srv
        .post_json(
            "/api/projects",
            None,
            json!({ "title": "Trains", "prompt": "Two friends meet.", "pageCount": 2 }),
        )
        .await
        .json()
        .await
        .unwrap();
    let dpid = p_draft["id"].as_str().unwrap();
    fake_text.push(draft_from(
        &engine::starter_documents("dialogue-two-page").unwrap(),
    ));
    let draft_run: Value = srv
        .post_json(
            &format!("/api/projects/{dpid}/plan/draft"),
            p_draft["revision"].as_i64(),
            json!({ "provider": "fake" }),
        )
        .await
        .json()
        .await
        .unwrap();
    let draft_done = wait_run(&srv, dpid, draft_run["id"].as_str().unwrap()).await;
    assert_eq!("succeeded", draft_done["status"]);
    assert_eq!(json!([]), draft_done["result"]["issues"]);
    let reloaded: Value = srv
        .get(&format!("/api/projects/{dpid}"))
        .await
        .json()
        .await
        .unwrap();
    assert!(reloaded["plan"]["storyboard"].is_null());

    // Unknown provider refused with 422.
    let bad = srv
        .post_json(
            &format!("/api/projects/{dpid}/plan/draft"),
            reloaded["revision"].as_i64(),
            json!({ "provider": "openai" }),
        )
        .await;
    assert_eq!(422, bad.status().as_u16());
}
