//! `nix-build-plus` library root orchestrating config, cgroups, Nix probing, DAG engine, and TUI.

mod cgroup;
pub mod config;
mod engine;
mod graph;
mod nix;
mod tui;

/// Verifies that the current process is running as `root` (effective UID 0).
pub fn ensure_root() -> anyhow::Result<()> {
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        anyhow::bail!(
            "nix-build-plus must run as root (current euid={euid}) to manage cgroup v2 CPU limits and local Nix store builds. Re-run with `sudo`."
        );
    }
    Ok(())
}

/// Boots the scheduling engine and runs the interactive TUI until exit.
pub async fn run(cli: config::CliArgs) -> anyhow::Result<()> {
    ensure_root()?;
    let cfg = config::load_config(&cli)?;
    let (handle, engine_task) = engine::spawn_engine(cfg, cli.drvs).await?;
    let tui_res = tui::run_tui(handle).await;
    let _ = engine_task.await;
    tui_res
}
