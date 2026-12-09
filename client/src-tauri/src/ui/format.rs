//! Display formatters shared by every section.

pub fn fmt_bytes(n: u64) -> String {
    const UNIT: f64 = 1024.0;
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= UNIT && i < units.len() - 1 {
        v /= UNIT;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0} {}", units[i])
    } else if v < 10.0 {
        format!("{v:.1} {}", units[i])
    } else {
        format!("{:.0} {}", v.round(), units[i])
    }
}

pub fn fmt_duration(secs: Option<f64>) -> String {
    let Some(secs) = secs.filter(|s| s.is_finite() && *s >= 0.0) else {
        return "—".into();
    };
    let s = secs.floor() as u64;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let r = s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{r:02}")
    } else {
        format!("{m}:{r:02}")
    }
}

pub fn short_id(id: &str, n: usize) -> String {
    if id.is_empty() {
        return "—".into();
    }
    if id.len() <= n * 2 {
        return id.to_string();
    }
    format!("{}…{}", &id[..n], &id[id.len() - n..])
}

pub fn fmt_ratio(r: f64) -> String {
    if r.is_finite() {
        format!("{r:.2}")
    } else {
        "—".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_page_formatters() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1536), "1.5 KiB");
        assert_eq!(fmt_duration(None), "—");
        assert_eq!(fmt_duration(Some(f64::NAN)), "—");
        assert_eq!(fmt_duration(Some(65.0)), "1:05");
        assert_eq!(fmt_duration(Some(3661.0)), "1:01:01");
        assert_eq!(short_id("", 8), "—");
        assert_eq!(short_id("abcdef", 8), "abcdef");
        assert_eq!(short_id("0123456789abcdef", 4), "0123…cdef");
    }
}
