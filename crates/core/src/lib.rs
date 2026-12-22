//! Video Compressor engine: probing, content analysis, planning and encoding.
//! No UI dependencies - used by both the desktop app and the CLI.
//!
//! Typical flow for one file:
//! ```no_run
//! # fn main() -> vidcomp_core::Result<()> {
//! use vidcomp_core::*;
//! let settings = Config::load().settings;
//! let calib = Calibration::new();
//! let info = probe(std::path::Path::new("clip.mp4"))?;
//! let cx = if settings.smart_probe { analyze_complexity(&info, Trim::NONE) } else { None };
//! let plan = make_plan(&info, &settings, cx, Trim::NONE);
//! let out = output_path_for(&info, &plan, &settings, None);
//! let mut progress = |frac: f64, speed: Option<f64>, stage: &str| println!("{stage} {frac:.2} {speed:?}");
//! let result = encode(&info, &plan, &settings, &out, Trim::NONE, &calib, Some(&mut progress), None)?;
//! println!("{} -> {}", result.output, fmt_size(Some(result.size as f64)));
//! # Ok(()) }
//! ```

mod calibration;
mod command;
mod config;
mod cutonly;
mod edit;
mod editcmd;
mod encode;
mod encoders;
mod error;
mod fmt;
mod output;
mod partfile;
mod plan;
mod probe;
mod pyfmt;
mod pypath;
mod pystr_format;
mod rate;
mod rational;
mod settings;
mod textpic;
mod tools;

pub use calibration::Calibration;
pub use command::{apply_turbo, build_commands};
pub use config::{
    APP_NAME, CONFIG_VERSION, Config, config_dir, config_path, save_calibration,
    save_calibration_to,
};
pub use edit::{
    BlurShape, Edit, MAX_ZOOM, MIN_SEGMENT, Overlay, OverlayKind, PosKey, Span, TextFont,
    TextOutline, TextShadow, ZoomKey, blur_radius, edited_duration, feather_alpha, segments,
    view_at,
};
pub use encode::{CancelToken, EncodeResult, ProgressFn, encode, encode_edit, run_ffmpeg};
pub use encoders::{
    Codec, ENCODERS, EncoderSpec, Family, available_encoders, cached_available_encoders,
    cuda_available, encoder_by_name, encoder_or_default, nvenc_load, refresh_available_encoders,
};
pub use error::{Error, Result};
pub use fmt::{complexity_label, fmt_dur, fmt_fps, fmt_kbps, fmt_size, parse_time};
pub use output::{output_path_for, unique_path};
pub use plan::{
    Action, DEFAULT_BPP, FPS_EXP, PROBE_QP, Plan, QP_PER_OCTAVE, RES_EXP, STANDARD_HEIGHTS, Trim,
    make_edit_plan, make_plan, parse_ladder, quality_label, trim_bounds,
};
pub use probe::{AudioStream, MediaInfo, analyze_complexity, analyze_segments, probe};
pub use settings::{
    AudioCodec, AudioMode, Container, Decoder, FpsMode, IfSmaller, Multipass, RateControl, ResMode,
    Scaler, Settings, SizeUnit, TargetMode,
};
pub use tools::{
    RUNNING_MUTEX_NAME, SETUP_MUTEX_NAME, ffmpeg_available, ffmpeg_path, ffprobe_path,
    hold_running_marker, prewarm_tools, setup_running, which,
};

/// Starting child processes the way the engine does: no console window, in the kill-on-close
/// job, ffmpeg and ffprobe kept warm.
pub mod process {
    pub use crate::tools::{Child, Cmd, command};
}

/// File extensions treated as videos when adding folders.
pub const VIDEO_EXTS: [&str; 16] = [
    ".mp4", ".mkv", ".mov", ".avi", ".webm", ".flv", ".wmv", ".m4v", ".ts", ".mts", ".m2ts",
    ".mpg", ".mpeg", ".3gp", ".ogv", ".gif",
];

/// True if `path` has one of [`VIDEO_EXTS`] (case-insensitive).
pub fn is_video_file(path: &std::path::Path) -> bool {
    path.extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .is_some_and(|e| VIDEO_EXTS.contains(&e.as_str()))
}
