//! The table of supported video encoders and detection of which ones work here.

use std::sync::{Condvar, Mutex, TryLockError};
use std::thread;
use std::time::Duration;

use serde::Serialize;

use crate::tools;

/// Video codec produced by an encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    /// `"h264"`, `"hevc"` or `"av1"` (also the `{codec}` output-name token).
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
        }
    }
}

/// Hardware vendor / software family of an encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Nvenc,
    Qsv,
    Amf,
    Cpu,
}

impl Family {
    /// `"nvenc"`, `"qsv"`, `"amf"` or `"cpu"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Family::Nvenc => "nvenc",
            Family::Qsv => "qsv",
            Family::Amf => "amf",
            Family::Cpu => "cpu",
        }
    }
}

/// One entry of [`ENCODERS`].
#[derive(Debug, PartialEq, Serialize)]
pub struct EncoderSpec {
    /// ffmpeg encoder name, also the value stored in `Settings::encoder`.
    pub name: &'static str,
    pub label: &'static str,
    pub codec: Codec,
    pub family: Family,
    /// Bits needed relative to hevc_nvenc (lower = better).
    pub efficiency: f64,
    /// Can produce 10-bit output.
    pub ten_bit: bool,
}

const fn spec(
    name: &'static str,
    label: &'static str,
    codec: Codec,
    family: Family,
    efficiency: f64,
    ten_bit: bool,
) -> EncoderSpec {
    EncoderSpec {
        name,
        label,
        codec,
        family,
        efficiency,
        ten_bit,
    }
}

/// Every encoder the app knows, in display order. The first entry is the fallback for an
/// unknown encoder name, as in the Python version.
pub static ENCODERS: [EncoderSpec; 12] = [
    spec(
        "h264_nvenc",
        "H.264 - NVIDIA NVENC  (plays everywhere)",
        Codec::H264,
        Family::Nvenc,
        1.35,
        false,
    ),
    spec(
        "hevc_nvenc",
        "H.265 / HEVC - NVIDIA NVENC  (recommended)",
        Codec::Hevc,
        Family::Nvenc,
        1.00,
        true,
    ),
    spec(
        "av1_nvenc",
        "AV1 - NVIDIA NVENC  (best quality per MB)",
        Codec::Av1,
        Family::Nvenc,
        0.82,
        true,
    ),
    spec(
        "h264_qsv",
        "H.264 - Intel QuickSync",
        Codec::H264,
        Family::Qsv,
        1.40,
        false,
    ),
    spec(
        "hevc_qsv",
        "HEVC - Intel QuickSync",
        Codec::Hevc,
        Family::Qsv,
        1.05,
        true,
    ),
    spec(
        "av1_qsv",
        "AV1 - Intel QuickSync",
        Codec::Av1,
        Family::Qsv,
        0.88,
        true,
    ),
    spec(
        "h264_amf",
        "H.264 - AMD AMF",
        Codec::H264,
        Family::Amf,
        1.50,
        false,
    ),
    spec(
        "hevc_amf",
        "HEVC - AMD AMF",
        Codec::Hevc,
        Family::Amf,
        1.10,
        true,
    ),
    spec(
        "av1_amf",
        "AV1 - AMD AMF",
        Codec::Av1,
        Family::Amf,
        0.90,
        true,
    ),
    spec(
        "libx264",
        "H.264 - CPU x264  (slow, 2-pass)",
        Codec::H264,
        Family::Cpu,
        1.10,
        false,
    ),
    spec(
        "libx265",
        "HEVC - CPU x265  (very slow, 2-pass)",
        Codec::Hevc,
        Family::Cpu,
        0.85,
        true,
    ),
    spec(
        "libsvtav1",
        "AV1 - CPU SVT-AV1  (slow)",
        Codec::Av1,
        Family::Cpu,
        0.75,
        true,
    ),
];

/// Looks an encoder up by its ffmpeg name.
pub fn encoder_by_name(name: &str) -> Option<&'static EncoderSpec> {
    ENCODERS.iter().find(|e| e.name == name)
}

/// The encoder for `name`, or `ENCODERS[0]` when unknown (Python's
/// `ENCODER_BY_NAME.get(name, ENCODERS[0])`).
pub fn encoder_or_default(name: &str) -> &'static EncoderSpec {
    encoder_by_name(name).unwrap_or(&ENCODERS[0])
}

static CACHE: Mutex<Option<Vec<&'static EncoderSpec>>> = Mutex::new(None);
/// Serialises detection so concurrent callers wait for one run instead of starting several.
static DETECTING: Mutex<()> = Mutex::new(());

const DETECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Encoders compiled into ffmpeg AND actually usable on this machine (hardware encoders are
/// test-encoded, since being compiled in doesn't mean the GPU exists). Blocks on the first
/// call (a second or two); later calls return the cached list.
pub fn available_encoders() -> Vec<&'static EncoderSpec> {
    if let Some(cached) = cached_available_encoders() {
        return cached;
    }
    let _guard = DETECTING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = cached_available_encoders() {
        return cached;
    }
    store(detect())
}

/// Runs detection again, replacing the cached list.
pub fn refresh_available_encoders() -> Vec<&'static EncoderSpec> {
    let _guard = DETECTING.lock().unwrap_or_else(|e| e.into_inner());
    store(detect())
}

/// The detected list if detection has already finished, without blocking on it.
pub fn cached_available_encoders() -> Option<Vec<&'static EncoderSpec>> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn store(list: Vec<&'static EncoderSpec>) -> Vec<&'static EncoderSpec> {
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(list.clone());
    list
}

/// Whether hevc_nvenc passed its test encode in the detection that is running or ran
/// last; `None` from the start of a detection until all its NVENC test encodes ended.
struct NvencTests {
    hevc_works: Mutex<Option<bool>>,
    changed: Condvar,
}

static NVENC_TESTS: NvencTests = NvencTests::new();

impl NvencTests {
    const fn new() -> Self {
        Self {
            hevc_works: Mutex::new(None),
            changed: Condvar::new(),
        }
    }

    fn set(&self, value: Option<bool>) {
        *self.hevc_works.lock().unwrap_or_else(|e| e.into_inner()) = value;
        self.changed.notify_all();
    }

    /// Blocks until the tests have ended; `None` if they haven't after `limit`.
    fn wait(&self, limit: Duration) -> Option<bool> {
        let guard = self.hevc_works.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, limit, |v| v.is_none())
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

/// Longest that [`hevc_nvenc_for_samples`] waits for a detection someone else is running:
/// one test encode with both of its busy retries.
const NVENC_TESTS_WAIT: Duration = Duration::from_secs(30);

/// Whether the complexity samples should be encoded with hevc_nvenc. Waits for the NVENC
/// test encodes of a detection in progress, but not for the rest of it (the other hardware
/// tests and the `-encoders` list), and runs detection itself if nobody has yet.
///
/// The samples must not start while the test encodes run: each of those holds an NVENC
/// session, and three of them on top of a file's five samples (ten for two files analysed
/// together) can exceed what the driver allows. Samples that get no session are redone on
/// the CPU, which gives a different complexity value and so, now and then, a different plan
/// for the same file. Waiting also spares a machine without NVIDIA hardware five ffmpeg
/// starts that can only fail.
pub(crate) fn hevc_nvenc_for_samples() -> bool {
    let has_hevc = |found: &[&EncoderSpec]| found.iter().any(|e| e.name == "hevc_nvenc");
    if let Some(found) = cached_available_encoders() {
        return has_hevc(&found);
    }
    match DETECTING.try_lock() {
        // Someone is detecting. If the tests take absurdly long, just try the encoder.
        Err(TryLockError::WouldBlock) => NVENC_TESTS.wait(NVENC_TESTS_WAIT).unwrap_or(true),
        // Nobody is: do it here, like `available_encoders`.
        Ok(_guard) => detected_under_lock(&has_hevc),
        Err(TryLockError::Poisoned(e)) => {
            let _guard = e.into_inner();
            detected_under_lock(&has_hevc)
        }
    }
}

/// For [`hevc_nvenc_for_samples`], called with `DETECTING` held.
fn detected_under_lock(has_hevc: &dyn Fn(&[&'static EncoderSpec]) -> bool) -> bool {
    let found = cached_available_encoders().unwrap_or_else(|| store(detect()));
    has_hevc(&found)
}

/// The list of compiled-in encoders and the hardware test encodes run at the same time
/// (starting ffmpeg is most of what each costs: measured 0.7 s for the list alone and 1.0 s
/// for the tests, 1.8 s one after the other). An encoder counts when it is both listed and,
/// for hardware encoders, its test encode worked; testing one that isn't compiled in just
/// fails. The NVENC results are announced as soon as they are in (see
/// [`hevc_nvenc_for_samples`]).
fn detect() -> Vec<&'static EncoderSpec> {
    NVENC_TESTS.set(None);
    thread::scope(|scope| {
        let listing = scope.spawn(compiled_encoders);
        let tests: Vec<_> = ENCODERS
            .iter()
            .map(|e| (e, scope.spawn(move || works(e))))
            .collect();
        let (nvenc, others): (Vec<_>, Vec<_>) = tests
            .into_iter()
            .partition(|(e, _)| e.family == Family::Nvenc);
        let join = |tests: Vec<(&'static EncoderSpec, thread::ScopedJoinHandle<'_, bool>)>| {
            tests
                .into_iter()
                .map(|(e, test)| (e, test.join().unwrap_or(false)))
                .collect::<Vec<_>>()
        };
        let mut results = join(nvenc);
        NVENC_TESTS.set(Some(
            results.iter().any(|(e, ok)| *ok && e.name == "hevc_nvenc"),
        ));
        results.extend(join(others));
        let listing = listing.join().ok().flatten();
        ENCODERS
            .iter()
            .filter(|e| {
                let works = results.iter().any(|(r, ok)| *ok && r.name == e.name);
                let compiled = listing.as_deref().is_some_and(|out| listed(out, e.name));
                works && compiled
            })
            .collect()
    })
}

/// Output of `ffmpeg -encoders`, or `None` if it couldn't be run.
fn compiled_encoders() -> Option<String> {
    let mut cmd = tools::command(tools::ffmpeg_path(), false);
    cmd.args(["-hide_banner", "-encoders"]);
    let out = tools::run_with_timeout(&cmd, DETECT_TIMEOUT, "ffmpeg").ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `re.search(rf"\s{name}\s", out)`: the name surrounded by whitespace.
fn listed(out: &str, name: &str) -> bool {
    out.match_indices(name).any(|(i, _)| {
        let before = out[..i].chars().next_back();
        let after = out[i + name.len()..].chars().next();
        before.is_some_and(char::is_whitespace) && after.is_some_and(char::is_whitespace)
    })
}

/// Pauses before re-testing an NVENC encoder that couldn't open a session. Other apps and
/// encodes can hold every session for a moment; without this one busy instant hid the
/// encoder for the whole run.
const BUSY_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];

fn works(e: &EncoderSpec) -> bool {
    if e.family == Family::Cpu {
        return true;
    }
    let mut delays = BUSY_RETRY_DELAYS.iter();
    loop {
        let mut cmd = tools::command(tools::ffmpeg_path(), false);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("color=black:s=320x240:r=30:d=0.2")
        .args(["-c:v", e.name, "-f", "null", "-"]);
        let stderr = match tools::run_with_timeout(&cmd, DETECT_TIMEOUT, "ffmpeg") {
            Ok(o) if o.status.success() => return true,
            Ok(o) => String::from_utf8_lossy(&o.stderr).into_owned(),
            Err(_) => return false,
        };
        // Only a busy NVENC is worth waiting for; a missing GPU fails the same way every
        // time, and retrying it would slow down detection on every machine.
        let busy = e.family == Family::Nvenc && crate::encode::nvenc_busy(&stderr);
        match delays.next() {
            Some(&delay) if busy => thread::sleep(delay),
            _ => return false,
        }
    }
}

/// True when an NVIDIA encoder is usable (blocks on detection like [`available_encoders`]).
pub fn cuda_available() -> bool {
    available_encoders()
        .iter()
        .any(|e| e.family == Family::Nvenc)
}

/// (active encoder sessions, encoder utilisation %) from nvidia-smi, or `None`.
/// Used to warn when another app (OBS replay buffer, ShadowPlay...) is sharing NVENC.
pub fn nvenc_load() -> Option<(u32, u32)> {
    let smi = tools::which("nvidia-smi")?;
    let mut cmd = tools::command(smi, false);
    cmd.args([
        "--query-gpu=encoder.stats.sessionCount,utilization.encoder",
        "--format=csv,noheader,nounits",
    ]);
    let out = tools::run_with_timeout(&cmd, Duration::from_secs(5), "nvidia-smi").ok()?;
    parse_nvenc_load(&String::from_utf8_lossy(&out.stdout))
}

fn parse_nvenc_load(out: &str) -> Option<(u32, u32)> {
    let first = out.lines().next()?;
    let parts: Vec<&str> = first.split(',').collect();
    let [sessions, util] = parts.as_slice() else {
        return None;
    };
    let parse = |s: &str| crate::pyfmt::py_int(s).and_then(|v| u32::try_from(v).ok());
    Some((parse(sessions)?, parse(util)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_and_fallback() {
        assert_eq!(
            encoder_by_name("av1_nvenc").map(|e| e.codec),
            Some(Codec::Av1)
        );
        assert!(encoder_by_name("nope").is_none());
        assert_eq!(encoder_or_default("nope").name, "h264_nvenc");
    }

    #[test]
    fn encoder_list_parsing() {
        let out = " V....D hevc_nvenc           NVIDIA NVENC hevc encoder (codec hevc)\n \
                   V....D libx264rgb          H.264 RGB\n";
        assert!(listed(out, "hevc_nvenc"));
        assert!(!listed(out, "libx264"));
        assert!(!listed("hevc_nvenc", "hevc_nvenc"));
    }

    /// A waiter gets the NVENC result when it is announced, not before, and gives up at
    /// its limit.
    #[test]
    fn nvenc_test_results_are_waited_for() {
        let tests = NvencTests::new();
        assert_eq!(tests.wait(Duration::from_millis(20)), None);
        thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let t0 = std::time::Instant::now();
                (tests.wait(Duration::from_secs(20)), t0.elapsed())
            });
            thread::sleep(Duration::from_millis(150));
            tests.set(Some(true));
            let (got, waited) = waiter.join().unwrap();
            assert_eq!(got, Some(true));
            assert!(waited >= Duration::from_millis(100), "{waited:?}");
        });
        assert_eq!(tests.wait(Duration::ZERO), Some(true));
        tests.set(Some(false));
        assert_eq!(tests.wait(Duration::ZERO), Some(false));
    }

    #[test]
    fn nvidia_smi_output() {
        assert_eq!(parse_nvenc_load("2, 37\n"), Some((2, 37)));
        assert_eq!(parse_nvenc_load("[N/A], 0\n"), None);
        assert_eq!(parse_nvenc_load("1, 2, 3\n"), None);
        assert_eq!(parse_nvenc_load(""), None);
    }
}
