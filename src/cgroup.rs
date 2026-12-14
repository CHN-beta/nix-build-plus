//! Linux cgroup v2 controller for enforcing per-build CPU quotas and atomic cancellation.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

/// Default CFS bandwidth period in microseconds (100 ms).
pub(crate) const CPU_PERIOD_US: u64 = 100_000;

/// Live resource usage snapshot read from a job's cgroup v2 control files.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CgroupStats {
    /// Cumulative CPU time consumed in microseconds (`cpu.stat` -> `usage_usec`).
    pub(crate) cpu_usage_usec: u64,
    /// Current memory usage in bytes (`memory.current`).
    pub(crate) memory_current_bytes: u64,
}

/// Manages the dedicated cgroup v2 hierarchy owned by this `nix-build-plus` process.
#[derive(Debug, Clone)]
pub(crate) struct CgroupManager {
    session_dir: PathBuf,
    memory_enabled: bool,
}

/// Handle to an individual build job's leaf cgroup v2 directory.
#[derive(Debug, Clone)]
pub(crate) struct JobCgroup {
    dir: PathBuf,
    procs_cstr: CString,
    cores: usize,
    memory_max_bytes: Option<u64>,
}

impl CgroupManager {
    /// Initializes `/sys/fs/cgroup/nix-build-plus-<pid>` and enables `+cpu` (and `+memory` if requested).
    pub(crate) fn init(cgroup_root: &Path, enable_memory: bool) -> anyhow::Result<Self> {
        let controllers_path = cgroup_root.join("cgroup.controllers");
        let controllers = std::fs::read_to_string(&controllers_path).with_context(|| {
            format!(
                "cgroup v2 unified hierarchy not available at {} (missing cgroup.controllers)",
                cgroup_root.display()
            )
        })?;

        if !controllers.split_whitespace().any(|c| c == "cpu") {
            anyhow::bail!(
                "cgroup v2 'cpu' controller is not available in {}",
                controllers_path.display()
            );
        }

        let has_memory = enable_memory && controllers.split_whitespace().any(|c| c == "memory");

        // Ensure parent subtree_control delegates cpu (and memory if needed) to our session dir.
        let parent_subtree = cgroup_root.join("cgroup.subtree_control");
        let _ = std::fs::write(&parent_subtree, "+cpu");
        if has_memory {
            let _ = std::fs::write(&parent_subtree, "+memory");
        }

        let session_dir = cgroup_root.join(format!("nix-build-plus-{}", std::process::id()));
        if session_dir.exists() {
            let _ = kill_and_remove_dir(&session_dir);
        }
        std::fs::create_dir_all(&session_dir).with_context(|| {
            format!(
                "failed to create session cgroup directory {}",
                session_dir.display()
            )
        })?;

        let subtree_path = session_dir.join("cgroup.subtree_control");
        std::fs::write(&subtree_path, "+cpu").with_context(|| {
            format!(
                "failed to enable +cpu controller in {}",
                subtree_path.display()
            )
        })?;

        let memory_enabled = if has_memory {
            std::fs::write(&subtree_path, "+memory").is_ok()
        } else {
            false
        };

        Ok(Self {
            session_dir,
            memory_enabled,
        })
    }

    /// Creates a leaf cgroup for a single build job and configures `cpu.max` (and optional `memory.max`).
    pub(crate) fn create_job_cgroup(
        &self,
        job_id: u64,
        short_name: &str,
        cores: usize,
        memory_max_bytes: Option<u64>,
    ) -> anyhow::Result<JobCgroup> {
        let sanitized: String = short_name
            .chars()
            .take(32)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dir = self.session_dir.join(format!("job-{job_id}-{sanitized}"));
        std::fs::create_dir(&dir)
            .with_context(|| format!("failed to create job cgroup {}", dir.display()))?;

        let cpu_max_val = format_cpu_max(cores);
        std::fs::write(dir.join("cpu.max"), &cpu_max_val).with_context(|| {
            format!(
                "failed to write cpu.max='{cpu_max_val}' in {}",
                dir.display()
            )
        })?;

        if let Some(mem_bytes) = memory_max_bytes
            && self.memory_enabled
        {
            let _ = std::fs::write(dir.join("memory.max"), mem_bytes.to_string());
        }

        let procs_path = dir.join("cgroup.procs");
        let procs_cstr = CString::new(procs_path.to_string_lossy().as_bytes())
            .context("job cgroup.procs path contains interior NUL")?;

        Ok(JobCgroup {
            dir,
            procs_cstr,
            cores,
            memory_max_bytes,
        })
    }

    /// Cleans up all remaining child cgroups and removes the session cgroup directory.
    pub(crate) fn shutdown(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.session_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let _ = kill_and_remove_dir(&path);
                }
            }
        }
        let _ = std::fs::remove_dir(&self.session_dir);
    }
}

impl JobCgroup {
    /// Returns the configured core limit for this cgroup.
    pub(crate) fn cores(&self) -> usize {
        self.cores
    }

    /// Returns the optional memory limit in bytes.
    pub(crate) fn memory_max_bytes(&self) -> Option<u64> {
        self.memory_max_bytes
    }

    /// Returns the pre-allocated NUL-terminated path to `cgroup.procs` for async-signal-safe `pre_exec`.
    pub(crate) fn procs_cstr(&self) -> &CString {
        &self.procs_cstr
    }

    /// Atomically kills every process in this cgroup using `cgroup.kill`, falling back to `SIGKILL`.
    pub(crate) fn kill_all(&self) {
        kill_cgroup_procs(&self.dir);
    }

    /// Freezes (`true`) or thaws (`false`) every process in this cgroup via `cgroup.freeze`,
    /// falling back to `SIGSTOP`/`SIGCONT` if `cgroup.freeze` is unavailable.
    pub(crate) fn set_frozen(&self, frozen: bool) -> std::io::Result<()> {
        let freeze_file = self.dir.join("cgroup.freeze");
        let val = if frozen { "1" } else { "0" };
        match std::fs::write(&freeze_file, val) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let sig = if frozen { libc::SIGSTOP } else { libc::SIGCONT };
                signal_cgroup_procs(&self.dir, sig);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Reads current CPU and memory statistics from `cpu.stat` and `memory.current`.
    pub(crate) fn read_stats(&self) -> CgroupStats {
        let mut stats = CgroupStats::default();
        if let Ok(cpu_stat) = std::fs::read_to_string(self.dir.join("cpu.stat")) {
            stats.cpu_usage_usec = parse_cpu_usage_usec(&cpu_stat).unwrap_or(0);
        }
        if let Ok(mem_cur) = std::fs::read_to_string(self.dir.join("memory.current")) {
            stats.memory_current_bytes = mem_cur.trim().parse::<u64>().unwrap_or(0);
        }
        stats
    }

    /// Kills any lingering processes and removes the job cgroup directory.
    pub(crate) fn cleanup(&self) {
        let _ = kill_and_remove_dir(&self.dir);
    }
}

/// Formats the cgroup v2 `cpu.max` value `<quota_us> <period_us>` for `cores` logical CPUs.
pub(crate) fn format_cpu_max(cores: usize) -> String {
    let clamped = cores.max(1) as u64;
    let quota_us = clamped.saturating_mul(CPU_PERIOD_US);
    format!("{quota_us} {CPU_PERIOD_US}")
}

/// Parses `usage_usec` from cgroup v2 `cpu.stat` content.
pub(crate) fn parse_cpu_usage_usec(cpu_stat: &str) -> Option<u64> {
    for line in cpu_stat.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("usage_usec")
            && let Some(val) = parts.next()
        {
            return val.parse::<u64>().ok();
        }
    }
    None
}

/// Async-signal-safe helper called inside `Command::pre_exec` to enroll the child PID into a cgroup.
///
/// Uses only raw `libc` syscalls and stack buffers (no heap allocations or locks).
pub(crate) unsafe fn attach_self_to_cgroup(procs_cstr: &CString) -> std::io::Result<()> {
    // SAFETY: `procs_cstr` is a valid NUL-terminated path allocated before fork.
    let fd = unsafe { libc::open(procs_cstr.as_ptr(), libc::O_WRONLY) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let pid = unsafe { libc::getpid() };
    let mut buf = [0u8; 32];
    let len = format_i32_newline(pid, &mut buf);

    let written = unsafe { libc::write(fd, buf.as_ptr().cast::<libc::c_void>(), len) };
    let err = if written < 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    unsafe { libc::close(fd) };

    if let Some(e) = err {
        return Err(e);
    }
    Ok(())
}

/// Formats a positive `i32` PID followed by `\n` into a stack buffer without heap allocation.
fn format_i32_newline(mut n: i32, buf: &mut [u8; 32]) -> usize {
    if n <= 0 {
        buf[0] = b'0';
        buf[1] = b'\n';
        return 2;
    }
    let mut digits = [0u8; 16];
    let mut count = 0;
    while n > 0 {
        digits[count] = b'0' + (n % 10) as u8;
        n /= 10;
        count += 1;
    }
    for i in 0..count {
        buf[i] = digits[count - 1 - i];
    }
    buf[count] = b'\n';
    count + 1
}

/// Kills all processes inside `dir` via `cgroup.kill`, falling back to direct `SIGKILL`.
fn kill_cgroup_procs(dir: &Path) {
    let kill_file = dir.join("cgroup.kill");
    if std::fs::write(&kill_file, "1").is_ok() {
        // Ensure frozen cgroups are thawed after kill so tasks can be reaped cleanly.
        let _ = std::fs::write(dir.join("cgroup.freeze"), "0");
        return;
    }
    let _ = std::fs::write(dir.join("cgroup.freeze"), "0");
    signal_cgroup_procs(dir, libc::SIGKILL);
}

/// Sends `signal` to every PID listed in `<dir>/cgroup.procs`.
fn signal_cgroup_procs(dir: &Path, signal: i32) {
    if let Ok(procs) = std::fs::read_to_string(dir.join("cgroup.procs")) {
        for line in procs.lines() {
            if let Ok(pid) = line.trim().parse::<i32>()
                && pid > 0
            {
                // SAFETY: Sending signal to a PID listed in our own job cgroup.
                unsafe {
                    libc::kill(pid, signal);
                }
            }
        }
    }
}

/// Kills all processes in `dir` and retries `remove_dir` briefly while the kernel reaps tasks.
fn kill_and_remove_dir(dir: &Path) -> std::io::Result<()> {
    kill_cgroup_procs(dir);
    for _ in 0..20 {
        match std::fs::remove_dir(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(25)),
        }
    }
    std::fs::remove_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_cpu_max_quotas() {
        assert_eq!(format_cpu_max(1), "100000 100000");
        assert_eq!(format_cpu_max(16), "1600000 100000");
        assert_eq!(format_cpu_max(0), "100000 100000");
    }

    #[test]
    fn parses_cpu_stat_usage() {
        let sample = "usage_usec 1234567\nuser_usec 1000000\nsystem_usec 234567\n";
        assert_eq!(parse_cpu_usage_usec(sample), Some(1_234_567));
    }

    #[test]
    fn formats_pid_without_allocation() {
        let mut buf = [0u8; 32];
        let len = format_i32_newline(42195, &mut buf);
        assert_eq!(&buf[..len], b"42195\n");
    }
}
