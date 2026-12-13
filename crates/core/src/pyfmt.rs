//! Small helpers that reproduce Python semantics exactly (number formatting, `round`,
//! `min`/`max`, `float()`/`int()` parsing, `str.strip`, `repr`). The planner and the
//! golden tests depend on these matching CPython to the last digit.

/// Python `max(a, b)`: keeps `a` unless `b` is strictly greater (so NaN handling and
/// which operand wins on ties match CPython, unlike `f64::max`).
pub(crate) fn py_max(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

/// Python `min(a, b)`: keeps `a` unless `b` is strictly smaller.
pub(crate) fn py_min(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

/// Python `round(x)` for floats: round half to even, returned as an integer value.
pub(crate) fn py_round(x: f64) -> f64 {
    x.round_ties_even()
}

/// Saturating float -> i64 conversion that truncates toward zero like Python `int()`.
/// Python raises on NaN/inf; those only arise from nonsense inputs, so 0 / saturation is fine.
pub(crate) fn trunc_i64(x: f64) -> i64 {
    x.trunc() as i64
}

/// Characters Python's `str.isspace()` accepts: Unicode White_Space plus the ASCII
/// file/group/record/unit separators, which Python also counts as whitespace.
pub(crate) fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// Python `str.strip()` with no arguments.
pub(crate) fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

fn non_finite(x: f64) -> Option<String> {
    if x.is_nan() {
        Some("nan".into())
    } else if x.is_infinite() {
        Some(if x > 0.0 { "inf" } else { "-inf" }.into())
    } else {
        None
    }
}

/// Python `f"{x:.{prec}f}"`. Rust's fixed-precision formatting is exact (it rounds the
/// true binary value half-to-even), the same as CPython's; only inf/nan spelling differs.
pub(crate) fn fmt_fixed(x: f64, prec: usize) -> String {
    non_finite(x).unwrap_or_else(|| format!("{x:.prec$}"))
}

/// Python `f"{x:g}"`: 6 significant digits, trailing zeros removed, exponent form when
/// the decimal exponent is < -4 or >= 6 (with a sign and at least two exponent digits).
pub(crate) fn fmt_g(x: f64) -> String {
    const P: i32 = 6;
    if let Some(s) = non_finite(x) {
        return s;
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0" } else { "0" }.into();
    }
    // The exponent has to be taken after rounding to P significant digits.
    let e_form = format!("{:.*e}", (P - 1) as usize, x);
    let (mantissa, exp) = match e_form.split_once('e') {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (e_form.as_str(), 0),
    };
    if (-4..P).contains(&exp) {
        let digits = (P - 1 - exp) as usize;
        strip_fraction_zeros(&format!("{x:.digits$}")).to_string()
    } else {
        let m = strip_fraction_zeros(mantissa);
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{m}e{sign}{:02}", exp.abs())
    }
}

fn strip_fraction_zeros(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// Python `float(text)` for strings: surrounding whitespace, underscores between digits,
/// `inf`/`nan` spellings. Returns `None` where Python raises `ValueError`.
pub(crate) fn py_float(text: &str) -> Option<f64> {
    let t = py_strip(text);
    if t.is_empty() {
        return None;
    }
    let cleaned = remove_digit_underscores(t)?;
    // Rust accepts a few spellings Python rejects (none relevant) and vice versa only for
    // non-ASCII digits, which ffprobe and our settings never produce.
    cleaned.parse::<f64>().ok()
}

/// Python `int(text)` for base-10 strings. Returns `None` where Python raises or the value
/// does not fit in an i64.
pub(crate) fn py_int(text: &str) -> Option<i64> {
    let t = py_strip(text);
    let cleaned = remove_digit_underscores(t)?;
    let digits = cleaned.strip_prefix(['+', '-']).unwrap_or(&cleaned);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    cleaned.parse::<i64>().ok()
}

/// Python allows single underscores between digits in numeric literals passed to
/// `int()`/`float()`; anything else with an underscore is invalid.
fn remove_digit_underscores(t: &str) -> Option<String> {
    if !t.contains('_') {
        return Some(t.to_string());
    }
    let chars: Vec<char> = t.chars().collect();
    let mut out = String::with_capacity(t.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            let prev_digit = i > 0 && chars[i - 1].is_ascii_digit();
            let next_digit = chars.get(i + 1).is_some_and(char::is_ascii_digit);
            if !(prev_digit && next_digit) {
                return None;
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

/// Python `repr(str)` (close enough for user-facing messages: quote choice and the common
/// escapes match; exotic non-printable Unicode is shown as-is).
pub(crate) fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Last `n` characters (code points) of `s`, like Python `s[-n:]`.
pub(crate) fn last_chars(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    if count <= n {
        return s;
    }
    match s.char_indices().nth(count - n) {
        Some((i, _)) => &s[i..],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g_format_matches_python() {
        // Expected values produced by CPython 3.12 f"{x:g}".
        let cases: &[(f64, &str)] = &[
            (10.0, "10"),
            (25.5, "25.5"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (123456.0, "123456"),
            (1234567.0, "1.23457e+06"),
            (999999.5, "1e+06"),
            (29.97002997002997, "29.97"),
            (12.5, "12.5"),
            (-0.0, "-0"),
            (1e100, "1e+100"),
            (f64::INFINITY, "inf"),
            (f64::NAN, "nan"),
            (0.1 + 0.2, "0.3"),
            (2.5e-5, "2.5e-05"),
            (100.0, "100"),
        ];
        for &(x, want) in cases {
            assert_eq!(fmt_g(x), want, "{x}");
        }
    }

    #[test]
    fn fixed_rounds_half_even_on_exact_binary_value() {
        assert_eq!(fmt_fixed(0.5, 0), "0");
        assert_eq!(fmt_fixed(1.5, 0), "2");
        assert_eq!(fmt_fixed(2.5, 0), "2");
        assert_eq!(fmt_fixed(0.125, 2), "0.12");
        assert_eq!(fmt_fixed(0.375, 2), "0.38");
        assert_eq!(fmt_fixed(2.675, 2), "2.67"); // binary value is below the half
        assert_eq!(fmt_fixed(-0.0001, 3), "-0.000");
        assert_eq!(fmt_fixed(f64::NEG_INFINITY, 1), "-inf");
    }

    #[test]
    fn round_is_bankers() {
        assert_eq!(py_round(0.5), 0.0);
        assert_eq!(py_round(1.5), 2.0);
        assert_eq!(py_round(2.5), 2.0);
        assert_eq!(py_round(-2.5), -2.0);
        assert_eq!(py_round(2.5000001), 3.0);
    }

    #[test]
    fn min_max_follow_python_operand_order() {
        assert!(py_max(0.75, f64::NAN) == 0.75);
        assert!(py_max(f64::NAN, 0.75).is_nan());
        assert_eq!(py_min(1.4, 2.0), 1.4);
    }

    #[test]
    fn float_and_int_parsing() {
        assert_eq!(py_float(" 1.5 "), Some(1.5));
        assert_eq!(py_float("1_000.5"), Some(1000.5));
        assert_eq!(py_float("1__0"), None);
        assert_eq!(py_float("_1"), None);
        assert_eq!(py_float(""), None);
        assert_eq!(py_float("abc"), None);
        assert!(py_float("nan").is_some_and(f64::is_nan));
        assert_eq!(py_float("-inf"), Some(f64::NEG_INFINITY));
        assert_eq!(py_float("1e2"), Some(100.0));
        assert_eq!(py_int(" 42\n"), Some(42));
        assert_eq!(py_int("+7"), Some(7));
        assert_eq!(py_int("-0"), Some(0));
        assert_eq!(py_int("1_000"), Some(1000));
        assert_eq!(py_int("4.0"), None);
        assert_eq!(py_int("N/A"), None);
        assert_eq!(py_int(""), None);
    }

    #[test]
    fn repr_and_strip() {
        assert_eq!(py_repr("abc"), "'abc'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("x\ty\\"), "'x\\ty\\\\'");
        assert_eq!(py_strip("\x1f a \u{3000}"), "a");
        assert_eq!(last_chars("héllo", 3), "llo");
        assert_eq!(last_chars("ab", 3), "ab");
    }
}
