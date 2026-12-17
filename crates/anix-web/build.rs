use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    paths.sort();

    for path in paths {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_posix = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel_posix, path));
            }
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
    );
    let dist_dir = manifest_dir.join("web").join("dist");
    println!("cargo:rerun-if-changed={}", dist_dir.display());

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    let blobs_dir = out_dir.join("web_assets");
    let _ = fs::remove_dir_all(&blobs_dir);
    fs::create_dir_all(&blobs_dir).expect("create OUT_DIR/web_assets");

    let mut files = Vec::new();
    if dist_dir.is_dir() {
        collect_files(&dist_dir, &dist_dir, &mut files);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut generated = String::from(
        "#[derive(Clone, Copy, Debug)]\n\
         pub(crate) struct EmbeddedAsset {\n\
             pub(crate) bytes: &'static [u8],\n\
             pub(crate) gzipped: bool,\n\
         }\n\n\
         pub(crate) fn get_embedded_asset(path: &str) -> Option<EmbeddedAsset> {\n\
             match path {\n",
    );

    for (idx, (rel_posix, full_path)) in files.iter().enumerate() {
        let raw = fs::read(full_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", full_path.display()));
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder
            .write_all(&raw)
            .expect("gzip write during web asset build");
        let compressed = encoder
            .finish()
            .expect("gzip finish during web asset build");

        let (payload, gzipped) = if compressed.len() < raw.len() {
            (compressed, true)
        } else {
            (raw, false)
        };

        let blob_name = format!("{idx}.bin");
        fs::write(blobs_dir.join(&blob_name), &payload).expect("write embedded asset blob");

        generated.push_str(&format!(
            "        {rel_posix:?} => Some(EmbeddedAsset {{ \
             bytes: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/web_assets/{blob_name}\")), \
             gzipped: {gzipped} }}),\n"
        ));
    }

    generated.push_str("        _ => None,\n    }\n}\n");
    fs::write(out_dir.join("web_assets.rs"), generated).expect("write generated web_assets.rs");
}
