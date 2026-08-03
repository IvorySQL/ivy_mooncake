use std::path::PathBuf;
use std::process::Command;

/// Probe the target PostgreSQL/IvorySQL server headers for struct fields that
/// only exist in some IvorySQL releases, and expose them as cfg flags so
/// table.rs can initialize TableAmRoutine exhaustively on every variant.
///
/// bindgen generates the bindings from whatever headers the build machine has,
/// so an exhaustive struct literal that compiles against one IvorySQL release
/// fails with E0063 (missing field) against another. The probe keeps the
/// literal in sync with the actual struct definition.
fn main() {
    println!("cargo:rustc-check-cfg=cfg(pg_has_tuple_lock_ext)");

    let Some(tableam) = find_tableam_header() else {
        // No pg_config found (e.g. plain `cargo check` without pgrx): leave
        // all probe cfgs unset and let the default shape apply.
        return;
    };
    println!("cargo:rerun-if-changed={}", tableam.display());

    let Ok(contents) = std::fs::read_to_string(&tableam) else {
        return;
    };
    if contents.contains("tuple_lock_ext") {
        println!("cargo:rustc-cfg=pg_has_tuple_lock_ext");
    }
}

fn find_tableam_header() -> Option<PathBuf> {
    // Same resolution order as the build itself: the Makefile exports
    // PG_CONFIG; cargo-pgrx exposes the selected one as PGRX_PG_CONFIG_PATH;
    // fall back to whatever is on PATH.
    let candidates = [
        std::env::var("PG_CONFIG").ok(),
        std::env::var("PGRX_PG_CONFIG_PATH").ok(),
        Some("pg_config".to_string()),
    ];
    for pg_config in candidates.into_iter().flatten() {
        println!("cargo:rerun-if-env-changed=PG_CONFIG");
        println!("cargo:rerun-if-env-changed=PGRX_PG_CONFIG_PATH");
        let Ok(out) = Command::new(&pg_config)
            .arg("--includedir-server")
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let path = PathBuf::from(dir).join("access/tableam.h");
        if path.exists() {
            return Some(path);
        }
    }
    None
}
