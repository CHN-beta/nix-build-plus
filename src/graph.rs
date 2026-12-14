//! Dynamic build DAG, root target management, reachability pruning, and ready-queue queries.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::config::ProfileKind;
use crate::nix::DrvTarget;
use crate::nix::substituter::{DiscoveredKind, DiscoveryResult};

/// Lifecycle state of a buildable derivation or downloadable store path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeStatus {
    /// Waiting for dependencies or scheduler capacity.
    Pending,
    /// Currently being built or downloaded.
    Running,
    /// Successfully realised in `/nix/store`.
    Completed,
    /// Failed with an error message.
    Failed(String),
}

/// Lifecycle state of a user-registered root target `.drv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetStatus {
    /// Dependency closure and substituter probing in progress.
    Probing,
    /// Active in the build DAG.
    Active,
    /// All required outputs realised.
    Completed,
    /// Probing or one of its required dependencies failed.
    Failed(String),
}

/// A user-added root target entry.
#[derive(Debug, Clone)]
pub(crate) struct TargetEntry {
    /// Parsed `.drv` target specification.
    pub(crate) target: DrvTarget,
    /// Current target status.
    pub(crate) status: TargetStatus,
}

/// Strategy for realising a derivation node.
#[derive(Debug, Clone)]
pub(crate) enum DrvPlan {
    /// Already present in `/nix/store` at discovery time.
    AlreadyValid,
    /// All missing outputs can be fetched from substituters.
    Substitutable {
        /// Direct output store paths to download (runtime references tracked via `DownloadNode`).
        download_paths: Vec<String>,
    },
    /// Must be built locally with the given profile after `input_drvs` complete.
    Buildable {
        /// Selected profile (`BigParallel` or `Default`).
        profile: ProfileKind,
        /// Direct dependency `.drv` paths that must complete first.
        input_drvs: Vec<String>,
    },
}

/// A derivation node in the build DAG.
#[derive(Debug, Clone)]
pub(crate) struct DrvNode {
    /// Absolute `.drv` path.
    pub(crate) drv_path: String,
    /// Short display name.
    pub(crate) name: String,
    /// Realisation strategy.
    pub(crate) plan: DrvPlan,
    /// Current execution status.
    pub(crate) status: NodeStatus,
}

/// A single store path scheduled for substitution from a binary cache.
#[derive(Debug, Clone)]
pub(crate) struct DownloadNode {
    /// Store path to fetch.
    pub(crate) store_path: String,
    /// Short display name.
    pub(crate) name: String,
    /// Runtime reference store paths (tracked for reachability pruning).
    pub(crate) references: Vec<String>,
    /// Compressed archive size in bytes, if reported.
    pub(crate) file_size: Option<u64>,
    /// Substituter URL serving this path.
    pub(crate) substituter: String,
    /// Current download status.
    pub(crate) status: NodeStatus,
}

/// Active jobs that became unreachable after removing a target and must be terminated immediately.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PruneActions {
    /// Running local builds (`.drv` paths) to kill via cgroup.
    pub(crate) cancel_builds: Vec<String>,
    /// Running downloads (store paths) to kill immediately.
    pub(crate) cancel_downloads: Vec<String>,
}

/// Dynamic build graph tracking targets, derivations, downloads, and reachability.
#[derive(Debug, Default)]
pub(crate) struct BuildGraph {
    /// Ordered map of active root targets keyed by `drv_path`.
    pub(crate) targets: BTreeMap<String, TargetEntry>,
    /// All reachable derivation nodes keyed by `drv_path`.
    pub(crate) drvs: HashMap<String, DrvNode>,
    /// All reachable download nodes keyed by `store_path`.
    pub(crate) downloads: HashMap<String, DownloadNode>,
}

impl BuildGraph {
    /// Registers a new target in `Probing` state. Returns `false` if already registered.
    pub(crate) fn add_probing_target(&mut self, target: DrvTarget) -> bool {
        if self.targets.contains_key(&target.drv_path) {
            return false;
        }
        self.targets.insert(
            target.drv_path.clone(),
            TargetEntry {
                target,
                status: TargetStatus::Probing,
            },
        );
        true
    }

    /// Marks a probing target as failed if it is still registered.
    pub(crate) fn mark_target_probe_failed(&mut self, drv_path: &str, err: String) {
        if let Some(entry) = self.targets.get_mut(drv_path) {
            entry.status = TargetStatus::Failed(err);
        }
    }

    /// Merges a completed discovery result into the DAG if the target is still registered.
    ///
    /// Preserves `Running` and `Completed` states of shared nodes already present in the graph.
    pub(crate) fn merge_discovery(&mut self, result: DiscoveryResult) {
        if !self.targets.contains_key(&result.target.drv_path) {
            // Target was removed while probing was in flight; discard cleanly.
            return;
        }

        for (store_path, spec) in result.download_paths {
            self.downloads
                .entry(store_path.clone())
                .and_modify(|existing| {
                    if matches!(existing.status, NodeStatus::Failed(_)) {
                        existing.status = NodeStatus::Pending;
                    }
                })
                .or_insert_with(|| DownloadNode {
                    name: crate::nix::short_store_name(&store_path).to_owned(),
                    store_path,
                    references: spec.references,
                    file_size: spec.file_size,
                    substituter: spec.substituter,
                    status: NodeStatus::Pending,
                });
        }

        for (drv_path, disc) in result.drvs {
            let (plan, initial_status) = match disc.kind {
                DiscoveredKind::AlreadyValid => (DrvPlan::AlreadyValid, NodeStatus::Completed),
                DiscoveredKind::Substitutable { download_paths } => (
                    DrvPlan::Substitutable { download_paths },
                    NodeStatus::Pending,
                ),
                DiscoveredKind::Buildable {
                    profile,
                    input_drvs,
                } => (
                    DrvPlan::Buildable {
                        profile,
                        input_drvs,
                    },
                    NodeStatus::Pending,
                ),
            };
            self.drvs
                .entry(drv_path.clone())
                .and_modify(|existing| {
                    // Never clobber an already running or completed node.
                    if matches!(existing.status, NodeStatus::Failed(_)) {
                        existing.plan = plan.clone();
                        existing.status = initial_status.clone();
                    }
                })
                .or_insert_with(|| DrvNode {
                    name: crate::nix::short_store_name(&drv_path).to_owned(),
                    drv_path,
                    plan,
                    status: initial_status,
                });
        }

        if let Some(entry) = self.targets.get_mut(&result.target.drv_path) {
            entry.status = TargetStatus::Active;
        }
        self.refresh_derived_statuses();
    }

    /// Removes a root target and prunes every node no longer reachable from any remaining target.
    ///
    /// Running builds/downloads that are still required by another remaining target are kept alive;
    /// those that are no longer reachable are returned in `PruneActions` for immediate termination.
    pub(crate) fn remove_target(&mut self, drv_path: &str) -> PruneActions {
        self.targets.remove(drv_path);

        let (reachable_drvs, reachable_downloads) = self.compute_reachable();
        let mut actions = PruneActions::default();

        // Partition unreachable drv nodes: cancel running ones, drop pending/unreachable ones.
        let unreachable_drvs: Vec<String> = self
            .drvs
            .keys()
            .filter(|k| !reachable_drvs.contains(*k))
            .cloned()
            .collect();
        for key in unreachable_drvs {
            if let Some(node) = self.drvs.remove(&key)
                && node.status == NodeStatus::Running
            {
                actions.cancel_builds.push(key);
            }
        }

        let unreachable_downloads: Vec<String> = self
            .downloads
            .keys()
            .filter(|k| !reachable_downloads.contains(*k))
            .cloned()
            .collect();
        for key in unreachable_downloads {
            if let Some(node) = self.downloads.remove(&key)
                && node.status == NodeStatus::Running
            {
                actions.cancel_downloads.push(key);
            }
        }

        self.refresh_derived_statuses();
        actions
    }

    /// Computes all derivation paths and download store paths reachable from remaining targets.
    fn compute_reachable(&self) -> (HashSet<String>, HashSet<String>) {
        let mut reachable_drvs = HashSet::new();
        let mut drv_queue = VecDeque::new();

        for target_drv in self.targets.keys() {
            if self.drvs.contains_key(target_drv) && reachable_drvs.insert(target_drv.clone()) {
                drv_queue.push_back(target_drv.clone());
            }
        }

        let mut reachable_downloads = HashSet::new();
        let mut dl_queue = VecDeque::new();

        while let Some(drv_path) = drv_queue.pop_front() {
            if let Some(node) = self.drvs.get(&drv_path) {
                match &node.plan {
                    DrvPlan::Buildable { input_drvs, .. } => {
                        for dep in input_drvs {
                            if self.drvs.contains_key(dep) && reachable_drvs.insert(dep.clone()) {
                                drv_queue.push_back(dep.clone());
                            }
                        }
                    }
                    DrvPlan::Substitutable { download_paths, .. } => {
                        for p in download_paths {
                            if self.downloads.contains_key(p)
                                && reachable_downloads.insert(p.clone())
                            {
                                dl_queue.push_back(p.clone());
                            }
                        }
                    }
                    DrvPlan::AlreadyValid => {}
                }
            }
        }

        while let Some(store_path) = dl_queue.pop_front() {
            if let Some(dl) = self.downloads.get(&store_path) {
                for r in &dl.references {
                    if self.downloads.contains_key(r) && reachable_downloads.insert(r.clone()) {
                        dl_queue.push_back(r.clone());
                    }
                }
            }
        }

        (reachable_drvs, reachable_downloads)
    }

    /// Returns all `Pending` buildable derivations whose `input_drvs` are all `Completed`.
    pub(crate) fn ready_builds(&self) -> Vec<(String, ProfileKind)> {
        let mut ready = Vec::new();
        for node in self.drvs.values() {
            if node.status != NodeStatus::Pending {
                continue;
            }
            if let DrvPlan::Buildable {
                profile,
                input_drvs,
            } = &node.plan
            {
                let deps_done = input_drvs.iter().all(|dep| {
                    self.drvs
                        .get(dep)
                        .is_some_and(|n| n.status == NodeStatus::Completed)
                });
                if deps_done {
                    ready.push((node.drv_path.clone(), *profile));
                }
            }
        }
        // Deterministic ordering by drv_path for stable scheduling & UI display.
        ready.sort_by(|a, b| a.0.cmp(&b.0));
        ready
    }

    /// Returns all `Pending` store paths ready to be downloaded from substituters.
    pub(crate) fn ready_downloads(&self) -> Vec<String> {
        let mut ready: Vec<String> = self
            .downloads
            .values()
            .filter(|d| d.status == NodeStatus::Pending)
            .map(|d| d.store_path.clone())
            .collect();
        ready.sort();
        ready
    }

    /// Marks a build node as `Running`.
    pub(crate) fn mark_build_running(&mut self, drv_path: &str) {
        if let Some(node) = self.drvs.get_mut(drv_path) {
            node.status = NodeStatus::Running;
        }
    }

    /// Marks a build node as `Completed` and updates dependent target statuses.
    pub(crate) fn mark_build_completed(&mut self, drv_path: &str) {
        if let Some(node) = self.drvs.get_mut(drv_path) {
            node.status = NodeStatus::Completed;
        }
        self.refresh_derived_statuses();
    }

    /// Marks a build node as `Failed` and propagates failure status to affected targets.
    pub(crate) fn mark_build_failed(&mut self, drv_path: &str, err: String) {
        if let Some(node) = self.drvs.get_mut(drv_path) {
            node.status = NodeStatus::Failed(err);
        }
        self.refresh_derived_statuses();
    }

    /// Marks a download node as `Running`.
    pub(crate) fn mark_download_running(&mut self, store_path: &str) {
        if let Some(dl) = self.downloads.get_mut(store_path) {
            dl.status = NodeStatus::Running;
        }
    }

    /// Marks a download node as `Completed` and updates substitutable drv & target statuses.
    pub(crate) fn mark_download_completed(&mut self, store_path: &str) {
        if let Some(dl) = self.downloads.get_mut(store_path) {
            dl.status = NodeStatus::Completed;
        }
        self.refresh_derived_statuses();
    }

    /// Marks a download node as `Failed` and updates substitutable drv & target statuses.
    pub(crate) fn mark_download_failed(&mut self, store_path: &str, err: String) {
        if let Some(dl) = self.downloads.get_mut(store_path) {
            dl.status = NodeStatus::Failed(err);
        }
        self.refresh_derived_statuses();
    }

    /// Recomputes completion/failure status of `Substitutable` derivations and root targets.
    pub(crate) fn refresh_derived_statuses(&mut self) {
        // 1. Update Substitutable DrvNodes from their download closure status.
        let subst_updates: Vec<(String, NodeStatus)> = self
            .drvs
            .values()
            .filter_map(|node| {
                let DrvPlan::Substitutable { download_paths, .. } = &node.plan else {
                    return None;
                };
                let mut any_failed = None;
                let mut all_done = true;
                let mut any_running = false;

                // Check direct download_paths and their transitive runtime references.
                let mut stack: Vec<&str> = download_paths.iter().map(String::as_str).collect();
                let mut seen = HashSet::new();
                while let Some(p) = stack.pop() {
                    if !seen.insert(p) {
                        continue;
                    }
                    if let Some(dl) = self.downloads.get(p) {
                        match &dl.status {
                            NodeStatus::Completed => {}
                            NodeStatus::Running => {
                                all_done = false;
                                any_running = true;
                            }
                            NodeStatus::Pending => {
                                all_done = false;
                            }
                            NodeStatus::Failed(e) => {
                                all_done = false;
                                any_failed = Some(e.clone());
                            }
                        }
                        for r in &dl.references {
                            stack.push(r.as_str());
                        }
                    }
                }

                let new_status = if let Some(err) = any_failed {
                    NodeStatus::Failed(err)
                } else if all_done {
                    NodeStatus::Completed
                } else if any_running {
                    NodeStatus::Running
                } else {
                    NodeStatus::Pending
                };

                if new_status != node.status {
                    Some((node.drv_path.clone(), new_status))
                } else {
                    None
                }
            })
            .collect();

        for (drv_path, status) in subst_updates {
            if let Some(node) = self.drvs.get_mut(&drv_path) {
                node.status = status;
            }
        }

        // 2. Update root targets from their reachable subgraph.
        let target_keys: Vec<String> = self.targets.keys().cloned().collect();
        for key in target_keys {
            let Some(entry) = self.targets.get(&key) else {
                continue;
            };
            if matches!(entry.status, TargetStatus::Probing) {
                continue;
            }
            let new_status = if let Some(root_node) = self.drvs.get(&key) {
                match &root_node.status {
                    NodeStatus::Completed => TargetStatus::Completed,
                    NodeStatus::Failed(e) => TargetStatus::Failed(e.clone()),
                    _ => {
                        if let Some(dep_err) = self.find_failed_dependency(&key) {
                            TargetStatus::Failed(dep_err)
                        } else {
                            TargetStatus::Active
                        }
                    }
                }
            } else {
                entry.status.clone()
            };

            if let Some(entry_mut) = self.targets.get_mut(&key) {
                entry_mut.status = new_status;
            }
        }
    }

    /// Checks whether any transitive dependency of `root_drv` has failed.
    fn find_failed_dependency(&self, root_drv: &str) -> Option<String> {
        let mut visited = HashSet::new();
        let mut stack = vec![root_drv];
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if let Some(node) = self.drvs.get(cur) {
                if let NodeStatus::Failed(e) = &node.status {
                    return Some(format!("{}: {e}", node.name));
                }
                if let DrvPlan::Buildable { input_drvs, .. } = &node.plan {
                    for dep in input_drvs {
                        stack.push(dep.as_str());
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nix::substituter::{DiscoveredDrv, DownloadSpec};

    fn drv(profile: ProfileKind, deps: &[&str]) -> DiscoveredDrv {
        DiscoveredDrv {
            kind: DiscoveredKind::Buildable {
                profile,
                input_drvs: deps.iter().map(|s| (*s).to_owned()).collect(),
            },
        }
    }

    #[test]
    fn removing_target_cancels_exclusive_builds_and_keeps_shared_builds() {
        let shared = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-shared.drv";
        let only_a = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-only-a.drv";
        let root_a = "/nix/store/cccccccccccccccccccccccccccccccc-root-a.drv";
        let root_b = "/nix/store/dddddddddddddddddddddddddddddddd-root-b.drv";

        let mut graph = BuildGraph::default();
        let ta = DrvTarget::parse(root_a).unwrap();
        let tb = DrvTarget::parse(root_b).unwrap();
        graph.add_probing_target(ta.clone());
        graph.add_probing_target(tb.clone());

        graph.merge_discovery(DiscoveryResult {
            target: ta,
            drvs: HashMap::from([
                (shared.to_owned(), drv(ProfileKind::Default, &[])),
                (only_a.to_owned(), drv(ProfileKind::BigParallel, &[])),
                (
                    root_a.to_owned(),
                    drv(ProfileKind::Default, &[shared, only_a]),
                ),
            ]),
            download_paths: HashMap::new(),
        });
        graph.merge_discovery(DiscoveryResult {
            target: tb,
            drvs: HashMap::from([
                (shared.to_owned(), drv(ProfileKind::Default, &[])),
                (root_b.to_owned(), drv(ProfileKind::Default, &[shared])),
            ]),
            download_paths: HashMap::new(),
        });

        // Both `shared` and `only_a` are actively building.
        graph.mark_build_running(shared);
        graph.mark_build_running(only_a);

        // Remove `root_a`: `only_a` must be cancelled, while `shared` must keep running for `root_b`.
        let actions = graph.remove_target(root_a);
        assert_eq!(actions.cancel_builds, vec![only_a.to_owned()]);
        assert!(actions.cancel_downloads.is_empty());
        assert_eq!(graph.drvs.get(shared).unwrap().status, NodeStatus::Running);
        assert!(!graph.drvs.contains_key(only_a));
        assert!(!graph.drvs.contains_key(root_a));

        // Remove `root_b`: now `shared` is no longer needed and must be cancelled.
        let actions2 = graph.remove_target(root_b);
        assert_eq!(actions2.cancel_builds, vec![shared.to_owned()]);
        assert!(graph.drvs.is_empty());
    }

    #[test]
    fn substitutable_node_completes_when_download_and_references_finish() {
        let dep_drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-lib.drv";
        let root_drv = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-app.drv";
        let lib_out = "/nix/store/cccccccccccccccccccccccccccccccc-lib";
        let runtime_ref = "/nix/store/dddddddddddddddddddddddddddddddd-glibc";

        let mut graph = BuildGraph::default();
        let target = DrvTarget::parse(root_drv).unwrap();
        graph.add_probing_target(target.clone());

        graph.merge_discovery(DiscoveryResult {
            target,
            drvs: HashMap::from([
                (
                    dep_drv.to_owned(),
                    DiscoveredDrv {
                        kind: DiscoveredKind::Substitutable {
                            download_paths: vec![lib_out.to_owned()],
                        },
                    },
                ),
                (root_drv.to_owned(), drv(ProfileKind::Default, &[dep_drv])),
            ]),
            download_paths: HashMap::from([
                (
                    lib_out.to_owned(),
                    DownloadSpec {
                        references: vec![runtime_ref.to_owned()],
                        file_size: Some(1000),
                        substituter: "https://cache.nixos.org".to_owned(),
                    },
                ),
                (
                    runtime_ref.to_owned(),
                    DownloadSpec {
                        references: Vec::new(),
                        file_size: Some(2000),
                        substituter: "https://cache.nixos.org".to_owned(),
                    },
                ),
            ]),
        });

        assert!(graph.ready_builds().is_empty());
        graph.mark_download_completed(lib_out);
        // Still waiting for runtime_ref
        assert!(graph.ready_builds().is_empty());
        graph.mark_download_completed(runtime_ref);
        // Now dep_drv is Completed, so root_drv is Ready!
        assert_eq!(
            graph.ready_builds(),
            vec![(root_drv.to_owned(), ProfileKind::Default)]
        );
    }
}
