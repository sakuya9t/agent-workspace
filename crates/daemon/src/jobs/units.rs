//! Sizes and durations as people write them: `13G`, `1h30m`.

const KB: u64 = 1 << 10;
const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;
const TB: u64 = 1 << 40;

/// `13G`, `512M`, `1.5g`, `6GiB`. The unit is required: a bare `13` could be
/// meant either way, and the wrong guess is off by a factor of a billion.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let bad = || format!("`{s}` isn't a size: write it like 13G or 512M");
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .ok_or_else(bad)?;
    let number: f64 = t[..split].parse().map_err(|_| bad())?;
    let unit = match t[split..].trim().to_ascii_lowercase().as_str() {
        "k" | "kb" | "kib" => KB,
        "m" | "mb" | "mib" => MB,
        "g" | "gb" | "gib" => GB,
        "t" | "tb" | "tib" => TB,
        _ => return Err(bad()),
    };
    let bytes = number * unit as f64;
    if !bytes.is_finite() || bytes < 1.0 || bytes > (1u64 << 50) as f64 {
        return Err(bad());
    }
    Ok(bytes as u64)
}

/// `13 GB`, `4.4 GB`, `512 MB`.
pub fn size(bytes: u64) -> String {
    let (n, unit) = match bytes {
        b if b >= GB => (b as f64 / GB as f64, "GB"),
        b if b >= MB => (b as f64 / MB as f64, "MB"),
        b => (b as f64 / KB as f64, "KB"),
    };
    let one = format!("{n:.1}");
    format!("{} {unit}", one.strip_suffix(".0").unwrap_or(&one))
}

/// `90s`, `20m`, `2h`, `1h30m`, in milliseconds.
pub fn parse_duration(s: &str) -> Result<i64, String> {
    let bad = || format!("`{s}` isn't a duration: write it like 90s, 20m or 1h30m");
    let mut total: i64 = 0;
    let mut digits = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let n: i64 = digits.parse().map_err(|_| bad())?;
        digits.clear();
        let unit = match c.to_ascii_lowercase() {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            'd' => 86_400_000,
            _ => return Err(bad()),
        };
        total = n
            .checked_mul(unit)
            .and_then(|ms| total.checked_add(ms))
            .ok_or_else(bad)?;
    }
    if !digits.is_empty() || total <= 0 {
        return Err(bad());
    }
    Ok(total)
}

/// `45 s`, `12 min`, `2 h`, `1 h 30 min`.
pub fn duration(ms: i64) -> String {
    let s = (ms.max(0) + 500) / 1000;
    match s {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", (s + 30) / 60),
        s => {
            let min = (s + 30) / 60;
            match min % 60 {
                0 => format!("{} h", min / 60),
                m => format!("{} h {m} min", min / 60),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_need_a_unit() {
        assert_eq!(parse_size("13G"), Ok(13 * GB));
        assert_eq!(parse_size("1.5g"), Ok(GB + GB / 2));
        assert_eq!(parse_size("512 MiB"), Ok(512 * MB));
        for bad in ["13", "", "G", "-1G", "13X", "0G", "1..5G", "99999999T"] {
            assert!(parse_size(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn durations_add_up() {
        assert_eq!(parse_duration("90s"), Ok(90_000));
        assert_eq!(parse_duration("1h30m"), Ok(5_400_000));
        for bad in ["", "90", "h", "0s", "5x", "1h30"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn both_print_short() {
        assert_eq!(size(13 * GB), "13 GB");
        assert_eq!(size(4 * GB + 400 * MB), "4.4 GB");
        assert_eq!(size(512 * MB), "512 MB");
        assert_eq!(duration(45_000), "45 s");
        assert_eq!(duration(7_200_000), "2 h");
        assert_eq!(duration(5_400_000), "1 h 30 min");
    }
}
