use std::{
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist_dir = manifest_dir.join("web").join("dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dest = out_dir.join("web_assets.rs");

    println!("cargo:rerun-if-changed=web/dist");

    let mut files = Vec::new();
    if dist_dir.is_dir() {
        collect_files(&dist_dir, &dist_dir, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let mut out = File::create(&dest).expect("create web_assets.rs");
    writeln!(
        out,
        "pub fn get_embedded_asset(path: &str) -> Option<(&'static [u8], &'static str)> {{"
    )
    .unwrap();
    writeln!(out, "    match path {{").unwrap();

    let mut has_index = false;
    for (web_path, abs_path) in &files {
        println!("cargo:rerun-if-changed={}", abs_path.display());
        if web_path == "/index.html" {
            has_index = true;
        }
        let mime = guess_mime(abs_path);
        let abs_str = abs_path.to_str().expect("utf-8 asset path");
        writeln!(
            out,
            "        {web_path:?} => Some((include_bytes!({abs_str:?}), {mime:?})),"
        )
        .unwrap();
    }

    if !has_index {
        let fallback = "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>wx-db Archive</title></head><body><h1>wx-db Archive</h1><p>Frontend bundle not built. Run <code>npm --prefix web run build</code> and rebuild.</p></body></html>";
        writeln!(
            out,
            "        \"/index.html\" => Some(({fallback:?}.as_bytes(), \"text/html; charset=utf-8\")),"
        )
        .unwrap();
    }

    writeln!(out, "        _ => None,").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out, "}}").unwrap();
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
        "woff" => "font/woff",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "json" => "application/json; charset=utf-8",
        _ => "application/octet-stream",
    }
}
