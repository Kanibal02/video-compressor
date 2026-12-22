# Golden fixtures from the original Python engine

These JSON files record what the original Python implementation (`vidcomp/engine.py`, plus
`complexity_label` from `vidcomp/gui.py`) returns for ~1,500 hand-built inputs. The Rust tests in
`crates/core/tests/` check the port against them: planning (`plans.json`), ffmpeg command lines
(`commands.json`), output naming (`output_paths.json`), formatting/parsing helpers
(`formatting.json`) and settings loading (`settings_load.json`).

They were generated from the Python 1.0.0 engine, which was removed from the repository in 2.0.0
and is in its git history at tag v1.0.0 (commit abeee25). The generator script only called pure
functions on hand-built `MediaInfo`/`Settings` values (no ffprobe, ffmpeg, GPU or settings file)
with one fixed-seed RNG, so its output was deterministic. That script was never committed and
was deleted along with the Python version, so it is not in the repository, not even in its
history. These files are a frozen record: do not regenerate or edit them by hand.

`VIDCOMP_PARITY_FIXTURES=<folder>` points the parity tests at another fixture set with the same
file names instead of this folder:

    VIDCOMP_PARITY_FIXTURES=<folder> cargo test -p vidcomp-core --test parity

## Deliberate deviations

Some behaviours were changed on purpose after the port. The fixture files stay untouched; the
parity tests (`crates/core/tests/parity.rs`) rewrite the Python-expected values by the rules below
and compare everything else exactly.

1. **NVENC rate-control arguments** (`deviate_nvenc_rate_args`; 176 of the 603 command cases).
   Python passed `-maxrate 1.5x -bufsize 2x` of `-b:v` (CBR: `-bufsize 2x`). Single-pass NVENC VBR
   mostly runs at `-maxrate`, so files landed anywhere from 1.0x to 1.5x of the requested video
   size depending on the content, and no calibration could aim them. Now `-maxrate` equals `-b:v`
   and `-bufsize` is 1x `-b:v`, half of it (integer division) when the output is shorter than
   30 s (the start-up overshoot is about a fixed number of seconds' worth of bits), and 5% of
   the output's length (at least 0.1 s) times `-b:v` when it is shorter than 10 s (measured on
   3-9 s cuts: 94.3-98.6% of the target and no second encode, against 91.0-99.4% with 2 of 18
   encoded twice). hevc_nvenc without Turbo keeps the half below 10 s as well: its B-frames
   left it at 79.9-97.8% of the target with the proportional buffer and at 92.9-99.4% with the
   half (18 cuts of 3 and 6 s, none over), down to outputs of 1 s; shorter ones get the
   proportional buffer (two of ten 0.5 s cuts ended over the target with the half). Measured: 0.99-1.02x of the request on 40 s+ clips for HEVC/H.264, VMAF at equal size and
   speed unchanged. QSV, AMF and CPU commands are unchanged.
2. **Output names within one run** (`deviate_output_path`; 15 of the 183 output-path cases).
   Python ignored the run's reservations when "overwrite" was on and compared them as exact
   strings, so two jobs of one run could be given the same file (also `clip.mp4` vs `CLIP.mp4`,
   which is the same file on Windows). Now a name that collides with a reservation (on Windows
   ignoring case and slash direction) becomes the first free `stem (N).ext`, N counting from 2.
   "Overwrite" still replaces files that existed before the run, never a numbered fallback.
   Python also produced double suffixes (`clip (4) (2).mp4`) when a numbered name was reserved;
   numbering now always starts from the plain name. That case needs files on disk, which no
   fixture has.

3. **Two settings defaults** (`deviate_new_defaults`; settings-load cases that don't set the key).
   `multipass` `"disabled"` -> `"qres"` (non-turbo NVENC then lands at 0.996-1.006x of the
   requested size instead of 0.93-1.0x, for about 3% more time) and `safety_margin` 3.0 -> 2.0
   (the new size model needs less slack). Saved files older than config version 5 that hold the
   old defaults are migrated to the new ones.

4. **Turbo on hevc_nvenc** (`deviate_turbo_hevc_nvenc`; 13 of the 603 command cases).
   Python's Turbo ran hevc_nvenc at `-preset p2` (p1 only when the speed setting was 1) and kept
   `-spatial-aq 1` when that setting was on. Now it is always `-preset p1` with no `-spatial-aq`.
   p2 puts a B-frame between every two P-frames and p1 none; that is the whole speed difference.
   Measured at equal bitrate (RTX 4070 SUPER, 2160p and 1440p sources, 10-50 MB targets): 14-24%
   less encode time where the encoder is the limit, VMAF +1.7 to +5.2 and PSNR +0.2 to +1.7 dB,
   output size within 0.5% of before. p1 with spatial AQ left on would be 1-3 VMAF worse than the
   old Turbo, so the two changes go together. Turbo on H.264, AV1 and non-NVENC encoders is
   unchanged, and so is every command without Turbo.
5. **GPU scaler numbers** (`deviate_cuda_scaler`). Python passed `scale_cuda` `interp_algo=2` for
   Bicubic and `1` for Bilinear, but ffmpeg numbers them 1 nearest, 2 bilinear, 3 bicubic,
   4 lanczos, so both settings got a worse filter than their name says. Now 3 and 2. Lanczos, the
   default, was right.

The size aiming itself (bitrate requested from the encoder, calibration, retries) lives in
`encode` and is not covered by the fixtures: `make_plan` and the plan's nominal `video_kbps` are
still compared exactly.

Two later additions are not covered by the fixtures either, because the Python `MediaInfo` had
no field for them and every fixture input leaves them false: `variable_fps` (2.0.0: a
variable-rate source is encoded at a constant rate) and `gpu_rotatable` (2.0.1: a source whose
display matrix is a plain 90/180/270-degree turn is decoded by NVDEC and turned with
`transpose_cuda` instead of being decoded on the CPU). With them false the commands are exactly
Python's, so the rotated fixture cases still check the CPU rotation path, which is unchanged.
Both are tested by the unit tests in `crates/core/src/command.rs` and `probe.rs`.
