//! User settings: every option of the app with its default, lenient loading from JSON and
//! the target size helpers.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::encoders::{EncoderSpec, encoder_or_default};
use crate::probe::MediaInfo;
use crate::pyfmt::{fmt_g, py_float, py_int, trunc_i64};

/// Declares a settings enum that (de)serializes as the Python string value.
macro_rules! str_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $var:ident = $s:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($(#[$vmeta])* $var),+ }

        impl $name {
            /// Every value, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$var),+];

            /// The string stored in settings.json.
            pub fn as_str(self) -> &'static str {
                match self { $($name::$var => $s),+ }
            }

            /// Parses the settings.json string; `None` for unknown values.
            pub fn parse(s: &str) -> Option<Self> {
                match s { $($s => Some($name::$var),)+ _ => None }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                Self::parse(&s).ok_or_else(|| {
                    serde::de::Error::custom(format!(concat!("unknown ", stringify!($name), " {:?}"), s))
                })
            }
        }
    };
}

str_enum!(
    /// What the size budget is derived from.
    TargetMode { Size = "size", Percent = "percent", Bitrate = "bitrate", Quality = "quality" }
);
str_enum!(
    /// `MB` = 1000^2 bytes, `MiB` = 1024^2 bytes.
    SizeUnit { MB = "MB", MiB = "MiB" }
);
str_enum!(
    /// What to do when the source is already under the target.
    IfSmaller { Copy = "copy", Skip = "skip", Encode = "encode" }
);
str_enum!(
    /// Output resolution policy.
    ResMode { Auto = "auto", Source = "source", Fixed = "fixed" }
);
str_enum!(
    /// Output framerate policy.
    FpsMode { Auto = "auto", Source = "source", Fixed = "fixed" }
);
str_enum!(
    /// Rate control for bitrate-targeted encodes.
    RateControl { Vbr = "vbr", Cbr = "cbr" }
);
str_enum!(
    /// NVENC multipass mode.
    Multipass { Disabled = "disabled", Qres = "qres", Fullres = "fullres" }
);
str_enum!(
    /// Decoder choice (NVDEC or CPU).
    Decoder { Auto = "auto", Cpu = "cpu", Gpu = "gpu" }
);
str_enum!(
    /// Scaling filter.
    Scaler { Lanczos = "lanczos", Bicubic = "bicubic", Bilinear = "bilinear" }
);
str_enum!(
    /// Which audio streams to keep.
    AudioMode { First = "first", Mix = "mix", All = "all", None = "none" }
);
str_enum!(
    /// Audio codec.
    AudioCodec { Aac = "aac", Opus = "opus", Copy = "copy" }
);
str_enum!(
    /// Output container.
    Container { Mp4 = "mp4", Mkv = "mkv" }
);

/// All user options. Field names, defaults and JSON shape match the Python `Settings`
/// dataclass, so settings.json files are interchangeable. Heights refer to the SHORT side,
/// so 1080p portrait works too.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Settings {
    // target
    pub target_mode: TargetMode,
    pub target_size: f64,
    pub size_unit: SizeUnit,
    pub target_percent: f64,
    /// Total kbps (video + audio).
    pub target_bitrate: i64,
    /// Constant quality value (quality mode).
    pub cq: i64,
    /// % below target to aim for. 2.0 since 2.0.0 (was 3.0): with the measured size model
    /// in [`crate::encode`], files land at about 96-98% of the target.
    pub safety_margin: f64,
    /// Re-encodes allowed if the result overshoots.
    pub max_attempts: i64,
    pub if_smaller: IfSmaller,

    // resolution
    pub res_mode: ResMode,
    pub fixed_height: i64,
    pub min_height: i64,
    pub max_height: i64,
    pub snap_standard: bool,

    // framerate
    pub fps_mode: FpsMode,
    pub fixed_fps: f64,
    pub min_fps: f64,
    pub max_fps: f64,
    pub fps_ladder: String,
    /// Prefer fps that divide the source evenly (no judder).
    pub prefer_clean_fps: bool,

    // trade-offs
    /// 0 = keep smoothness (fps) ... 100 = keep detail (resolution).
    pub priority: i64,
    /// 0 = cleaner frames (downscale more) ... 100 = max resolution.
    pub quality_bias: i64,
    pub smart_probe: bool,

    // video encoder
    /// ffmpeg encoder name (see [`crate::ENCODERS`]).
    pub encoder: String,
    /// 1 fastest ... 7 best quality (NVENC p4: p5+ is slower, no better).
    pub speed: i64,
    pub rate_control: RateControl,
    /// NVENC. `qres` since 2.0.0 (was `disabled`): with `-maxrate` equal to `-b:v` it keeps
    /// non-turbo HEVC/H.264 at 0.996-1.006x of the requested size instead of 0.93-1.0x, for
    /// about 3% more time. Turbo turns it off (see [`crate::apply_turbo`]).
    pub multipass: Multipass,
    pub ten_bit: bool,
    pub spatial_aq: bool,
    pub temporal_aq: bool,
    /// Measured: no VMAF gain, ~8% slower.
    pub lookahead: i64,
    pub decoder: Decoder,
    pub tonemap_hdr: bool,
    pub scaler: Scaler,

    // audio
    pub audio_mode: AudioMode,
    pub audio_codec: AudioCodec,
    pub audio_bitrate: i64,
    /// Lower audio bitrate when the budget is tiny.
    pub audio_auto: bool,
    pub audio_mono: bool,

    // output
    /// Empty = next to the source.
    pub output_dir: String,
    pub name_template: String,
    pub container: Container,
    pub overwrite: bool,
    pub strip_metadata: bool,

    // performance
    pub parallel_jobs: i64,
    pub low_priority: bool,
    /// Trade a little quality for ~1.5-1.7x speed (see [`crate::apply_turbo`]).
    pub turbo: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            target_mode: TargetMode::Size,
            target_size: 10.0,
            size_unit: SizeUnit::MB,
            target_percent: 25.0,
            target_bitrate: 3000,
            cq: 28,
            safety_margin: 2.0,
            max_attempts: 3,
            if_smaller: IfSmaller::Copy,
            res_mode: ResMode::Auto,
            fixed_height: 1080,
            min_height: 360,
            max_height: 2160,
            snap_standard: false,
            fps_mode: FpsMode::Auto,
            fixed_fps: 30.0,
            min_fps: 24.0,
            max_fps: 240.0,
            fps_ladder: "60, 50, 48, 30, 25, 24, 20, 15".into(),
            prefer_clean_fps: true,
            priority: 50,
            quality_bias: 50,
            smart_probe: true,
            encoder: "hevc_nvenc".into(),
            speed: 4,
            rate_control: RateControl::Vbr,
            multipass: Multipass::Qres,
            ten_bit: false,
            spatial_aq: true,
            temporal_aq: true,
            lookahead: 0,
            decoder: Decoder::Auto,
            tonemap_hdr: true,
            scaler: Scaler::Lanczos,
            audio_mode: AudioMode::First,
            audio_codec: AudioCodec::Aac,
            audio_bitrate: 128,
            audio_auto: true,
            audio_mono: false,
            output_dir: String::new(),
            name_template: "{name}_{target}".into(),
            container: Container::Mp4,
            overwrite: false,
            strip_metadata: false,
            parallel_jobs: 2,
            low_priority: true,
            turbo: false,
        }
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => py_float(s),
        _ => None,
    }
}

/// Python `int(v)`: ints as-is, floats truncated, numeric strings parsed.
fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && f.abs() < 9.2e18)
                .map(trunc_i64)
        }),
        Value::String(s) => py_int(s),
        _ => None,
    }
}

fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        _ => None,
    }
}

fn as_string(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

impl Settings {
    /// Lenient load like Python `Settings.from_dict`: unknown keys are ignored and a missing,
    /// wrong-typed or unknown-valued field keeps its default instead of failing the load.
    /// Ints are accepted for floats and floats (truncated) for ints.
    pub fn from_json(value: &Value) -> Settings {
        let mut s = Settings::default();
        if let Some(map) = value.as_object() {
            s.apply_json(map);
        }
        s
    }

    fn apply_json(&mut self, m: &Map<String, Value>) {
        macro_rules! set {
            ($field:ident, $conv:expr) => {
                if let Some(v) = m.get(stringify!($field)).and_then($conv) {
                    self.$field = v;
                }
            };
        }
        macro_rules! set_enum {
            ($field:ident, $ty:ident) => {
                set!($field, |v: &Value| v.as_str().and_then($ty::parse));
            };
        }
        set_enum!(target_mode, TargetMode);
        set!(target_size, as_f64);
        set_enum!(size_unit, SizeUnit);
        set!(target_percent, as_f64);
        set!(target_bitrate, as_i64);
        set!(cq, as_i64);
        set!(safety_margin, as_f64);
        set!(max_attempts, as_i64);
        set_enum!(if_smaller, IfSmaller);
        set_enum!(res_mode, ResMode);
        set!(fixed_height, as_i64);
        set!(min_height, as_i64);
        set!(max_height, as_i64);
        set!(snap_standard, as_bool);
        set_enum!(fps_mode, FpsMode);
        set!(fixed_fps, as_f64);
        set!(min_fps, as_f64);
        set!(max_fps, as_f64);
        set!(fps_ladder, as_string);
        set!(prefer_clean_fps, as_bool);
        set!(priority, as_i64);
        set!(quality_bias, as_i64);
        set!(smart_probe, as_bool);
        set!(encoder, |v: &Value| v
            .as_str()
            .filter(|name| crate::encoders::encoder_by_name(name).is_some())
            .map(str::to_string));
        set!(speed, as_i64);
        set_enum!(rate_control, RateControl);
        set_enum!(multipass, Multipass);
        set!(ten_bit, as_bool);
        set!(spatial_aq, as_bool);
        set!(temporal_aq, as_bool);
        set!(lookahead, as_i64);
        set_enum!(decoder, Decoder);
        set!(tonemap_hdr, as_bool);
        set_enum!(scaler, Scaler);
        set_enum!(audio_mode, AudioMode);
        set_enum!(audio_codec, AudioCodec);
        set!(audio_bitrate, as_i64);
        set!(audio_auto, as_bool);
        set!(audio_mono, as_bool);
        set!(output_dir, as_string);
        set!(name_template, as_string);
        set_enum!(container, Container);
        set!(overwrite, as_bool);
        set!(strip_metadata, as_bool);
        set!(parallel_jobs, as_i64);
        set!(low_priority, as_bool);
        set!(turbo, as_bool);
    }

    /// The JSON object Python's `Settings.to_dict()` produces.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The selected encoder, or `ENCODERS[0]` when the name is unknown (as in Python).
    pub fn encoder_spec(&self) -> &'static EncoderSpec {
        encoder_or_default(&self.encoder)
    }

    /// Target file size in bytes, or `None` when the mode has no size target.
    /// `duration` is the trimmed length; percent targets scale with it.
    pub fn target_bytes(&self, info: Option<&MediaInfo>, duration: Option<f64>) -> Option<i64> {
        match self.target_mode {
            TargetMode::Size => {
                let unit = if self.size_unit == SizeUnit::MB {
                    1_000_000.0
                } else {
                    1_048_576.0
                };
                Some(trunc_i64(self.target_size * unit))
            }
            TargetMode::Percent => {
                let info = info?;
                let frac = match duration {
                    Some(d) if d != 0.0 => d / info.duration,
                    _ => 1.0,
                };
                Some(trunc_i64(
                    info.size as f64 * self.target_percent / 100.0 * frac,
                ))
            }
            _ => None,
        }
    }

    /// Short description of the target used in output names: `10MB`, `25pct`, `3000k`, `cq28`.
    pub fn target_label(&self) -> String {
        match self.target_mode {
            TargetMode::Size => format!("{}{}", fmt_g(self.target_size), self.size_unit),
            TargetMode::Percent => format!("{}pct", fmt_g(self.target_percent)),
            TargetMode::Bitrate => format!("{}k", self.target_bitrate),
            TargetMode::Quality => format!("cq{}", self.cq),
        }
    }
}

impl<'de> Deserialize<'de> for Settings {
    /// Always lenient (see [`Settings::from_json`]); never fails on a JSON value.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Settings::from_json(&Value::deserialize(d)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trip_shape() {
        let s = Settings::default();
        let v = s.to_json();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 47);
        assert_eq!(v["target_mode"], json!("size"));
        assert_eq!(v["size_unit"], json!("MB"));
        assert_eq!(v["target_size"], json!(10.0));
        assert_eq!(v["encoder"], json!("hevc_nvenc"));
        assert_eq!(Settings::from_json(&v), s);
    }

    #[test]
    fn lenient_load() {
        let s = Settings::from_json(&json!({
            "cq": 30.0, "speed": 7.9, "target_size": 8, "unknown": 1, "target_mode": "bogus",
            "encoder": "nope", "audio_codec": "opus", "turbo": "yes", "fps_ladder": 5,
            "priority": "70", "spatial_aq": 0,
        }));
        assert_eq!(s.cq, 30);
        assert_eq!(s.speed, 7);
        assert_eq!(s.target_size, 8.0);
        assert_eq!(s.target_mode, TargetMode::Size);
        assert_eq!(s.encoder, "hevc_nvenc");
        assert_eq!(s.audio_codec, AudioCodec::Opus);
        assert!(!s.turbo);
        assert_eq!(s.fps_ladder, Settings::default().fps_ladder);
        assert_eq!(s.priority, 70);
        assert!(!s.spatial_aq);
        assert_eq!(Settings::from_json(&json!([1, 2])), Settings::default());
        let parsed: Settings = serde_json::from_str("{\"cq\": 22}").unwrap();
        assert_eq!(parsed.cq, 22);
    }

    #[test]
    fn targets() {
        let mut s = Settings {
            target_size: 25.5,
            ..Default::default()
        };
        assert_eq!(s.target_bytes(None, None), Some(25_500_000));
        assert_eq!(s.target_label(), "25.5MB");
        s.size_unit = SizeUnit::MiB;
        s.target_size = 8.0;
        assert_eq!(s.target_bytes(None, None), Some(8_388_608));
        assert_eq!(s.target_label(), "8MiB");
        s.target_mode = TargetMode::Percent;
        s.target_percent = 12.5;
        assert_eq!(s.target_bytes(None, None), None);
        assert_eq!(s.target_label(), "12.5pct");
        s.target_mode = TargetMode::Bitrate;
        assert_eq!(s.target_label(), "3000k");
        assert_eq!(s.target_bytes(None, None), None);
        s.target_mode = TargetMode::Quality;
        assert_eq!(s.target_label(), "cq28");
    }
}
