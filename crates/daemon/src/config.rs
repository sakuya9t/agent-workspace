use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use directories::ProjectDirs;

/// Runtime configuration and platform-specific directory resolution.
///
/// This is the seed of the Platform abstraction from the architecture doc:
/// data dir, config dir, and a per-user runtime dir (future sidecar sockets).
/// Which session backend the daemon drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// In-process native PTYs (default). PTYs die with the daemon.
    Native,
    /// Out-of-process `asmux` holder. Sessions survive daemon restart (adopt).
    Sidecar,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    /// Reserved platform dirs: `config_dir` for future config files,
    /// `runtime_dir` for per-user sidecar sockets. Created at resolve time.
    #[allow(dead_code)]
    pub config_dir: PathBuf,
    pub runtime_dir: PathBuf,
    /// Optional path to a built web client (client/dist) for packaged serving.
    pub static_dir: Option<PathBuf>,
    /// Selected session backend (`ASM_BACKEND=native|sidecar`, default native).
    pub backend: BackendKind,
    /// asmux UDS path (`ASMUX_SOCK` override, else `runtime_dir/asmux.sock`).
    pub asmux_socket: PathBuf,
    /// Auto-spawn asmux if its socket is dead (`ASM_ASMUX_AUTOSPAWN=0` disables,
    /// e.g. when asmux is a peer container the daemon only connects to).
    pub asmux_autospawn: bool,
    /// How long to wait for the holder's socket to appear before giving up
    /// (`ASM_ASMUX_WAIT_MS`, default 15000).
    ///
    /// A single connect attempt is wrong in both deployments: as a peer
    /// container asmux may still be starting, and locally the socket may be
    /// briefly absent. Dying on the first refused connect is what turned a
    /// missing socket into a hard boot failure on 2026-07-12.
    pub asmux_wait: Duration,
    /// Explicit asmux binary path (`ASM_ASMUX_BIN`); else a sibling of the
    /// daemon binary, else `asmux` on `PATH`.
    pub asmux_bin: Option<PathBuf>,
    /// Relay base URL to register outbound to (`ASM_RELAY_URL`, e.g.
    /// `wss://relay.example.com`). When set (with a key), the daemon dials the
    /// relay and serves relayed traffic on a loopback tunnel listener so it is
    /// reachable from behind NAT. See docs/connectivity-execution-plan.md.
    pub relay_url: Option<String>,
    /// Relay access key (`ASM_RELAY_KEY`). Required alongside `relay_url`.
    pub relay_key: Option<String>,
    /// Human label advertised to the relay and shown in clients
    /// (`ASM_NODE_LABEL`, default: hostname).
    pub node_label: String,
    /// The repo's `scripts/` dir (`ASM_SCRIPTS_DIR`, set by `scripts/start.sh`).
    /// With it the daemon can apply its saved startup config on request by
    /// running `apply-config.sh`; without it (a hand-started daemon) it cannot.
    pub scripts_dir: Option<PathBuf>,
    /// Enrollment token to use instead of the generated one
    /// (`ASM_ENROLLMENT_TOKEN`, from the saved startup config). Applied to the
    /// database at startup; unset keeps whatever token the database holds.
    pub enrollment_token: Option<String>,
    /// Egress-less downstreams this daemon bridges as a gateway
    /// (`ASM_RELAY_DOWNSTREAMS`, comma-separated `host:port`). Each is probed on
    /// `/health` for its `node_id`/`label`, then advertised to the relay so a
    /// client can reach it through this gateway (R4). Empty ⇒ a leaf node.
    pub relay_downstreams: Vec<String>,
    /// How often to re-probe each downstream's `/health`
    /// (`ASM_RELAY_PROBE_INTERVAL_MS`, default 5000).
    pub relay_probe_interval: Duration,
    /// Where the host's job queue is kept (see [`crate::jobs::paths`]).
    pub jobs: Option<crate::jobs::Paths>,
}

impl Config {
    pub fn resolve() -> Result<Self> {
        let bind: SocketAddr = std::env::var("ASM_BIND")
            .unwrap_or_else(|_| "127.0.0.1:4600".to_string())
            .parse()
            .context("invalid ASM_BIND address")?;

        let (data_dir, config_dir, runtime_dir) = match ProjectDirs::from("dev", "agentsm", "asm") {
            Some(dirs) => {
                let data = dirs.data_dir().to_path_buf();
                let config = dirs.config_dir().to_path_buf();
                // runtime_dir is None on macOS/Windows; fall back to data_dir/run.
                let runtime = dirs
                    .runtime_dir()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| data.join("run"));
                (data, config, runtime)
            }
            None => {
                let base = PathBuf::from(".asm");
                (base.join("data"), base.join("config"), base.join("run"))
            }
        };

        // Allow overrides (useful for tests and multi-instance dev).
        let default_data_dir = data_dir.clone();
        let data_dir = env_path("ASM_DATA_DIR").unwrap_or(data_dir);
        let own_data_dir = data_dir != default_data_dir;
        let config_dir = env_path("ASM_CONFIG_DIR").unwrap_or(config_dir);
        let runtime_dir = env_path("ASM_RUNTIME_DIR").unwrap_or(runtime_dir);
        let static_dir = env_path("ASM_STATIC_DIR");

        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("creating data dir {}", data_dir.display()))?;
        std::fs::create_dir_all(&config_dir)
            .with_context(|| format!("creating config dir {}", config_dir.display()))?;
        std::fs::create_dir_all(&runtime_dir)
            .with_context(|| format!("creating runtime dir {}", runtime_dir.display()))?;

        let backend = parse_backend(
            std::env::var_os("ASM_BACKEND")
                .map(|v| v.to_string_lossy().into_owned())
                .as_deref(),
        )?;
        let asmux_socket = env_path("ASMUX_SOCK").unwrap_or_else(|| runtime_dir.join("asmux.sock"));
        let asmux_autospawn = !matches!(std::env::var("ASM_ASMUX_AUTOSPAWN").as_deref(), Ok("0"));
        let asmux_wait = std::env::var("ASM_ASMUX_WAIT_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_millis(15_000));
        let asmux_bin = env_path("ASM_ASMUX_BIN");

        let relay_url = env_nonempty("ASM_RELAY_URL");
        let relay_key = env_nonempty("ASM_RELAY_KEY");
        let node_label = env_nonempty("ASM_NODE_LABEL").unwrap_or_else(hostname_label);
        let enrollment_token = env_nonempty("ASM_ENROLLMENT_TOKEN");
        let scripts_dir = env_path("ASM_SCRIPTS_DIR").filter(|p| !p.as_os_str().is_empty());
        if let Some(token) = &enrollment_token {
            // The LAN's only gate to enrolling: refuse a weak one outright
            // rather than quietly running with it (or with the old one).
            crate::startup_config::validate_value("ASM_ENROLLMENT_TOKEN", token)
                .map_err(|e| anyhow::anyhow!("invalid {e}"))?;
        }
        let relay_downstreams = env_nonempty("ASM_RELAY_DOWNSTREAMS")
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let relay_probe_interval = std::env::var("ASM_RELAY_PROBE_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_millis(5000));

        Ok(Self {
            bind,
            data_dir,
            config_dir,
            runtime_dir,
            static_dir,
            backend,
            asmux_socket,
            asmux_autospawn,
            asmux_wait,
            asmux_bin,
            relay_url,
            relay_key,
            node_label,
            enrollment_token,
            scripts_dir,
            relay_downstreams,
            relay_probe_interval,
            jobs: crate::jobs::paths(own_data_dir),
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("asm.sqlite3")
    }
}

/// `ASM_BACKEND` → [`BackendKind`]. Unset (or empty) keeps the documented
/// default; every other value must be one we recognise.
///
/// Rejecting is the point. This used to match `sidecar` and send *everything
/// else* to the in-process backend, so `ASM_BACKEND=sidcar` — or any other
/// typo — booted a green, healthy daemon that had quietly given up
/// restart-survival: the sessions it holds die with the process, and nobody
/// finds out until the restart that was supposed to adopt them. A deployment
/// that asks for a backend by name and gets a different one is a failure to
/// report, not a default to fall back on.
fn parse_backend(raw: Option<&str>) -> Result<BackendKind> {
    match raw.map(str::trim) {
        None | Some("") | Some("native") => Ok(BackendKind::Native),
        Some("sidecar") => Ok(BackendKind::Sidecar),
        Some(other) => bail!(
            "invalid ASM_BACKEND {other:?}: expected `native` or `sidecar` \
             (unset means `native`). Refusing to start rather than silently \
             running without session durability."
        ),
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).map(PathBuf::from)
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// Best-effort host label for the node (advertised to the relay / shown in the
/// client) when `ASM_NODE_LABEL` is unset.
fn hostname_label() -> String {
    env_nonempty("HOSTNAME")
        .or_else(|| env_nonempty("COMPUTERNAME"))
        .unwrap_or_else(|| "asm-node".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_or_empty_backend_keeps_the_documented_default() {
        assert_eq!(parse_backend(None).unwrap(), BackendKind::Native);
        assert_eq!(parse_backend(Some("")).unwrap(), BackendKind::Native);
        assert_eq!(parse_backend(Some("  ")).unwrap(), BackendKind::Native);
    }

    #[test]
    fn both_backends_are_selectable_by_name() {
        assert_eq!(parse_backend(Some("native")).unwrap(), BackendKind::Native);
        assert_eq!(parse_backend(Some("sidecar")).unwrap(), BackendKind::Sidecar);
        // Surrounding whitespace is an env-file artefact, not a typo.
        assert_eq!(
            parse_backend(Some(" sidecar ")).unwrap(),
            BackendKind::Sidecar
        );
    }

    #[test]
    fn a_typo_is_rejected_rather_than_silently_dropping_durability() {
        // The exact failure this guards: `sidcar` used to boot green as the
        // non-durable in-process backend.
        for bad in ["sidcar", "Sidecar", "asmux", "true", "1"] {
            let err = parse_backend(Some(bad)).unwrap_err().to_string();
            assert!(
                err.contains("invalid ASM_BACKEND") && err.contains(bad),
                "{bad:?} must be rejected by name, got: {err}"
            );
        }
    }
}
