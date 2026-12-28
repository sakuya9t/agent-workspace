//! Containers of Docker's that jobs start.
//!
//! `docker run` only asks Docker's service for a container, and that runs it in
//! a cgroup of its own, outside the job's. So the queue looks for the containers
//! of its jobs, and counts, pauses and stops them with the job.

use std::collections::HashMap;

use serde::Deserialize;

/// A running container, as Docker lists it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    /// Its words joined, some of them in quotes.
    pub command: String,
    /// Docker gives whole seconds.
    pub created_ms: i64,
    pub labels: HashMap<String, String>,
    /// The host's folders and volumes in it.
    pub folders: Vec<String>,
}

/// A `docker` command that runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DockerCommand {
    pub pid: u32,
    pub args: Vec<String>,
    pub cwd: String,
    pub since_ms: i64,
}

/// What a container can be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tell {
    /// `SIGTERM`.
    End,
    Kill,
    Pause,
    GoOn,
}

/// Names the job a container belongs to, by its unit. For `docker run -d`: that
/// command is gone before anyone can see what it started.
pub const LABEL: &str = "asm.job";
const PROJECT: &str = "com.docker.compose.project";
const PROJECT_DIR: &str = "com.docker.compose.project.working_dir";

/// How well it is known that a command started a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Link {
    /// It looks the same and came just after. Enough to count it, not to stop
    /// it: it could be another's.
    Likely,
    /// By its name.
    Sure,
}

impl DockerCommand {
    fn compose(&self) -> bool {
        let program = self.args.first().and_then(|a| a.rsplit('/').next());
        program == Some("docker-compose") || self.args.iter().any(|a| a == "compose")
    }

    /// Whether this command started `c` and stays for as long as it runs. One
    /// that leaves it behind may or may not be seen in time, so it never counts.
    pub fn started(&self, c: &Container) -> Option<Link> {
        let compose = self.compose();
        let at = self.args.iter().position(|a| a == "run" || (compose && a == "up"))?;
        // What follows the image is the container's own command.
        let words = &self.args[at + 1..];
        let image = words.iter().position(|w| *w == c.image && !compose);
        let options = &words[..image.unwrap_or(words.len())];
        if options.iter().any(|w| detaches(w)) || c.created_ms + 999 < self.since_ms {
            return None;
        }
        if compose {
            let project = value_of(&self.args, "-p").or_else(|| value_of(&self.args, "--project-name"));
            let same = match project {
                Some(p) => c.labels.get(PROJECT).is_some_and(|l| l == p),
                None => c.labels.get(PROJECT_DIR).is_some_and(|d| *d == self.cwd),
            };
            return same.then_some(Link::Sure);
        }
        match value_of(options, "--name") {
            Some(name) => (name == c.name).then_some(Link::Sure),
            None => {
                let own = plain(&words[image? + 1..].join(" "));
                plain(&c.command).ends_with(&own).then_some(Link::Likely)
            }
        }
    }
}

/// `-d`, also among others as in `-itd`.
fn detaches(word: &str) -> bool {
    let short = |w: &str| w.contains('d') && w.chars().all(|c| "ditqP".contains(c));
    word == "--detach" || word == "--detach=true" || word.strip_prefix('-').is_some_and(short)
}

/// `--name x` or `--name=x`.
fn value_of<'a>(words: &'a [String], flag: &str) -> Option<&'a str> {
    let at = words.iter().position(|w| {
        w.strip_prefix(flag).is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    })?;
    match words[at].split_once('=') {
        Some((_, v)) => Some(v),
        None => words.get(at + 1).map(String::as_str),
    }
}

/// Without what Docker adds when it joins the words.
fn plain(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && !matches!(c, '\'' | '"' | '\\')).collect()
}

/// Docker's list of running containers.
pub fn parse(body: &[u8]) -> serde_json::Result<Vec<Container>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Listed {
        id: String,
        #[serde(default)]
        names: Vec<String>,
        #[serde(default)]
        image: String,
        #[serde(default)]
        command: String,
        created: i64,
        #[serde(default)]
        labels: Option<HashMap<String, String>>,
        #[serde(default)]
        mounts: Option<Vec<Mount>>,
    }
    #[derive(Deserialize)]
    struct Mount {
        #[serde(rename = "Source", default)]
        source: String,
    }
    let listed: Vec<Listed> = serde_json::from_slice(body)?;
    Ok(listed
        .into_iter()
        .map(|l| Container {
            // Others are names that linked containers have for it.
            name: l
                .names
                .iter()
                .filter_map(|n| n.strip_prefix('/'))
                .find(|n| !n.contains('/'))
                .unwrap_or_default()
                .to_string(),
            id: l.id,
            image: l.image,
            command: l.command,
            created_ms: l.created * 1000,
            labels: l.labels.unwrap_or_default(),
            folders: l.mounts.into_iter().flatten().map(|m| m.source).filter(|s| !s.is_empty()).collect(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(s: &str) -> DockerCommand {
        DockerCommand {
            pid: 1,
            args: s.split_whitespace().map(str::to_owned).collect(),
            cwd: "/project".into(),
            since_ms: 10_500,
        }
    }

    fn container(name: &str) -> Container {
        Container {
            id: "0123456789abcdef".into(),
            name: name.into(),
            image: "wine".into(),
            command: "/entry.sh game 'a b'".into(),
            created_ms: 10_000,
            ..Default::default()
        }
    }

    #[test]
    fn a_container_is_known_by_the_name_its_command_gave_it() {
        let run = |s: &str| command(s).started(&container("box"));
        assert_eq!(run("docker run --rm --name box --memory 16g wine game"), Some(Link::Sure));
        assert_eq!(run("/usr/bin/docker -H unix:///x container run --name=box wine"), Some(Link::Sure));
        assert_eq!(run("docker run --name other wine game"), None);
        assert_eq!(run("docker run --rm wine other --name box"), None, "that is the container's own word");
        for other in ["docker build -t wine .", "docker logs -f box", "docker exec box game", "docker start -a box", "docker"] {
            assert_eq!(run(other), None, "{other}");
        }
        let before = Container { created_ms: 9_000, ..container("box") };
        assert_eq!(command("docker run --name box wine").started(&before), None, "an older one of that name");
    }

    #[test]
    fn a_command_that_leaves_its_container_behind_doesnt_count() {
        let run = |s: &str| command(s).started(&container("box"));
        for d in ["-d", "-itd", "--detach", "--detach=true"] {
            assert_eq!(run(&format!("docker run {d} --name box wine game")), None, "{d}");
        }
        for stays in ["-it", "--detach=false", "--device /dev/dri"] {
            assert_eq!(run(&format!("docker run {stays} --name box wine -d")), Some(Link::Sure), "{stays}");
        }
    }

    #[test]
    fn one_without_a_name_is_known_by_what_it_runs_and_when() {
        let run = |s: &str, c: &Container| {
            let mut cmd = command(s);
            cmd.args = cmd.args.iter().map(|a| a.replace('_', " ")).collect();
            cmd.started(c)
        };
        let c = container("happy_hopper");
        assert_eq!(run("docker run --rm -v /a:/b wine game a_b", &c), Some(Link::Likely));
        assert_eq!(run("docker run wine", &c), Some(Link::Likely), "the image's own command");
        assert_eq!(run("docker run wine other", &c), None);
        assert_eq!(run("docker run debian game a_b", &c), None);
        assert_eq!(run("docker run wine", &Container { created_ms: 9_000, ..c }), None);
    }

    #[test]
    fn those_of_a_compose_project_are_known_by_its_folder_or_name() {
        let mut c = container("project-db-1");
        c.labels.insert(PROJECT.into(), "project".into());
        c.labels.insert(PROJECT_DIR.into(), "/project".into());
        assert_eq!(command("docker compose up").started(&c), Some(Link::Sure));
        assert_eq!(command("/usr/libexec/docker/cli-plugins/docker-compose compose -p project up").started(&c), Some(Link::Sure));
        assert_eq!(command("docker compose -p other up").started(&c), None);
        assert_eq!(command("docker compose up -d").started(&c), None);
        assert_eq!(command("docker compose up").started(&container("box")), None);
    }

    #[test]
    fn dockers_list_is_read() {
        let body = br#"[{"Id":"ab","Names":["/web/db","/db"],"Image":"mongo:8.0","Command":"docker-entrypoint.sh --quiet",
            "Created":1798002557,"Labels":{"asm.job":"x"},"Mounts":[{"Type":"bind","Source":"/home/a"},{"Type":"tmpfs"}]},
            {"Id":"cd","Names":["/n"],"Image":"i","Command":"c","Created":1,"Labels":null}]"#;
        let got = parse(body).unwrap();
        assert_eq!((got[0].name.as_str(), got[0].created_ms), ("db", 1_798_002_557_000));
        assert_eq!((got[0].labels[LABEL].as_str(), &got[0].folders[..]), ("x", &["/home/a".to_string()][..]));
        assert_eq!(got[1].name, "n");
        assert!(parse(b"{}").is_err());
    }
}
