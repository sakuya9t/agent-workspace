//! What the queue reads from the machine, and the few things it does to it.
//!
//! One trait, so the queue's rules are tested against a fake. The real one
//! needs Linux with cgroup v2 and the user's systemd manager, and no root:
//! each job is a transient scope under that manager, whose files the user owns.

use anyhow::Result;
use serde_json::{json, Value};

use super::admit::GpuNow;
use super::docker::{Container, DockerCommand, Tell};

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
    pub frozen: bool,
}

/// A service that runs under the user's systemd manager.
#[derive(Debug, Clone, PartialEq)]
pub struct Unit {
    pub cgroup: String,
    /// New at every start.
    pub run: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuUse {
    pub pid: u32,
    pub bytes: u64,
    /// The GPU it is on.
    pub gpu: String,
}

/// The time of one process.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProcUse {
    /// In seconds since the machine did.
    pub started_s: u64,
    /// Its own CPU time, without that of children that ended.
    pub cpu_us: u64,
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
    fn process_use(&self, pid: u32) -> Option<ProcUse>;
    /// RAM of one process that the kernel can't take back. What processes share
    /// counts in each.
    fn process_held(&self, pid: u32) -> u64;
    fn terminate(&self, pids: &[u32]);
    fn kill_group(&self, cgroup: &str);
    /// Past `high` the kernel slows the job down, at `max` it kills it.
    fn set_limits(&self, unit: &str, high: u64, max: u64) -> Result<()>;
    /// Stop every process of a job where it is, or let them go on.
    fn freeze(&self, cgroup: &str, on: bool) -> Result<()>;
    /// Whether systemd says the scope was ended by the kernel for want of
    /// memory. Also clears the failed scope away.
    fn ended_by_oom(&self, unit: &str) -> bool;
    /// Be rid of a scope whose job never started. When `job run` is killed
    /// while systemd makes the scope, it stays: as failed, or as running with
    /// no process in it, for good.
    fn drop_scope(&self, unit: &str);
    /// `None`: it doesn't run.
    fn unit(&self, name: &str) -> Result<Option<Unit>>;
    /// Returns once it has started again.
    fn restart_unit(&self, name: &str) -> Result<()>;
    /// Run a command of the user's to its end, for a minute or two at most.
    fn shell(&self, command: &str) -> Result<()>;
    /// Those of these processes, or of all, that are `docker` commands.
    fn docker_commands(&self, pids: Option<&[u32]>) -> Vec<DockerCommand>;
    /// The id and the cgroup of every container of Docker's. Cheap.
    fn containers_there(&self) -> Vec<(String, String)>;
    /// The containers that run, as Docker describes them.
    fn containers(&self) -> Result<Vec<Container>>;
    fn tell_container(&self, id: &str, what: Tell) -> Result<()>;
    /// The RAM a container may hold. `None`: it has no limit.
    fn container_limit(&self, cgroup: &str) -> Option<u64>;
    /// Let a container hold this much, and swap out nothing. Docker can raise it
    /// again, but not take it off.
    fn limit_container(&self, id: &str, max: u64) -> Result<()>;
    /// Whether the kernel killed a process in a container for want of memory
    /// after `since_ms`. Also of one that is gone.
    fn container_ran_out(&self, id: &str, since_ms: i64) -> bool;
    /// The status and the body of the answer.
    fn http(&self, method: &str, url: &str, body: Option<&Value>) -> Result<(u16, Vec<u8>)>;
}

#[cfg(target_os = "linux")]
pub use linux::{LinuxHost, Systemd};

#[cfg(target_os = "linux")]
mod linux {
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Context, Result};
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;

    use super::super::sessions::{Cgroups, KILL_FIRST};
    use super::*;

    const CGROUPS: &str = "/sys/fs/cgroup";
    /// `USER_HZ`: 100 on every Linux architecture Rust's std supports.
    const TICKS_PER_SEC: u64 = 100;

    pub struct LinuxHost {
        uid: u32,
        nvidia: bool,
        web: ureq::Agent,
    }

    /// A service answers from this machine, or is stuck.
    const ANSWER: Duration = Duration::from_secs(4);
    /// Its queue lists whole workflows.
    const MOST_BODY: u64 = 64 << 20;
    /// Only members of its group may ask it.
    const DOCKER: &str = "/var/run/docker.sock";
    const DOCKER_ANSWERS: Duration = Duration::from_secs(3);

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
            let web = ureq::AgentBuilder::new().timeout(ANSWER).build();
            Ok(LinuxHost { uid, nvidia, web })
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
                "--query-compute-apps=pid,used_memory,gpu_uuid",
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
            let dir = any_dir(cgroup)?;
            let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
            let mut pids = Vec::new();
            collect_pids(&dir, 0, &mut pids);
            if pids.is_empty() {
                return None;
            }
            Some(Group {
                pids,
                held: held_in(&dir).unwrap_or(0),
                cpu_us: field(&read("cpu.stat"), "usage_usec").unwrap_or(0),
                oom_kills: field(&read("memory.events"), "oom_kill").unwrap_or(0),
                frozen: read("cgroup.freeze").trim() == "1",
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

        fn process_use(&self, pid: u32) -> Option<ProcUse> {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (_, start) = parse_stat(&stat)?;
            // From the third field on, past a name that can have anything in it.
            let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace().skip(11);
            let mut ticks = || fields.next()?.parse::<u64>().ok();
            Some(ProcUse {
                started_s: start / TICKS_PER_SEC,
                cpu_us: (ticks()? + ticks()?) * (1_000_000 / TICKS_PER_SEC),
            })
        }

        fn process_held(&self, pid: u32) -> u64 {
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
            let kb = |key: &str| field(&status, key).unwrap_or(0);
            (kb("RssAnon:") + kb("RssShmem:")) * 1024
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

        fn set_limits(&self, unit: &str, high: u64, max: u64) -> Result<()> {
            let scope = format!("{unit}.scope");
            let (high, max) = (format!("MemoryHigh={high}"), format!("MemoryMax={max}"));
            let args = ["--user", "set-property", "--runtime", &scope, &high, &max];
            run("systemctl", &args, Duration::from_secs(5)).map(|_| ())
        }

        fn freeze(&self, cgroup: &str, on: bool) -> Result<()> {
            let dir = group_dir(cgroup).ok_or_else(|| anyhow!("{cgroup} isn't a job's"))?;
            std::fs::write(dir.join("cgroup.freeze"), if on { "1" } else { "0" })
                .with_context(|| format!("freezing or thawing {cgroup}"))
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

        fn unit(&self, name: &str) -> Result<Option<Unit>> {
            let args = ["--user", "show", name, "-p", "ActiveState,InvocationID,ControlGroup"];
            run("systemctl", &args, Duration::from_secs(5)).map(|out| parse_unit(&out))
        }

        fn restart_unit(&self, name: &str) -> Result<()> {
            run("systemctl", &["--user", "restart", name], Duration::from_secs(120)).map(|_| ())
        }

        fn shell(&self, command: &str) -> Result<()> {
            // Into a file: a program it leaves running may hold a pipe open.
            let path = std::env::temp_dir().join(format!("asm-start-{}", uuid::Uuid::new_v4()));
            let log = std::fs::File::create(&path)?;
            let mut sh = Command::new("sh");
            sh.args(["-c", command]).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
            let done = sh.spawn().map_err(Into::into).and_then(|mut c| wait(&mut c, Duration::from_secs(120)));
            let said = std::fs::read(&path).unwrap_or_default();
            let _ = std::fs::remove_file(&path);
            let status = done.with_context(|| format!("`{command}`"))?;
            if !status.success() {
                let said = String::from_utf8_lossy(&said);
                let last = said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("it said nothing");
                bail!("`{command}` failed ({status}): {}", last.trim());
            }
            Ok(())
        }

        fn docker_commands(&self, pids: Option<&[u32]>) -> Vec<DockerCommand> {
            let read = |pid: u32| {
                let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
                if !matches!(name.trim(), "docker" | "docker-compose") {
                    return None;
                }
                let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
                let text = String::from_utf8_lossy(&raw);
                let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap_or_default();
                Some(DockerCommand {
                    pid,
                    args: text.trim_end_matches('\0').split('\0').map(str::to_owned).collect(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    since_ms: crate::util::now_millis() - self.process(pid)?.age_ms,
                })
            };
            match pids {
                Some(pids) => pids.iter().filter_map(|&pid| read(pid)).collect(),
                None => names_in("/proc").iter().filter_map(|n| read(n.parse().ok()?)).collect(),
            }
        }

        fn containers_there(&self) -> Vec<(String, String)> {
            // Where Docker puts them with systemd, and without.
            let by_systemd = names_in(&format!("{CGROUPS}/system.slice")).into_iter().filter_map(|n| {
                let id = n.strip_prefix("docker-")?.strip_suffix(".scope")?;
                Some((id.to_owned(), format!("/system.slice/{n}")))
            });
            let by_itself = names_in(&format!("{CGROUPS}/docker")).into_iter().map(|n| (n.clone(), format!("/docker/{n}")));
            by_systemd
                .chain(by_itself)
                .filter(|(id, _)| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                .collect()
        }

        fn containers(&self) -> Result<Vec<Container>> {
            match docker("GET", "/containers/json", None).context("asking Docker")? {
                (200, body) => super::super::docker::parse(&body).context("reading Docker's list"),
                (status, _) => bail!("Docker answered {status}"),
            }
        }

        fn tell_container(&self, id: &str, what: Tell) -> Result<()> {
            let act = match what {
                Tell::End => "kill?signal=SIGTERM",
                Tell::Kill => "kill?signal=SIGKILL",
                Tell::Pause => "pause",
                Tell::GoOn => "unpause",
            };
            match docker("POST", &format!("/containers/{id}/{act}"), None)? {
                // It is gone, or as it was told to be.
                (200..=299 | 304 | 404 | 409, _) => Ok(()),
                (status, body) => bail!("Docker answered {status}: {}", String::from_utf8_lossy(&body).trim()),
            }
        }

        fn container_limit(&self, cgroup: &str) -> Option<u64> {
            Systemd.max(cgroup).flatten()
        }

        fn limit_container(&self, id: &str, max: u64) -> Result<()> {
            // Docker wants the limit of RAM and swap together to be no less.
            let body = json!({ "Memory": max, "MemorySwap": max }).to_string();
            match docker("POST", &format!("/containers/{id}/update"), Some(&body))? {
                // It is gone, or about to be.
                (200..=299 | 404 | 409, _) => Ok(()),
                (status, body) => bail!("Docker answered {status}: {}", String::from_utf8_lossy(&body).trim()),
            }
        }

        fn container_ran_out(&self, id: &str, since_ms: i64) -> bool {
            let at = |ms: i64| format!("{}.{:03}", ms / 1000, ms % 1000);
            let (since, until) = (at(since_ms), at(crate::util::now_millis()));
            // {"container":["<id>"],"event":["oom"]}
            let only = format!("%7B%22container%22%3A%5B%22{id}%22%5D%2C%22event%22%3A%5B%22oom%22%5D%7D");
            let path = format!("/events?since={since}&until={until}&filters={only}");
            // One line for each event.
            docker("GET", &path, None).is_ok_and(|(status, body)| status == 200 && !body.trim_ascii().is_empty())
        }

        fn http(&self, method: &str, url: &str, body: Option<&Value>) -> Result<(u16, Vec<u8>)> {
            let req = self.web.request(method, url);
            let res = match body {
                Some(body) => req.send_json(body),
                None => req.call(),
            };
            let res = match res {
                Ok(res) | Err(ureq::Error::Status(_, res)) => res,
                Err(e) => bail!("{e}"),
            };
            let (status, mut out) = (res.status(), Vec::new());
            res.into_reader().take(MOST_BODY).read_to_end(&mut out)?;
            Ok((status, out))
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

    /// The cgroups of sessions, under the user's systemd manager.
    pub struct Systemd;

    impl Cgroups for Systemd {
        fn of(&self, pid: u32) -> Option<String> {
            let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
            text.lines().find_map(|l| l.strip_prefix("0::")).map(str::to_owned)
        }

        fn make(&self, unit: &str, slice: &str, pid: u32, max: Option<u64>) -> Result<()> {
            let scope = format!("{unit}.scope");
            let (pid_arg, max_arg) = (pid.to_string(), max.unwrap_or(0).to_string());
            // Delegated, or systemd lets no more processes in later. It also
            // keeps systemd from ending the scope when one is killed in it.
            let mut props = vec![
                vec!["PIDs", "au", "1", &pid_arg],
                vec!["Slice", "s", slice],
                vec!["Description", "s", "An ASM session"],
                vec!["Delegate", "b", "true"],
                vec!["CollectMode", "s", "inactive-or-failed"],
            ];
            if max.is_some() {
                props.push(vec!["MemoryMax", "t", &max_arg]);
            }
            let count = props.len().to_string();
            let mut args = vec!["StartTransientUnit", "ssa(sv)a(sa(sv))", &scope, "fail", &count];
            args.extend(props.iter().flatten());
            args.push("0");
            to_systemd(&args)?;
            // It has only taken the order.
            let until = Instant::now() + Duration::from_secs(2);
            while !self.of(pid).is_some_and(|c| c.ends_with(&scope)) {
                if Instant::now() >= until {
                    bail!("systemd didn't move process {pid} into {scope}");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }

        fn join(&self, unit: &str, pids: &[u32]) -> Result<()> {
            let (scope, count) = (format!("{unit}.scope"), pids.len().to_string());
            let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
            let mut args = vec!["AttachProcessesToUnit", "ssau", &scope, "", &count];
            args.extend(pids.iter().map(String::as_str));
            to_systemd(&args)
        }

        fn held(&self, cgroup: &str) -> Option<u64> {
            held_in(&any_dir(cgroup)?)
        }

        fn max(&self, cgroup: &str) -> Option<Option<u64>> {
            let text = std::fs::read_to_string(any_dir(cgroup)?.join("memory.max")).ok()?;
            match text.trim() {
                "max" => Some(None),
                n => n.parse().ok().map(Some),
            }
        }

        fn set_max(&self, unit: &str, max: Option<u64>) -> Result<()> {
            let max = format!("MemoryMax={}", max.map_or("infinity".into(), |n| n.to_string()));
            let args = ["--user", "set-property", "--runtime", &format!("{unit}.scope"), &max];
            run("systemctl", &args, Duration::from_secs(5)).map(|_| ())
        }

        fn set_slice_max(&self, cgroup: &str, max: Option<u64>) -> Result<()> {
            // Written past systemd, which would be a program to start each time.
            // When systemd puts its own value back, the next look sees it.
            let name = cgroup.rsplit('/').next().unwrap_or_default();
            let dir = any_dir(cgroup).filter(|_| name.starts_with("asm-sessions") && name.ends_with(".slice"));
            let dir = dir.ok_or_else(|| anyhow!("{cgroup} isn't the sessions'"))?;
            std::fs::write(dir.join("memory.max"), max.map_or("max".into(), |n| n.to_string()))
                .with_context(|| format!("writing the limit of {cgroup}"))
        }

        fn events(&self, cgroup: &str, own: bool) -> Option<(u64, u64)> {
            let file = if own { "memory.events.local" } else { "memory.events" };
            let text = std::fs::read_to_string(any_dir(cgroup)?.join(file)).ok()?;
            Some((field(&text, "oom")?, field(&text, "oom_kill")?))
        }

        fn pids(&self, cgroup: &str) -> Vec<u32> {
            let mut pids = Vec::new();
            if let Some(dir) = any_dir(cgroup) {
                collect_pids(&dir, 0, &mut pids);
            }
            pids
        }

        fn started(&self, pid: u32) -> Option<u64> {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            Some(parse_stat(&stat)?.1 / TICKS_PER_SEC)
        }

        fn kill_first(&self, pid: u32) {
            // What it starts inherits it, and `job start` takes it back.
            let _ = std::fs::write(format!("/proc/{pid}/oom_score_adj"), KILL_FIRST);
        }
    }

    fn to_systemd(call: &[&str]) -> Result<()> {
        let mut args = vec![
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        ];
        args.extend(call);
        run("busctl", &args, Duration::from_secs(5)).map(|_| ())
    }

    /// RAM in a cgroup that the kernel can't take back.
    fn held_in(dir: &Path) -> Option<u64> {
        let current: u64 = std::fs::read_to_string(dir.join("memory.current")).ok()?.trim().parse().ok()?;
        let stat = std::fs::read_to_string(dir.join("memory.stat")).ok()?;
        let part = |k: &str| field(&stat, k).unwrap_or(0);
        let cache = part("file").saturating_sub(part("shmem")) + part("slab_reclaimable");
        Some(current.saturating_sub(cache))
    }

    /// The directory of one of our own job cgroups. The path comes from the
    /// journal and from `/proc`; anything else is refused, since what is found
    /// here may be killed or frozen.
    fn group_dir(cgroup: &str) -> Option<PathBuf> {
        let name = cgroup.rsplit('/').next()?;
        let ours = name.starts_with("asm-job-") && name.ends_with(".scope");
        any_dir(cgroup).filter(|_| ours)
    }

    /// Any cgroup's, to read.
    fn any_dir(cgroup: &str) -> Option<PathBuf> {
        (cgroup.len() > 1 && cgroup.starts_with('/') && !cgroup.contains(".."))
            .then(|| PathBuf::from(format!("{CGROUPS}{cgroup}")))
    }

    fn names_in(dir: &str) -> Vec<String> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.filter_map(|e| e.file_name().into_string().ok()).collect()
    }

    /// One request to Docker. In HTTP/1.0, so that the answer ends where the
    /// connection does.
    fn docker(method: &str, path: &str, json: Option<&str>) -> std::io::Result<(u16, Vec<u8>)> {
        let mut s = UnixStream::connect(DOCKER)?;
        s.set_read_timeout(Some(DOCKER_ANSWERS))?;
        s.set_write_timeout(Some(DOCKER_ANSWERS))?;
        let (kind, body) = json.map_or(("", ""), |j| ("Content-Type: application/json\r\n", j));
        write!(s, "{method} {path} HTTP/1.0\r\nHost: docker\r\n{kind}Content-Length: {}\r\n\r\n{body}", body.len())?;
        let mut out = Vec::new();
        s.take(MOST_BODY).read_to_end(&mut out)?;
        parse_answer(&out).ok_or_else(|| ErrorKind::InvalidData.into())
    }

    fn parse_answer(out: &[u8]) -> Option<(u16, Vec<u8>)> {
        let end = out.windows(4).position(|w| w == b"\r\n\r\n")?;
        let status = std::str::from_utf8(&out[..end]).ok()?.split_whitespace().nth(1)?.parse().ok()?;
        Some((status, out[end + 4..].to_vec()))
    }

    fn parse_unit(out: &str) -> Option<Unit> {
        let get = |k: &str| out.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).unwrap_or("");
        // Not while it starts or stops.
        (get("ActiveState") == "active" && !get("ControlGroup").is_empty()).then(|| Unit {
            cgroup: get("ControlGroup").into(),
            run: get("InvocationID").into(),
        })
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
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {program}"))?;
        let status = wait(&mut child, limit).with_context(|| program.to_string())?;
        let mut out = String::new();
        if let Some(mut pipe) = child.stdout.take() {
            pipe.read_to_string(&mut out)?;
        }
        if !status.success() {
            let mut why = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut why);
            }
            bail!("{program} {} failed ({status}): {}", args.join(" "), why.trim());
        }
        Ok(out)
    }

    fn wait(child: &mut Child, limit: Duration) -> Result<ExitStatus> {
        let until = Instant::now() + limit;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= until {
                let _ = child.kill();
                let _ = child.wait();
                bail!("no answer within {limit:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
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
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        let [pid, used, gpu] = parts[..] else { return None };
        Some(GpuUse {
            pid: pid.parse().ok()?,
            bytes: used.parse::<u64>().ok()? << 20,
            gpu: gpu.into(),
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
                parse_gpu_use("77, 512, GPU-1"),
                Some(GpuUse {
                    pid: 77,
                    bytes: 512 << 20,
                    gpu: "GPU-1".into()
                })
            );
            assert_eq!(parse_gpu_use("77, [N/A], GPU-1"), None);
            assert_eq!(
                parse_answer(b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n[]\n"),
                Some((200, b"[]\n".to_vec()))
            );
            assert_eq!(parse_answer(b"HTTP/1.0 200 OK\r\n"), None);
            let u = parse_unit("ControlGroup=/a/x.service\nInvocationID=i1\nActiveState=active\n").unwrap();
            assert_eq!((u.cgroup.as_str(), u.run.as_str()), ("/a/x.service", "i1"));
            assert_eq!(parse_unit("ControlGroup=/a/x.service\nInvocationID=i1\nActiveState=activating\n"), None);
            assert_eq!(parse_unit("ControlGroup=\nInvocationID=\nActiveState=inactive\n"), None);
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
                web: ureq::Agent::new(),
            };
            let me = std::process::id();
            assert!(h.started(me).is_some());
            assert!(h.process(me).unwrap().rss > 0);
            let (total, free) = h.memory().unwrap();
            assert!(total > free && free > 0);
        }
    }
}
