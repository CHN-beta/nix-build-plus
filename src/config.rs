//! Configuration loading, YAML schema, CLI overrides, and resource validation.

use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use serde::Deserialize;

/// Command-line interface for `nix-build-plus`.
#[derive(Debug, Parser)]
#[command(
    name = "nix-build-plus",
    version,
    about = "Enhanced Nix derivation builder TUI with cgroup v2 limits and dynamic targets"
)]
pub struct CliArgs {
    /// Path to YAML configuration file.
    #[arg(short = 'c', long = "config")]
    pub config: Option<PathBuf>,

    /// Initial derivation paths to build (supports `/nix/store/...drv` or `...drv!out,dev`).
    #[arg(value_name = "DRV")]
    pub drvs: Vec<String>,

    /// Override global total CPU core budget.
    #[arg(long = "total-cores")]
    pub total_cores: Option<usize>,

    /// Override core limit for `big-parallel` derivations.
    #[arg(long = "big-parallel-cores")]
    pub big_parallel_cores: Option<usize>,

    /// Override core limit for normal (non-`big-parallel`) derivations.
    #[arg(long = "default-cores")]
    pub default_cores: Option<usize>,

    /// Override maximum concurrent jobs for `big-parallel` derivations.
    #[arg(long = "big-parallel-max-jobs")]
    pub big_parallel_max_jobs: Option<usize>,

    /// Override maximum concurrent jobs for normal derivations.
    #[arg(long = "default-max-jobs")]
    pub default_max_jobs: Option<usize>,

    /// Override maximum concurrent substituter downloads.
    #[arg(long = "max-downloads")]
    pub max_downloads: Option<usize>,

    /// Override cgroup v2 root mount path.
    #[arg(long = "cgroup-root")]
    pub cgroup_root: Option<PathBuf>,
}

/// Which build profile a derivation is routed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileKind {
    /// Derivation declares `big-parallel` in `requiredSystemFeatures`.
    BigParallel,
    /// Standard derivation without `big-parallel`.
    Default,
}

impl ProfileKind {
    /// Returns a compact display label for UI and logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::BigParallel => "big-parallel",
            Self::Default => "default",
        }
    }
}

/// Resolved execution settings for a single build profile.
#[derive(Debug, Clone)]
pub struct BuildProfile {
    /// CPU cores granted to each build (`--cores` and cgroup `cpu.max`).
    pub cores: usize,
    /// Optional cap on simultaneous builds using this profile.
    pub max_jobs: Option<usize>,
    /// Optional cgroup `memory.max` limit in bytes.
    pub memory_max_bytes: Option<u64>,
}

/// Fully resolved runtime configuration after merging defaults, YAML, and CLI overrides.
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// Global CPU core budget shared across all running local builds.
    pub total_cores: usize,
    /// Maximum concurrent substituter downloads.
    pub max_downloads: usize,
    /// Maximum concurrent narinfo HTTP probes.
    pub max_probes: usize,
    /// Optional explicit substituter URLs; when `None`, queried from `nix config show substituters`.
    pub substituters: Option<Vec<String>>,
    /// Base cgroup v2 mount point.
    pub cgroup_root: PathBuf,
    /// Profile for derivations with `big-parallel`.
    pub big_parallel: BuildProfile,
    /// Profile for derivations without `big-parallel`.
    pub default_profile: BuildProfile,
}

impl AppConfig {
    /// Returns the resolved profile matching `kind`.
    pub fn profile(&self, kind: ProfileKind) -> &BuildProfile {
        match kind {
            ProfileKind::BigParallel => &self.big_parallel,
            ProfileKind::Default => &self.default_profile,
        }
    }

    /// Returns effective cores allocated to a job of `kind`, clamped to `total_cores`
    /// so a single job can never deadlock the global budget pool.
    pub fn effective_cores(&self, kind: ProfileKind) -> usize {
        self.profile(kind).cores.min(self.total_cores).max(1)
    }
}

/// Raw YAML file representation.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfigFile {
    total_cores: Option<usize>,
    max_downloads: Option<usize>,
    max_probes: Option<usize>,
    substituters: Option<Vec<String>>,
    cgroup_root: Option<PathBuf>,
    profiles: Option<RawProfiles>,
}

/// Raw YAML `profiles` block.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfiles {
    big_parallel: Option<RawProfile>,
    default: Option<RawProfile>,
}

/// Raw YAML single profile entry.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    cores: usize,
    max_jobs: Option<usize>,
    memory_max: Option<MemoryLimitSpec>,
}

/// Memory limit value accepted in YAML as integer bytes or suffixed string (e.g., `"16G"`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MemoryLimitSpec {
    Bytes(u64),
    Text(String),
}

/// Loads configuration from optional YAML file and applies CLI overrides.
pub fn load_config(cli: &CliArgs) -> anyhow::Result<AppConfig> {
    let raw = match &cli.config {
        Some(path) => {
            let content = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read config file {}", path.display()))?;
            let parsed: RawConfigFile = serde_yaml::from_str(&content)
                .with_context(|| format!("failed to parse YAML config {}", path.display()))?;
            Some(parsed)
        }
        None => None,
    };

    let host_cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);

    let mut total_cores = raw
        .as_ref()
        .and_then(|r| r.total_cores)
        .unwrap_or(host_cpus);
    let mut max_downloads = raw.as_ref().and_then(|r| r.max_downloads).unwrap_or(8);
    let max_probes = raw.as_ref().and_then(|r| r.max_probes).unwrap_or(32);
    let substituters = raw.as_ref().and_then(|r| r.substituters.clone());
    let mut cgroup_root = raw
        .as_ref()
        .and_then(|r| r.cgroup_root.clone())
        .unwrap_or_else(|| PathBuf::from("/sys/fs/cgroup"));

    let mut big_parallel = match raw
        .as_ref()
        .and_then(|r| r.profiles.as_ref())
        .and_then(|p| p.big_parallel.as_ref())
    {
        Some(p) => resolve_raw_profile(p, "profiles.big_parallel")?,
        None => BuildProfile {
            cores: 1,
            max_jobs: None,
            memory_max_bytes: None,
        },
    };

    let mut default_profile = match raw
        .as_ref()
        .and_then(|r| r.profiles.as_ref())
        .and_then(|p| p.default.as_ref())
    {
        Some(p) => resolve_raw_profile(p, "profiles.default")?,
        None => BuildProfile {
            cores: host_cpus.min(16),
            max_jobs: None,
            memory_max_bytes: None,
        },
    };

    if let Some(v) = cli.total_cores {
        total_cores = v;
    }
    if let Some(v) = cli.big_parallel_cores {
        big_parallel.cores = v;
    }
    if let Some(v) = cli.default_cores {
        default_profile.cores = v;
    }
    if let Some(v) = cli.big_parallel_max_jobs {
        big_parallel.max_jobs = Some(v);
    }
    if let Some(v) = cli.default_max_jobs {
        default_profile.max_jobs = Some(v);
    }
    if let Some(v) = cli.max_downloads {
        max_downloads = v;
    }
    if let Some(v) = &cli.cgroup_root {
        cgroup_root = v.clone();
    }

    validate_positive("total_cores", total_cores)?;
    validate_positive("max_downloads", max_downloads)?;
    validate_positive("max_probes", max_probes)?;
    validate_positive("profiles.big_parallel.cores", big_parallel.cores)?;
    validate_positive("profiles.default.cores", default_profile.cores)?;
    if let Some(mj) = big_parallel.max_jobs {
        validate_positive("profiles.big_parallel.max_jobs", mj)?;
    }
    if let Some(mj) = default_profile.max_jobs {
        validate_positive("profiles.default.max_jobs", mj)?;
    }

    Ok(AppConfig {
        total_cores,
        max_downloads,
        max_probes,
        substituters,
        cgroup_root,
        big_parallel,
        default_profile,
    })
}

/// Converts a raw YAML profile entry into a validated `BuildProfile`.
fn resolve_raw_profile(raw: &RawProfile, field: &str) -> anyhow::Result<BuildProfile> {
    let memory_max_bytes = match &raw.memory_max {
        Some(MemoryLimitSpec::Bytes(b)) => Some(*b),
        Some(MemoryLimitSpec::Text(s)) => {
            Some(parse_memory_bytes(s).with_context(|| format!("invalid {field}.memory_max"))?)
        }
        None => None,
    };
    Ok(BuildProfile {
        cores: raw.cores,
        max_jobs: raw.max_jobs,
        memory_max_bytes,
    })
}

/// Parses human-readable byte sizes such as `"512M"`, `"16G"`, `"4GiB"`, or plain integers.
pub fn parse_memory_bytes(input: &str) -> anyhow::Result<u64> {
    let s = input.trim();
    if s.is_empty() {
        anyhow::bail!("memory limit string is empty");
    }
    let split_idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num_str, unit_raw) = s.split_at(split_idx);
    let value: u64 = num_str
        .parse()
        .with_context(|| format!("invalid numeric prefix in memory limit '{input}'"))?;
    let unit = unit_raw.trim().to_ascii_uppercase();
    let multiplier: u64 = match unit.as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KI" | "KIB" => 1024,
        "M" | "MB" | "MI" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GI" | "GIB" => 1024 * 1024 * 1024,
        "T" | "TB" | "TI" | "TIB" => 1024 * 1024 * 1024 * 1024,
        _ => anyhow::bail!("unsupported memory unit '{unit_raw}' in '{input}'"),
    };
    value
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow::anyhow!("memory limit '{input}' overflows u64"))
}

/// Ensures a configuration count is strictly positive.
fn validate_positive(name: &str, value: usize) -> anyhow::Result<()> {
    if value == 0 {
        anyhow::bail!("configuration field '{name}' must be >= 1");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_sizes() {
        assert_eq!(parse_memory_bytes("1024").unwrap(), 1024);
        assert_eq!(parse_memory_bytes("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_memory_bytes("16G").unwrap(), 16 * 1024 * 1024 * 1024);
        assert_eq!(parse_memory_bytes("4GiB").unwrap(), 4 * 1024 * 1024 * 1024);
        assert!(parse_memory_bytes("10X").is_err());
    }

    #[test]
    fn clamps_effective_cores_to_total_budget() {
        let cfg = AppConfig {
            total_cores: 8,
            max_downloads: 4,
            max_probes: 16,
            substituters: None,
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            big_parallel: BuildProfile {
                cores: 1,
                max_jobs: None,
                memory_max_bytes: None,
            },
            default_profile: BuildProfile {
                cores: 16,
                max_jobs: None,
                memory_max_bytes: None,
            },
        };
        assert_eq!(cfg.effective_cores(ProfileKind::BigParallel), 1);
        assert_eq!(cfg.effective_cores(ProfileKind::Default), 8);
    }
}
