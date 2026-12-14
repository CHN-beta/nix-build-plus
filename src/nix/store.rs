//! Local Nix store validity queries (SQLite fast-path with CLI fallback).

use std::collections::HashSet;

use anyhow::Context as _;

const NIX_DB_PATH: &str = "/nix/var/nix/db/db.sqlite";

/// Checks which store paths are currently valid in the local Nix store.
///
/// Opens `/nix/var/nix/db/db.sqlite` read-only for O(1) batch lookups; falls back to
/// `nix-store --check-validity` if the SQLite database cannot be queried.
pub(crate) fn query_valid_paths(paths: &[String]) -> anyhow::Result<HashSet<String>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    match query_valid_paths_sqlite(paths) {
        Ok(valid) => Ok(valid),
        Err(_) => query_valid_paths_cli(paths),
    }
}

/// Queries `ValidPaths` in Nix's SQLite database using a read-only connection.
fn query_valid_paths_sqlite(paths: &[String]) -> anyhow::Result<HashSet<String>> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = rusqlite::Connection::open_with_flags(NIX_DB_PATH, flags)
        .context("failed to open Nix SQLite database read-only")?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;

    let mut stmt = conn.prepare("SELECT 1 FROM ValidPaths WHERE path = ?1 LIMIT 1")?;
    let mut valid = HashSet::with_capacity(paths.len());
    for path in paths {
        let exists = stmt.exists([path.as_str()])?;
        if exists {
            valid.insert(path.clone());
        }
    }
    Ok(valid)
}

/// Fallback validity check using `nix-store --check-validity` for each path.
fn query_valid_paths_cli(paths: &[String]) -> anyhow::Result<HashSet<String>> {
    let mut valid = HashSet::new();
    for path in paths {
        let status = std::process::Command::new("nix-store")
            .args(["--check-validity", path])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .with_context(|| format!("failed to invoke nix-store --check-validity for {path}"))?;
        if status.success() {
            valid.insert(path.clone());
        }
    }
    Ok(valid)
}

/// Reads configured Nix substituter URLs via `nix config show substituters`.
pub(crate) async fn detect_substituters() -> anyhow::Result<Vec<String>> {
    let output = tokio::process::Command::new("nix")
        .args(["config", "show", "substituters"])
        .output()
        .await
        .context("failed to execute `nix config show substituters`")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("`nix config show substituters` failed: {}", stderr.trim());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let urls = stdout
        .split_whitespace()
        .map(|u| u.trim_end_matches('/').to_owned())
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .collect();
    Ok(urls)
}
