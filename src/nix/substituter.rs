//! Substituter `.narinfo` probing and top-down dependency closure discovery.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use anyhow::Context as _;

use crate::config::ProfileKind;
use crate::nix::DrvTarget;
use crate::nix::aterm::Derivation;

/// Metadata parsed from a substituter `.narinfo` response.
#[derive(Debug, Clone)]
pub(crate) struct NarInfo {
    /// Compressed download size in bytes (if reported).
    pub(crate) file_size: Option<u64>,
    /// Runtime store-path references required alongside this output.
    pub(crate) references: Vec<String>,
    /// Substituter base URL that served this narinfo.
    pub(crate) substituter: String,
}

/// Classification of a single derivation node discovered during top-down probing.
#[derive(Debug, Clone)]
pub(crate) enum DiscoveredKind {
    /// All requested outputs are already valid in `/nix/store`.
    AlreadyValid,
    /// All missing outputs can be fetched from substituters (with runtime closure paths).
    Substitutable {
        /// Store paths that must be downloaded (output paths + missing runtime references).
        download_paths: Vec<String>,
    },
    /// At least one required output is absent from all substituters and must be built locally.
    Buildable {
        /// Build profile selected from `requiredSystemFeatures`.
        profile: ProfileKind,
        /// Direct `inputDrvs` that must complete before this derivation can build.
        input_drvs: Vec<String>,
    },
}

/// A discovered derivation entry ready to be merged into the build DAG.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveredDrv {
    /// How this derivation will be satisfied.
    pub(crate) kind: DiscoveredKind,
}

/// Complete discovery result for one added root target.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveryResult {
    /// Root target that was probed.
    pub(crate) target: DrvTarget,
    /// Every derivation visited during top-down discovery.
    pub(crate) drvs: HashMap<String, DiscoveredDrv>,
    /// All unique store paths requiring substitution (including runtime `References`
    /// of substitutable outputs).
    pub(crate) download_paths: HashMap<String, DownloadSpec>,
}

/// Download metadata for a single store path to be fetched from substituters.
#[derive(Debug, Clone)]
pub(crate) struct DownloadSpec {
    /// Runtime references that should also be realised (for progress/graph tracking).
    pub(crate) references: Vec<String>,
    /// Compressed archive size in bytes, if known.
    pub(crate) file_size: Option<u64>,
    /// Substituter URL where the narinfo was found.
    pub(crate) substituter: String,
}
/// HTTP client wrapper for concurrent `.narinfo` probing across configured substituters.
#[derive(Clone)]
pub(crate) struct SubstituterProber {
    client: reqwest::Client,
    substituters: Arc<Vec<String>>,
    semaphore: Arc<tokio::sync::Semaphore>,
    cache: Arc<tokio::sync::RwLock<HashMap<String, Option<NarInfo>>>>,
}

impl SubstituterProber {
    /// Creates a new prober with bounded HTTP concurrency.
    pub(crate) fn new(substituters: Vec<String>, max_probes: usize) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .connect_timeout(std::time::Duration::from_secs(5))
            .pool_max_idle_per_host(max_probes)
            .build()
            .context("failed to initialize HTTP client for substituter probing")?;

        Ok(Self {
            client,
            substituters: Arc::new(substituters),
            semaphore: Arc::new(tokio::sync::Semaphore::new(max_probes)),
            cache: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
        })
    }

    /// Probes all substituters in priority order for `store_path`, caching results.
    pub(crate) async fn probe_path(&self, store_path: &str) -> Option<NarInfo> {
        if let Some(cached) = self.cache.read().await.get(store_path) {
            return cached.clone();
        }

        let Some(hash) = super::store_hash(store_path) else {
            return None;
        };

        let mut found = None;
        for base in self.substituters.iter() {
            let url = format!("{base}/{hash}.narinfo");
            let permit = match self.semaphore.acquire().await {
                Ok(p) => p,
                Err(_) => return None,
            };
            let resp = self.client.get(&url).send().await;
            drop(permit);

            if let Ok(r) = resp
                && r.status().is_success()
                && let Ok(body) = r.text().await
                && let Some(info) = parse_narinfo(&body, base)
            {
                found = Some(info);
                break;
            }
        }

        self.cache
            .write()
            .await
            .insert(store_path.to_owned(), found.clone());
        found
    }

    /// Performs top-down discovery starting from `target`.
    ///
    /// If a derivation's outputs are all present locally, its `inputDrvs` are not expanded.
    /// If all missing outputs are available from substituters, its `inputDrvs` are likewise
    /// pruned and only missing runtime `References` from `.narinfo` are queued for download.
    /// Only derivations that must be built locally have their `inputDrvs` recursively expanded.
    pub(crate) async fn discover_target(
        &self,
        target: DrvTarget,
    ) -> anyhow::Result<DiscoveryResult> {
        let mut drvs: HashMap<String, DiscoveredDrv> = HashMap::new();
        let mut download_paths: HashMap<String, DownloadSpec> = HashMap::new();
        let mut parsed_cache: HashMap<String, Derivation> = HashMap::new();

        // Queue of (drv_path, requested_outputs)
        let mut queue: VecDeque<(String, Vec<String>)> = VecDeque::new();
        let mut visited_drv_outputs: HashMap<String, HashSet<String>> = HashMap::new();
        queue.push_back((target.drv_path.clone(), target.outputs.clone()));

        while !queue.is_empty() {
            // Drain current BFS frontier so we can batch SQLite and HTTP probes concurrently.
            let mut frontier = Vec::new();
            while let Some((drv_path, wanted_outputs)) = queue.pop_front() {
                let drv = if let Some(cached) = parsed_cache.get(&drv_path) {
                    cached.clone()
                } else {
                    let parsed = super::aterm::parse_drv_file(&drv_path)?;
                    parsed_cache.insert(drv_path.clone(), parsed.clone());
                    parsed
                };

                let effective_wanted: Vec<String> = if wanted_outputs.is_empty() {
                    drv.outputs.keys().cloned().collect()
                } else {
                    wanted_outputs
                };

                let seen = visited_drv_outputs.entry(drv_path.clone()).or_default();
                let mut newly_wanted = Vec::new();
                for out in &effective_wanted {
                    if seen.insert(out.clone()) {
                        newly_wanted.push(out.clone());
                    }
                }
                if newly_wanted.is_empty() {
                    continue;
                }
                frontier.push((drv_path, drv, effective_wanted));
            }

            if frontier.is_empty() {
                break;
            }

            // Collect all output paths in this frontier and batch-check local validity.
            let mut all_out_paths = Vec::new();
            for (_, drv, wanted) in &frontier {
                all_out_paths.extend(drv.output_paths(wanted));
            }
            let valid_set = tokio::task::spawn_blocking(move || {
                super::store::query_valid_paths(&all_out_paths)
            })
            .await??;

            // Collect missing paths to probe concurrently on substituters.
            let mut missing_paths: Vec<String> = Vec::new();
            for (_, drv, wanted) in &frontier {
                for p in drv.output_paths(wanted) {
                    if !valid_set.contains(&p) {
                        missing_paths.push(p);
                    }
                }
            }
            missing_paths.sort();
            missing_paths.dedup();

            let probed = self.probe_batch(&missing_paths).await;

            // Classify each frontier derivation and enqueue inputDrvs only for Buildable nodes.
            let mut runtime_ref_seeds: Vec<NarInfo> = Vec::new();
            for (drv_path, drv, wanted) in frontier {
                let out_paths = drv.output_paths(&wanted);
                let missing: Vec<String> = out_paths
                    .iter()
                    .filter(|p| !valid_set.contains(*p))
                    .cloned()
                    .collect();

                if missing.is_empty() && !out_paths.is_empty() {
                    drvs.entry(drv_path).or_insert(DiscoveredDrv {
                        kind: DiscoveredKind::AlreadyValid,
                    });
                    continue;
                }

                let all_substitutable = !missing.is_empty()
                    && missing
                        .iter()
                        .all(|p| probed.get(p).and_then(|o| o.as_ref()).is_some());

                if all_substitutable {
                    for p in &missing {
                        if let Some(Some(info)) = probed.get(p) {
                            download_paths
                                .entry(p.clone())
                                .or_insert_with(|| DownloadSpec {
                                    references: info.references.clone(),
                                    file_size: info.file_size,
                                    substituter: info.substituter.clone(),
                                });
                            runtime_ref_seeds.push(info.clone());
                        }
                    }
                    drvs.insert(
                        drv_path,
                        DiscoveredDrv {
                            kind: DiscoveredKind::Substitutable {
                                download_paths: missing,
                            },
                        },
                    );
                } else {
                    let profile = if drv.is_big_parallel() {
                        ProfileKind::BigParallel
                    } else {
                        ProfileKind::Default
                    };
                    let mut dep_drvs = Vec::with_capacity(drv.input_drvs.len());
                    for (dep_drv, dep_outs) in &drv.input_drvs {
                        dep_drvs.push(dep_drv.clone());
                        queue.push_back((dep_drv.clone(), dep_outs.clone()));
                    }
                    drvs.insert(
                        drv_path,
                        DiscoveredDrv {
                            kind: DiscoveredKind::Buildable {
                                profile,
                                input_drvs: dep_drvs,
                            },
                        },
                    );
                }
            }

            // Expand runtime References of substitutable outputs so we know the full download closure.
            if !runtime_ref_seeds.is_empty() {
                self.expand_runtime_references(runtime_ref_seeds, &mut download_paths)
                    .await?;
            }
        }

        Ok(DiscoveryResult {
            target,
            drvs,
            download_paths,
        })
    }

    /// Probes a batch of store paths concurrently.
    async fn probe_batch(&self, paths: &[String]) -> HashMap<String, Option<NarInfo>> {
        let mut join_set = tokio::task::JoinSet::new();
        for p in paths {
            let prober = self.clone();
            let path = p.clone();
            join_set.spawn(async move {
                let info = prober.probe_path(&path).await;
                (path, info)
            });
        }
        let mut out = HashMap::with_capacity(paths.len());
        while let Some(res) = join_set.join_next().await {
            if let Ok((path, info)) = res {
                out.insert(path, info);
            }
        }
        out
    }

    /// Recursively discovers missing runtime `References` for substitutable outputs.
    async fn expand_runtime_references(
        &self,
        seeds: Vec<NarInfo>,
        download_paths: &mut HashMap<String, DownloadSpec>,
    ) -> anyhow::Result<()> {
        let mut seen: HashSet<String> = download_paths.keys().cloned().collect();
        let mut pending: Vec<String> = Vec::new();
        for seed in seeds {
            for r in seed.references {
                if seen.insert(r.clone()) {
                    pending.push(r);
                }
            }
        }

        while !pending.is_empty() {
            let check_batch = std::mem::take(&mut pending);
            let valid_set = tokio::task::spawn_blocking({
                let paths = check_batch.clone();
                move || super::store::query_valid_paths(&paths)
            })
            .await??;

            let missing: Vec<String> = check_batch
                .into_iter()
                .filter(|p| !valid_set.contains(p))
                .collect();
            if missing.is_empty() {
                break;
            }

            let probed = self.probe_batch(&missing).await;
            for p in missing {
                if let Some(Some(info)) = probed.get(&p) {
                    for r in &info.references {
                        if seen.insert(r.clone()) {
                            pending.push(r.clone());
                        }
                    }
                    download_paths.entry(p).or_insert_with(|| DownloadSpec {
                        references: info.references.clone(),
                        file_size: info.file_size,
                        substituter: info.substituter.clone(),
                    });
                }
            }
        }

        Ok(())
    }
}

/// Parses a Nix `.narinfo` key-value response body.
pub(crate) fn parse_narinfo(body: &str, substituter: &str) -> Option<NarInfo> {
    let mut store_path = None;
    let mut file_size = None;
    let mut references = Vec::new();

    for line in body.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let val = val.trim();
        match key.trim() {
            "StorePath" => store_path = Some(val.to_owned()),
            "FileSize" => file_size = val.parse::<u64>().ok(),
            "References" => {
                for r in val.split_whitespace() {
                    if r.starts_with("/nix/store/") {
                        references.push(r.to_owned());
                    } else {
                        references.push(format!("/nix/store/{r}"));
                    }
                }
            }
            _ => {}
        }
    }

    let store_path = store_path?;
    references.retain(|r| r != &store_path);

    Some(NarInfo {
        file_size,
        references,
        substituter: substituter.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_narinfo_fields_and_references() {
        let body = "\
StorePath: /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello-2.12
URL: nar/xyz.nar.xz
Compression: xz
FileSize: 45678
NarSize: 123456
References: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello-2.12 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-glibc-2.40
";
        let info = parse_narinfo(body, "https://cache.nixos.org").unwrap();
        assert_eq!(info.file_size, Some(45678));
        assert_eq!(
            info.references,
            vec!["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-glibc-2.40"]
        );
    }
}
