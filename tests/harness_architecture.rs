//! Architectural Fitness & File-Size Ratchet Tests ("Harness Engineering").
//!
//! Moves mechanical engineering invariants out of `AGENTS.md` prose into deterministic `cargo test`
//! checks so context pressure can never silently regress them:
//! 1. **Layer 3-4 Boundary**: Workspace crates must never embed external LLM HTTP clients
//!    (`reqwest`, `ureq`, `surf`, `isahc`), and `workbench-proto` must stay pure (no `tokio`/`axum`).
//! 2. **Single-Source Frontend ACP Profiles**: No duplicated hardcoded `['agy', 'claude', ...]`
//!    arrays outside `crates/anix-web/web/src/lib/acpProfiles.ts`.
//! 3. **No Catastrophic Full-Clear Eviction in Relay E2E**: Prevents regressing back to
//!    `MAX_CACHED_SESSIONS -> .clear()` cluster-wide eviction storms.
//! 4. **File-Size Ratchets**: Monolith files have explicit high-water ceilings that may only be
//!    lowered as modules are split and slimmed.

use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn walk_files(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if let Some(name) = p.file_name().and_then(|s| s.to_str())
            && matches!(name, "target" | "node_modules" | "dist" | ".git")
        {
            continue;
        }
        if p.is_dir() {
            walk_files(&p, exts, out);
        } else if p
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| exts.contains(&e))
        {
            out.push(p);
        }
    }
}

#[test]
fn layer3_4_forbids_embedded_llm_http_clients_and_keeps_proto_pure() {
    let root = repo_root();
    let mut manifests = vec![root.join("Cargo.toml")];
    if let Ok(rd) = fs::read_dir(root.join("crates")) {
        for e in rd.flatten() {
            let m = e.path().join("Cargo.toml");
            if m.is_file() {
                manifests.push(m);
            }
        }
    }

    const FORBIDDEN_HTTP_CLIENTS: &[&str] = &["reqwest", "ureq", "isahc", "surf", "time"];
    for manifest in &manifests {
        let raw = fs::read_to_string(manifest).expect("read Cargo.toml");
        for dep in FORBIDDEN_HTTP_CLIENTS {
            for line in raw.lines() {
                let t = line.trim();
                if t.starts_with('#') {
                    continue;
                }
                assert!(
                    !t.starts_with(&format!("{dep} =")) && !t.starts_with(&format!("{dep}.")),
                    "Workspace dependency guardrail violation: `{}` must not depend on `{dep}` \
                     (LLM HTTP belongs in Layer 1 `anix`; RFC 3339 time lives in `workbench_proto::time`)",
                    manifest.display()
                );
            }
        }
    }

    let proto_manifest = fs::read_to_string(root.join("crates/workbench-proto/Cargo.toml"))
        .expect("read workbench-proto/Cargo.toml");
    for forbidden in ["tokio", "axum", "hyper", "anix-hive", "anix-acp"] {
        for line in proto_manifest.lines() {
            let t = line.trim();
            if t.starts_with('#') {
                continue;
            }
            assert!(
                !t.starts_with(&format!("{forbidden} =")),
                "workbench-proto must remain pure wire/protocol DTOs without `{forbidden}`"
            );
        }
    }
}

#[test]
fn webui_has_single_source_for_acp_profile_lists() {
    let web_src = repo_root().join("crates/anix-web/web/src");
    let mut files = Vec::new();
    walk_files(&web_src, &["ts", "tsx"], &mut files);
    assert!(!files.is_empty(), "expected WebUI source files");

    for file in files {
        let rel = file.strip_prefix(&web_src).unwrap().to_string_lossy();
        if rel == "lib/acpProfiles.ts" {
            continue;
        }
        let body = fs::read_to_string(&file).expect("read ts/tsx file");
        assert!(
            !body.contains("['agy', 'claude', 'codex'")
                && !body.contains("[\"agy\", \"claude\", \"codex\""),
            "Duplicated hardcoded ACP profile list in `web/src/{rel}` — import from `lib/acpProfiles.ts` instead"
        );
    }
}

#[test]
fn relay_e2e_never_clears_entire_session_table_on_capacity() {
    let path = repo_root().join("crates/hive-auth/src/relay_e2e.rs");
    let body = fs::read_to_string(&path).expect("read relay_e2e.rs");
    assert!(
        !body.contains("guard.clear()"),
        "relay_e2e.rs must use bounded LRU / per-peer eviction instead of catastrophic guard.clear()"
    );
}

#[test]
fn single_source_for_local_ipc_shell_quote_and_title_cleanup() {
    let root = repo_root();
    let mut rust_files = Vec::new();
    walk_files(&root.join("src"), &["rs"], &mut rust_files);
    walk_files(&root.join("crates"), &["rs"], &mut rust_files);

    for file in rust_files {
        let rel = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let body = fs::read_to_string(&file).expect("read rs file");

        if rel != "crates/workbench-proto/src/local_ipc.rs"
            && rel != "crates/hive-auth/src/transport.rs"
        {
            assert!(
                !body.contains("fn decode_chunked_body(")
                    && !body.contains("fn decode_chunked_body<")
                    && !body.contains("fn decode_http_chunked("),
                "Duplicated HTTP chunked decoder in `{rel}` — use `workbench_proto::decode_chunked_body` / `local_http_ipc_json`"
            );
        }
        if rel != "crates/workbench-proto/src/local_ipc.rs" {
            assert!(
                !body.contains("fn read_loopback_descriptor("),
                "Duplicated loopback descriptor parser in `{rel}` — use `workbench_proto::read_loopback_descriptor`"
            );
        }
        if rel != "crates/workbench-proto/src/paths.rs" {
            assert!(
                !body.contains("fn shell_quote(") && !body.contains("fn shell_quote_arg("),
                "Duplicated shell_quote helper in `{rel}` — use `workbench_proto::shell_quote`"
            );
        }
        if rel != "crates/workbench-proto/src/time.rs" {
            assert!(
                !body.contains("fn days_from_civil(") && !body.contains("fn civil_from_days("),
                "Duplicated civil calendar arithmetic in `{rel}` — use `workbench_proto::time`"
            );
        }
        // Guardrail: never byte-slice `&s[..n].eq_ignore_ascii_case(...)` directly (panics when
        // UTF-8 multibyte text such as CJK straddles byte index `n`); use `s.get(..n)`.
        for (idx, line) in body.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if let Some(pos) = trimmed.find("].eq_ignore_ascii_case(") {
                assert!(
                    !trimmed[..pos].contains("[.."),
                    "Unsafe UTF-8 byte slice before `eq_ignore_ascii_case` in `{rel}:{}` — use `.get(..n).is_some_and(|h| h.eq_ignore_ascii_case(...))`",
                    idx + 1
                );
            }
        }
        if rel == "crates/workbench-host/src/engine.rs" {
            assert!(
                !body.contains("self.inner.lock().unwrap()"),
                "engine.rs must acquire `self.inner` via poison-resilient `self.lock_inner()` so a single request panic cannot permanently wedge the daemon into HTTP 500s"
            );
        }
    }

    let web_src = root.join("crates/anix-web/web/src");
    let mut ts_files = Vec::new();
    walk_files(&web_src, &["ts", "tsx"], &mut ts_files);
    for file in ts_files {
        let rel = file
            .strip_prefix(&web_src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let body = fs::read_to_string(&file).expect("read ts/tsx file");
        if rel != "lib/format.ts" {
            assert!(
                !body.contains(".replace(/^\\[acp:[^\\]]+\\]"),
                "Duplicated ACP title prefix regex in `web/src/{rel}` — import `cleanSessionTitle` from `lib/format.ts`"
            );
            assert!(
                !body.contains("function fmtBytes(")
                    && !body.contains("function formatBytes(")
                    && !body.contains("function fmtByteSize(")
                    && !body.contains("function fmtSize("),
                "Duplicated byte-size formatter in `web/src/{rel}` — import `fmtBytes` from `lib/format.ts`"
            );
        }
        if rel != "lib/clipboard.ts" {
            assert!(
                !body.contains("navigator.clipboard.writeText"),
                "Raw `navigator.clipboard.writeText` in `web/src/{rel}` crashes on non-HTTPS LAN — import `copyTextToClipboard` from `lib/clipboard.ts`"
            );
        }
    }
}

#[test]
fn monolith_file_size_ratchet_prevents_silent_rebloat() {
    let root = repo_root();
    // High-water marks (lines). Lower these ceilings as modules are split/slimmed — never raise
    // without an explicit architectural reason.
    let ceilings: &[(&str, usize)] = &[
        ("crates/anix-web/src/server/mod.rs", 800),
        ("crates/anix-web/src/server/auth.rs", 350),
        ("crates/anix-web/src/server/sessions.rs", 1_720),
        ("crates/anix-web/src/server/config.rs", 1_420),
        ("crates/anix-web/src/server/hive.rs", 1_250),
        ("crates/anix-web/src/server/fleet_api.rs", 1_000),
        ("crates/anix-web/src/server/node_proxy.rs", 850),
        ("crates/anix-web/src/server/files_ws.rs", 750),
        ("crates/anix-web/src/server/light_node.rs", 600),
        ("crates/anix-web/src/lib.rs", 2_300),
        ("crates/anix-hive/src/cli.rs", 3_060),
        ("crates/anix-hive/src/mesh_http.rs", 2_630),
        ("crates/workbench-host/src/engine.rs", 5_360),
        (
            "crates/anix-web/web/src/components/SettingsModal.tsx",
            2_910,
        ),
        ("crates/anix-web/web/src/components/Composer.tsx", 2_150),
        ("crates/anix-acp/src/supervisor.rs", 720),
        ("crates/anix-acp/src/mcp.rs", 1_000),
        ("crates/anix-web/src/service.rs", 2_100),
        ("crates/workbench-core/src/pricing.rs", 580),
        ("src/statusbar.rs", 930),
        ("src/update.rs", 820),
    ];

    for (rel, max_lines) in ceilings {
        let path = root.join(rel);
        if !path.is_file() {
            // File was split into a submodule directory or removed — ratchet satisfied!
            continue;
        }
        let lines = fs::read_to_string(&path)
            .expect("read ratcheted file")
            .lines()
            .count();
        assert!(
            lines <= *max_lines,
            "File-size ratchet exceeded for `{rel}`: {lines} lines > ceiling {max_lines}. \
             Extract cohesive submodules instead of growing the monolith."
        );
    }
}
