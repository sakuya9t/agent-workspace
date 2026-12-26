//! What the queue reads from the machine, and the few things it does to it.
//!
//! One trait, so the queue's rules are tested against a fake. The real one
//! needs Linux with cgroup v2 and the user's systemd manager, and no root:
//! each job is a transient scope under that manager, whose files the user owns.

use anyhow::Result;

use super::admit::GpuNow;

/// The user's systemd manager, which every job's cgroup is under. When it
/// dies, they all do (docs/job-queue.md → When the user's systemd manager dies).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Manager {
    pub up: bool,
    /// New at every start.
    pub id: String,
    /// It is spared when memory runs out, and starts again if it dies.
    pub protected: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Group {
    pub pids: Vec<u32>,
    /// RAM the kernel can't take back: without file cache and the like.
    pub held: u64,
    pub cpu_us: u64,
    /// Processes the kernel killed for want of memory.
    pub oom_kills: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuUse {
    pub pid: u32,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcInfo {
    pub pid: u32,
    pub command: String,
    pub age_ms: i64,
    pub rss: u64,
}

pub trait Host: Send + Sync {
    /// Total and available RAM, in bytes.
    fn memory(&self) -> Result<(u64, u64)>;
    fn cpus(&self) -> u32;
    fn gpus(&self) -> Vec<GpuNow>;
    /// GPU memory by process.
    fn gpu_use(&self) -> Vec<GpuUse>;
    fn manager(&self) -> Manager;
    /// The cgroup a process is in, like `/user.slice/…/x.scope`.
    fn cgroup_of(&self, pid: u32) -> Option<String>;
    /// `None` once the cgroup is gone or empty.
    fn group(&self, cgroup: &str) -> Option<Group>;
    /// When the process started; `None` when there is none (or a zombie).
    fn started(&self, pid: u32) -> Option<u64>;
    fn process(&self, pid: u32) -> Option<ProcInfo>;
    fn terminate(&self, pids: &[u32]);
    fn kill_group(&self, cgroup: &str);
    fn set_ceiling(&self, unit: &str, bytes: u64) -> Result<()>;
    /// Whether systemd says the scope was ended by the kernel for want of
    /// memory. Also clears the failed scope away.
    fn ended_by_oom(&self, unit: &str) -> bool;
    /// Be rid of a scope whose job never started. When `job run` is killed
    /// while systemd makes the scope, it stays: as failed, or as running with
    /// no process in it, for good.
    fn drop_scope(&self, unit: &str);
}

#[cfg(target_os = "linux")]
pub use linux::LinuxHost;

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Context, Result};
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    use super::*;

    const CGROUPS: &str = "/sys/fs/cgroup";
    /// `USER_HZ`: 100 on every Linux architecture Rust's std supports.
    const TICKS_PER_SEC: u64 = 100;

    pub struct LinuxHost {
        uid: u32,
        nvidia: bool,
    }

    impl LinuxHost {
        /// Refused where the queue couldn't hold a job to its size.
        pub fn new() -> Result<LinuxHost> {
            if !Path::new(CGROUPS).join("cgroup.controllers").exists() {
                bail!("this host has no cgroup v2");
            }
            let uid = std::fs::metadata("/proc/self").context("reading /proc")?.uid();
            run("systemctl", &["--version"], Duration::from_secs(5))
                .context("this host has no systemd")?;
            let nvidia = run("nvidia-smi", &["-L"], Duration::from_secs(10)).is_ok();
            Ok(LinuxHost { uid, nvidia })
        }
    }

    impl Host for LinuxHost {
        fn memory(&self) -> Result<(u64, u64)> {
            let text = std::fs::read_to_string("/proc/meminfo")?;
            let get = |key: &str| {
                field(&text, key)
                    .map(|kb| kb * 1024)
                    .ok_or_else(|| anyhow!("no {key} in /proc/meminfo"))
            };
            Ok((get("MemTotal:")?, get("MemAvailable:")?))
        }

        fn cpus(&self) -> u32 {
            std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
        }

        fn gpus(&self) -> Vec<GpuNow> {
            if !self.nvidia {
                return Vec::new();
            }
            let args = [
                "--query-gpu=uuid,name,memory.total,memory.free",
                "--format=csv,noheader,nounits",
            ];
            match run("nvidia-smi", &args, Duration::from_secs(10)) {
                Ok(out) => out.lines().filter_map(parse_gpu).collect(),
                Err(e) => {
                    tracing::warn!("can't read the GPUs: {e:#}");
                    Vec::new()
                }
            }
        }

        fn gpu_use(&self) -> Vec<GpuUse> {
            if !self.nvidia {
                return Vec::new();
            }
            let args = [
                "--query-compute-apps=pid,used_memory",
                "--format=csv,noheader,nounits",
            ];
            run("nvidia-smi", &args, Duration::from_secs(10))
                .map(|out| out.lines().filter_map(parse_gpu_use).collect())
                .unwrap_or_default()
        }

        fn manager(&self) -> Manager {
            // Asked of the system's manager, which answers while the user's
            // is down.
            let unit = format!("user@{}.service", self.uid);
            let args = [
                "show",
                &unit,
                "-p",
                "ActiveState,InvocationID,OOMScoreAdjust,Restart",
            ];
            match run("systemctl", &args, Duration::from_secs(5)) {
                Ok(out) => parse_manager(&out),
                Err(e) => {
                    tracing::warn!("can't ask systemd about {unit}: {e:#}");
                    Manager::default()
                }
            }
        }

        fn cgroup_of(&self, pid: u32) -> Option<String> {
            std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
                .ok()?
                .lines()
                .find_map(|l| l.strip_prefix("0::"))
                .map(str::to_owned)
        }

        fn group(&self, cgroup: &str) -> Option<Group> {
            let dir = group_dir(cgroup)?;
            let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
            let mut pids = Vec::new();
            collect_pids(&dir, 0, &mut pids);
            if pids.is_empty() {
                return None;
            }
            let stat = read("memory.stat");
            let part = |k: &str| field(&stat, k).unwrap_or(0);
            let current: u64 = read("memory.current").trim().parse().unwrap_or(0);
            let cache = part("file").saturating_sub(part("shmem")) + part("slab_reclaimable");
            Some(Group {
                pids,
                held: current.saturating_sub(cache),
                cpu_us: field(&read("cpu.stat"), "usage_usec").unwrap_or(0),
                oom_kills: field(&read("memory.events"), "oom_kill").unwrap_or(0),
            })
        }

        fn started(&self, pid: u32) -> Option<u64> {
            let (state, start) = parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
            (state != 'Z' && state != 'X').then_some(start)
        }

        fn process(&self, pid: u32) -> Option<ProcInfo> {
            let start = self.started(pid)?;
            let up: f64 = std::fs::read_to_string("/proc/uptime")
                .ok()?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let command = String::from_utf8_lossy(&raw)
                .split('\0')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            Some(ProcInfo {
                pid,
                command,
                age_ms: ((up - start as f64 / TICKS_PER_SEC as f64).max(0.0) * 1000.0) as i64,
                rss: field(&status, "VmRSS:").unwrap_or(0) * 1024,
            })
        }

        fn terminate(&self, pids: &[u32]) {
            for &pid in pids {
                if let Ok(pid) = i32::try_from(pid) {
                    let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
                }
            }
        }

        fn kill_group(&self, cgroup: &str) {
            let Some(dir) = group_dir(cgroup) else { return };
            // Kills the whole tree at once; a fork can't slip past it.
            if std::fs::write(dir.join("cgroup.kill"), "1").is_err() {
                let mut pids = Vec::new();
                collect_pids(&dir, 0, &mut pids);
                for pid in pids.into_iter().filter_map(|p| i32::try_from(p).ok()) {
                    let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
                }
            }
        }

        fn set_ceiling(&self, unit: &str, bytes: u64) -> Result<()> {
            let scope = format!("{unit}.scope");
            let max = format!("MemoryMax={bytes}");
            let args = ["--user", "set-property", "--runtime", &scope, &max];
            run("systemctl", &args, Duration::from_secs(5)).map(|_| ())
        }

        fn drop_scope(&self, unit: &str) {
            let scope = format!("{unit}.scope");
            // Each fails where the other is what was needed, or neither was.
            for args in [
                &["--user", "stop", "--no-block", &scope][..],
                &["--user", "reset-failed", &scope],
            ] {
                let _ = run("systemctl", args, Duration::from_secs(5));
            }
        }

        fn ended_by_oom(&self, unit: &str) -> bool {
            let scope = format!("{unit}.scope");
            let args = ["--user", "show", &scope, "-p", "Result", "--value"];
            let result = run("systemctl", &args, Duration::from_secs(5)).unwrap_or_default();
            let result = result.trim();
            if !result.is_empty() && result != "success" {
                let _ = run(
                    "systemctl",
                    &["--user", "reset-failed", &scope],
                    Duration::from_secs(5),
                );
            }
            result == "oom-kill"
        }
    }

    /// The directory of one of our own job cgroups. The path comes from the
    /// journal and from `/proc`; anything else is refused, since what is found
    /// here may be killed.
    fn group_dir(cgroup: &str) -> Option<PathBuf> {
        let name = cgroup.rsplit('/').next()?;
        let ours = name.starts_with("asm-job-") && name.ends_with(".scope");
        (ours && cgroup.starts_with('/') && !cgroup.contains(".."))
            .then(|| PathBuf::from(format!("{CGROUPS}{cgroup}")))
    }

    fn collect_pids(dir: &Path, depth: usize, out: &mut Vec<u32>) {
        if let Ok(text) = std::fs::read_to_string(dir.join("cgroup.procs")) {
            out.extend(text.lines().filter_map(|l| l.parse::<u32>().ok()));
        }
        if depth >= 4 {
            return;
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                collect_pids(&e.path(), depth + 1, out);
            }
        }
    }

    /// Run a short command and return its stdout. One that hangs is killed.
    fn run(program: &str, args: &[&str], limit: Duration) -> Result<String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("running {program}"))?;
        let until = Instant::now() + limit;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{program} didn't answer within {limit:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut out = String::new();
        if let Some(mut pipe) = child.stdout.take() {
            pipe.read_to_string(&mut out)?;
        }
        if !status.success() {
            bail!("{program} {} failed ({status})", args.join(" "));
        }
        Ok(out)
    }

    /// The number after `key` at the start of a line.
    fn field(text: &str, key: &str) -> Option<u64> {
        text.lines().find_map(|l| {
            let mut words = l.split_whitespace();
            (words.next()? == key).then(|| words.next()?.parse().ok())?
        })
    }

    /// State and start time from `/proc/<pid>/stat`, read after the command
    /// name's last `)`.
    fn parse_stat(stat: &str) -> Option<(char, u64)> {
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut words = rest.split_whitespace();
        let state = words.next()?.chars().next()?;
        Some((state, words.nth(18)?.parse().ok()?))
    }

    fn parse_gpu(line: &str) -> Option<GpuNow> {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        let [uuid, name, total, free] = parts[..] else {
            return None;
        };
        Some(GpuNow {
            uuid: uuid.into(),
            name: name.into(),
            total: total.parse::<u64>().ok()? << 20,
            free: free.parse::<u64>().ok()? << 20,
        })
    }

    fn parse_gpu_use(line: &str) -> Option<GpuUse> {
        let (pid, used) = line.split_once(',')?;
        Some(GpuUse {
            pid: pid.trim().parse().ok()?,
            bytes: used.trim().parse::<u64>().ok()? << 20,
        })
    }

    fn parse_manager(out: &str) -> Manager {
        let get = |k: &str| {
            out.lines()
                .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
                .unwrap_or("")
        };
        let adjust: i64 = get("OOMScoreAdjust").parse().unwrap_or(0);
        Manager {
            up: get("ActiveState") == "active",
            id: get("InvocationID").into(),
            protected: adjust < 0 && !matches!(get("Restart"), "" | "no"),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_our_own_scopes_are_ever_looked_into() {
            assert!(group_dir("/user.slice/asm.slice/asm-job-1.scope").is_some());
            assert!(group_dir("/user.slice/user-1000.slice/session-3.scope").is_none());
            assert!(group_dir("/asm-job-1.scope/../../x/asm-job-2.scope").is_none());
            assert!(group_dir("").is_none());
        }

        #[test]
        fn what_the_kernel_and_the_tools_print_is_read() {
            assert_eq!(
                parse_stat("42 (a) b) S 1 42 42 0 -1 4194304 1 0 0 0 5 6 0 0 20 0 1 0 98765 0"),
                Some(('S', 98765))
            );
            let g = parse_gpu("GPU-1, NVIDIA GeForce RTX 3060, 12288, 9000").unwrap();
            assert_eq!((g.uuid.as_str(), g.total, g.free), ("GPU-1", 12 << 30, 9000 << 20));
            assert_eq!(
                parse_gpu_use("77, 512"),
                Some(GpuUse {
                    pid: 77,
                    bytes: 512 << 20
                })
            );
            assert_eq!(parse_gpu_use("77, [N/A]"), None);
            assert_eq!(field("file 5\nfile_mapped 7\n", "file"), Some(5));
        }

        #[test]
        fn a_manager_is_protected_by_both_settings_together() {
            let m = |adj: &str, restart: &str| {
                parse_manager(&format!(
                    "Restart={restart}\nOOMScoreAdjust={adj}\nActiveState=active\nInvocationID=abc\n"
                ))
            };
            assert!(m("-900", "on-failure").protected);
            assert!(!m("100", "on-failure").protected);
            assert!(!m("-900", "no").protected);
            assert_eq!(m("0", "no").id, "abc");
            assert!(!parse_manager("ActiveState=failed\n").up);
        }

        #[test]
        fn this_process_can_be_read() {
            let h = LinuxHost {
                uid: 0,
                nvidia: false,
            };
            let me = std::process::id();
            assert!(h.started(me).is_some());
            assert!(h.process(me).unwrap().rss > 0);
            let (total, free) = h.memory().unwrap();
            assert!(total > free && free > 0);
        }
    }
}
