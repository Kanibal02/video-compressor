//! Exact rational numbers for frame rates, standing in for Python's `fractions.Fraction`
//! (ffprobe reports rates like `30000/1001`, and the planner divides them exactly).

use std::fmt;

/// A reduced fraction with a positive denominator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rational {
    num: i64,
    den: i64,
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl Rational {
    /// `num/den` reduced; `None` when `den` is zero.
    pub(crate) fn new(num: i64, den: i64) -> Option<Self> {
        Self::from_i128(i128::from(num), i128::from(den))
    }

    fn from_i128(num: i128, den: i128) -> Option<Self> {
        if den == 0 {
            return None;
        }
        let (num, den) = if den < 0 { (-num, -den) } else { (num, den) };
        let g = i128::from(gcd(
            u64::try_from(num.unsigned_abs()).ok()?,
            u64::try_from(den.unsigned_abs()).ok()?,
        ))
        .max(1);
        Some(Self {
            num: i64::try_from(num / g).ok()?,
            den: i64::try_from(den / g).ok()?,
        })
    }

    pub(crate) fn from_int(n: i64) -> Self {
        Self { num: n, den: 1 }
    }

    /// Parses the forms Python's `Fraction(str)` accepts that ffprobe can produce:
    /// `"a/b"` (spaces around the slash allowed), integers and plain decimals, with an
    /// optional sign and surrounding whitespace. Everything else is rejected.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let t = crate::pyfmt::py_strip(text);
        let (neg, body) = match t.as_bytes().first() {
            Some(b'-') => (true, &t[1..]),
            Some(b'+') => (false, &t[1..]),
            _ => (false, t),
        };
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let r = if let Some((n, d)) = body.split_once('/') {
            let (n, d) = (n.trim_end(), d.trim_start());
            if !digits(n) || !digits(d) {
                return None;
            }
            Self::from_i128(n.parse().ok()?, d.parse().ok()?)?
        } else if let Some((int_part, frac_part)) = body.split_once('.') {
            if (int_part.is_empty() && frac_part.is_empty())
                || !(int_part.is_empty() || digits(int_part))
                || !(frac_part.is_empty() || digits(frac_part))
            {
                return None;
            }
            let scale = 10i128.checked_pow(u32::try_from(frac_part.len()).ok()?)?;
            let whole: i128 = if int_part.is_empty() {
                0
            } else {
                int_part.parse().ok()?
            };
            let frac: i128 = if frac_part.is_empty() {
                0
            } else {
                frac_part.parse().ok()?
            };
            Self::from_i128(whole.checked_mul(scale)?.checked_add(frac)?, scale)?
        } else if digits(body) {
            Self::from_int(body.parse().ok()?)
        } else {
            return None;
        };
        Some(if neg {
            Self {
                num: -r.num,
                den: r.den,
            }
        } else {
            r
        })
    }

    /// Closest fraction with denominator 1000, for when only a float rate is known.
    pub(crate) fn approx(x: f64) -> Option<Self> {
        if !x.is_finite() || x <= 0.0 || x > 1e12 {
            return None;
        }
        Self::new((x * 1000.0).round() as i64, 1000)
    }

    /// `self / k` for a positive integer `k`, exactly. `None` on overflow.
    pub(crate) fn div_int(self, k: i64) -> Option<Self> {
        Self::from_i128(
            i128::from(self.num),
            i128::from(self.den).checked_mul(i128::from(k))?,
        )
    }

    /// Correctly rounded conversion like Python's `float(Fraction)` (exact while both
    /// parts fit in 53 bits, which covers every real frame rate).
    pub(crate) fn to_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    pub(crate) fn is_positive(self) -> bool {
        self.num > 0
    }

    /// `self > n`, exactly.
    pub(crate) fn gt_int(self, n: i64) -> bool {
        i128::from(self.num) > i128::from(n) * i128::from(self.den)
    }
}

impl fmt::Display for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_reduces() {
        assert_eq!(
            Rational::parse("30000/1001").map(|r| r.to_string()),
            Some("30000/1001".into())
        );
        assert_eq!(
            Rational::parse("60/2").map(|r| r.to_string()),
            Some("30/1".into())
        );
        assert_eq!(
            Rational::parse(" 25 ").map(|r| r.to_string()),
            Some("25/1".into())
        );
        assert_eq!(
            Rational::parse("29.97").map(|r| r.to_string()),
            Some("2997/100".into())
        );
        assert_eq!(
            Rational::parse("3 / 1").map(|r| r.to_string()),
            Some("3/1".into())
        );
        assert_eq!(
            Rational::parse("-5/1").map(|r| r.to_string()),
            Some("-5/1".into())
        );
        assert_eq!(Rational::parse("0/0"), None);
        assert_eq!(Rational::parse("1/0"), None);
        assert_eq!(Rational::parse("abc"), None);
        assert_eq!(Rational::parse(""), None);
        assert_eq!(Rational::parse("1e3"), None);
        assert_eq!(Rational::parse("."), None);
    }

    #[test]
    fn exact_division_and_float() {
        let r = Rational::parse("60000/1001").unwrap();
        let half = r.div_int(2).unwrap();
        assert_eq!(half.to_string(), "30000/1001");
        assert_eq!(half.to_f64(), 30000.0 / 1001.0);
        assert!(Rational::from_int(481).gt_int(480));
        assert!(!Rational::from_int(480).gt_int(480));
    }
}
