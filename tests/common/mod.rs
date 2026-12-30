//! Shared test harness for the Comic Sol Studio Rust integration suite.

#![allow(dead_code)]

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use image::{ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage};
use reqwest::header::{COOKIE, HeaderMap, HeaderValue};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use comicsol_studio::api::{AppState, build_app};
use comicsol_studio::config::{ProviderKeys, StudioConfig};
use comicsol_studio::providers::Providers;

pub fn png_bytes(width: u32, height: u32, seed: u32) -> Vec<u8> {
    let mut img = RgbImage::from_pixel(width, height, Rgb([210, 190, 160]));
    for index in 0..40u32 {
        let x0 = (index * 53 + seed * 17) % width;
        let y0 = (index * 97 + seed * 29) % height;
        let rw = (width / 8).max(1);
        let rh = (height / 10).max(1);
        let color = Rgb([
            ((index * 37) % 255) as u8,
            ((seed * 41) % 255) as u8,
            ((index * 13) % 255) as u8,
        ]);
        for y in y0..(y0 + rh).min(height) {
            for x in x0..(x0 + rw).min(width) {
                img.put_pixel(x, y, color);
            }
        }
    }
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
        .expect("encode png");
    out
}

pub fn rgba_png_bytes(width: u32, height: u32, seed: u32) -> Vec<u8> {
    let mut img = RgbaImage::from_pixel(width, height, Rgba([210, 190, 160, 200]));
    for index in 0..40u32 {
        let x0 = (index * 53 + seed * 17) % width;
        let y0 = (index * 97 + seed * 29) % height;
        let rw = (width / 8).max(1);
        let rh = (height / 10).max(1);
        let color = Rgba([
            ((index * 37) % 255) as u8,
            ((seed * 41) % 255) as u8,
            ((index * 13) % 255) as u8,
            255,
        ]);
        for y in y0..(y0 + rh).min(height) {
            for x in x0..(x0 + rw).min(width) {
                img.put_pixel(x, y, color);
            }
        }
    }
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgba8)
        .expect("encode rgba png");
    out
}

pub fn decode_png_size(bytes: &[u8]) -> (u32, u32, image::ColorType) {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .expect("guess format");
    let img = reader.decode().expect("decode image");
    (img.width(), img.height(), img.color())
}

pub fn checks_for(check_ids: &[String], subject: &str) -> Vec<Value> {
    check_ids
        .iter()
        .map(|cid| {
            json!({
                "id": cid,
                "result": "pass",
                "severity": "error",
                "evidence": format!("Checked {cid} on {subject}: matches the storyboard description"),
                "regions": [],
            })
        })
        .collect()
}

pub fn assessments_for(context: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(chars) = context.get("characters").and_then(Value::as_array) {
        for character in chars {
            let cid = character
                .get("characterId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(traits) = character.get("traits").and_then(Value::as_array) {
                for tr in traits {
                    let tname = tr.get("trait").and_then(Value::as_str).unwrap_or("");
                    out.push(json!({
                        "character_id": cid,
                        "trait": tname,
                        "result": "pass",
                        "severity": "error",
                        "evidence": format!("{cid} {tname} matches the reference sheet"),
                    }));
                }
            }
        }
    }
    out
}

pub struct TestServer {
    pub _temp: Option<TempDir>,
    pub data_root: PathBuf,
    pub port: u16,
    pub base_url: String,
    pub state: AppState,
    pub client: Client,
    pub csrf: String,
    pub csrf_cookie: String,
    pub session: Value,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with_providers(Providers::default()).await
    }

    pub async fn start_with_providers(providers: Providers) -> Self {
        let temp = TempDir::with_prefix("comicsol-studio-rust-test-").expect("tempdir");
        let data_root = temp.path().canonicalize().expect("canonicalize");
        Self::start_at_root(Some(temp), data_root, providers, None, false, true).await
    }

    pub async fn start_at_root(
        temp: Option<TempDir>,
        data_root: PathBuf,
        providers: Providers,
        public_origin: Option<String>,
        allow_non_loopback: bool,
        fetch_session: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        let web_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web");
        let config = StudioConfig::build(
            data_root.clone(),
            "127.0.0.1".to_string(),
            port,
            ProviderKeys::default(),
            public_origin,
            allow_non_loopback,
            Some(web_dir),
        )
        .expect("build config");
        let (router, state) = build_app(config, Some(providers)).expect("build app");
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .cookie_store(true)
            .build()
            .expect("build client");
        let base_url = format!("http://127.0.0.1:{port}");

        let (csrf, csrf_cookie, session) = if fetch_session {
            let resp = client
                .get(format!("{base_url}/api/session"))
                .send()
                .await
                .expect("GET /api/session");
            assert_eq!(200, resp.status().as_u16());
            let cookie = resp
                .headers()
                .get_all(reqwest::header::SET_COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .filter_map(|s| s.split(';').next())
                .find(|s| s.starts_with("comicsol_studio_csrf="))
                .unwrap_or("")
                .to_string();
            let body: Value = resp.json().await.expect("session json");
            let token = body["csrfToken"].as_str().expect("csrfToken").to_string();
            (token, cookie, body)
        } else {
            (String::new(), String::new(), Value::Null)
        };

        Self {
            _temp: temp,
            data_root,
            port,
            base_url,
            state,
            client,
            csrf,
            csrf_cookie,
            session,
            shutdown_tx: Some(tx),
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    pub fn write_headers(&self, revision: Option<i64>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if !self.csrf.is_empty() {
            h.insert(
                "x-csrf-token",
                HeaderValue::from_str(&self.csrf).expect("csrf header"),
            );
        }
        if let Some(rev) = revision {
            h.insert(
                "x-revision",
                HeaderValue::from_str(&rev.to_string()).expect("rev header"),
            );
        }
        h
    }

    pub async fn get(&self, path: &str) -> Response {
        self.client.get(self.url(path)).send().await.expect("GET")
    }

    pub async fn post_json(&self, path: &str, revision: Option<i64>, body: Value) -> Response {
        self.client
            .post(self.url(path))
            .headers(self.write_headers(revision))
            .json(&body)
            .send()
            .await
            .expect("POST json")
    }

    pub async fn post_empty(&self, path: &str, revision: Option<i64>) -> Response {
        self.client
            .post(self.url(path))
            .headers(self.write_headers(revision))
            .send()
            .await
            .expect("POST empty")
    }

    pub async fn put_json(&self, path: &str, revision: Option<i64>, body: Value) -> Response {
        self.client
            .put(self.url(path))
            .headers(self.write_headers(revision))
            .json(&body)
            .send()
            .await
            .expect("PUT json")
    }

    pub async fn patch_json(&self, path: &str, revision: Option<i64>, body: Value) -> Response {
        self.client
            .patch(self.url(path))
            .headers(self.write_headers(revision))
            .json(&body)
            .send()
            .await
            .expect("PATCH json")
    }

    pub async fn delete(&self, path: &str) -> Response {
        self.client
            .delete(self.url(path))
            .headers(self.write_headers(None))
            .send()
            .await
            .expect("DELETE")
    }

    pub async fn post_with_raw_cookie(
        &self,
        path: &str,
        cookie: &str,
        csrf: &str,
        body: Value,
    ) -> Response {
        let bare = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("bare client");
        let mut h = HeaderMap::new();
        if !cookie.is_empty() {
            h.insert(COOKIE, HeaderValue::from_str(cookie).expect("cookie"));
        }
        if !csrf.is_empty() {
            h.insert("x-csrf-token", HeaderValue::from_str(csrf).expect("csrf"));
        }
        bare.post(self.url(path))
            .headers(h)
            .json(&body)
            .send()
            .await
            .expect("raw POST")
    }

    pub fn studio(&self) -> Arc<comicsol_studio::services::Studio> {
        Arc::clone(&self.state.studio)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.state.studio.close();
    }
}
