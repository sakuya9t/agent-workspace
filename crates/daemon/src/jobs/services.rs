//! The shared services jobs send their work to, such as ComfyUI: which there
//! are, and how one is spoken to (docs/job-queue.md → Services).
//!
//! They are the user's to name, in `jobs.toml`:
//!
//! ```toml
//! [service.comfyui]
//! kind = "comfyui"
//! unit = "comfyui-headless.service"   # of the user's systemd manager
//! url = "http://127.0.0.1:8188"
//! start = "/path/to/comfyctl.sh start" # when systemd can't start it by name
//! ```

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use super::host::Host;
use super::units::parse_duration;

pub type Services = BTreeMap<String, Service>;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    /// The API it speaks. One so far.
    #[allow(dead_code)]
    kind: Kind,
    pub unit: String,
    pub url: String,
    /// The shell command that starts it. A transient unit is forgotten by
    /// systemd when it ends, so its name alone doesn't bring it back.
    #[serde(default)]
    pub start: Option<String>,
    /// The GPU it uses, by UUID. Only a host with several needs it.
    #[serde(default)]
    pub gpu: Option<String>,
    #[serde(default)]
    pub maintenance: Maintenance,
    /// Give up on a prompt nobody has seen after this long. `None`: never.
    #[serde(default, deserialize_with = "time")]
    pub unknown_release: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Comfyui,
}

/// Who may take a service out of use for a while.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Maintenance {
    #[default]
    Agents,
    /// Each time waits for the user to start it.
    User,
}

fn time<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<i64>, D::Error> {
    let text = String::deserialize(d)?;
    parse_duration(&text).map(Some).map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    service: Services,
}

pub fn read(text: &str) -> Result<Services, String> {
    let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut services = config.service;
    for (name, s) in &mut services {
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_@.".contains(c);
        if name.is_empty() || !name.chars().all(plain) {
            return Err(format!("`{name}` isn't a name for a service"));
        }
        if !s.unit.ends_with(".service") {
            return Err(format!("{name}: unit is the name of a systemd service, like x.service"));
        }
        if !s.url.starts_with("http://") && !s.url.starts_with("https://") {
            return Err(format!("{name}: url starts with http://"));
        }
        s.url.truncate(s.url.trim_end_matches('/').len());
    }
    Ok(services)
}

/// The service a job means. With several instances, `comfyui@big` and
/// `comfyui@small`, it has to say which.
pub fn pick(services: &Services, name: &str) -> Result<String, String> {
    if services.contains_key(name) {
        return Ok(name.into());
    }
    let family = format!("{name}@");
    let of_it: Vec<&str> = services.keys().filter(|k| k.starts_with(&family)).map(String::as_str).collect();
    match of_it[..] {
        [one] => Ok(one.into()),
        [] if services.is_empty() => Err(format!("`{name}` isn't a service the queue knows: none is set up here")),
        [] => {
            let all: Vec<&str> = services.keys().map(String::as_str).collect();
            Err(format!("`{name}` isn't a service the queue knows. There is {}", all.join(", ")))
        }
        _ => Err(format!("there are several: say which of {}", of_it.join(", "))),
    }
}

/// One piece of work in a service's own queue.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub id: String,
    /// Who sent it, as the client named itself.
    pub client: Option<String>,
    pub running: bool,
}

/// What became of a prompt a job sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fate {
    /// Not seen anywhere: never sent, refused, or still on its way.
    Unknown,
    /// In the service's queue.
    Accepted,
    Done,
    Failed,
    /// Gone from the service's queue, and not in its history: taken out, or over
    /// and its entry deleted.
    Removed,
    /// The service it was sent to is gone, or was started anew.
    Lost,
}

impl Fate {
    pub fn open(self) -> bool {
        matches!(self, Fate::Unknown | Fate::Accepted)
    }
}

impl Service {
    fn ask(&self, host: &dyn Host, method: &str, path: &str, body: Option<Value>) -> Result<Vec<u8>> {
        let (status, answer) = host.http(method, &format!("{}{path}", self.url), body.as_ref())?;
        if status != 200 {
            bail!("it answered {path} with {status}");
        }
        Ok(answer)
    }

    /// What it works on and what waits in it.
    pub fn queue(&self, host: &dyn Host) -> Result<Vec<Prompt>> {
        let v: Value = serde_json::from_slice(&self.ask(host, "GET", "/queue", None)?).context("reading its queue")?;
        let mut out = Vec::new();
        for (list, running) in [("queue_running", true), ("queue_pending", false)] {
            let items = v[list].as_array().with_context(|| format!("its queue has no {list}"))?;
            for p in items {
                out.push(Prompt {
                    id: p[1].as_str().context("a prompt without an id")?.into(),
                    client: p[3]["client_id"].as_str().map(str::to_owned),
                    running,
                });
            }
        }
        Ok(out)
    }

    /// How a prompt that isn't in the queue ended. Ask for the queue first: a
    /// prompt that ends between the two is then found here. `None`: it has
    /// never been seen.
    pub fn outcome(&self, host: &dyn Host, id: &str) -> Result<Option<Fate>> {
        if !plain_id(id) {
            return Ok(None);
        }
        let v: Value =
            serde_json::from_slice(&self.ask(host, "GET", &format!("/history/{id}"), None)?).context("reading its history")?;
        let Some(entry) = v.get(id) else { return Ok(None) };
        let done = entry["status"]["status_str"] == "success";
        Ok(Some(if done { Fate::Done } else { Fate::Failed }))
    }

    /// Take this one prompt out, whether it runs or waits. Never an interrupt
    /// without an id: that stops whoever's turn it is.
    pub fn cancel(&self, host: &dyn Host, id: &str) -> Result<()> {
        // From the waiting line first: it could be reached in between.
        self.ask(host, "POST", "/queue", Some(json!({ "delete": [id] })))?;
        self.ask(host, "POST", "/interrupt", Some(json!({ "prompt_id": id })))?;
        Ok(())
    }

    /// Let go of the models it keeps for later.
    pub fn free(&self, host: &dyn Host) -> Result<()> {
        let all = json!({ "unload_models": true, "free_memory": true });
        self.ask(host, "POST", "/free", Some(all)).map(|_| ())
    }
}

/// It goes into a URL.
fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_are_read_and_mistakes_are_named() {
        let s = read(
            "[service.comfyui]\nkind = \"comfyui\"\nunit = \"c.service\"\nurl = \"http://127.0.0.1:8188/\"\n\
             unknown_release = \"10m\"\nstart = \"ctl start\"\n",
        )
        .unwrap();
        let c = &s["comfyui"];
        assert_eq!((c.url.as_str(), c.unknown_release), ("http://127.0.0.1:8188", Some(600_000)));
        assert_eq!((c.maintenance, c.start.as_deref()), (Maintenance::Agents, Some("ctl start")));
        assert!(read("").unwrap().is_empty());
        for (text, says) in [
            ("[service.x]\nkind = \"comfyui\"\nunit = \"c\"\nurl = \"http://h\"", "unit"),
            ("[service.x]\nkind = \"comfyui\"\nunit = \"c.service\"\nurl = \"h\"", "http://"),
            ("[service.x]\nkind = \"comfyui\"\nunit = \"c.service\"\nurl = \"http://h\"\nunits = 2", "units"),
            ("[service.x]\nkind = \"other\"\nunit = \"c.service\"\nurl = \"http://h\"", "other"),
            ("[reserve]\nram = \"8G\"", "reserve"),
        ] {
            let e = read(text).unwrap_err();
            assert!(e.contains(says), "{text}: {e}");
        }
    }

    #[test]
    fn a_job_names_an_instance_when_there_are_several() {
        let of = |names: &[&str]| {
            let text: String = names
                .iter()
                .map(|n| format!("[service.\"{n}\"]\nkind = \"comfyui\"\nunit = \"{n}.service\"\nurl = \"http://h\"\n"))
                .collect();
            read(&text).unwrap()
        };
        assert_eq!(pick(&of(&["comfyui"]), "comfyui").unwrap(), "comfyui");
        assert_eq!(pick(&of(&["comfyui@big"]), "comfyui").unwrap(), "comfyui@big");
        assert!(pick(&of(&["comfyui@a", "comfyui@b"]), "comfyui").unwrap_err().contains("comfyui@a, comfyui@b"));
        assert!(pick(&of(&["comfyui"]), "comfy").unwrap_err().contains("There is comfyui"));
        assert!(pick(&of(&[]), "comfyui").unwrap_err().contains("none is set up"));
    }
}
