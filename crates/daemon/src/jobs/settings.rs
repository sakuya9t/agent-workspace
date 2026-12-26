//! The queue's limits. Defaults are the ones docs/job-queue.md proposes; each
//! can be set in the environment (`ASM_JOBS_RESERVE_RAM=8G`, …).

use super::admit::Limits;
use super::units::{parse_duration, parse_size};

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub limits: Limits,
    pub ttl_ms: i64,
    pub ttl_min_ms: i64,
    pub ttl_max_ms: i64,
    pub idle_review_ms: i64,
    pub review_wait_ms: i64,
    pub stop_on_no_answer: bool,
    pub stop_grace_ms: i64,
    /// How long a grant holds before the job's first process shows it.
    pub grant_ms: i64,
}

const MIN: i64 = 60_000;

impl Default for Settings {
    fn default() -> Self {
        Settings {
            limits: Limits {
                reserve_ram: 8 << 30,
                reserve_vram: 1 << 30,
                reserve_cpus: 4,
                gpu_shared_max: 2,
                head_wait_ms: 10 * MIN,
            },
            ttl_ms: 120 * MIN,
            ttl_min_ms: 10 * MIN,
            ttl_max_ms: 720 * MIN,
            idle_review_ms: 20 * MIN,
            review_wait_ms: 30 * MIN,
            stop_on_no_answer: false,
            stop_grace_ms: 2 * MIN,
            grant_ms: MIN / 2,
        }
    }
}

impl Settings {
    /// Read with `get`, which returns a variable's value. A bad value is an
    /// error: a queue with other limits than the ones asked for isn't safer
    /// than none.
    pub fn read(get: impl Fn(&str) -> Option<String>) -> Result<Settings, String> {
        let mut s = Settings::default();
        let value = |name: &str| {
            let key = format!("ASM_JOBS_{name}");
            get(&key).filter(|v| !v.trim().is_empty()).map(|v| (key, v))
        };
        let size = |name: &str, to: &mut u64| match value(name) {
            // A reserve of nothing is a choice, and has no unit to give.
            Some((_, v)) if v.trim() == "0" => {
                *to = 0;
                Ok(())
            }
            Some((key, v)) => parse_size(&v).map(|n| *to = n).map_err(|e| format!("{key}: {e}")),
            None => Ok(()),
        };
        size("RESERVE_RAM", &mut s.limits.reserve_ram)?;
        size("RESERVE_VRAM", &mut s.limits.reserve_vram)?;
        let time = |name: &str, to: &mut i64| match value(name) {
            Some((key, v)) => parse_duration(&v).map(|n| *to = n).map_err(|e| format!("{key}: {e}")),
            None => Ok(()),
        };
        time("HEAD_WAIT_MAX", &mut s.limits.head_wait_ms)?;
        time("TTL", &mut s.ttl_ms)?;
        time("TTL_MIN", &mut s.ttl_min_ms)?;
        time("TTL_MAX", &mut s.ttl_max_ms)?;
        time("IDLE_REVIEW", &mut s.idle_review_ms)?;
        time("REVIEW_WAIT", &mut s.review_wait_ms)?;
        time("STOP_GRACE", &mut s.stop_grace_ms)?;
        if let Some((key, v)) = value("RESERVE_CPUS") {
            s.limits.reserve_cpus = v.trim().parse().map_err(|_| format!("{key}: `{v}` isn't a number"))?;
        }
        if let Some((key, v)) = value("GPU_SHARED_MAX") {
            s.limits.gpu_shared_max = v
                .trim()
                .parse()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| format!("{key}: `{v}` isn't a number above 0"))?;
        }
        if let Some((key, v)) = value("ON_NO_ANSWER") {
            s.stop_on_no_answer = match v.trim() {
                "ask-user" => false,
                "stop" => true,
                _ => return Err(format!("{key}: `{v}` is neither ask-user nor stop")),
            };
        }
        if s.ttl_min_ms > s.ttl_max_ms {
            return Err("ASM_JOBS_TTL_MIN is above ASM_JOBS_TTL_MAX".into());
        }
        s.ttl_ms = s.ttl(None);
        Ok(s)
    }

    /// The TTL a job gets: what it asks for, within bounds.
    pub fn ttl(&self, asked: Option<i64>) -> i64 {
        asked
            .unwrap_or(self.ttl_ms)
            .clamp(self.ttl_min_ms, self.ttl_max_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_come_from_the_environment_or_the_defaults() {
        assert_eq!(Settings::read(|_| None).unwrap(), Settings::default());
        let s = Settings::read(|k| match k {
            "ASM_JOBS_RESERVE_RAM" => Some("2G".into()),
            "ASM_JOBS_RESERVE_VRAM" => Some("0".into()),
            "ASM_JOBS_TTL_MIN" => Some("1s".into()),
            "ASM_JOBS_ON_NO_ANSWER" => Some("stop".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!((s.limits.reserve_ram, s.limits.reserve_vram), (2 << 30, 0));
        assert!(s.stop_on_no_answer);
        assert_eq!(s.ttl(Some(5)), 1_000);
        assert_eq!(s.ttl(None), 120 * MIN);
    }

    #[test]
    fn a_bad_value_is_refused_by_name() {
        for (k, v) in [("TTL", "soon"), ("RESERVE_RAM", "8"), ("GPU_SHARED_MAX", "0"), ("ON_NO_ANSWER", "x")] {
            let key = format!("ASM_JOBS_{k}");
            let e = Settings::read(|q| (q == key).then(|| v.to_string())).unwrap_err();
            assert!(e.contains(&key), "{e}");
        }
    }
}
