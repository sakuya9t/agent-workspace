//! Reaching the queue when another daemon on this host keeps it.
//!
//! A session only knows its own daemon, and only that daemon knows the
//! session's token. So the session's daemon checks who is asking, then passes
//! the request on to the owner of the queue, with the secret from the owner's
//! lock file. Only this user's processes can read that file.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::queue::Caller;

pub const SECRET: &str = "x-asm-jobs-secret";
pub const NODE: &str = "x-asm-jobs-node";
pub const SESSION: &str = "x-asm-jobs-session";
pub const LABEL: &str = "x-asm-jobs-label";

/// What the owner writes into its lock file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Owner {
    pub url: String,
    pub secret: String,
    pub pid: u32,
}

impl Owner {
    pub fn read(path: &Path) -> Option<Owner> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    }

    /// Ask the owner on behalf of `caller`. `path` starts at `/api/jobs`.
    /// Returns its answer, whatever its status; `Err` when there was none.
    pub fn call(
        &self,
        caller: &Caller,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<(u16, Vec<u8>), String> {
        let mut req = ureq::AgentBuilder::new()
            .timeout(timeout)
            .build()
            .request(method, &format!("{}{path}", self.url))
            .set(SECRET, &self.secret)
            .set(NODE, &caller.node)
            .set(LABEL, &caller.label);
        if let Some(s) = &caller.session {
            req = req.set(SESSION, s);
        }
        let res = match body {
            Some(b) => req.set("Content-Type", "application/json").send_bytes(b),
            None => req.call(),
        };
        let res = match res {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r,
            Err(e) => {
                return Err(format!(
                    "the ASM daemon that keeps this host's job queue doesn't answer at {}: {e}",
                    self.url
                ))
            }
        };
        let status = res.status();
        let mut out = Vec::new();
        res.into_reader()
            .read_to_end(&mut out)
            .map_err(|e| format!("the job queue's answer broke off: {e}"))?;
        Ok((status, out))
    }
}
