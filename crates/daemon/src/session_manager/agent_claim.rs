//! Access for a session process that was never given a token: to the forum and
//! the job queue.
//!
//! A session gets `ASM_AGENT_TOKEN` in its environment when its process is
//! spawned ([`SessionManager::agent_access`]). A process the holder kept alive
//! across daemon restarts keeps the environment it started with. If a daemon
//! older than the forum started it, it has no token, and nothing outside it
//! can add one. Restarting it to get one would stop the agent's running work.
//!
//! So the CLIs, when it has no token, asks the daemon which session it
//! runs in (`POST /api/agent/claim`, with its own pid). The daemon follows the
//! process's parents in `/proc` up to a live session's root process and returns
//! that session's token, minting it if needed. Only loopback-trusted callers
//! may ask, and they already have the whole client API. The walk keeps
//! authorship right: a process outside every session gets no token.

use super::*;

/// How many parents to follow before giving up.
const MAX_DEPTH: usize = 64;

/// The session a process runs in, and the token that lets it post as it.
#[derive(Debug, Clone)]
pub struct AgentClaim {
    pub session_id: String,
    pub token: String,
}

/// Why a process was refused a token.
#[derive(Debug)]
pub enum ClaimError {
    /// The process doesn't descend from any running session's process.
    NoSession,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for ClaimError {
    fn from(e: anyhow::Error) -> Self {
        ClaimError::Failed(e)
    }
}

impl SessionManager {
    /// The session that process `pid` runs in, and that session's agent
    /// token. Blocking: it may ask the holder for its sessions' pids.
    pub fn claim_agent_access(&self, pid: u32) -> Result<AgentClaim, ClaimError> {
        let roots = self.session_roots();
        let Some(session_id) = session_of(pid, &roots, parent_of).cloned() else {
            return Err(ClaimError::NoSession);
        };
        if self.db.get_session(&session_id)?.is_none() {
            return Err(ClaimError::NoSession);
        }
        let token = self.db.agent_token(&session_id, now_millis())?;
        tracing::debug!(session = %session_id, pid, "a session process claimed its agent token");
        Ok(AgentClaim { session_id, token })
    }

    /// The session a process runs in, found by its parents, or by its cgroup
    /// once it detached from them. Where sessions have no cgroups of their own
    /// (`limits.rs`), a process that detached isn't found.
    pub fn session_of_process(&self, pid: u32) -> Result<Option<Session>> {
        match session_of(pid, &self.session_roots(), parent_of).cloned().or_else(|| session_by_cgroup_of(pid)) {
            Some(id) => self.db.get_session(&id),
            None => Ok(None),
        }
    }

    /// The session whose environment a process has, which most likely started
    /// it: what is left to go by once its parents are gone. Never enough to act
    /// as that session, because any process can be given any environment.
    pub fn session_by_environment(&self, pid: u32) -> Result<Option<Session>> {
        match session_in_environment_of(pid) {
            Some(id) => self.db.get_session(&id),
            None => Ok(None),
        }
    }

    /// The session that works in the folder that one of these is in. `None` if
    /// more than one does.
    pub fn session_by_folders(&self, folders: &[String]) -> Result<Option<Session>> {
        let mut all = self.db.list_sessions()?;
        all.retain(|s| {
            let root = Path::new(&s.working_directory);
            root.components().count() > 1 && folders.iter().any(|f| Path::new(f).starts_with(root))
        });
        let deepest = all.iter().map(|s| s.working_directory.len()).max();
        all.retain(|s| Some(s.working_directory.len()) == deepest);
        // Of those that share it, only one may still run.
        if all.len() > 1 {
            all.retain(|s| matches!(s.status, SessionStatus::Starting | SessionStatus::Running));
        }
        Ok(if all.len() == 1 { all.pop() } else { None })
    }

    /// The root process of every live session, by pid. An in-process session
    /// knows its own; a holder's sessions are listed by the holder, asked only
    /// when some live session needs it.
    pub(super) fn session_roots(&self) -> HashMap<u32, String> {
        let live: Vec<(String, Option<u32>)> = self
            .live
            .lock()
            .iter()
            .map(|(id, handle)| (id.clone(), handle.pid()))
            .collect();
        let mut roots = HashMap::new();
        let mut unknown = HashSet::new();
        for (id, pid) in live {
            match pid {
                Some(pid) => {
                    roots.insert(pid, id);
                }
                None => {
                    unknown.insert(id);
                }
            }
        }
        if unknown.is_empty() {
            return roots;
        }
        match self.backend.holder_list() {
            Ok(entries) => {
                for e in entries {
                    if e.alive && e.pid != 0 && unknown.contains(&e.id) {
                        roots.insert(e.pid, e.id);
                    }
                }
            }
            Err(e) => tracing::warn!("can't list the holder's sessions to place a process: {e:#}"),
        }
        roots
    }
}

/// The session whose root process is `pid` or one of its parents.
pub(super) fn session_of(
    pid: u32,
    roots: &HashMap<u32, String>,
    parent_of: impl Fn(u32) -> Option<u32>,
) -> Option<&String> {
    let mut pid = pid;
    for _ in 0..MAX_DEPTH {
        if let Some(id) = roots.get(&pid) {
            return Some(id);
        }
        match parent_of(pid) {
            Some(parent) if parent != 0 && parent != pid => pid = parent,
            _ => return None,
        }
    }
    None
}

/// The session whose cgroup a process is in.
pub(super) fn session_by_cgroup_of(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    crate::jobs::sessions::session_in(text.trim_end()).map(str::to_owned)
}

/// The session whose environment a process has.
pub(super) fn session_in_environment_of(pid: u32) -> Option<String> {
    // ASM's own programs have the environment of whichever session restarted
    // them. They aren't that session's to stop.
    let program = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if ["asmux", "asm-daemon"].contains(&program.trim()) {
        return None;
    }
    let environment = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    session_in(&environment).map(str::to_owned)
}

/// The session named in a `/proc/<pid>/environ`: `NAME=value`, each ended by a
/// NUL.
fn session_in(environment: &[u8]) -> Option<&str> {
    let id = environment.split(|b| *b == 0).find_map(|v| v.strip_prefix(b"ASM_SESSION_ID="))?;
    std::str::from_utf8(id).ok().filter(|id| !id.is_empty())
}

/// `pid`'s parent, as `/proc` has it now. `None` where there is no `/proc`.
pub(super) fn parent_of(pid: u32) -> Option<u32> {
    parse_ppid(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The parent pid in a `/proc/<pid>/stat` line: `pid (comm) state ppid …`.
/// The command name can hold spaces and parentheses, so the fields are read
/// after its last `)`.
fn parse_ppid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_is_read_from_an_environment() {
        assert_eq!(session_in(b"HOME=/h\0ASM_SESSION_ID=ab-12\0X=1\0"), Some("ab-12"));
        assert_eq!(session_in(b"NOT_ASM_SESSION_ID=ab\0ASM_SESSION_ID=\0"), None);
        assert_eq!(session_in(b""), None);
    }

    #[test]
    fn the_parent_is_read_past_a_command_name_with_parentheses() {
        assert_eq!(parse_ppid("4242 (bash) S 4100 4242 4100 0 -1"), Some(4100));
        assert_eq!(parse_ppid("77 (a) b (c)) R 12 77 12 0"), Some(12));
        assert_eq!(parse_ppid("77 (no close"), None);
    }

    #[test]
    fn a_process_belongs_to_the_nearest_session_root_above_it() {
        // 1 ← 10 (holder) ← 20 (session a) ← 30 (bash) ← 40 (cli)
        //                ← 21 (session b)
        let parents: HashMap<u32, u32> = [(10, 1), (20, 10), (21, 10), (30, 20), (40, 30)].into();
        let parent = |pid| parents.get(&pid).copied();
        let roots: HashMap<u32, String> = [(20, "a".to_string()), (21, "b".to_string())].into();

        assert_eq!(
            session_of(40, &roots, parent).map(String::as_str),
            Some("a")
        );
        assert_eq!(
            session_of(21, &roots, parent).map(String::as_str),
            Some("b")
        );
        assert_eq!(session_of(10, &roots, parent), None, "the holder itself");
        assert_eq!(
            session_of(99, &roots, parent),
            None,
            "a process /proc doesn't show"
        );
    }

    #[test]
    fn a_cycle_in_the_parents_ends_the_walk() {
        let roots: HashMap<u32, String> = [(5, "a".to_string())].into();
        assert_eq!(
            session_of(7, &roots, |p| Some(if p == 7 { 8 } else { 7 })),
            None
        );
    }
}
