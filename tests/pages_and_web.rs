//! GitHub Pages preview build/record verification, WCAG AA token contrast,
//! frontend source rules, and Node.js browser-module unit tests.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;
use serde_json::{Value, json};
use tempfile::TempDir;
use walkdir::WalkDir;

use comicsol_studio::engine;
use comicsol_studio::tooling::{pages_build, pages_record};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn web_dir() -> PathBuf {
    repo_root().join("web")
}

fn run_node(script: &str) -> String {
    let out = Command::new("node")
        .args(["--input-type=module", "--eval", script])
        .current_dir(web_dir())
        .output()
        .expect("node must be installed for browser module tests");
    assert!(
        out.status.success(),
        "Node check failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn parse_tokens(block: &str) -> HashMap<String, String> {
    let re = Regex::new(r"--([a-z0-9-]+):\s*(#[0-9a-fA-F]{6})").unwrap();
    re.captures_iter(block)
        .map(|c| (c[1].to_string(), c[2].to_string()))
        .collect()
}

fn luminance(hex_color: &str) -> f64 {
    let ch = |i: usize| -> f64 {
        let v = u8::from_str_radix(&hex_color[i..i + 2], 16).unwrap() as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(1) + 0.7152 * ch(3) + 0.0722 * ch(5)
}

fn contrast(a: &str, b: &str) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[test]
fn wcag_aa_contrast_in_night_and_day_themes() {
    let css = fs::read_to_string(web_dir().join("assets/css/tokens.css")).unwrap();
    let night_block = css
        .split(":root {")
        .nth(1)
        .unwrap()
        .split('}')
        .next()
        .unwrap();
    let day_block = css
        .split(":root[data-theme=\"day\"] {")
        .nth(1)
        .unwrap()
        .split('}')
        .next()
        .unwrap();
    let night = parse_tokens(night_block);
    let mut day = night.clone();
    day.extend(parse_tokens(day_block));

    for (name, theme) in [("night", &night), ("day", &day)] {
        for text in ["ivory", "ivory-2", "ivory-3", "amber-text", "sage", "ember"] {
            for surface in ["obsidian", "ink-1", "ink-2", "ink-3"] {
                let ratio = contrast(&theme[text], &theme[surface]);
                assert!(
                    ratio >= 4.5,
                    "{name}: contrast({text}, {surface}) = {ratio:.2} < 4.5"
                );
            }
        }
        assert!(contrast(&theme["on-amber"], &theme["amber"]) >= 4.5);
        for surface in ["obsidian", "ink-1", "ink-2", "ink-3"] {
            assert!(contrast(&theme["control-edge"], &theme[surface]) >= 3.0);
            assert!(contrast(&theme["amber-text"], &theme[surface]) >= 3.0);
        }
    }
}

#[test]
fn frontend_source_rules_and_book_layouts() {
    let remote_re = Regex::new(r#"(?:src|href)=["'](https?:[^"']+)"#).unwrap();
    let inline_script_re = Regex::new(r"<script(?:\s+[^>]*)?>").unwrap();
    let outline_re = Regex::new(r"outline:\s*(none|0)\s*;").unwrap();

    for entry in WalkDir::new(web_dir()) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.components().any(|c| c.as_os_str() == "vendor") {
            continue;
        }
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        if !matches!(ext, "html" | "css" | "js") {
            continue;
        }
        let text = fs::read_to_string(path).unwrap();
        assert!(!text.contains('—'), "em dash found in {}", path.display());
        for cap in remote_re.captures_iter(&text) {
            let url = &cap[1];
            assert!(
                url.starts_with("https://github.com/wenn-id/"),
                "remote origin {url} in {}",
                path.display()
            );
        }
        if ext == "html" {
            for m in inline_script_re.find_iter(&text) {
                assert!(
                    m.as_str().contains("src="),
                    "inline script in {}",
                    path.display()
                );
            }
        }
        if ext == "js" {
            assert!(
                !text.contains("innerHTML"),
                "innerHTML in {}",
                path.display()
            );
            assert!(
                !text.contains("fetch(\"http"),
                "remote fetch in {}",
                path.display()
            );
            assert!(
                !text.contains("\"/static/"),
                "legacy /static/ in {}",
                path.display()
            );
        }
        if ext == "css" {
            for m in outline_re.find_iter(&text) {
                let tail = &text[m.end()..];
                let block_end = tail.find('}').unwrap_or(tail.len());
                assert!(
                    tail[..block_end].contains("box-shadow"),
                    "focus outline removed without box-shadow in {}",
                    path.display()
                );
            }
        }
    }

    let out = run_node(
        "import { LAYOUTS } from './assets/js/landing/textures.js'; console.log(JSON.stringify(LAYOUTS));",
    );
    let mirrored: Value = serde_json::from_str(&out).unwrap();
    let expected: serde_json::Map<String, Value> = engine::layouts()
        .into_iter()
        .map(|(k, rects)| {
            let arr: Vec<Value> = rects
                .into_iter()
                .map(|r| json!([r["x"], r["y"], r["width"], r["height"]]))
                .collect();
            (k, Value::Array(arr))
        })
        .collect();
    assert_eq!(Value::Object(expected), mirrored);
}

#[test]
fn browser_js_modules_via_node() {
    // 1. Segmented keyboard focus survives rerender.
    run_node(
        r#"
        import assert from 'node:assert/strict';
        import { segmented } from './assets/js/console/ui.js';
        let groups = [], focused;
        globalThis.Node = class {
            attributes = new Map(); children = []; events = {};
            setAttribute(key, value) { this.attributes.set(key, value); }
            addEventListener(key, callback) { this.events[key] = callback; }
            append(child) { this.children.push(child); child.parentElement = this; }
            querySelector() { return this.children.find(child => child.attributes.get('aria-checked') === 'true'); }
            focus() { focused = this; }
        };
        globalThis.document = {
            createElement: () => new Node(),
            createTextNode: () => new Node(),
            querySelectorAll: () => groups,
        };
        globalThis.requestAnimationFrame = callback => callback();
        const options = [[1, '1'], [2, '2'], [3, '3']];
        const draw = value => {
            groups = [segmented(1, options, () => {}, { label: 'Choice' }),
                      segmented(value, options, draw, { label: 'Choice' })];
        };
        draw(1);
        groups[1].children[0].focus();
        for (const [key, expected] of [['ArrowRight', 2], ['ArrowDown', 3], ['ArrowRight', 1], ['ArrowLeft', 3], ['ArrowUp', 2]]) {
            focused.events.keydown({ key, target: focused, preventDefault() {} });
            assert.equal(focused, groups[1].children[expected - 1]);
            assert.equal(focused.attributes.get('aria-checked'), 'true');
            assert.equal(focused.attributes.get('tabindex'), '0');
        }
        "#,
    );

    // 2. Expired login redirects to /login.
    run_node(
        r#"
        import assert from 'node:assert/strict';
        import { request, loadSession } from './assets/js/console/api.js';
        const redirects = [];
        globalThis.location = { assign: (path) => redirects.push(path) };
        globalThis.fetch = async () => ({
          status: 401, ok: false,
          json: async () => ({ error: { code: 'login_required', message: 'Sign in to continue.' } }),
        });
        await assert.rejects(() => loadSession(), error => error.code === 'login_required');
        await assert.rejects(() => request('GET', '/api/projects'), error => error.code === 'login_required');
        assert.deepEqual(redirects, ['/login', '/login']);
        "#,
    );

    // 3. Book views, icon-only accessible name, plan model, lifecycle nextStep, Verlet paper tear.
    let layouts_json = serde_json::to_string(&engine::layouts()).unwrap();
    run_node(&format!(
        r#"
        import assert from 'node:assert/strict';
        import {{ BOOK_VIEWS, LEAVES, coverAngle, leafAngle }} from './assets/js/landing/timeline.js';
        import {{ PAGE_COUNT }} from './assets/js/landing/textures.js';
        import {{ button }} from './assets/js/console/ui.js';
        import * as m from './assets/js/console/plan-model.js';
        import {{ nextStep, stageStates }} from './assets/js/console/model.js';
        import {{ COLS, SEAM_Y, VerletPaper }} from './assets/js/console/edition/paper.js';
        import {{ formatDate }} from './assets/js/console/edition/textures.js';

        assert.equal(PAGE_COUNT, 2);
        assert.equal(LEAVES * 2, PAGE_COUNT);
        assert.equal(coverAngle(BOOK_VIEWS[0].progress), 0);
        assert.equal(coverAngle(BOOK_VIEWS[2].progress), Math.PI);
        assert.equal(leafAngle(BOOK_VIEWS[2].progress, 0), 0);
        assert.equal(leafAngle(BOOK_VIEWS[3].progress, 0), Math.PI);

        globalThis.Node = class {{
            attributes = new Map(); children = [];
            setAttribute(k, v) {{ this.attributes.set(k, v); }}
            append(c) {{ this.children.push(c); }}
        }};
        globalThis.document = {{
            createElement: () => new Node(),
            createElementNS: () => new Node(),
            createTextNode: (t) => Object.assign(new Node(), {{ textContent: t }}),
        }};
        const remove = button('', {{ iconName: 'trash', title: 'Remove page' }});
        assert.equal(remove.attributes.get('aria-label'), 'Remove page');

        const layouts = {layouts_json};
        const plan = m.emptyPlan({{ title: 'T', pageCount: 2 }}, layouts);
        assert.equal(plan.storyboard.pages.length, 2);
        const hero = m.setLayout(plan, 0, 'hero-top-two-bottom', layouts);
        assert.equal(hero.storyboard.pages[0].panels.length, 3);
        assert.equal(m.slugify('Mara Quinn'), 'mara-quinn');
        assert.equal(m.isValidId('9lives'), false);

        const base = {{ status: 'INIT', plan: {{}}, panels: [], pages: [], generation: {{ prepared: false, jobs: [] }}, runs: [] }};
        assert.equal(nextStep(base).stage, 'plan');
        const reviewed = {{ ...base, status: 'COMPOSED', plan: {{ storyboard: {{}} }}, panels: [{{ id: 'p01-01', image: 'x', decision: 'accept' }}], pages: [{{ number: 1, image: 'x', decision: 'accept' }}], pagesReviewed: true }};
        assert.equal(stageStates(reviewed).finish, 'current');
        assert.equal(nextStep({{ ...reviewed, status: 'COMPLETE' }}).title, 'Your comic is bound');

        const down = {{ x: 0, y: -1, z: 0 }};
        function pull(x) {{
          const order = [];
          let released = 0;
          const paper = new VerletPaper({{ onSnap: (c) => order.push(c), onDetach: () => released++ }});
          const y = SEAM_Y - 0.4;
          paper.startGrab(x, y, 'pull');
          for (let f = 0, now = 0; f < 120; f++, now += 16.7) {{
            paper.moveGrab(x, y - Math.min(1, f / 30) * 0.9);
            paper.step(1 / 60, down, now);
          }}
          return {{ order, released }};
        }}
        const right = pull(0.85);
        assert.ok(right.order[0] >= 20);
        assert.equal(right.order.length, COLS);
        assert.equal(right.released, 1);
        assert.ok(pull(-0.85).order[0] <= 4);

        const sliced = [];
        const paper = new VerletPaper({{ onSnap: (c) => sliced.push(c) }});
        assert.equal(paper.sliceBetween(1.2, 0), 13);
        assert.equal(paper.sliceBetween(0, -1.2), 12);
        assert.ok(paper.detached);
        assert.match(formatDate(1792756800), /OCT 2026$/);
        assert.equal(paper.bodyIndexCount, 24 * 24 * 6);
        "#
    ));
}

#[test]
fn pages_build_rebases_routes_and_validates_rooftop_sample() {
    let temp = TempDir::new().unwrap();
    let rec = temp.path().join("recording");
    fs::create_dir_all(rec.join("files")).unwrap();
    fs::write(rec.join("recording.json"), "{\"steps\":[]}").unwrap();
    let out = temp.path().join("site");
    let base = "/comicsol-studio/";
    pages_build::build_pages(
        &rec,
        &out,
        base,
        Some(&web_dir()),
        Some(&repo_root().join("pages/demo")),
    )
    .unwrap();

    for rel in [
        "index.html",
        "studio/index.html",
        "404.html",
        ".nojekyll",
        "demo/mock.js",
        "demo/demo.css",
    ] {
        assert!(out.join(rel).is_file(), "missing {rel}");
    }
    for rel in ["index.html", "studio/index.html"] {
        let html = fs::read_to_string(out.join(rel)).unwrap();
        let needle = format!("<script src=\"{base}demo/mock.js\"></script>");
        assert!(html.contains(&needle));
        assert!(html.find("demo/mock.js").unwrap() < html.find("</head>").unwrap());
    }
    let main_js = fs::read_to_string(out.join("assets/js/console/main.js")).unwrap();
    assert!(main_js.contains(&format!("const BASE = \"{base}studio\";")));
    assert!(main_js.contains("/^\\/comicsol-studio\\/studio\\/p\\/"));
    let landing = fs::read_to_string(out.join("index.html")).unwrap();
    assert!(landing.contains(&format!("href=\"{base}studio/\"")));
    assert!(!landing.contains("\"/assets/"));

    // Shipped web files untouched.
    assert!(
        !fs::read_to_string(web_dir().join("index.html"))
            .unwrap()
            .contains("mock.js")
    );
    assert!(
        fs::read_to_string(web_dir().join("assets/js/console/main.js"))
            .unwrap()
            .contains("const BASE = \"/studio\";")
    );

    // demo/mock.js parses cleanly under Node.
    let chk = Command::new("node")
        .args([
            "--check",
            repo_root().join("pages/demo/mock.js").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );

    // Rooftop Stories sample integrity.
    let sample = repo_root().join("pages/sample");
    let request: Value =
        serde_json::from_str(&fs::read_to_string(sample.join("source/request.json")).unwrap())
            .unwrap();
    let plan: Value =
        serde_json::from_str(&fs::read_to_string(sample.join("plan/storyboard.json")).unwrap())
            .unwrap();
    let cast: Value = serde_json::from_str(
        &fs::read_to_string(sample.join("plan/character-bible.json")).unwrap(),
    )
    .unwrap();
    assert_eq!("Rooftop Stories", request["title"]);
    assert_eq!(
        request["page_count"].as_u64().unwrap() as usize,
        plan["pages"].as_array().unwrap().len()
    );
    let mut subjects = HashSet::new();
    for page in plan["pages"].as_array().unwrap() {
        for panel in page["panels"].as_array().unwrap() {
            subjects.insert(panel["id"].as_str().unwrap().to_string());
        }
    }
    for ch in cast["characters"].as_array().unwrap() {
        subjects.insert(ch["id"].as_str().unwrap().to_string());
    }
    let art_keys: HashSet<String> = request["art"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(subjects, art_keys);
    let img_dir = web_dir().join("assets/img").canonicalize().unwrap();
    for rel in request["art"].as_object().unwrap().values() {
        let art = sample
            .join("source")
            .join(Path::new(rel.as_str().unwrap()))
            .canonicalize()
            .unwrap();
        assert!(art.starts_with(&img_dir));
        assert!(art.is_file());
    }
}

#[tokio::test]
async fn rooftop_stories_pages_record_and_build_end_to_end() {
    let temp = TempDir::new().unwrap();
    let rec_dir = temp.path().join("recording");
    let site_dir = temp.path().join("_site");
    let (steps, files) =
        pages_record::record_pages_session(&repo_root().join("pages/sample"), &rec_dir)
            .await
            .unwrap();
    assert_eq!(18, steps, "expected 18 Rooftop Stories recorded steps");
    assert!(
        files >= 14,
        "expected at least 14 recorded asset files, got {files}"
    );
    pages_build::build_pages(
        &rec_dir,
        &site_dir,
        "/comicsol-studio/",
        Some(&web_dir()),
        Some(&repo_root().join("pages/demo")),
    )
    .unwrap();
    assert!(site_dir.join("demo/recording.json").is_file());
}

#[test]
fn pages_recorder_caches_encoded_assets_by_input_digest() {
    let temp = TempDir::new().unwrap();
    let files_dir = temp.path().join("files");
    fs::create_dir_all(&files_dir).unwrap();
    let mut cache = pages_record::RecordedFileCache::new(files_dir.clone());

    let mut encodes = 0usize;
    let img_a = b"png-bytes-version-1";
    let img_b = b"png-bytes-version-2";

    let first = cache
        .store_with_encoder("image/png", img_a, |raw| {
            encodes += 1;
            Ok(format!("webp:{:?}", raw).into_bytes())
        })
        .unwrap();
    // Second revision with identical PNG bytes must reuse the cached WebP without re-encoding.
    let second = cache
        .store_with_encoder("image/png", img_a, |raw| {
            encodes += 1;
            Ok(format!("webp:{:?}", raw).into_bytes())
        })
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(1, encodes, "identical input PNG must encode only once");

    // Different PNG bytes at the same logical path must encode and write a new file.
    let updated = cache
        .store_with_encoder("image/png", img_b, |raw| {
            encodes += 1;
            Ok(format!("webp:{:?}", raw).into_bytes())
        })
        .unwrap();
    assert_ne!(first, updated);
    assert_eq!(2, encodes);
    assert!(temp.path().join(&first).is_file());
    assert!(temp.path().join(&updated).is_file());
}

#[test]
fn playwright_runner_resolves_paths_with_spaces_and_platform_suffix() {
    let node = matches!(
        Command::new("node").arg("--version").output(),
        Ok(o) if o.status.success()
    );
    if !node {
        return;
    }

    let temp = TempDir::new().unwrap();
    let spaced_repo = temp.path().join("checkout with spaces");
    let script_dst = spaced_repo.join("tests/e2e/browser_e2e.mjs");
    fs::create_dir_all(script_dst.parent().unwrap()).unwrap();
    fs::copy(repo_root().join("tests/e2e/browser_e2e.mjs"), &script_dst).unwrap();

    let out = Command::new("node")
        .arg(&script_dst)
        .arg("--check-paths")
        .env_remove("STUDIO_BIN")
        .env_remove("COMIC_SOL_BIN")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "browser_e2e --check-paths failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let resolved_repo = PathBuf::from(parsed["repo"].as_str().unwrap());
    assert_eq!(
        spaced_repo.canonicalize().unwrap(),
        resolved_repo.canonicalize().unwrap()
    );
    let studio_bin = parsed["studioBin"].as_str().unwrap();
    if cfg!(windows) {
        assert!(studio_bin.ends_with("comicsol-studio.exe"));
    } else {
        assert!(studio_bin.ends_with("comicsol-studio"));
    }
    let engine_bin = parsed["comicSolBin"].as_str().unwrap();
    assert!(
        !engine_bin.contains("/home/ubuntu/comicsol-native"),
        "engine fallback must not hardcode a developer home path: {engine_bin}"
    );
}
