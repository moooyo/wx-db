use std::{
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use flate2::{write::GzEncoder, Compression};
use sha2::{Digest, Sha256};

const PRECOMPRESS_MIN_BYTES: usize = 512;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dist_dir = manifest_dir.join("../../web/dist");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let pre_dir = out_dir.join("web_assets_pre");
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
        "#[derive(Copy, Clone)]\npub struct EmbeddedAsset {{\n    pub mime: &'static str,\n    pub etag: &'static str,\n    pub zst: Option<&'static [u8]>,\n    pub gz: Option<&'static [u8]>,\n    pub raw: Option<&'static [u8]>,\n}}\n"
    )
    .unwrap();
    writeln!(
        out,
        "pub fn get_embedded_asset(path: &str) -> Option<EmbeddedAsset> {{"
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
        let prepared = prepare_asset(abs_path, mime, &pre_dir, idx);
        let zst_expr = opt_include_bytes(prepared.zst.as_deref());
        let gz_expr = opt_include_bytes(prepared.gz.as_deref());
        let raw_expr = opt_include_bytes(prepared.raw.as_deref());
        let etag = prepared.etag;
        writeln!(
            out,
            "        {web_path:?} => Some(EmbeddedAsset {{ mime: {mime:?}, etag: {etag:?}, zst: {zst_expr}, gz: {gz_expr}, raw: {raw_expr} }}),"
        )
        .unwrap();
    }

    if !has_index {
        let fallback = "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>wx-db Archive</title></head><body><h1>wx-db Archive</h1><p>Frontend bundle not built. Run <code>npm --prefix web run build</code> and rebuild.</p></body></html>";
        let etag = compute_etag(fallback.as_bytes());
        writeln!(
            out,
            "        \"/index.html\" => Some(EmbeddedAsset {{ mime: \"text/html; charset=utf-8\", etag: {etag:?}, zst: None, gz: None, raw: Some({fallback:?}.as_bytes()) }}),"
        )
        .unwrap();
    }

    writeln!(out, "        _ => None,").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out, "}}").unwrap();
}

struct PreparedAsset {
    etag: String,
    zst: Option<PathBuf>,
    gz: Option<PathBuf>,
    raw: Option<PathBuf>,
}

fn compute_etag(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let hex_digest = hex::encode(digest);
    format!("\"{}\"", &hex_digest[..16])
}

fn opt_include_bytes(path: Option<&Path>) -> String {
    match path {
        Some(p) => {
            let s = p.to_str().expect("utf-8 asset path");
            format!("Some(include_bytes!({s:?}))")
        }
        None => "None".to_string(),
    }
}

fn prepare_asset(abs_path: &Path, mime: &str, pre_dir: &Path, idx: usize) -> PreparedAsset {
    let Ok(raw_bytes) = fs::read(abs_path) else {
        return PreparedAsset {
            etag: compute_etag(&[]),
            zst: None,
            gz: None,
            raw: Some(abs_path.to_path_buf()),
        };
    };
    let etag = compute_etag(&raw_bytes);
    let compressible = mime.starts_with("text/")
        || mime.starts_with("application/javascript")
        || mime.starts_with("application/json")
        || mime.starts_with("image/svg+xml");
    if !compressible || raw_bytes.len() < PRECOMPRESS_MIN_BYTES {
        return PreparedAsset {
            etag,
            zst: None,
            gz: None,
            raw: Some(abs_path.to_path_buf()),
        };
    }

    let zst = zstd::bulk::compress(&raw_bytes, 11)
        .ok()
        .filter(|compressed| compressed.len() < raw_bytes.len())
        .and_then(|compressed| {
            let zst_path = pre_dir.join(format!("asset-{idx}.zst"));
            fs::write(&zst_path, &compressed).ok().map(|()| zst_path)
        });

    let gz = compress_gzip_best(&raw_bytes)
        .filter(|compressed| compressed.len() < raw_bytes.len())
        .and_then(|compressed| {
            let gz_path = pre_dir.join(format!("asset-{idx}.gz"));
            fs::write(&gz_path, &compressed).ok().map(|()| gz_path)
        });

    // Omit raw copy when zstd is embedded so binary size does not bloat; identity clients lazily
    // decode from the embedded zstd payload once.
    let raw = if zst.is_some() {
        None
    } else {
        Some(abs_path.to_path_buf())
    };

    PreparedAsset { etag, zst, gz, raw }
}

fn compress_gzip_best(raw: &[u8]) -> Option<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(raw).ok()?;
    enc.finish().ok()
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
