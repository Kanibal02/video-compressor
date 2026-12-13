//! Command line of `vidcomp`, kept option-for-option compatible with the command line of
//! the 1.x Python version, and its mapping onto engine [`Settings`].

use std::path::PathBuf;

use clap::Parser;
use clap::builder::{PossibleValuesParser, TypedValueParser};
use vidcomp_core::{
    AudioCodec, AudioMode, ENCODERS, FpsMode, ResMode, Settings, SizeUnit, TargetMode, Trim,
    parse_time,
};

const TARGET: &str = "target";
const VIDEO: &str = "resolution / framerate";
const ENCODING: &str = "encoding";
const OUTPUT: &str = "output";

/// Every option is an `Option` (or a flag) so that only what the user typed overrides
/// [`Settings::default`]: the CLI and the GUI share one set of defaults. (The Python CLI
/// repeated the defaults in argparse and its `--speed 5` had gone stale; the engine's is 4.)
#[derive(Debug, Parser)]
#[command(
    name = "vidcomp",
    bin_name = "vidcomp",
    version,
    about = "Compress videos to a target size with GPU encoding."
)]
pub struct Cli {
    /// files or folders
    #[arg(required = true, value_name = "INPUTS")]
    pub inputs: Vec<PathBuf>,

    /// target size (default 10)
    #[arg(short = 's', long, help_heading = TARGET)]
    pub size: Option<f64>,
    /// size is in MiB instead of MB
    #[arg(long, help_heading = TARGET)]
    pub mib: bool,
    /// target % of the original size instead
    #[arg(long, help_heading = TARGET)]
    pub percent: Option<f64>,
    /// total kbps instead of a size
    #[arg(long, help_heading = TARGET)]
    pub bitrate: Option<i64>,
    /// constant quality instead of a size
    #[arg(long, help_heading = TARGET)]
    pub cq: Option<i64>,

    /// keep source resolution
    #[arg(long, help_heading = VIDEO)]
    pub lock_res: bool,
    /// fixed output height (short side)
    #[arg(long, help_heading = VIDEO)]
    pub height: Option<i64>,
    #[arg(long, help_heading = VIDEO)]
    pub min_height: Option<i64>,
    #[arg(long, help_heading = VIDEO)]
    pub max_height: Option<i64>,
    /// keep source framerate
    #[arg(long, help_heading = VIDEO)]
    pub lock_fps: bool,
    /// fixed output framerate
    #[arg(long, help_heading = VIDEO)]
    pub fps: Option<f64>,
    #[arg(long, help_heading = VIDEO)]
    pub min_fps: Option<f64>,
    /// 0 = keep fps, drop resolution ... 100 = keep resolution, drop fps
    #[arg(long, help_heading = VIDEO)]
    pub priority: Option<i64>,
    /// 0 = cleaner frames (downscale more) ... 100 = more pixels
    #[arg(long, help_heading = VIDEO)]
    pub quality_bias: Option<i64>,
    /// skip the content complexity analysis
    #[arg(long, help_heading = VIDEO)]
    pub no_probe: bool,

    #[arg(long, help_heading = ENCODING, value_parser = PossibleValuesParser::new(ENCODERS.iter().map(|e| e.name)))]
    pub encoder: Option<String>,
    /// 1 fastest ... 7 best
    #[arg(long, help_heading = ENCODING)]
    pub speed: Option<i64>,
    #[arg(long, help_heading = ENCODING)]
    pub ten_bit: bool,
    /// fastest presets, slightly lower quality
    #[arg(long, help_heading = ENCODING)]
    pub turbo: bool,
    #[arg(long, help_heading = ENCODING, value_parser = choice(AudioMode::ALL, AudioMode::as_str))]
    pub audio: Option<AudioMode>,
    #[arg(long, help_heading = ENCODING, value_parser = choice(AudioCodec::ALL, AudioCodec::as_str))]
    pub audio_codec: Option<AudioCodec>,
    #[arg(long, help_heading = ENCODING)]
    pub audio_bitrate: Option<i64>,
    /// trim start (e.g. 1:05)
    #[arg(long, help_heading = ENCODING)]
    pub start: Option<String>,
    /// trim end
    #[arg(long, help_heading = ENCODING)]
    pub end: Option<String>,

    #[arg(short = 'o', long, help_heading = OUTPUT)]
    pub output_dir: Option<String>,
    /// template: {name} {target} {res} {fps} {codec}
    #[arg(long, help_heading = OUTPUT)]
    pub name: Option<String>,
    /// parallel encodes (default 2)
    #[arg(short = 'j', long, help_heading = OUTPUT)]
    pub jobs: Option<i64>,
    /// only print the plan
    #[arg(long, help_heading = OUTPUT)]
    pub dry_run: bool,
}

/// A clap parser accepting exactly the settings.json strings of a settings enum.
fn choice<T: Copy + Send + Sync + 'static>(
    all: &'static [T],
    as_str: fn(T) -> &'static str,
) -> impl TypedValueParser<Value = T> {
    PossibleValuesParser::new(all.iter().map(|v| as_str(*v))).try_map(move |text| {
        all.iter()
            .copied()
            .find(|v| as_str(*v) == text)
            .ok_or_else(|| format!("unknown value {text:?}"))
    })
}

/// Python truthiness of a number: `--percent 0` etc. are ignored, as in the 1.x Python
/// version.
fn truthy<T: Default + PartialEq + Copy>(v: Option<T>) -> Option<T> {
    v.filter(|x| *x != T::default())
}

impl Cli {
    /// Engine settings: [`Settings::default`] with the options the user passed on top.
    pub fn settings(&self) -> Settings {
        let mut s = Settings::default();
        if let Some(v) = self.size {
            s.target_size = v;
        }
        if self.mib {
            s.size_unit = SizeUnit::MiB;
        }
        macro_rules! copy {
            ($($opt:ident => $field:ident),+ $(,)?) => {
                $(if let Some(v) = &self.$opt {
                    s.$field = v.clone();
                })+
            };
        }
        copy!(
            min_height => min_height,
            max_height => max_height,
            min_fps => min_fps,
            priority => priority,
            quality_bias => quality_bias,
            encoder => encoder,
            speed => speed,
            audio => audio_mode,
            audio_codec => audio_codec,
            audio_bitrate => audio_bitrate,
            output_dir => output_dir,
            name => name_template,
            jobs => parallel_jobs,
        );
        if self.no_probe {
            s.smart_probe = false;
        }
        if self.ten_bit {
            s.ten_bit = true;
        }
        if self.turbo {
            s.turbo = true;
        }

        // Precedence: percent, then bitrate, then cq (as in the 1.x Python version); the
        // losers are ignored entirely.
        if let Some(p) = truthy(self.percent) {
            s.target_mode = TargetMode::Percent;
            s.target_percent = p;
        } else if let Some(b) = truthy(self.bitrate) {
            s.target_mode = TargetMode::Bitrate;
            s.target_bitrate = b;
        } else if let Some(q) = truthy(self.cq) {
            s.target_mode = TargetMode::Quality;
            s.cq = q;
        }
        if self.lock_res {
            s.res_mode = ResMode::Source;
        } else if let Some(h) = truthy(self.height) {
            s.res_mode = ResMode::Fixed;
            s.fixed_height = h;
        }
        if self.lock_fps {
            s.fps_mode = FpsMode::Source;
        } else if let Some(f) = truthy(self.fps) {
            s.fps_mode = FpsMode::Fixed;
            s.fixed_fps = f;
        }
        s
    }

    /// The trim range from `--start` / `--end`; an error text for unreadable times or an
    /// end that isn't after the start. (The 1.x Python version accepted `--start 5 --end 4`
    /// and encoded from 5 s to the end of the file.)
    pub fn trim(&self) -> Result<Trim, String> {
        let parse =
            |t: &Option<String>| parse_time(t.as_deref().unwrap_or("")).map_err(|e| e.to_string());
        let trim = Trim::new(parse(&self.start)?, parse(&self.end)?);
        // Same reading as the engine's trim_bounds: 0 means "not set" for both ends.
        let start = trim.start.filter(|v| *v != 0.0).unwrap_or(0.0);
        if let Some(end) = trim.end.filter(|v| *v != 0.0)
            && end <= start
        {
            return Err(format!(
                "--end ({}) must be after --start ({})",
                self.end.as_deref().unwrap_or_default(),
                self.start.as_deref().unwrap_or("0")
            ));
        }
        Ok(trim)
    }
}

/// Number of worker threads (at least one, like Python's `max(1, jobs)`).
pub fn workers(settings: &Settings) -> usize {
    usize::try_from(settings.parallel_jobs.max(1)).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        let mut argv = vec!["vidcomp"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv) {
            Ok(cli) => cli,
            Err(e) => panic!("parse failed: {e}"),
        }
    }

    fn settings(args: &[&str]) -> Settings {
        parse(args).settings()
    }

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn no_options_means_engine_defaults() {
        let cli = parse(&["a.mp4"]);
        assert_eq!(cli.settings(), Settings::default());
        assert_eq!(cli.trim().ok(), Some(Trim::NONE));
        assert_eq!(cli.inputs, vec![PathBuf::from("a.mp4")]);
        assert_eq!(workers(&cli.settings()), 2);
        assert!(!cli.dry_run);
    }

    #[test]
    fn every_value_option() {
        let s = settings(&[
            "a.mp4",
            "b dir",
            "-s",
            "7.5",
            "--mib",
            "--min-height",
            "240",
            "--max-height",
            "1440",
            "--min-fps",
            "20",
            "--priority",
            "80",
            "--quality-bias",
            "30",
            "--no-probe",
            "--encoder",
            "av1_nvenc",
            "--speed",
            "6",
            "--ten-bit",
            "--turbo",
            "--audio",
            "mix",
            "--audio-codec",
            "opus",
            "--audio-bitrate",
            "96",
            "-o",
            "out dir",
            "--name",
            "{name}_x",
            "-j",
            "3",
        ]);
        let expected = Settings {
            target_size: 7.5,
            size_unit: SizeUnit::MiB,
            min_height: 240,
            max_height: 1440,
            min_fps: 20.0,
            priority: 80,
            quality_bias: 30,
            smart_probe: false,
            encoder: "av1_nvenc".into(),
            speed: 6,
            ten_bit: true,
            turbo: true,
            audio_mode: AudioMode::Mix,
            audio_codec: AudioCodec::Opus,
            audio_bitrate: 96,
            output_dir: "out dir".into(),
            name_template: "{name}_x".into(),
            parallel_jobs: 3,
            ..Settings::default()
        };
        assert_eq!(s, expected);
    }

    #[test]
    fn long_forms_and_dry_run() {
        let cli = parse(&[
            "a.mp4",
            "--size",
            "3",
            "--output-dir",
            "o",
            "--jobs",
            "0",
            "--dry-run",
        ]);
        let s = cli.settings();
        assert_eq!(s.target_size, 3.0);
        assert_eq!(s.output_dir, "o");
        assert_eq!(s.parallel_jobs, 0);
        assert_eq!(workers(&s), 1);
        assert!(cli.dry_run);
    }

    #[test]
    fn target_mode_precedence() {
        let s = settings(&["a", "--percent", "20", "--bitrate", "900", "--cq", "30"]);
        assert_eq!(s.target_mode, TargetMode::Percent);
        assert_eq!(s.target_percent, 20.0);
        assert_eq!(s.target_bitrate, Settings::default().target_bitrate);
        assert_eq!(s.cq, Settings::default().cq);

        let s = settings(&["a", "--bitrate", "900", "--cq", "30"]);
        assert_eq!(s.target_mode, TargetMode::Bitrate);
        assert_eq!(s.target_bitrate, 900);
        assert_eq!(s.cq, Settings::default().cq);

        let s = settings(&["a", "--cq", "30"]);
        assert_eq!(s.target_mode, TargetMode::Quality);
        assert_eq!(s.cq, 30);

        // Zero is falsy in Python, so it falls through to the next mode.
        let s = settings(&["a", "--percent", "0", "--bitrate", "900"]);
        assert_eq!(s.target_mode, TargetMode::Bitrate);
        let s = settings(&["a", "--cq", "0"]);
        assert_eq!(s.target_mode, TargetMode::Size);
    }

    #[test]
    fn resolution_and_fps_modes() {
        let s = settings(&["a", "--lock-res", "--height", "720"]);
        assert_eq!(s.res_mode, ResMode::Source);
        assert_eq!(s.fixed_height, Settings::default().fixed_height);
        let s = settings(&["a", "--height", "720"]);
        assert_eq!((s.res_mode, s.fixed_height), (ResMode::Fixed, 720));

        let s = settings(&["a", "--lock-fps", "--fps", "30"]);
        assert_eq!(s.fps_mode, FpsMode::Source);
        let s = settings(&["a", "--fps", "23.976"]);
        assert_eq!((s.fps_mode, s.fixed_fps), (FpsMode::Fixed, 23.976));
        let s = settings(&["a", "--fps", "0"]);
        assert_eq!(s.fps_mode, FpsMode::Auto);
    }

    #[test]
    fn trim_parsing() {
        let cli = parse(&["a", "--start", "1:05", "--end", "90.5"]);
        assert_eq!(cli.trim().ok(), Some(Trim::new(Some(65.0), Some(90.5))));
        let cli = parse(&["a", "--end", "0:10"]);
        assert_eq!(cli.trim().ok(), Some(Trim::new(None, Some(10.0))));
        let cli = parse(&["a", "--start", "abc"]);
        assert_eq!(cli.trim().err().as_deref(), Some("Bad time: 'abc'"));
        // 0 means "not set", as in the engine.
        let cli = parse(&["a", "--start", "5", "--end", "0"]);
        assert_eq!(cli.trim().ok(), Some(Trim::new(Some(5.0), Some(0.0))));
        for (start, end) in [("5", "4"), ("5", "0:05"), ("0", "-1")] {
            let (start, end) = (format!("--start={start}"), format!("--end={end}"));
            let cli = parse(&["a", &start, &end]);
            let end = cli.end.clone().unwrap_or_default();
            let err = cli.trim().err().unwrap_or_default();
            assert!(
                err.starts_with(&format!("--end ({end}) must be after")),
                "{err}"
            );
        }
    }

    #[test]
    fn usage_errors() {
        let bad: &[&[&str]] = &[
            &[],
            &["a", "--encoder", "nope"],
            &["a", "--audio", "stereo"],
            &["a", "--audio-codec", "mp3"],
            &["a", "-s", "ten"],
            &["a", "--cq", "1.5"],
            &["a", "--bogus"],
        ];
        for args in bad {
            let mut argv = vec!["vidcomp"];
            argv.extend_from_slice(args);
            let err = Cli::try_parse_from(&argv).err();
            assert_eq!(err.map(|e| e.exit_code()), Some(2), "{args:?}");
        }
    }

    #[test]
    fn every_encoder_is_accepted() {
        for e in &ENCODERS {
            assert_eq!(settings(&["a", "--encoder", e.name]).encoder, e.name);
        }
    }
}
