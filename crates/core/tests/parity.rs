//! Golden parity tests: the Rust engine against what the original Python engine returned for
//! the same inputs. The fixtures in `tests/fixtures/` were generated from the Python 1.0.0
//! engine (git tag v1.0.0, commit abeee25; see the README there) and are a frozen record of
//! its behaviour.
//!
//! Some behaviours were changed on purpose after the port. Instead of editing the frozen
//! fixtures, the tests rewrite the Python-expected values by a documented rule and compare
//! everything else exactly (see "Deliberate deviations" in `tests/fixtures/README.md`):
//! [`deviate_nvenc_rate_args`] for the NVENC `-maxrate`/`-bufsize` values,
//! [`deviate_output_path`] for in-run name de-duplication, [`deviate_new_defaults`] for
//! two changed settings defaults, [`deviate_turbo_hevc_nvenc`] for Turbo's hevc_nvenc
//! preset and [`deviate_cuda_scaler`] for the GPU scaler's filter numbers.
//!
//! Each test walks every case of one fixture file and collects all mismatches before failing,
//! so a single run shows the full picture. Floats are compared with a relative and absolute
//! tolerance of 1e-9; everything else (ints, strings, nulls, key sets, the int/float shape of
//! numbers, command lines) must match exactly.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Display;
use std::path::PathBuf;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use vidcomp_core::{
    MediaInfo, Plan, Settings, Trim, build_commands, complexity_label, fmt_dur, fmt_fps, fmt_kbps,
    fmt_size, make_plan, output_path_for, parse_ladder, parse_time, quality_label,
};

const TOL: f64 = 1e-9;

/// Mismatches are printed only up to this many per file, but all are counted.
const MAX_PRINTED: usize = 200;

/// `VIDCOMP_PARITY_FIXTURES` points the tests at another fixture set with the same file names;
/// default: the committed fixtures.
fn load(name: &str) -> Value {
    let dir = std::env::var_os("VIDCOMP_PARITY_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
        });
    let path = dir.join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name} is not valid JSON: {e}"))
}

/// Collects mismatches for one fixture file and turns them into a single test failure.
struct Report {
    file: &'static str,
    cases: usize,
    failed_cases: usize,
    mismatches: Vec<String>,
}

impl Report {
    fn new(file: &'static str) -> Self {
        Self {
            file,
            cases: 0,
            failed_cases: 0,
            mismatches: Vec::new(),
        }
    }

    /// Records one case; `errs` are its mismatches (empty = pass).
    fn case(&mut self, id: impl Display, errs: Vec<String>) {
        self.cases += 1;
        if !errs.is_empty() {
            self.failed_cases += 1;
            for e in errs {
                self.mismatches.push(format!("case {id}: {e}"));
            }
        }
    }

    fn finish(self) {
        for m in self.mismatches.iter().take(MAX_PRINTED) {
            eprintln!("{}: {m}", self.file);
        }
        if self.mismatches.len() > MAX_PRINTED {
            eprintln!(
                "{}: ... {} more mismatches not shown",
                self.file,
                self.mismatches.len() - MAX_PRINTED
            );
        }
        let passed = self.cases - self.failed_cases;
        println!("{}: {passed}/{} cases pass", self.file, self.cases);
        assert!(self.cases > 0, "{}: no cases found", self.file);
        assert_eq!(
            self.failed_cases,
            0,
            "{}: {} of {} cases fail ({} mismatches)",
            self.file,
            self.failed_cases,
            self.cases,
            self.mismatches.len()
        );
    }
}

fn floats_close(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= TOL.max(TOL * a.abs().max(b.abs()))
}

fn is_int(n: &serde_json::Number) -> bool {
    n.is_i64() || n.is_u64()
}

/// Deep comparison of `want` (Python) and `got` (Rust), pushing one message per difference.
/// Numbers must agree in kind (Python int vs float), so JSON written by either side has the
/// same shape.
fn diff(want: &Value, got: &Value, path: &str, errs: &mut Vec<String>) {
    match (want, got) {
        (Value::Number(w), Value::Number(g)) => match (is_int(w), is_int(g)) {
            (true, true) => {
                if w != g {
                    errs.push(format!("{path}: expected {w}, got {g}"));
                }
            }
            (false, false) => {
                let (w, g) = (
                    w.as_f64().unwrap_or(f64::NAN),
                    g.as_f64().unwrap_or(f64::NAN),
                );
                if !floats_close(w, g) {
                    errs.push(format!("{path}: expected {w:?}, got {g:?}"));
                }
            }
            _ => errs.push(format!(
                "{path}: number kind differs (int vs float): expected {w}, got {g}"
            )),
        },
        (Value::Object(w), Value::Object(g)) => {
            let keys: BTreeSet<&String> = w.keys().chain(g.keys()).collect();
            for k in keys {
                let sub = format!("{path}.{k}");
                match (w.get(k), g.get(k)) {
                    (Some(a), Some(b)) => diff(a, b, &sub, errs),
                    (Some(_), None) => errs.push(format!("{sub}: missing in Rust output")),
                    (None, Some(_)) => errs.push(format!("{sub}: not in Python output")),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(w), Value::Array(g)) => {
            if w.len() != g.len() {
                errs.push(format!(
                    "{path}: length differs: expected {} {want}, got {} {got}",
                    w.len(),
                    g.len()
                ));
                return;
            }
            for (i, (a, b)) in w.iter().zip(g).enumerate() {
                diff(a, b, &format!("{path}[{i}]"), errs);
            }
        }
        _ => {
            if want != got {
                errs.push(format!("{path}: expected {want}, got {got}"));
            }
        }
    }
}

fn to_json(v: &impl Serialize) -> Value {
    serde_json::to_value(v).unwrap_or_else(|e| panic!("serialize failed: {e}"))
}

/// Deserializes a fixture value into a Rust type and checks it serializes back to exactly
/// the same JSON (the shared field-name / value-shape contract).
fn decode<T: Serialize + DeserializeOwned>(
    v: &Value,
    what: &str,
    errs: &mut Vec<String>,
) -> Option<T> {
    match serde_json::from_value::<T>(v.clone()) {
        Ok(t) => {
            diff(v, &to_json(&t), &format!("{what} (round trip)"), errs);
            Some(t)
        }
        Err(e) => {
            errs.push(format!("{what}: cannot deserialize: {e}"));
            None
        }
    }
}

/// Decodes the fields every case shares; `None` if any of them failed.
fn decode_settings(v: &Value, errs: &mut Vec<String>) -> Option<Settings> {
    let s: Settings = decode(v, "settings", errs)?;
    diff(v, &s.to_json(), "settings.to_json()", errs);
    Some(s)
}

fn case_id(c: &Value, index: usize) -> String {
    match c.get("id") {
        Some(id) => id.to_string(),
        None => format!("#{index}"),
    }
}

#[test]
fn plans_match_python() {
    let fx = load("plans.json");
    let mut report = Report::new("plans.json");
    for (i, c) in fx["cases"].as_array().into_iter().flatten().enumerate() {
        let mut errs = Vec::new();
        let info: Option<MediaInfo> = decode(&c["info"], "info", &mut errs);
        let settings = decode_settings(&c["settings"], &mut errs);
        let trim: Option<Trim> = decode(&c["trim"], "trim", &mut errs);
        let complexity: Option<Option<f64>> = decode(&c["complexity"], "complexity", &mut errs);
        // The expected plan must also fit the Rust type (shape check), independent of make_plan.
        let _: Option<Plan> = decode(&c["plan"], "expected plan", &mut errs);
        if let (Some(info), Some(s), Some(trim), Some(cx)) = (info, settings, trim, complexity) {
            let plan = make_plan(&info, &s, cx, trim);
            diff(&c["plan"], &to_json(&plan), "plan", &mut errs);
        }
        report.case(case_id(c, i), errs);
    }
    report.finish();
}

#[test]
fn commands_match_python() {
    let fx = load("commands.json");
    let mut report = Report::new("commands.json");
    for (i, c) in fx["cases"].as_array().into_iter().flatten().enumerate() {
        let mut errs = Vec::new();
        let info: Option<MediaInfo> = decode(&c["info"], "info", &mut errs);
        let settings = decode_settings(&c["settings"], &mut errs);
        let plan: Option<Plan> = decode(&c["plan"], "plan", &mut errs);
        let trim: Option<Trim> = decode(&c["trim"], "trim", &mut errs);
        let vk: Option<Option<f64>> = decode(&c["video_kbps"], "video_kbps", &mut errs);
        let gpu: Option<Option<bool>> = decode(&c["gpu_decode"], "gpu_decode", &mut errs);
        let want: Option<Vec<Vec<String>>> = decode(&c["commands"], "commands", &mut errs);
        let out_path = c["out_path"].as_str();
        if out_path.is_none() {
            errs.push("out_path is not a string".into());
        }
        if let (
            Some(info),
            Some(s),
            Some(plan),
            Some(trim),
            Some(vk),
            Some(gpu),
            Some(mut want),
            Some(out),
        ) = (info, settings, plan, trim, vk, gpu, want, out_path)
        {
            for cmd in &mut want {
                deviate_nvenc_rate_args(cmd, plan.duration, s.turbo);
                deviate_cuda_scaler(cmd);
                if s.turbo {
                    deviate_turbo_hevc_nvenc(cmd);
                }
            }
            let mut got = build_commands(&info, &plan, &s, out, trim, vk, gpu);
            // The fixture normalises the executable path to "ffmpeg".
            for cmd in &mut got {
                if let Some(exe) = cmd.first_mut() {
                    *exe = "ffmpeg".into();
                }
            }
            compare_commands(&want, &got, &mut errs);
        }
        report.case(case_id(c, i), errs);
    }
    report.finish();
}

/// Deliberate deviation 1. Python gave NVENC `-maxrate 1.5x -bufsize 2x` of `-b:v` (CBR:
/// `-bufsize 2x`); measured, that let single-pass VBR land anywhere from 1.0x to 1.5x of
/// the request. Now `-maxrate` equals `-b:v` and `-bufsize` is 1x `-b:v`, half of it for
/// outputs shorter than 30 s, and 5% of the output's length in seconds (at least 0.1) times
/// `-b:v` for outputs shorter than 10 s, rounded down, except for hevc_nvenc without Turbo,
/// which keeps the half there for outputs of 1 s and longer. QSV/AMF/CPU commands are
/// unchanged.
fn deviate_nvenc_rate_args(cmd: &mut [String], duration: f64, turbo: bool) {
    let value_of = |cmd: &[String], flag: &str| cmd.iter().position(|a| a == flag).map(|i| i + 1);
    let encoder = value_of(cmd, "-c:v")
        .and_then(|i| cmd.get(i))
        .cloned()
        .unwrap_or_default();
    let nvenc = encoder.ends_with("_nvenc");
    let half_when_short = encoder == "hevc_nvenc" && !turbo && duration >= 1.0;
    let Some(kbps) = value_of(cmd, "-b:v")
        .and_then(|i| cmd.get(i))
        .and_then(|b| b.strip_suffix('k'))
        .and_then(|b| b.parse::<i64>().ok())
    else {
        return;
    };
    if !nvenc || kbps == 0 {
        return;
    }
    let buf = if duration >= 30.0 {
        kbps
    } else if duration >= 10.0 || half_when_short {
        (kbps / 2).max(1)
    } else {
        ((kbps as f64 * (0.05 * duration).max(0.1)) as i64).max(1)
    };
    for (flag, value) in [("-maxrate", kbps), ("-bufsize", buf)] {
        if let Some(arg) = value_of(cmd, flag).and_then(|i| cmd.get_mut(i)) {
            *arg = format!("{value}k");
        }
    }
}

/// Deliberate deviation 4. Turbo ran hevc_nvenc at `-preset p2` (or p1 when the speed
/// setting was 1) with `-spatial-aq 1` when that setting was on. Now it is always
/// `-preset p1` without `-spatial-aq`: faster, and better by VMAF and PSNR at equal size.
/// Call only for cases with Turbo on; other encoders are left alone.
fn deviate_turbo_hevc_nvenc(cmd: &mut Vec<String>) {
    let value_of = |cmd: &[String], flag: &str| cmd.iter().position(|a| a == flag).map(|i| i + 1);
    if value_of(cmd, "-c:v")
        .and_then(|i| cmd.get(i))
        .map(String::as_str)
        != Some("hevc_nvenc")
    {
        return;
    }
    if let Some(preset) = value_of(cmd, "-preset").and_then(|i| cmd.get_mut(i)) {
        *preset = "p1".into();
    }
    if let Some(i) = cmd.iter().position(|a| a == "-spatial-aq") {
        cmd.drain(i..(i + 2).min(cmd.len()));
    }
}

/// Deliberate deviation 5. Python sent `scale_cuda` interp_algo 2 for Bicubic and 1 for
/// Bilinear, which ffmpeg reads as bilinear and nearest neighbour; now 3 and 2.
fn deviate_cuda_scaler(cmd: &mut [String]) {
    for a in cmd.iter_mut().filter(|a| a.contains("scale_cuda=")) {
        // 2 first, so a corrected 1 isn't moved twice.
        *a = a
            .replace("interp_algo=2", "interp_algo=3")
            .replace("interp_algo=1", "interp_algo=2");
    }
}

fn compare_commands(want: &[Vec<String>], got: &[Vec<String>], errs: &mut Vec<String>) {
    if want.len() != got.len() {
        errs.push(format!(
            "number of commands differs: expected {}, got {}",
            want.len(),
            got.len()
        ));
    }
    for (n, (w, g)) in want.iter().zip(got).enumerate() {
        // Only the first differing argument: after an insertion everything else shifts too.
        let first_diff = w.iter().zip(g).position(|(a, b)| a != b);
        if let Some(k) = first_diff {
            errs.push(format!(
                "commands[{n}][{k}]: expected {:?}, got {:?}",
                w[k], g[k]
            ));
        }
        if w.len() != g.len() {
            errs.push(format!(
                "commands[{n}]: length differs: expected {}, got {}",
                w.len(),
                g.len()
            ));
        }
        if first_diff.is_some() || w.len() != g.len() {
            errs.push(format!(
                "commands[{n}] in full:\n      expected: {}\n      got:      {}",
                w.join(" "),
                g.join(" ")
            ));
        }
    }
}

#[test]
fn output_paths_match_python() {
    let fx = load("output_paths.json");
    let mut report = Report::new("output_paths.json");
    for (i, c) in fx["cases"].as_array().into_iter().flatten().enumerate() {
        let mut errs = Vec::new();
        let info: Option<MediaInfo> = decode(&c["info"], "info", &mut errs);
        let settings = decode_settings(&c["settings"], &mut errs);
        let plan: Option<Plan> = decode(&c["plan"], "plan", &mut errs);
        let reserve: Option<Vec<String>> = decode(&c["reserve"], "reserve", &mut errs);
        let reserve_after: Option<Vec<String>> =
            decode(&c["reserve_after"], "reserve_after", &mut errs);
        let expected = c["expected"].as_str();
        if expected.is_none() {
            errs.push("expected is not a string".into());
        }
        if let (Some(info), Some(s), Some(plan), Some(reserve), Some(after), Some(expected)) =
            (info, settings, plan, reserve, reserve_after, expected)
        {
            let (expected, after) = match deviate_output_path(expected, &reserve, &mut errs) {
                Some(new) => {
                    let mut after = reserve.clone();
                    after.push(new.clone());
                    (new, after)
                }
                None => (expected.to_string(), after),
            };
            let expected = expected.as_str();
            let mut reserve: HashSet<String> = reserve.into_iter().collect();
            let got = output_path_for(&info, &plan, &s, Some(&mut reserve));
            if got != expected {
                errs.push(format!("path: expected {expected:?}, got {got:?}"));
            }
            let want_after: BTreeSet<String> = after.into_iter().collect();
            let got_after: BTreeSet<String> = reserve.into_iter().collect();
            if want_after != got_after {
                errs.push(format!(
                    "reserve after: expected {want_after:?}, got {got_after:?}"
                ));
            }
        }
        report.case(case_id(c, i), errs);
    }
    report.finish();
}

/// How Windows compares paths: case-insensitively, `/` same as `\`.
fn path_key(p: &str) -> String {
    if cfg!(windows) {
        p.replace('/', "\\").to_lowercase()
    } else {
        p.to_string()
    }
}

/// Deliberate deviation 2. Python skipped the run's reservations when overwrite was on and
/// compared them as exact strings, so two jobs of one run could be given the same file
/// (also `clip.mp4` vs `CLIP.mp4`, the same file on Windows). Now a Python result that
/// collides with a reservation (on Windows ignoring case and slash direction) becomes the
/// first free `stem (N).ext` from N = 2. Returns the new expected path, or `None` when the
/// case is unaffected. (Python's third quirk, a double suffix `clip (4) (2).mp4`, needs
/// existing files on disk, which no fixture has.)
fn deviate_output_path(
    expected: &str,
    reserve: &[String],
    errs: &mut Vec<String>,
) -> Option<String> {
    let taken = |p: &str| reserve.iter().any(|r| path_key(r) == path_key(p));
    if !taken(expected) {
        return None;
    }
    let dot = expected
        .rfind('.')
        .filter(|&i| i > expected.rfind(['\\', '/']).map_or(0, |s| s + 1));
    let (stem, ext) = expected.split_at(dot.unwrap_or(expected.len()));
    if stem.ends_with(')') {
        errs.push(format!(
            "{expected:?}: a numbered Python result collides; the deviation rule doesn't cover it"
        ));
    }
    (2u64..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|p| !taken(p))
}

/// Deliberate deviation 3. Two defaults changed with the size-accuracy work: `multipass`
/// `"disabled"` -> `"qres"` and `safety_margin` 3.0 -> 2.0. Where the input doesn't set the
/// key, the expected value is the new default.
fn deviate_new_defaults(input: &Value, expected: &mut Value) {
    for (key, new) in [("multipass", json!("qres")), ("safety_margin", json!(2.0))] {
        if input.get(key).is_none()
            && let Some(slot) = expected.get_mut(key)
        {
            *slot = new;
        }
    }
}

#[test]
fn settings_load_matches_python() {
    let fx = load("settings_load.json");
    let mut report = Report::new("settings_load.json");
    for (i, c) in fx["cases"].as_array().into_iter().flatten().enumerate() {
        let mut errs = Vec::new();
        let s = Settings::from_json(&c["input"]);
        let mut expected = c["expected"].clone();
        deviate_new_defaults(&c["input"], &mut expected);
        let c = &json!({"input": c["input"].clone(), "expected": expected});
        diff(
            &c["expected"],
            &s.to_json(),
            "from_json().to_json()",
            &mut errs,
        );
        // serde's Deserialize is documented to be the same lenient load.
        match serde_json::from_value::<Settings>(c["input"].clone()) {
            Ok(d) => diff(&c["expected"], &to_json(&d), "Deserialize", &mut errs),
            Err(e) => errs.push(format!("Deserialize failed: {e}")),
        }
        report.case(case_id(c, i), errs);
    }
    report.finish();
}

/// Rows of one `formatting.json` table.
fn rows<'a>(fx: &'a Value, key: &str) -> &'a [Value] {
    let rows = fx[key].as_array().map(Vec::as_slice).unwrap_or_default();
    assert!(!rows.is_empty(), "formatting.json: no rows for {key}");
    rows
}

fn num(v: &Value, errs: &mut Vec<String>) -> f64 {
    v.as_f64().unwrap_or_else(|| {
        errs.push(format!("input {v} is not a number"));
        f64::NAN
    })
}

fn string(v: &Value, errs: &mut Vec<String>) -> String {
    v.as_str().map(str::to_string).unwrap_or_else(|| {
        errs.push(format!("{v} is not a string"));
        String::new()
    })
}

fn check_str(want: &Value, got: &str, errs: &mut Vec<String>) {
    if want.as_str() != Some(got) {
        errs.push(format!("expected {want}, got {got:?}"));
    }
}

#[test]
fn formatting_matches_python() {
    let fx = load("formatting.json");
    let mut report = Report::new("formatting.json");

    for r in rows(&fx, "fmt_size") {
        let mut errs = Vec::new();
        let input = if r[0].is_null() {
            None
        } else {
            Some(num(&r[0], &mut errs))
        };
        check_str(&r[1], &fmt_size(input), &mut errs);
        report.case(format!("fmt_size({})", r[0]), errs);
    }
    for (key, f) in [
        ("fmt_dur", fmt_dur as fn(f64) -> String),
        ("fmt_fps", fmt_fps),
        ("fmt_kbps", fmt_kbps),
    ] {
        for r in rows(&fx, key) {
            let mut errs = Vec::new();
            let x = num(&r[0], &mut errs);
            check_str(&r[1], &f(x), &mut errs);
            report.case(format!("{key}({})", r[0]), errs);
        }
    }
    for r in rows(&fx, "parse_time") {
        let mut errs = Vec::new();
        let got = match parse_time(&string(&r[0], &mut errs)) {
            Ok(Some(x)) => json!(x),
            Ok(None) => Value::Null,
            Err(_) => json!({"error": true}),
        };
        diff(&r[1], &got, "result", &mut errs);
        report.case(format!("parse_time({})", r[0]), errs);
    }
    for r in rows(&fx, "parse_ladder") {
        let mut errs = Vec::new();
        let got = json!(parse_ladder(&string(&r[0], &mut errs)));
        diff(&r[1], &got, "result", &mut errs);
        report.case(format!("parse_ladder({})", r[0]), errs);
    }
    for r in rows(&fx, "quality_label") {
        let mut errs = Vec::new();
        let qp = num(&r[0], &mut errs);
        check_str(&r[1], quality_label(qp), &mut errs);
        report.case(format!("quality_label({})", r[0]), errs);
    }
    for (i, r) in rows(&fx, "target_label").iter().enumerate() {
        let mut errs = Vec::new();
        if let Some(s) = decode_settings(&r[0], &mut errs) {
            check_str(&r[1], &s.target_label(), &mut errs);
        }
        report.case(format!("target_label #{i}"), errs);
    }
    for (i, r) in rows(&fx, "target_bytes").iter().enumerate() {
        let mut errs = Vec::new();
        let s = decode_settings(&r[0], &mut errs);
        let info: Option<Option<MediaInfo>> = decode(&r[1], "info", &mut errs);
        let dur: Option<Option<f64>> = decode(&r[2], "duration", &mut errs);
        if let (Some(s), Some(info), Some(dur)) = (s, info, dur) {
            let got = json!(s.target_bytes(info.as_ref(), dur));
            diff(&r[3], &got, "result", &mut errs);
        }
        report.case(format!("target_bytes #{i}"), errs);
    }
    for r in rows(&fx, "complexity_label") {
        let mut errs = Vec::new();
        let bpp = if r[0].is_null() {
            None
        } else {
            Some(num(&r[0], &mut errs))
        };
        check_str(&r[1], &complexity_label(bpp), &mut errs);
        report.case(format!("complexity_label({})", r[0]), errs);
    }

    report.finish();
}

/// The comparison itself must catch the differences the parity tests rely on it for.
#[test]
fn diff_detects_differences() {
    let mut errs = Vec::new();
    diff(&json!(1.0), &json!(1.0 + 1e-12), "close", &mut errs);
    diff(&json!(0.0), &json!(1e-12), "near zero", &mut errs);
    assert!(errs.is_empty(), "{errs:?}");

    for (want, got) in [
        (json!(1.0), json!(1.000_000_1)),
        (json!(48), json!(48.0)),
        (json!(48), json!(49)),
        (json!(null), json!(0.0)),
        (json!("a"), json!("b")),
        (json!({"a": 1}), json!({"a": 1, "b": 2})),
        (json!([1, 2]), json!([1])),
    ] {
        let mut errs = Vec::new();
        diff(&want, &got, "x", &mut errs);
        assert_eq!(errs.len(), 1, "{want} vs {got}: {errs:?}");
    }
}
