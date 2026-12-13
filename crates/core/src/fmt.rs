//! User-facing number formatting and time parsing (identical output to the Python app).

use crate::error::{Error, Result};
use crate::pyfmt::{fmt_fixed, py_float, py_round, py_strip};

/// `12.3 MB`-style size (decimal units); `"?"` for `None`.
pub fn fmt_size(bytes: Option<f64>) -> String {
    let Some(b) = bytes else {
        return "?".into();
    };
    if b >= 1e9 {
        format!("{} GB", fmt_fixed(b / 1e9, 2))
    } else if b >= 1e6 {
        format!("{} MB", fmt_fixed(b / 1e6, 1))
    } else {
        format!("{} KB", fmt_fixed(b / 1e3, 0))
    }
}

/// `m:ss` or `h:mm:ss`, rounded to the nearest second (half to even, like Python).
pub fn fmt_dur(sec: f64) -> String {
    let sec = py_round(sec) as i64;
    // Python's // and % floor toward negative infinity.
    let (h, m, s) = (
        sec.div_euclid(3600),
        sec.rem_euclid(3600) / 60,
        sec.rem_euclid(60),
    );
    if h != 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// `60`, `29.97`, or empty for 0. Whole-ish rates print without decimals.
pub fn fmt_fps(f: f64) -> String {
    if f == 0.0 {
        return String::new();
    }
    let r = py_round(f);
    if (f - r).abs() < 0.05 {
        // `{:.0}` prints the exact integer value; normalise -0 to 0 like Python's int.
        if r == 0.0 {
            "0".into()
        } else {
            format!("{r:.0}")
        }
    } else {
        fmt_fixed(f, 2)
    }
}

/// `850 kbps` or `2.4 Mbps`.
pub fn fmt_kbps(k: f64) -> String {
    if k >= 1000.0 {
        format!("{} Mbps", fmt_fixed(k / 1000.0, 1))
    } else {
        format!("{} kbps", fmt_fixed(k, 0))
    }
}

/// `"1:05"`, `"65"`, `"0:01:05.5"` -> seconds. Empty (or blank) -> `Ok(None)`.
pub fn parse_time(text: &str) -> Result<Option<f64>> {
    let t = py_strip(text);
    if t.is_empty() {
        return Ok(None);
    }
    let mut sec = 0.0;
    for part in t.split(':') {
        let v = py_float(part).ok_or_else(|| Error::BadTime(t.to_string()))?;
        sec = sec * 60.0 + v;
    }
    Ok(Some(sec))
}

/// Describes a complexity value (bits/pixel/frame) from the content probe.
pub fn complexity_label(bpp: Option<f64>) -> String {
    let Some(b) = bpp else {
        return "unknown (not analysed)".into();
    };
    let v = fmt_fixed(b, 3);
    if b < 0.012 {
        format!("Low motion ({v})")
    } else if b < 0.03 {
        format!("Medium ({v})")
    } else if b < 0.055 {
        format!("High ({v})")
    } else {
        format!("Very high ({v})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(fmt_size(None), "?");
        assert_eq!(fmt_size(Some(500.0)), "0 KB");
        assert_eq!(fmt_size(Some(1500.0)), "2 KB");
        assert_eq!(fmt_size(Some(2500.0)), "2 KB");
        assert_eq!(fmt_size(Some(12_345_678.0)), "12.3 MB");
        assert_eq!(fmt_size(Some(1.5e9)), "1.50 GB");
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_dur(0.5), "0:00");
        assert_eq!(fmt_dur(1.5), "0:02");
        assert_eq!(fmt_dur(2.5), "0:02");
        assert_eq!(fmt_dur(65.0), "1:05");
        assert_eq!(fmt_dur(3725.0), "1:02:05");
        assert_eq!(fmt_dur(-5.0), "-1:59:55");
    }

    #[test]
    fn fps_and_kbps() {
        assert_eq!(fmt_fps(0.0), "");
        assert_eq!(fmt_fps(60.0), "60");
        assert_eq!(fmt_fps(59.94), "59.94");
        assert_eq!(fmt_fps(29.97002997002997), "30");
        assert_eq!(fmt_fps(1e-9), "0");
        assert_eq!(fmt_fps(-0.01), "0");
        assert_eq!(fmt_fps(0.5), "0.50");
        assert_eq!(fmt_fps(23.98), "24");
        assert_eq!(fmt_fps(23.9), "23.90");
        assert_eq!(fmt_kbps(999.4), "999 kbps");
        assert_eq!(fmt_kbps(0.5), "0 kbps");
        assert_eq!(fmt_kbps(2500.0), "2.5 Mbps");
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("").unwrap(), None);
        assert_eq!(parse_time("   ").unwrap(), None);
        assert_eq!(parse_time("65").unwrap(), Some(65.0));
        assert_eq!(parse_time("1:05").unwrap(), Some(65.0));
        assert_eq!(parse_time(" 0:01:05.5 ").unwrap(), Some(65.5));
        assert_eq!(parse_time("1:2:3:4").unwrap(), Some(223_384.0));
        let err = parse_time("1:x").unwrap_err();
        assert_eq!(err.to_string(), "Bad time: '1:x'");
        assert!(parse_time("1::2").is_err());
    }

    #[test]
    fn complexity() {
        assert_eq!(complexity_label(None), "unknown (not analysed)");
        assert_eq!(complexity_label(Some(0.0119995)), "Low motion (0.012)");
        assert_eq!(complexity_label(Some(0.012)), "Medium (0.012)");
        assert_eq!(complexity_label(Some(0.04)), "High (0.040)");
        assert_eq!(complexity_label(Some(0.06)), "Very high (0.060)");
    }
}
