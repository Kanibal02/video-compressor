//! Rate-control calibration: how much each encoder over/undershoots the requested bitrate.
//! Learned from finished encodes so the first attempt lands just under the target.
//!
//! Policy (the owner prefers a small undershoot to re-encoding a big file):
//! * Every key starts at 1.0. With `-maxrate` equal to `-b:v` (see [`crate::build_commands`])
//!   NVENC HEVC/H.264 delivered 0.99-1.02x of the request on 40 s+ clips, so there is no
//!   bias left to seed.
//! * NVENC keys are kept within 1.0..1.25. The factor divides the request, so learning can
//!   only lower it: an encoder that came in under (NVENC normal mode 0.88-1.0, AV1 down to
//!   0.53 at low rates) never makes the next file ask for more than the size model says
//!   and overshoot. One that systematically overshoots (another GPU or driver) is learned.
//! * NVENC results above 1.15x are not learned. The VBV buffer bounds what rate control
//!   can overspend; beyond that the content needed more bits than the rate allows at the
//!   quantizer ceiling (seen at 1.3-9x on high-motion 1080p at 800 kbps), which says
//!   nothing about the next file.
//! * QSV, AMF and CPU keys keep 0.9..1.5: their arguments weren't changed or measured,
//!   QSV/AMF still allow a 1.5x peak, and a retry catches the rest.
//! * Values learned before config version 5 (under the old 1.5x peak, often drifted to
//!   1.4) are dropped when the config loads.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;

use crate::encoders::{Family, encoder_by_name};
use crate::pyfmt::{py_float, py_max, py_min};
use crate::settings::Settings;

/// Weight of a new measurement in the moving average.
const ALPHA: f64 = 0.5;
/// NVENC measurements above this are content (quantizer ceiling), not rate control.
const NVENC_MAX_LEARNED: f64 = 1.15;

/// Allowed range of the stored factor for a key (`encoder|rc[|turbo]`).
fn bounds(key: &str) -> (f64, f64) {
    let encoder = key.split('|').next().unwrap_or_default();
    match encoder_by_name(encoder) {
        Some(e) if e.family == Family::Nvenc => (1.0, 1.25),
        _ => (0.9, 1.5),
    }
}

/// Clamps `x` into the key's range; NaN becomes the lower bound (Python's
/// `min(hi, max(lo, nan))`).
fn clamp(key: &str, x: f64) -> f64 {
    let (lo, hi) = bounds(key);
    py_min(hi, py_max(lo, x))
}

/// Shared, thread-safe calibration table (cheap to clone: clones share the same table).
/// Values are output/requested size ratios; see the module docs for the ranges.
#[derive(Debug, Clone)]
pub struct Calibration {
    table: Arc<Mutex<BTreeMap<String, f64>>>,
}

impl Default for Calibration {
    fn default() -> Self {
        Self::new()
    }
}

impl Calibration {
    /// An empty table: every key reads 1.0 until something is learned.
    pub fn new() -> Self {
        Self {
            table: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// A table holding saved values (e.g. [`crate::Config::calibration`]), clamped.
    pub fn with_saved(saved: &BTreeMap<String, f64>) -> Self {
        let c = Self::new();
        c.merge(saved.iter().map(|(k, v)| (k.clone(), *v)));
        c
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, f64>> {
        // The table is always left consistent, so a poisoned lock is still usable.
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Calibration key for settings, e.g. `hevc_nvenc|vbr|turbo`.
    pub fn key(s: &Settings) -> String {
        let turbo = if s.turbo { "|turbo" } else { "" };
        format!("{}|{}{turbo}", s.encoder, s.rate_control)
    }

    /// The ratio for `key`, 1.0 when unknown.
    pub fn get(&self, key: &str) -> f64 {
        self.lock().get(key).copied().unwrap_or(1.0)
    }

    /// A copy of the whole table (what gets saved to settings.json).
    pub fn snapshot(&self) -> BTreeMap<String, f64> {
        self.lock().clone()
    }

    /// Sets values (clamped to each key's range), keeping other keys.
    pub fn merge(&self, values: impl IntoIterator<Item = (String, f64)>) {
        let mut t = self.lock();
        for (k, v) in values {
            let v = clamp(&k, v);
            t.insert(k, v);
        }
    }

    /// Merges a JSON object of `key: number` pairs, skipping entries that aren't numbers
    /// (Python's `set_calibration`).
    pub fn merge_json(&self, value: &Value) {
        self.merge(parse_json(value));
    }

    /// Moves the stored factor toward `ratio`, the delivered/expected size ratio an encode
    /// just measured (`encode` divides its request by the stored factor, so `ratio` is the
    /// encoder's own error and doesn't depend on the old value).
    ///
    /// Deliberately different from Python's `_learn` (`old * 0.5 + old * ratio * 0.5`),
    /// whose only fixed point was 1.0: an encoder that steadily overshot by 10% walked the
    /// value to the 1.4 clamp within a few encodes, and every later file landed about 25%
    /// under its target. Non-finite ratios and NVENC outliers (see the module docs) are
    /// ignored.
    pub fn learn(&self, s: &Settings, ratio: f64) {
        let key = Self::key(s);
        let (lo, hi) = bounds(&key);
        if !ratio.is_finite() || ratio <= 0.0 || (lo >= 1.0 && ratio > NVENC_MAX_LEARNED) {
            return;
        }
        let mut t = self.lock();
        let old = t.get(&key).copied().unwrap_or(1.0);
        let new = old * (1.0 - ALPHA) + ratio * ALPHA;
        t.insert(key, py_min(hi, py_max(lo, new)));
    }
}

/// `key: number` pairs of a JSON object, clamped like the table; non-numbers skipped.
pub(crate) fn parse_json(value: &Value) -> BTreeMap<String, f64> {
    let Some(obj) = value.as_object() else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter_map(|(k, v)| {
            let x = match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => py_float(s),
                Value::Bool(b) => Some(f64::from(u8::from(*b))),
                _ => None,
            }?;
            Some((k.clone(), clamp(k, x)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::RateControl;
    use serde_json::json;

    #[test]
    fn keys_start_at_one_and_clones_share() {
        let c = Calibration::new();
        let mut s = Settings::default();
        assert_eq!(Calibration::key(&s), "hevc_nvenc|vbr");
        assert_eq!(c.get("hevc_nvenc|vbr"), 1.0);
        assert!(c.snapshot().is_empty());
        s.turbo = true;
        s.rate_control = RateControl::Cbr;
        assert_eq!(Calibration::key(&s), "hevc_nvenc|cbr|turbo");
        c.learn(&s, 1.1);
        assert!((c.get("hevc_nvenc|cbr|turbo") - 1.05).abs() < 1e-12);
        let shared = c.clone();
        shared.learn(&s, 1.1);
        assert!(
            (c.get("hevc_nvenc|cbr|turbo") - 1.075).abs() < 1e-12,
            "clones share"
        );
    }

    /// NVENC: learning can only lower the request (factor >= 1), undershoots pull an
    /// elevated factor back down, and quantizer-ceiling outliers are ignored.
    #[test]
    fn nvenc_policy() {
        let c = Calibration::new();
        let s = Settings::default();
        let key = Calibration::key(&s);
        for _ in 0..10 {
            c.learn(&s, 0.6); // AV1-style undershoot
        }
        assert_eq!(c.get(&key), 1.0);
        c.learn(&s, 1.1);
        assert!((c.get(&key) - 1.05).abs() < 1e-12);
        c.learn(&s, 0.98);
        assert!((c.get(&key) - 1.015).abs() < 1e-12);
        c.learn(&s, 3.0); // QP ceiling: not rate control
        c.learn(&s, f64::NAN);
        c.learn(&s, f64::INFINITY);
        assert!((c.get(&key) - 1.015).abs() < 1e-12);
        for _ in 0..30 {
            c.learn(&s, 1.15);
        }
        assert!((c.get(&key) - 1.15).abs() < 1e-6);
        c.merge([(key.clone(), 2.0), ("av1_nvenc|vbr|turbo".into(), 0.5)]);
        assert_eq!(c.get(&key), 1.25);
        assert_eq!(c.get("av1_nvenc|vbr|turbo"), 1.0);
    }

    /// Unmeasured families: a wider range both ways, converging to what they deliver.
    #[test]
    fn other_encoders_converge_to_the_measured_ratio() {
        let c = Calibration::new();
        let s = Settings {
            encoder: "hevc_qsv".into(),
            ..Default::default()
        };
        let key = Calibration::key(&s);
        let plan_kbps = 1000.0;
        let mut last_output = 0.0;
        for _ in 0..30 {
            let asked = plan_kbps / c.get(&key);
            let produced = asked * 1.3;
            c.learn(&s, produced / asked);
            last_output = produced;
        }
        assert!((c.get(&key) - 1.3).abs() < 1e-6, "{}", c.get(&key));
        assert!(
            (last_output / plan_kbps - 1.0).abs() < 1e-3,
            "{last_output}"
        );
        for _ in 0..30 {
            c.learn(&s, 0.5);
        }
        assert_eq!(c.get(&key), 0.9);
        for _ in 0..30 {
            c.learn(&s, 4.0);
        }
        assert_eq!(c.get(&key), 1.5);
    }

    #[test]
    fn merging() {
        let c = Calibration::new();
        c.merge_json(
            &json!({"a": 2.0, "b": "0.95", "c": null, "d": [1], "e": 0.1, "f": "nan",
                             "hevc_nvenc|vbr": 1.4, "h264_nvenc|vbr|turbo": 0.8}),
        );
        let snap = c.snapshot();
        assert_eq!(snap["a"], 1.5);
        assert_eq!(snap["b"], 0.95);
        assert_eq!(snap["e"], 0.9);
        assert_eq!(snap["f"], 0.9); // like Python: min(hi, max(lo, nan)) == lo
        assert_eq!(snap["hevc_nvenc|vbr"], 1.25);
        assert_eq!(snap["h264_nvenc|vbr|turbo"], 1.0);
        assert!(!snap.contains_key("c") && !snap.contains_key("d"));
        let saved = BTreeMap::from([("hevc_nvenc|vbr".to_string(), 1.2)]);
        assert_eq!(Calibration::with_saved(&saved).get("hevc_nvenc|vbr"), 1.2);
    }
}
