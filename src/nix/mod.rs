//! Nix derivation parsing, store validity checks, and substituter probing.

pub(crate) mod aterm;
pub(crate) mod store;
pub(crate) mod substituter;

/// Parsed target specification referencing a `.drv` path and requested output names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DrvTarget {
    /// Absolute `/nix/store/...drv` path.
    pub(crate) drv_path: String,
    /// Requested output names; empty means all outputs declared by the derivation.
    pub(crate) outputs: Vec<String>,
}

impl DrvTarget {
    /// Parses a user-supplied derivation target such as `/nix/store/xxx.drv`
    /// or `/nix/store/xxx.drv!out,dev` (or `^out,dev`).
    pub(crate) fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!("empty derivation target");
        }
        let (path_part, outputs) = if let Some((p, outs)) = trimmed.split_once('!') {
            (p, parse_output_list(outs))
        } else if let Some((p, outs)) = trimmed.split_once('^') {
            (p, parse_output_list(outs))
        } else {
            (trimmed, Vec::new())
        };

        if !path_part.starts_with("/nix/store/") || !path_part.ends_with(".drv") {
            anyhow::bail!(
                "derivation target '{trimmed}' must be an absolute /nix/store/*.drv path"
            );
        }

        Ok(Self {
            drv_path: path_part.to_owned(),
            outputs,
        })
    }

    /// Returns a human-readable short package name extracted from `/nix/store/<hash>-<name>.drv`.
    pub(crate) fn short_name(&self) -> &str {
        short_store_name(&self.drv_path)
    }
}

/// Parses comma-separated output names, treating `*` as "all outputs" (empty vector).
fn parse_output_list(raw: &str) -> Vec<String> {
    if raw.trim() == "*" || raw.trim().is_empty() {
        return Vec::new();
    }
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Extracts the 32-character Nix store hash from `/nix/store/<hash>-<name>`.
pub(crate) fn store_hash(store_path: &str) -> Option<&str> {
    let rest = store_path.strip_prefix("/nix/store/")?;
    let (hash, _) = rest.split_once('-')?;
    if hash.len() == 32 { Some(hash) } else { None }
}

/// Extracts the package name portion after `/nix/store/<32-char-hash>-` (stripping trailing `.drv`).
pub(crate) fn short_store_name(store_path: &str) -> &str {
    let base = store_path.strip_prefix("/nix/store/").unwrap_or(store_path);
    let after_hash = base.split_once('-').map(|(_, name)| name).unwrap_or(base);
    after_hash.strip_suffix(".drv").unwrap_or(after_hash)
}
