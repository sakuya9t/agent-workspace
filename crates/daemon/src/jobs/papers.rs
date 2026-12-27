//! The files a job and the queue leave for each other, one directory for each
//! attempt (docs/job-queue.md → Confirming a checkpoint).
//!
//! - `stop`: the queue asks the job to save and exit.
//! - `saved`: the job says that a checkpoint is complete.
//!
//! They belong to one attempt, so a second one can't find the first one's
//! request and quit at its first step.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};

pub struct Papers {
    dir: PathBuf,
}

impl Papers {
    pub fn new(dir: PathBuf) -> Papers {
        Papers { dir }
    }

    pub fn stop_file(&self, unit: &str) -> PathBuf {
        self.dir.join(unit).join("stop")
    }

    pub fn saved_file(&self, unit: &str) -> PathBuf {
        self.dir.join(unit).join("saved")
    }

    pub fn open(&self, unit: &str) -> Result<()> {
        let dir = self.dir.join(unit);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))
    }

    /// Ask the job to save and exit. Asking again changes nothing: when it was
    /// asked is what tells a save made for this from an older one.
    pub fn ask(&self, unit: &str, text: &str) -> Result<()> {
        let path = self.stop_file(unit);
        if path.exists() {
            return Ok(());
        }
        self.open(unit)?;
        // It must never be seen half written.
        let draft = path.with_extension("new");
        std::fs::write(&draft, text)
            .and_then(|()| std::fs::rename(&draft, &path))
            .with_context(|| format!("writing {}", path.display()))
    }

    /// When the job last said that a checkpoint is complete.
    pub fn saved_at(&self, unit: &str) -> Option<i64> {
        modified(&self.saved_file(unit))
    }

    /// Whether it has said so since it was asked to stop.
    pub fn saved_when_asked(&self, unit: &str) -> bool {
        match (self.saved_at(unit), modified(&self.stop_file(unit))) {
            (Some(saved), Some(asked)) => saved >= asked,
            _ => false,
        }
    }

    pub fn close(&self, unit: &str) {
        let _ = std::fs::remove_dir_all(self.dir.join(unit));
    }

    /// Be rid of what attempts that are over left here.
    pub fn keep_only(&self, units: &HashSet<String>) {
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("asm-job-") && !units.contains(&name) {
                self.close(&name);
            }
        }
    }
}

fn modified(path: &Path) -> Option<i64> {
    let at = std::fs::metadata(path).ok()?.modified().ok()?;
    i64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_counts_for_a_stop_only_when_it_came_after_it() {
        let dir = std::env::temp_dir().join(format!("asm-papers-{}", uuid::Uuid::new_v4()));
        let p = Papers::new(dir.clone());
        let unit = "asm-job-1";
        p.open(unit).unwrap();
        assert_eq!(p.saved_at(unit), None);
        std::fs::write(p.saved_file(unit), "").unwrap();
        assert!(!p.saved_when_asked(unit), "nobody has asked");
        std::thread::sleep(std::time::Duration::from_millis(20));
        p.ask(unit, "first").unwrap();
        assert!(!p.saved_when_asked(unit), "that one is older");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(p.saved_file(unit), "").unwrap();
        assert!(p.saved_when_asked(unit));
        p.ask(unit, "second").unwrap();
        assert_eq!(std::fs::read_to_string(p.stop_file(unit)).unwrap(), "first");
        assert!(p.saved_when_asked(unit), "asking again isn't a new request");

        p.open("asm-job-2").unwrap();
        p.keep_only(&HashSet::from(["asm-job-2".to_string()]));
        assert!(!dir.join(unit).exists() && dir.join("asm-job-2").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
