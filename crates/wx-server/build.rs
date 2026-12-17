use std::{
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

const PRECOMPRESS_MIN_BYTES: usize = 512;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist_dir = manifest_dir.join("../../web/dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let pre_dir = out_dir.join("web_assets_zst");
    let _ = fs::create_dir_all(&pre_dir);
    let dest = out_dir.join("web_assets.rs");

    println!("cargo:rerun-if-changed=../../web/dist");

    let mut files = Vec::new();
    if dist_dir.is_dir() {
        collect_files(&dist_dir, &dist_dir, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let mut out = File::create(&dest).expect("create web_assets.rs");
    writeln!(
        out,
        "pub fn get_embedded_asset(path: &str) -> Option<(&'static [u8], &'static str, bool)> {{"
    )
    .unwrap();
    writeln!(out, "    match path {{").unwrap();

    let mut has_index = false;
    for (idx, (web_path, abs_path)) in files.iter().enumerate() {
        println!("cargo:rerun-if-changed={}", abs_path.display());
        // Skip legacy `.woff` fonts (modern browsers use `.woff2`).
        if abs_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("woff"))
        {
            continue;
        }
        if web_path == "/index.html" {
            has_index = true;
        }
        let mime = guess_mime(abs_path);
        let (embed_path, is_zstd) = maybe_precompress(abs_path, mime, &pre_dir, idx);
        let embed_str = embed_path.to_str().expect("utf-8 asset path");
        writeln!(
            out,
            "        {web_path:?} => Some((include_bytes!({embed_str:?}), {mime:?}, {is_zstd})),"
        )
        .unwrap();
    }

    if !has_index {
        let fallback = "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>wx-db Archive</title></head><body><h1>wx-db Archive</h1><p>Frontend bundle not built. Run <code>npm --prefix web run build</code> and rebuild.</p></body></html>";
        writeln!(
            out,
            "        \"/index.html\" => Some(({fallback:?}.as_bytes(), \"text/html; charset=utf-8\", false)),"
        )
        .unwrap();
    }

    writeln!(out, "        _ => None,").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out, "}}").unwrap();
}

fn maybe_precompress(abs_path: &Path, mime: &str, pre_dir: &Path, idx: usize) -> (PathBuf, bool) {
    let compressible = mime.starts_with("text/")
        || mime.starts_with("application/javascript")
        || mime.starts_with("application/json")
        || mime.starts_with("image/svg+xml");
    if !compressible {
        return (abs_path.to_path_buf(), false);
    }
    let Ok(raw) = fs::read(abs_path) else {
        return (abs_path.to_path_buf(), false);
    };
    if raw.len() < PRECOMPRESS_MIN_BYTES {
        return (abs_path.to_path_buf(), false);
    }
    if let Ok(compressed) = zstd::bulk::compress(&raw, 11) {
        if compressed.len() < raw.len() {
            let zst_path = pre_dir.join(format!("asset-{idx}.zst"));
            if fs::write(&zst_path, &compressed).is_ok() {
                return (zst_path, true);
            }
        }
    }
    (abs_path.to_path_buf(), false)
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files(root, &p, out);
        } else if p.is_file() {
            if let Ok(rel) = p.strip_prefix(root) {
                let web_path = format!(
                    "/{}",
                    rel.components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/")
                );
                out.push((web_path, p));
            }
        }
    }
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "woff2" => "font/woff2",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "json" => "application/json; charset=utf-8",
        _ => "application/octet-stream",
    }
}
