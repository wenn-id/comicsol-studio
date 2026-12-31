//! Assemble the GitHub Pages preview of Comic Sol Studio (`comicsol-studio pages-build`).
//! Replaces `pages/build.py` with identical rebasing, injection, and path-leak checks.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use walkdir::WalkDir;

use crate::config::default_web_dir;
use crate::tooling::landing::copy_dir_recursive;

const ROUTE_SUFFIXES: &[&str] = &["`/${stage}", "\"/plan"];

pub fn rebase_rules(base: &str) -> Vec<(String, String)> {
    let escaped = base.replace('/', "\\/");
    vec![
        ("\"/assets/".to_string(), format!("\"{base}assets/")),
        ("\"/studio".to_string(), format!("\"{base}studio")),
        ("\"/login\"".to_string(), format!("\"{base}login\"")),
        ("\"/logout\"".to_string(), format!("\"{base}logout\"")),
        ("`/studio/".to_string(), format!("`{base}studio/")),
        (
            "/^\\/studio\\/p\\/".to_string(),
            format!("/^{escaped}studio\\/p\\/"),
        ),
        ("href: \"/\"".to_string(), format!("href: \"{base}\"")),
        (
            "location.href = \"/\"".to_string(),
            format!("location.href = \"{base}\""),
        ),
        ("href=\"/\"".to_string(), format!("href=\"{base}\"")),
    ]
}

/// Quoted root-absolute paths that would escape the Pages project path.
pub fn leftover_root_paths(text: &str, base: &str) -> Vec<String> {
    let re = Regex::new(r#"(["'`])/([^"'`\s]*)"#).expect("valid regex");
    let mut found = Vec::new();
    for cap in re.captures_iter(text) {
        let full = cap.get(0).map(|m| m.as_str()).unwrap_or("");
        let quote = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let rest = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        // Match Python's negative lookahead: (?!api/|/|\1)
        if rest.starts_with("api/") || rest.starts_with('/') || rest.is_empty() {
            // Note: empty rest means `"/"` which starts with quote `\1` in Python regex!
            continue;
        }
        if rest.starts_with(quote) {
            continue;
        }
        let path_with_slash = format!("/{rest}");
        if path_with_slash.starts_with(base) {
            continue;
        }
        if ROUTE_SUFFIXES.contains(&full) {
            continue;
        }
        found.push(full.to_string());
    }
    found
}

pub fn build_pages(
    recording: &Path,
    out: &Path,
    base: &str,
    web_dir: Option<&Path>,
    demo_dir: Option<&Path>,
) -> Result<(), String> {
    if !base.starts_with('/') || !base.ends_with('/') {
        return Err("--base must start and end with '/'".to_string());
    }
    if !recording.join("recording.json").is_file() {
        return Err(format!(
            "{} has no recording.json; run comicsol-studio pages-record first",
            recording.display()
        ));
    }

    let web = web_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_web_dir);
    let demo = demo_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("pages/demo"));

    if out.exists() {
        fs::remove_dir_all(out).map_err(|e| format!("failed to remove output dir: {e}"))?;
    }
    copy_dir_recursive(&web.join("assets"), &out.join("assets"))?;
    fs::copy(web.join("index.html"), out.join("index.html"))
        .map_err(|e| format!("failed to copy index.html: {e}"))?;
    fs::create_dir_all(out.join("studio"))
        .map_err(|e| format!("failed to create studio dir: {e}"))?;
    fs::copy(
        web.join("studio.html"),
        out.join("studio").join("index.html"),
    )
    .map_err(|e| format!("failed to copy studio.html: {e}"))?;
    copy_dir_recursive(recording, &out.join("demo"))?;
    for name in ["mock.js", "demo.css"] {
        fs::copy(demo.join(name), out.join("demo").join(name))
            .map_err(|e| format!("failed to copy {name}: {e}"))?;
    }

    let rules = rebase_rules(base);
    let injection = format!(
        "  <link rel=\"stylesheet\" href=\"{base}demo/demo.css\">\n  <script src=\"{base}demo/mock.js\"></script>\n"
    );

    let mut sources = vec![
        out.join("index.html"),
        out.join("studio").join("index.html"),
    ];
    let mut js_files: Vec<PathBuf> = WalkDir::new(out.join("assets").join("js"))
        .into_iter()
        .filter_map(Result::ok)
        .map(|e| e.into_path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("js"))
        .collect();
    js_files.sort();
    sources.extend(js_files);

    let mut problems = Vec::new();
    for path in sources {
        let mut text = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        for (old, new) in &rules {
            text = text.replace(old, new);
        }
        if path.extension().and_then(|s| s.to_str()) == Some("html") {
            let count = text.matches("</head>").count();
            if count != 1 {
                return Err(format!(
                    "{} no longer has exactly one </head>",
                    path.display()
                ));
            }
            text = text.replacen("</head>", &format!("{injection}</head>"), 1);
        }
        fs::write(&path, &text).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        let rel = path.strip_prefix(out).unwrap_or(&path);
        for leaked in leftover_root_paths(&text, base) {
            problems.push(format!("{}: {leaked}", rel.display()));
        }
    }

    if !problems.is_empty() {
        return Err(format!(
            "Root-absolute paths left after rebasing:\n{}",
            problems.join("\n")
        ));
    }

    fs::copy(out.join("studio").join("index.html"), out.join("404.html"))
        .map_err(|e| format!("failed to copy 404.html: {e}"))?;
    fs::write(out.join(".nojekyll"), "").map_err(|e| format!("failed to write .nojekyll: {e}"))?;
    Ok(())
}
