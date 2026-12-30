//! Build the public landing only (`comicsol-studio build-landing`).
//! Replaces `deploy/build_landing.py` with zero Python dependency.

use std::fs;
use std::path::Path;

use walkdir::WalkDir;

use crate::config::default_web_dir;

pub fn build_landing(
    output: &Path,
    studio_origin: &str,
    web_dir: Option<&Path>,
) -> Result<(), String> {
    if !studio_origin.starts_with("https://") || studio_origin.matches('/').count() != 2 {
        return Err("Studio origin must be an HTTPS origin without a path".to_string());
    }
    let web = web_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_web_dir);
    if output.exists() {
        fs::remove_dir_all(output).map_err(|e| format!("failed to clear output directory: {e}"))?;
    }
    fs::create_dir_all(output).map_err(|e| format!("failed to create output directory: {e}"))?;

    copy_dir_recursive(&web.join("assets"), &output.join("assets"))?;

    let mut source = fs::read_to_string(web.join("index.html"))
        .map_err(|e| format!("failed to read index.html: {e}"))?;
    source = source.replace(
        "href=\"/studio/\"",
        &format!("href=\"{studio_origin}/studio/\""),
    );
    source = source.replace(
        "All of it runs on your own machine.",
        "Create your comic in Studio.",
    );
    fs::write(output.join("index.html"), source)
        .map_err(|e| format!("failed to write index.html: {e}"))?;

    let headers = concat!(
        "/*\n",
        "  X-Content-Type-Options: nosniff\n",
        "  Referrer-Policy: strict-origin-when-cross-origin\n",
        "  X-Frame-Options: DENY\n",
        "  Permissions-Policy: camera=(), microphone=(), geolocation=()\n",
    );
    fs::write(output.join("_headers"), headers)
        .map_err(|e| format!("failed to write _headers: {e}"))?;
    Ok(())
}

pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("failed to create {}: {e}", dst.display()))?;
    for entry in WalkDir::new(src) {
        let entry = entry.map_err(|e| format!("walk error: {e}"))?;
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| format!("strip prefix error: {e}"))?;
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)
                .map_err(|e| format!("failed to create {}: {e}", target.display()))?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
            }
            fs::copy(entry.path(), &target)
                .map_err(|e| format!("failed to copy {}: {e}", entry.path().display()))?;
        }
    }
    Ok(())
}
