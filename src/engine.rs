//! Asynchronous build/download scheduling engine with global core budgeting and cgroup enforcement.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};

use anyhow::Context as _;
use tokio::io::AsyncBufReadExt as _;

use crate::cgroup::{CgroupManager, JobCgroup};
use crate::config::{AppConfig, ProfileKind};
use crate::graph::{BuildGraph, DrvPlan, NodeStatus, TargetStatus};
use crate::nix::DrvTarget;
use crate::nix::substituter::{DiscoveryResult, SubstituterProber};

const MAX_LOG_LINES_PER_JOB: usize = 2000;
const MAX_SYSTEM_LOG_LINES: usize = 500;

/// Commands sent from the TUI to the scheduling engine.
#[derive(Debug)]
pub(crate) enum EngineCommand {
    /// Add one or more derivation paths (raw user input strings).
    AddTarget(String),
    /// Remove a root target `.drv` path and prune unreachable running/pending jobs.
    RemoveTarget(String),
    /// Toggle pause/resume for a single active build `.drv` (freezes/thaws its cgroup).
    TogglePauseBuild(String),
    /// Toggle global pause/resume (freezes/thaws all running builds and pauses scheduling new ones).
    TogglePauseAll,
    /// Gracefully cancel all active jobs, clean up cgroups, and exit the engine loop.
    Shutdown,
}

/// Shared ring-buffer log store read on-demand by the TUI without copying on every snapshot.
#[derive(Debug, Default)]
pub(crate) struct LogStore {
    system: VecDeque<String>,
    per_job: HashMap<String, VecDeque<String>>,
}

impl LogStore {
    /// Appends a timestamped system event line.
    pub(crate) fn push_system(&mut self, msg: impl Into<String>) {
        if self.system.len() >= MAX_SYSTEM_LOG_LINES {
            self.system.pop_front();
        }
        self.system.push_back(msg.into());
    }

    /// Appends a build/download output line for `key` (`.drv` or store path).
    pub(crate) fn push_job(&mut self, key: &str, line: String) {
        let buf = self
            .per_job
            .entry(key.to_owned())
            .or_insert_with(|| VecDeque::with_capacity(128));
        if buf.len() >= MAX_LOG_LINES_PER_JOB {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    /// Returns a cloned slice of system log lines.
    pub(crate) fn system_lines(&self) -> Vec<String> {
        self.system.iter().cloned().collect()
    }

    /// Returns a cloned slice of log lines for a specific job key.
    pub(crate) fn job_lines(&self, key: &str) -> Vec<String> {
        self.per_job
            .get(key)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Read-only target view published in `EngineSnapshot`.
#[derive(Debug, Clone)]
pub(crate) struct TargetView {
    pub(crate) drv_path: String,
    pub(crate) name: String,
    pub(crate) status: TargetStatus,
}

/// Read-only active local build view published in `EngineSnapshot`.
#[derive(Debug, Clone)]
pub(crate) struct ActiveBuildView {
    pub(crate) drv_path: String,
    pub(crate) name: String,
    pub(crate) profile: ProfileKind,
    pub(crate) cores_limit: usize,
    pub(crate) memory_max_bytes: Option<u64>,
    pub(crate) cpu_usage_cores: f64,
    pub(crate) memory_current_bytes: u64,
    pub(crate) elapsed_secs: u64,
    pub(crate) paused: bool,
}

/// Read-only active download view published in `EngineSnapshot`.
#[derive(Debug, Clone)]
pub(crate) struct ActiveDownloadView {
    pub(crate) store_path: String,
    pub(crate) name: String,
    pub(crate) substituter: String,
    pub(crate) file_size: Option<u64>,
    pub(crate) elapsed_secs: u64,
}

/// Read-only pending build queue entry published in `EngineSnapshot`.
#[derive(Debug, Clone)]
pub(crate) struct PendingBuildView {
    pub(crate) name: String,
    pub(crate) profile: ProfileKind,
    pub(crate) cores_needed: usize,
    pub(crate) ready: bool,
}

/// Read-only failed build or download entry published in `EngineSnapshot`.
#[derive(Debug, Clone)]
pub(crate) struct FailedJobView {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) is_build: bool,
    pub(crate) profile: Option<ProfileKind>,
    pub(crate) error: String,
}

/// Lightweight UI snapshot published by the engine via `tokio::sync::watch`.
#[derive(Debug, Clone, Default)]
pub(crate) struct EngineSnapshot {
    pub(crate) paused: bool,
    pub(crate) total_cores: usize,
    pub(crate) used_cores: usize,
    pub(crate) big_parallel_cores: usize,
    pub(crate) default_cores: usize,
    pub(crate) max_downloads: usize,
    pub(crate) targets: Vec<TargetView>,
    pub(crate) active_builds: Vec<ActiveBuildView>,
    pub(crate) active_downloads: Vec<ActiveDownloadView>,
    pub(crate) pending_builds: Vec<PendingBuildView>,
    pub(crate) failed_jobs: Vec<FailedJobView>,
    pub(crate) pending_downloads_count: usize,
    pub(crate) completed_builds_count: usize,
    pub(crate) completed_downloads_count: usize,
    pub(crate) failed_count: usize,
}

/// Internal events produced by background probe/build/download tasks.
enum InternalEvent {
    DiscoveryDone {
        drv_path: String,
        result: anyhow::Result<DiscoveryResult>,
    },
    BuildFinished {
        drv_path: String,
        outcome: JobOutcome,
    },
    DownloadFinished {
        store_path: String,
        outcome: JobOutcome,
    },
}

/// Completion outcome of a spawned build or download worker.
enum JobOutcome {
    Succeeded,
    Failed(String),
    Cancelled,
}

/// Runtime metadata tracked for a currently running local build.
struct RunningBuild {
    drv_path: String,
    name: String,
    profile: ProfileKind,
    cores_allocated: usize,
    started_at: std::time::Instant,
    cgroup: JobCgroup,
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
    last_cpu_usec: u64,
    last_sample_at: std::time::Instant,
    cpu_usage_cores: f64,
    memory_current_bytes: u64,
    paused_individual: bool,
    paused_since: Option<std::time::Instant>,
    paused_total: std::time::Duration,
}

/// Runtime metadata tracked for a currently running substituter download.
struct RunningDownload {
    store_path: String,
    name: String,
    substituter: String,
    file_size: Option<u64>,
    started_at: std::time::Instant,
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

/// Handle returned to the TUI to send commands and observe engine state/logs.
pub(crate) struct EngineHandle {
    pub(crate) cmd_tx: tokio::sync::mpsc::UnboundedSender<EngineCommand>,
    pub(crate) snapshot_rx: tokio::sync::watch::Receiver<EngineSnapshot>,
    pub(crate) logs: Arc<RwLock<LogStore>>,
}

/// Spawns the background scheduling engine and returns its control/observation handle.
pub(crate) async fn spawn_engine(
    config: AppConfig,
    initial_drvs: Vec<String>,
) -> anyhow::Result<(EngineHandle, tokio::task::JoinHandle<()>)> {
    let enable_memory = config.big_parallel.memory_max_bytes.is_some()
        || config.default_profile.memory_max_bytes.is_some();
    let cgroup_mgr = CgroupManager::init(&config.cgroup_root, enable_memory)?;

    let substituters = match &config.substituters {
        Some(list) => list.clone(),
        None => crate::nix::store::detect_substituters()
            .await
            .unwrap_or_default(),
    };
    let prober = SubstituterProber::new(substituters.clone(), config.max_probes)?;

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let logs = Arc::new(RwLock::new(LogStore::default()));
    {
        if let Ok(mut guard) = logs.write() {
            guard.push_system(format!(
                "Engine started: total_cores={}, big-parallel={}c, default={}c, substituters={}",
                config.total_cores,
                config.effective_cores(ProfileKind::BigParallel),
                config.effective_cores(ProfileKind::Default),
                substituters.len()
            ));
        }
    }

    let initial_snapshot = EngineSnapshot {
        total_cores: config.total_cores,
        big_parallel_cores: config.effective_cores(ProfileKind::BigParallel),
        default_cores: config.effective_cores(ProfileKind::Default),
        max_downloads: config.max_downloads,
        ..EngineSnapshot::default()
    };
    let (snapshot_tx, snapshot_rx) = tokio::sync::watch::channel(initial_snapshot);

    for drv in initial_drvs {
        let _ = cmd_tx.send(EngineCommand::AddTarget(drv));
    }

    let engine = Engine {
        config,
        cgroup_mgr,
        prober,
        graph: BuildGraph::default(),
        running_builds: HashMap::new(),
        running_downloads: HashMap::new(),
        next_job_id: 1,
        logs: Arc::clone(&logs),
        paused: false,
        snapshot_tx,
    };

    let join_handle = tokio::spawn(engine.run(cmd_rx));

    Ok((
        EngineHandle {
            cmd_tx,
            snapshot_rx,
            logs,
        },
        join_handle,
    ))
}

/// Core stateful scheduler running on its own async task.
struct Engine {
    config: AppConfig,
    cgroup_mgr: CgroupManager,
    prober: SubstituterProber,
    graph: BuildGraph,
    running_builds: HashMap<String, RunningBuild>,
    running_downloads: HashMap<String, RunningDownload>,
    next_job_id: u64,
    logs: Arc<RwLock<LogStore>>,
    paused: bool,
    snapshot_tx: tokio::sync::watch::Sender<EngineSnapshot>,
}

impl Engine {
    /// Main event loop handling TUI commands, worker completions, and periodic cgroup metrics.
    async fn run(mut self, mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<EngineCommand>) {
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<InternalEvent>();
        let mut stats_tick = tokio::time::interval(std::time::Duration::from_millis(250));
        stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        EngineCommand::AddTarget(raw) => {
                            self.handle_add_target(&raw, &ev_tx);
                            self.publish_snapshot();
                        }
                        EngineCommand::RemoveTarget(drv_path) => {
                            self.handle_remove_target(&drv_path);
                            self.schedule(&ev_tx);
                            self.publish_snapshot();
                        }
                        EngineCommand::TogglePauseBuild(drv_path) => {
                            self.handle_toggle_pause_build(&drv_path);
                            self.publish_snapshot();
                        }
                        EngineCommand::TogglePauseAll => {
                            self.handle_toggle_pause_all();
                            if !self.paused {
                                self.schedule(&ev_tx);
                            }
                            self.publish_snapshot();
                        }
                        EngineCommand::Shutdown => {
                            self.shutdown_all().await;
                            break;
                        }
                    }
                }
                Some(ev) = ev_rx.recv() => {
                    self.handle_internal_event(ev);
                    self.schedule(&ev_tx);
                    self.publish_snapshot();
                }
                _ = stats_tick.tick() => {
                    if !self.running_builds.is_empty() {
                        self.sample_cgroup_stats();
                        self.publish_snapshot();
                    }
                }
                else => {
                    self.shutdown_all().await;
                    break;
                }
            }
        }
    }

    /// Parses and registers a new target `.drv`, spawning async top-down substituter discovery.
    fn handle_add_target(
        &mut self,
        raw: &str,
        ev_tx: &tokio::sync::mpsc::UnboundedSender<InternalEvent>,
    ) {
        let target = match DrvTarget::parse(raw) {
            Ok(t) => t,
            Err(e) => {
                self.log_system(format!("Invalid target '{raw}': {e}"));
                return;
            }
        };

        if !self.graph.add_probing_target(target.clone()) {
            self.log_system(format!("Target already present: {}", target.short_name()));
            return;
        }

        self.log_system(format!("Probing closure for {}...", target.short_name()));
        let prober = self.prober.clone();
        let tx = ev_tx.clone();
        let drv_path = target.drv_path.clone();
        tokio::spawn(async move {
            let result = prober.discover_target(target).await;
            let _ = tx.send(InternalEvent::DiscoveryDone { drv_path, result });
        });
    }

    /// Removes a target and immediately kills any running builds/downloads no longer reachable.
    fn handle_remove_target(&mut self, drv_path: &str) {
        let name = crate::nix::short_store_name(drv_path).to_owned();
        let actions = self.graph.remove_target(drv_path);

        for build_drv in &actions.cancel_builds {
            if let Some(mut running) = self.running_builds.remove(build_drv) {
                self.log_system(format!(
                    "Cancelling unneeded build {} (cgroup.kill)",
                    running.name
                ));
                running.cgroup.kill_all();
                if let Some(cancel_tx) = running.cancel_tx.take() {
                    let _ = cancel_tx.send(());
                }
            }
        }

        for dl_path in &actions.cancel_downloads {
            if let Some(mut running) = self.running_downloads.remove(dl_path) {
                self.log_system(format!("Cancelling unneeded download {}", running.name));
                if let Some(cancel_tx) = running.cancel_tx.take() {
                    let _ = cancel_tx.send(());
                }
            }
        }

        self.log_system(format!(
            "Removed target {name} (cancelled {} builds, {} downloads)",
            actions.cancel_builds.len(),
            actions.cancel_downloads.len()
        ));
    }

    /// Toggles pause/resume for a single running local build.
    fn handle_toggle_pause_build(&mut self, drv_path: &str) {
        let now = std::time::Instant::now();
        let global_paused = self.paused;
        let Some(build) = self.running_builds.get_mut(drv_path) else {
            return;
        };

        let was_frozen = global_paused || build.paused_individual;
        build.paused_individual = !build.paused_individual;
        let now_frozen = global_paused || build.paused_individual;
        let name = build.name.clone();
        let log_msg = if !was_frozen && now_frozen {
            if let Err(e) = build.cgroup.set_frozen(true) {
                build.paused_individual = false;
                Some(format!("Failed to pause build {name}: {e}"))
            } else {
                build.paused_since = Some(now);
                build.cpu_usage_cores = 0.0;
                Some(format!("Paused build: {name}"))
            }
        } else if was_frozen && !now_frozen {
            if let Err(e) = build.cgroup.set_frozen(false) {
                build.paused_individual = true;
                Some(format!("Failed to resume build {name}: {e}"))
            } else {
                if let Some(since) = build.paused_since.take() {
                    build.paused_total += now.duration_since(since);
                }
                build.last_sample_at = now;
                Some(format!("Resumed build: {name}"))
            }
        } else if global_paused {
            let indiv = build.paused_individual;
            Some(format!(
                "Marked {name} as {} (global pause active)",
                if indiv {
                    "individually paused"
                } else {
                    "will resume on global unpause"
                }
            ))
        } else {
            None
        };
        if let Some(msg) = log_msg {
            self.log_system(msg);
        }
    }

    /// Toggles global pause/resume across all running builds and the build scheduler.
    fn handle_toggle_pause_all(&mut self) {
        let now = std::time::Instant::now();
        self.paused = !self.paused;
        let pausing = self.paused;

        let mut errors = Vec::new();
        for build in self.running_builds.values_mut() {
            if pausing {
                if build.paused_since.is_none() {
                    if let Err(e) = build.cgroup.set_frozen(true) {
                        errors.push(format!("Failed to pause {}: {e}", build.name));
                        continue;
                    }
                    build.paused_since = Some(now);
                    build.cpu_usage_cores = 0.0;
                }
            } else if !build.paused_individual
                && let Some(since) = build.paused_since.take()
            {
                if let Err(e) = build.cgroup.set_frozen(false) {
                    build.paused_since = Some(since);
                    errors.push(format!("Failed to resume {}: {e}", build.name));
                    continue;
                }
                build.paused_total += now.duration_since(since);
                build.last_sample_at = now;
            }
        }
        for err in errors {
            self.log_system(err);
        }

        self.log_system(if pausing {
            "Global compilation PAUSED (all builds frozen)".to_owned()
        } else {
            "Global compilation RESUMED".to_owned()
        });
    }

    /// Applies an internal discovery/build/download completion event to the graph.
    fn handle_internal_event(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::DiscoveryDone { drv_path, result } => match result {
                Ok(discovery) => {
                    let name = discovery.target.short_name().to_owned();
                    let buildable_cnt = discovery
                        .drvs
                        .values()
                        .filter(|d| {
                            matches!(
                                d.kind,
                                crate::nix::substituter::DiscoveredKind::Buildable { .. }
                            )
                        })
                        .count();
                    let dl_cnt = discovery.download_paths.len();
                    self.graph.merge_discovery(discovery);
                    self.log_system(format!(
                        "Discovered {name}: {buildable_cnt} to build, {dl_cnt} to download"
                    ));
                }
                Err(e) => {
                    self.graph
                        .mark_target_probe_failed(&drv_path, e.to_string());
                    self.log_system(format!(
                        "Discovery failed for {}: {e}",
                        crate::nix::short_store_name(&drv_path)
                    ));
                }
            },
            InternalEvent::BuildFinished { drv_path, outcome } => {
                self.running_builds.remove(&drv_path);
                let name = crate::nix::short_store_name(&drv_path);
                match outcome {
                    JobOutcome::Succeeded => {
                        self.graph.mark_build_completed(&drv_path);
                        self.log_system(format!("Build completed: {name}"));
                    }
                    JobOutcome::Failed(err) => {
                        self.graph.mark_build_failed(&drv_path, err.clone());
                        self.log_system(format!("Build failed: {name} ({err})"));
                    }
                    JobOutcome::Cancelled => {
                        self.log_system(format!("Build cancelled: {name}"));
                    }
                }
            }
            InternalEvent::DownloadFinished {
                store_path,
                outcome,
            } => {
                self.running_downloads.remove(&store_path);
                let name = crate::nix::short_store_name(&store_path);
                match outcome {
                    JobOutcome::Succeeded => {
                        self.graph.mark_download_completed(&store_path);
                        self.log_system(format!("Downloaded: {name}"));
                    }
                    JobOutcome::Failed(err) => {
                        self.graph.mark_download_failed(&store_path, err.clone());
                        self.log_system(format!("Download failed: {name} ({err})"));
                    }
                    JobOutcome::Cancelled => {
                        self.log_system(format!("Download cancelled: {name}"));
                    }
                }
            }
        }
    }

    /// Dispatches ready downloads up to `max_downloads` and ready builds within the core budget.
    fn schedule(&mut self, ev_tx: &tokio::sync::mpsc::UnboundedSender<InternalEvent>) {
        // 1. Schedule substituter downloads.
        let dl_slots = self
            .config
            .max_downloads
            .saturating_sub(self.running_downloads.len());
        if dl_slots > 0 {
            let ready_dls = self.graph.ready_downloads();
            for store_path in ready_dls.into_iter().take(dl_slots) {
                self.spawn_download(store_path, ev_tx.clone());
            }
        }

        // 2. Schedule local builds using the global core budget pool (unless globally paused).
        if self.paused {
            return;
        }
        let ready = self.graph.ready_builds();
        if ready.is_empty() {
            return;
        }
        let used_cores = self.used_cores();
        let running_bp = self
            .running_builds
            .values()
            .filter(|b| b.profile == ProfileKind::BigParallel)
            .count();
        let running_def = self
            .running_builds
            .values()
            .filter(|b| b.profile == ProfileKind::Default)
            .count();

        let to_launch =
            pick_next_builds(&ready, &self.config, used_cores, (running_bp, running_def));
        for (drv_path, profile) in to_launch {
            self.spawn_build(drv_path, profile, ev_tx.clone());
        }
    }

    /// Launches a single local `nix-store --realise` worker inside its dedicated cgroup v2 leaf.
    fn spawn_build(
        &mut self,
        drv_path: String,
        profile: ProfileKind,
        ev_tx: tokio::sync::mpsc::UnboundedSender<InternalEvent>,
    ) {
        let cores = self.config.effective_cores(profile);
        let mem_max = self.config.profile(profile).memory_max_bytes;
        let name = crate::nix::short_store_name(&drv_path).to_owned();
        let job_id = self.next_job_id;
        self.next_job_id += 1;

        let job_cgroup = match self
            .cgroup_mgr
            .create_job_cgroup(job_id, &name, cores, mem_max)
        {
            Ok(cg) => cg,
            Err(e) => {
                self.graph.mark_build_failed(&drv_path, e.to_string());
                self.log_system(format!("Failed to create cgroup for {name}: {e}"));
                return;
            }
        };

        self.graph.mark_build_running(&drv_path);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let now = std::time::Instant::now();

        self.running_builds.insert(
            drv_path.clone(),
            RunningBuild {
                drv_path: drv_path.clone(),
                name: name.clone(),
                profile,
                cores_allocated: cores,
                started_at: now,
                cgroup: job_cgroup.clone(),
                cancel_tx: Some(cancel_tx),
                last_cpu_usec: 0,
                last_sample_at: now,
                cpu_usage_cores: 0.0,
                memory_current_bytes: 0,
                paused_individual: false,
                paused_since: None,
                paused_total: std::time::Duration::ZERO,
            },
        );

        self.log_system(format!(
            "Starting build {name} [profile={}, cores={cores}]",
            profile.label()
        ));

        let logs = Arc::clone(&self.logs);
        tokio::spawn(async move {
            let outcome =
                run_build_process(&drv_path, cores, job_cgroup.clone(), cancel_rx, logs).await;
            job_cgroup.cleanup();
            let _ = ev_tx.send(InternalEvent::BuildFinished { drv_path, outcome });
        });
    }

    /// Launches a single `nix-store --realise --option max-jobs 0` worker to substitute one path.
    fn spawn_download(
        &mut self,
        store_path: String,
        ev_tx: tokio::sync::mpsc::UnboundedSender<InternalEvent>,
    ) {
        let Some(node) = self.graph.downloads.get(&store_path) else {
            return;
        };
        let name = node.name.clone();
        let substituter = node.substituter.clone();
        let file_size = node.file_size;

        self.graph.mark_download_running(&store_path);
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();

        self.running_downloads.insert(
            store_path.clone(),
            RunningDownload {
                store_path: store_path.clone(),
                name: name.clone(),
                substituter,
                file_size,
                started_at: std::time::Instant::now(),
                cancel_tx: Some(cancel_tx),
            },
        );

        let logs = Arc::clone(&self.logs);
        tokio::spawn(async move {
            let outcome = run_download_process(&store_path, cancel_rx, logs).await;
            let _ = ev_tx.send(InternalEvent::DownloadFinished {
                store_path,
                outcome,
            });
        });
    }

    /// Samples cgroup `cpu.stat` and `memory.current` for every active build.
    fn sample_cgroup_stats(&mut self) {
        let now = std::time::Instant::now();
        let global_paused = self.paused;
        for build in self.running_builds.values_mut() {
            let stats = build.cgroup.read_stats();
            if global_paused || build.paused_individual {
                build.cpu_usage_cores = 0.0;
            } else {
                let dt_usec = now.duration_since(build.last_sample_at).as_micros() as u64;
                if dt_usec > 0 && stats.cpu_usage_usec >= build.last_cpu_usec {
                    let d_cpu = stats.cpu_usage_usec - build.last_cpu_usec;
                    build.cpu_usage_cores = d_cpu as f64 / dt_usec as f64;
                }
            }
            build.last_cpu_usec = stats.cpu_usage_usec;
            build.last_sample_at = now;
            build.memory_current_bytes = stats.memory_current_bytes;
        }
    }

    /// Kills all active jobs and removes the session cgroup hierarchy.
    async fn shutdown_all(&mut self) {
        for (_, mut build) in self.running_builds.drain() {
            build.cgroup.kill_all();
            if let Some(tx) = build.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
        for (_, mut dl) in self.running_downloads.drain() {
            if let Some(tx) = dl.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
        // Brief grace period for reaped workers to finish cleanup before removing parent cgroup.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        self.cgroup_mgr.shutdown();
    }

    /// Returns total cores currently reserved by running local builds.
    fn used_cores(&self) -> usize {
        self.running_builds
            .values()
            .map(|b| b.cores_allocated)
            .sum()
    }

    /// Appends a message to the system log buffer.
    fn log_system(&self, msg: String) {
        if let Ok(mut guard) = self.logs.write() {
            guard.push_system(msg);
        }
    }

    /// Builds and publishes a fresh `EngineSnapshot` for the TUI.
    fn publish_snapshot(&self) {
        let now = std::time::Instant::now();

        let targets: Vec<TargetView> = self
            .graph
            .targets
            .values()
            .map(|t| TargetView {
                drv_path: t.target.drv_path.clone(),
                name: t.target.short_name().to_owned(),
                status: t.status.clone(),
            })
            .collect();

        let mut running_builds_sorted: Vec<&RunningBuild> = self.running_builds.values().collect();
        running_builds_sorted.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.drv_path.cmp(&b.drv_path))
        });
        let active_builds: Vec<ActiveBuildView> = running_builds_sorted
            .into_iter()
            .map(|b| {
                let paused = self.paused || b.paused_individual;
                let active_paused = b
                    .paused_since
                    .map_or(std::time::Duration::ZERO, |s| now.duration_since(s));
                let elapsed_secs = now
                    .duration_since(b.started_at)
                    .saturating_sub(b.paused_total + active_paused)
                    .as_secs();
                ActiveBuildView {
                    drv_path: b.drv_path.clone(),
                    name: b.name.clone(),
                    profile: b.profile,
                    cores_limit: b.cgroup.cores(),
                    memory_max_bytes: b.cgroup.memory_max_bytes(),
                    cpu_usage_cores: b.cpu_usage_cores,
                    memory_current_bytes: b.memory_current_bytes,
                    elapsed_secs,
                    paused,
                }
            })
            .collect();

        let mut running_dls_sorted: Vec<&RunningDownload> =
            self.running_downloads.values().collect();
        running_dls_sorted.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.store_path.cmp(&b.store_path))
        });
        let active_downloads: Vec<ActiveDownloadView> = running_dls_sorted
            .into_iter()
            .map(|d| ActiveDownloadView {
                store_path: d.store_path.clone(),
                name: d.name.clone(),
                substituter: d.substituter.clone(),
                file_size: d.file_size,
                elapsed_secs: now.duration_since(d.started_at).as_secs(),
            })
            .collect();
        let ready_set: std::collections::HashSet<String> = self
            .graph
            .ready_builds()
            .into_iter()
            .map(|(p, _)| p)
            .collect();

        let mut pending_builds = Vec::new();
        let mut failed_jobs = Vec::new();
        let mut completed_builds_count = 0;
        for node in self.graph.drvs.values() {
            match &node.status {
                NodeStatus::Pending => {
                    if let DrvPlan::Buildable { profile, .. } = &node.plan {
                        pending_builds.push(PendingBuildView {
                            name: node.name.clone(),
                            profile: *profile,
                            cores_needed: self.config.effective_cores(*profile),
                            ready: ready_set.contains(&node.drv_path),
                        });
                    }
                }
                NodeStatus::Completed => {
                    if matches!(node.plan, DrvPlan::Buildable { .. }) {
                        completed_builds_count += 1;
                    }
                }
                NodeStatus::Failed(err) => {
                    if let DrvPlan::Buildable { profile, .. } = &node.plan {
                        failed_jobs.push(FailedJobView {
                            key: node.drv_path.clone(),
                            name: node.name.clone(),
                            is_build: true,
                            profile: Some(*profile),
                            error: err.clone(),
                        });
                    }
                }
                NodeStatus::Running => {}
            }
        }
        for dl in self.graph.downloads.values() {
            if let NodeStatus::Failed(err) = &dl.status {
                failed_jobs.push(FailedJobView {
                    key: dl.store_path.clone(),
                    name: dl.name.clone(),
                    is_build: false,
                    profile: None,
                    error: err.clone(),
                });
            }
        }
        pending_builds.sort_by(|a, b| b.ready.cmp(&a.ready).then_with(|| a.name.cmp(&b.name)));
        failed_jobs.sort_by(|a, b| {
            b.is_build
                .cmp(&a.is_build)
                .then_with(|| a.name.cmp(&b.name))
        });
        let failed_count = failed_jobs.len();
        let pending_downloads_count = self
            .graph
            .downloads
            .values()
            .filter(|d| d.status == NodeStatus::Pending)
            .count();
        let completed_downloads_count = self
            .graph
            .downloads
            .values()
            .filter(|d| d.status == NodeStatus::Completed)
            .count();

        let snapshot = EngineSnapshot {
            total_cores: self.config.total_cores,
            used_cores: self.used_cores(),
            big_parallel_cores: self.config.effective_cores(ProfileKind::BigParallel),
            default_cores: self.config.effective_cores(ProfileKind::Default),
            max_downloads: self.config.max_downloads,
            targets,
            active_builds,
            active_downloads,
            pending_builds,
            failed_jobs,
            pending_downloads_count,
            completed_builds_count,
            completed_downloads_count,
            failed_count,
            paused: self.paused,
        };

        let _ = self.snapshot_tx.send(snapshot);
    }
}

/// Pure scheduling policy selecting which ready builds fit inside the remaining core budget.
///
/// Sorts candidates by descending `effective_cores` so wide builds get first chance at free
/// capacity while still allowing smaller builds to backfill leftover cores.
pub(crate) fn pick_next_builds(
    ready: &[(String, ProfileKind)],
    config: &AppConfig,
    used_cores: usize,
    running_by_profile: (usize, usize),
) -> Vec<(String, ProfileKind)> {
    let mut candidates: Vec<(String, ProfileKind, usize)> = ready
        .iter()
        .map(|(drv, prof)| (drv.clone(), *prof, config.effective_cores(*prof)))
        .collect();
    candidates.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let mut available = config.total_cores.saturating_sub(used_cores);
    let (mut running_bp, mut running_def) = running_by_profile;
    let mut picked = Vec::new();

    for (drv, profile, needed) in candidates {
        if needed > available {
            continue;
        }
        let current_for_profile = match profile {
            ProfileKind::BigParallel => running_bp,
            ProfileKind::Default => running_def,
        };
        if let Some(max_jobs) = config.profile(profile).max_jobs
            && current_for_profile >= max_jobs
        {
            continue;
        }

        available -= needed;
        match profile {
            ProfileKind::BigParallel => running_bp += 1,
            ProfileKind::Default => running_def += 1,
        }
        picked.push((drv, profile));
    }

    picked
}

/// Spawns `nix-store --realise <drv>` enrolled into `job_cgroup` and streams its output to `logs`.
async fn run_build_process(
    drv_path: &str,
    cores: usize,
    job_cgroup: JobCgroup,
    mut cancel_rx: tokio::sync::oneshot::Receiver<()>,
    logs: Arc<RwLock<LogStore>>,
) -> JobOutcome {
    let mut cmd = tokio::process::Command::new("nix-store");
    cmd.args([
        "--realise",
        drv_path,
        "--max-jobs",
        "1",
        "--cores",
        &cores.to_string(),
        "--option",
        "builders",
        "",
        "--option",
        "substitute",
        "false",
    ])
    .env("NIX_REMOTE", "local")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());

    let procs_cstr = job_cgroup.procs_cstr().clone();
    // SAFETY: `attach_self_to_cgroup` uses only async-signal-safe raw libc syscalls and stack memory.
    unsafe {
        cmd.pre_exec(move || crate::cgroup::attach_self_to_cgroup(&procs_cstr));
    }

    let mut child = match cmd
        .spawn()
        .with_context(|| format!("failed to spawn nix-store for {drv_path}"))
    {
        Ok(c) => c,
        Err(e) => return JobOutcome::Failed(e.to_string()),
    };

    let stdout_task = child
        .stdout
        .take()
        .map(|out| spawn_log_reader(out, drv_path.to_owned(), Arc::clone(&logs)));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| spawn_log_reader(err, drv_path.to_owned(), Arc::clone(&logs)));

    let outcome = tokio::select! {
        _ = &mut cancel_rx => {
            job_cgroup.kill_all();
            let _ = child.wait().await;
            JobOutcome::Cancelled
        }
        status = child.wait() => {
            match status {
                Ok(s) if s.success() => JobOutcome::Succeeded,
                Ok(s) => JobOutcome::Failed(format!("exited with {s}")),
                Err(e) => JobOutcome::Failed(e.to_string()),
            }
        }
    };

    if let Some(t) = stdout_task {
        let _ = t.await;
    }
    if let Some(t) = stderr_task {
        let _ = t.await;
    }
    outcome
}

/// Spawns `nix-store --realise <store_path> --option max-jobs 0` to fetch from substituters only.
async fn run_download_process(
    store_path: &str,
    mut cancel_rx: tokio::sync::oneshot::Receiver<()>,
    logs: Arc<RwLock<LogStore>>,
) -> JobOutcome {
    let mut cmd = tokio::process::Command::new("nix-store");
    cmd.args([
        "--realise",
        store_path,
        "--option",
        "max-jobs",
        "0",
        "--option",
        "builders",
        "",
    ])
    .env("NIX_REMOTE", "local")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return JobOutcome::Failed(e.to_string()),
    };

    let stderr_task = child
        .stderr
        .take()
        .map(|err| spawn_log_reader(err, store_path.to_owned(), Arc::clone(&logs)));

    let outcome = tokio::select! {
        _ = &mut cancel_rx => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            JobOutcome::Cancelled
        }
        status = child.wait() => {
            match status {
                Ok(s) if s.success() => JobOutcome::Succeeded,
                Ok(s) => JobOutcome::Failed(format!("download exited with {s}")),
                Err(e) => JobOutcome::Failed(e.to_string()),
            }
        }
    };

    if let Some(t) = stderr_task {
        let _ = t.await;
    }
    outcome
}

/// Streams lines from an async reader into `LogStore` under `job_key`.
fn spawn_log_reader<R>(
    reader: R,
    job_key: String,
    logs: Arc<RwLock<LogStore>>,
) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(mut guard) = logs.write() {
                guard.push_job(&job_key, line);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BuildProfile;

    fn test_config(total_cores: usize, bp_cores: usize, def_cores: usize) -> AppConfig {
        AppConfig {
            total_cores,
            max_downloads: 8,
            max_probes: 16,
            substituters: None,
            cgroup_root: std::path::PathBuf::from("/sys/fs/cgroup"),
            big_parallel: BuildProfile {
                cores: bp_cores,
                max_jobs: None,
                memory_max_bytes: None,
            },
            default_profile: BuildProfile {
                cores: def_cores,
                max_jobs: None,
                memory_max_bytes: None,
            },
        }
    }

    #[test]
    fn budget_scheduler_packs_within_total_cores() {
        let cfg = test_config(16, 1, 16);
        let ready = vec![
            ("/nix/store/a.drv".to_owned(), ProfileKind::BigParallel),
            ("/nix/store/b.drv".to_owned(), ProfileKind::Default),
            ("/nix/store/c.drv".to_owned(), ProfileKind::BigParallel),
        ];

        // With 0 used cores, the 16-core default job fits and takes all 16 cores.
        let picked = pick_next_builds(&ready, &cfg, 0, (0, 0));
        assert_eq!(
            picked,
            vec![("/nix/store/b.drv".to_owned(), ProfileKind::Default)]
        );

        // With 14 used cores, 2 cores remain -> both 1-core big-parallel jobs fit.
        let picked2 = pick_next_builds(&ready, &cfg, 14, (0, 0));
        assert_eq!(
            picked2,
            vec![
                ("/nix/store/a.drv".to_owned(), ProfileKind::BigParallel),
                ("/nix/store/c.drv".to_owned(), ProfileKind::BigParallel),
            ]
        );
    }

    #[test]
    fn budget_scheduler_respects_profile_max_jobs() {
        let mut cfg = test_config(16, 2, 4);
        cfg.big_parallel.max_jobs = Some(1);
        let ready = vec![
            ("/nix/store/a.drv".to_owned(), ProfileKind::BigParallel),
            ("/nix/store/b.drv".to_owned(), ProfileKind::BigParallel),
            ("/nix/store/c.drv".to_owned(), ProfileKind::Default),
        ];

        let picked = pick_next_builds(&ready, &cfg, 0, (0, 0));
        assert_eq!(
            picked,
            vec![
                ("/nix/store/c.drv".to_owned(), ProfileKind::Default),
                ("/nix/store/a.drv".to_owned(), ProfileKind::BigParallel),
            ]
        );
    }
}
