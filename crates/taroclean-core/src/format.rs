use anyhow::{Context, Result, bail};
use std::path::Path;
use std::time::Duration;

const KIB: f64 = 1024.0;
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

pub fn format_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{} B", bytes)
    }
}

pub fn format_bytes_signed(delta: i128) -> String {
    if delta >= 0 {
        format!("+{}", format_bytes(delta as u64))
    } else {
        format!("-{}", format_bytes(delta.unsigned_abs() as u64))
    }
}

pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &ch) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch as char);
    }
    out
}

pub fn format_age(dur: Duration) -> String {
    let secs = dur.as_secs();
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

pub fn format_age_zh(dur: Duration) -> String {
    let secs = dur.as_secs();
    if secs < 60 {
        format!("{secs} 秒前")
    } else if secs < 3600 {
        format!("{} 分钟前", secs / 60)
    } else if secs < 86400 {
        format!("{} 小时前", secs / 3600)
    } else {
        format!("{} 天未动", secs / 86400)
    }
}

pub fn shorten_home(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        let home_path = Path::new(&home);
        if let Ok(rel) = path.strip_prefix(home_path) {
            if rel.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

pub fn parse_duration_spec(raw: &str) -> Result<Duration> {
    let s = raw.trim().to_ascii_lowercase();
    if s == "0" || s == "0s" || s == "0m" || s == "0h" || s == "0d" {
        return Ok(Duration::ZERO);
    }
    let (num_part, unit) = if let Some(v) = s.strip_suffix("ms") {
        (v, "ms")
    } else if let Some(v) = s.strip_suffix('s') {
        (v, "s")
    } else if let Some(v) = s.strip_suffix('m') {
        (v, "m")
    } else if let Some(v) = s.strip_suffix('h') {
        (v, "h")
    } else if let Some(v) = s.strip_suffix('d') {
        (v, "d")
    } else if let Some(v) = s.strip_suffix('w') {
        (v, "w")
    } else {
        bail!("invalid duration '{raw}': expected suffix s, m, h, d, or w (e.g. 24h, 7d, 0)");
    };

    let n: u64 = num_part
        .trim()
        .parse()
        .with_context(|| format!("invalid number in duration '{raw}'"))?;
    let secs = match unit {
        "ms" => return Ok(Duration::from_millis(n)),
        "s" => n,
        "m" => n.saturating_mul(60),
        "h" => n.saturating_mul(3600),
        "d" => n.saturating_mul(86_400),
        "w" => n.saturating_mul(7 * 86_400),
        _ => unreachable!(),
    };
    Ok(Duration::from_secs(secs))
}

pub fn parse_size_spec(raw: &str) -> Result<u64> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() {
        bail!("empty size specification");
    }
    let suffixes: &[(&str, f64)] = &[
        ("TIB", TIB),
        ("TB", 1_000_000_000_000.0),
        ("T", GIB * 1024.0),
        ("GIB", GIB),
        ("GB", 1_000_000_000.0),
        ("G", GIB),
        ("MIB", MIB),
        ("MB", 1_000_000.0),
        ("M", MIB),
        ("KIB", KIB),
        ("KB", 1_000.0),
        ("K", KIB),
        ("B", 1.0),
    ];
    for &(suffix, mult) in suffixes {
        if let Some(num_str) = s.strip_suffix(suffix) {
            let val: f64 = num_str
                .trim()
                .parse()
                .with_context(|| format!("invalid size '{raw}'"))?;
            if val < 0.0 || !val.is_finite() {
                bail!("invalid size '{raw}'");
            }
            return Ok((val * mult).round() as u64);
        }
    }
    let val: u64 = s.parse().with_context(|| {
        format!("invalid size '{raw}': expected bytes or suffix like 100M, 50G")
    })?;
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_cleanly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1024 * 1024 * 5), "5.0 MiB");
        assert_eq!(format_bytes(1024 * 1024 * 1024 * 2), "2.0 GiB");
    }

    #[test]
    fn parses_durations_and_sizes() {
        assert_eq!(parse_duration_spec("0").unwrap(), Duration::ZERO);
        assert_eq!(
            parse_duration_spec("24h").unwrap(),
            Duration::from_secs(86400)
        );
        assert_eq!(
            parse_duration_spec("7d").unwrap(),
            Duration::from_secs(7 * 86400)
        );
        assert_eq!(parse_size_spec("50G").unwrap(), 50 * 1024 * 1024 * 1024);
        assert_eq!(parse_size_spec("100M").unwrap(), 100 * 1024 * 1024);
        assert_eq!(parse_size_spec("1024").unwrap(), 1024);
    }
}
