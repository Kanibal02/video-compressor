# Video Compressor

Shrink videos to an exact file size (Discord's 10 / 50 / 500 MB limits, for example) using your
graphics card's video encoder. Drop clips in, pick a size, press **Compress**. The app works out
the resolution, framerate and bitrate that look best for that size, and the file comes out just
under the limit.

![Video Compressor](docs/screenshot.png)

## Download and install

1. Download **`VideoCompressor-Setup-2.x.x.exe`** from the
   [latest release](https://github.com/Kanibal02/video-compressor/releases/latest).
2. Run it. It installs for your Windows user only, so it doesn't ask for admin rights.

That's all: FFmpeg (the video engine) is included, and there is nothing else to install or set up.
The installer can also add the app to the right-click **Send to** menu (on by default) and put a
shortcut on the desktop (off by default).

The installer isn't code-signed, so Windows SmartScreen may warn about it the first time: click
*More info → Run anyway*. The warning means Windows cannot tell who published the file, not that
it found anything wrong with it; the release page lists the installer's SHA-256 checksum if you
want to check your download.

**Already using 1.x?** Just run the 2.0 installer; it replaces the old version in the same place.
Your settings are kept and converted (see [What's new in 2.0](#whats-new-in-20)).

**System requirements:** 64-bit Windows 10 or 11.

- An **NVIDIA** graphics card (NVENC) gives the best speed. AV1 encoding needs an RTX 40-series
  card or newer.
- Intel QuickSync and AMD AMF encoders are offered when your PC has them.
- Without a hardware encoder the app uses CPU encoders (x264, x265, SVT-AV1), which are much slower.
- The window itself runs on any PC: when no graphics driver works (a virtual machine, a remote
  desktop, a broken driver), the app draws its window on the CPU instead.

**Uninstall** from Windows *Settings → Apps* (close the app first; the uninstaller asks if it is
still open). Your settings stay in `%APPDATA%\Video Compressor`;
delete that folder too if you want them gone.

## How to use it

1. **Add videos**: drag files or whole folders onto the window, use **+ Add files** (Ctrl+O) or
   **+ Add folder**, or select videos in Explorer → right-click → **Send to → Video Compressor**.
   If the app is already open, Send to adds the files to the open window.
2. **Pick a size** on the **Target** tab: type a size or click a preset (8, 10, 25, 50, 100,
   500 MB).
3. **Pick a codec** at the bottom (H.264, H.265 or AV1) and, if you like, switch on **⚡ Turbo**.
4. Click **Compress**. **Stop** cancels the run.

The **Output plan** column shows what each file will become before you start (hover over it for
resolution, framerate, bitrate, expected size and predicted quality). When a file is done, the
**Result** column shows its size; double-click the row to show it in Explorer.

Right-click a file for more: **Copy output file** (then paste it straight into Discord with
Ctrl+V), show or play the output or the original, set or clear a trim, compress it again, or
remove it from the list.

**Cut and edit**: click **Edit** in a file's row (or double-click it) to open the
[cut editor](#the-cut-editor). To type a start and an end instead, right-click → *Set trim...*;
times are written as `75`, `1:15` or `0:01:15.5`.

**⚡ Turbo** uses the encoder's fastest settings, for more speed. With H.265 on an NVIDIA card,
on a PC that was busy with other programs, it was about twice as fast as normal mode (1.9-2.2x)
on four of the five cases measured (for
example the 100 s 4K recording at 10 MB: 21.7 s instead of 40.8 s) and 1.1x on the fifth (the 40 s 4K AV1
clip: 12.1 s instead of 13.4 s); see [Speed and accuracy](#speed-and-accuracy).
Those runs were not taken back to back, and on an idle PC the 40 s clip showed no gain (10.0 s
against 9.7 s), so treat the figure as a rough guide; a cleaner benchmark is planned. Quality at
the same size (VMAF) was the same on the recording (85.2 against 85.1) and 3.6 points lower on
the 40 s clip (72.7 against 76.3): the difference shows mainly in fast-moving, fast-changing
scenes, so normal mode is the better choice for those. Turbo with H.265 NVENC always runs the encoder's fastest preset
and ignores the Encoder tab's multipass, lookahead and adaptive-quantisation settings. Turbo
with the H.264 and AV1 encoders was not compared with normal mode.

### The cut editor

The editor shows the video with a timeline below it. Drag on the timeline to move through the
video; what you cut away is dimmed, and the length that is left is shown at the top. **Done** goes
back to the queue, where **Compress** makes the file. The original is never changed.

- **Start and end**: *Set IN* and *Set OUT* at the playhead, or drag the handles.
- **Cut a piece out of the middle**: *Cut out from here...* at its start, then *to here* at its
  end. Repeat as often as you like; the parts that are left are joined.
- **Save as**:
  - *Cut + compress* cuts exactly to the frame and compresses to your target size.
  - *Cut only* copies the video without compressing it again: very fast, no quality loss. Such a
    copy can only start at a keyframe, so each part may start a little earlier than you set it; the
    editor marks where. The file is saved as `name_cut`.
  - *Keep quality* takes the place of *Cut only* once there are effects: they can't be added
    without encoding again, so the video is encoded at such high quality that the loss isn't
    visible, at its original size and framerate and without a size target. The file can get as
    large as the original or larger, and is saved as `name_edit`.
- **Effects**: blur (box or circle), text in any installed font, and zoom. Drag them on the
  picture to place them. Each one is a bar under the timeline: drag its ends to change when it
  shows, its middle to move it, and the dots in its corners to fade it in and out. Blur and text
  can also be see-through; a blur has soft edges, a text an outline and a shadow, all
  adjustable. With *Keyframes* on, moving an effect at different times makes it
  travel between those places in a straight line. Videos with effects take longer to compress,
  most of all with a moving zoom at 4K.
- **Timeline size**: drag the grip above it. *+* and *-* or the mouse wheel zoom in on a part.

| Key | Does |
|---|---|
| Space | Play or pause (skips what is cut out) |
| ← / → | One frame back or forward; with Shift one second |
| ↑ / ↓ | Previous or next edit point |
| I / O | Set IN / OUT |
| X | Start a cut-out, then end it |
| Delete | Remove the selected cut, effect or key |
| S | Split the selected effect at the playhead |
| Ctrl+D, Ctrl+C / Ctrl+V | Duplicate, copy and paste an effect |
| Ctrl+Z / Ctrl+Y | Undo / redo |
| Mouse wheel on the timeline | Zoom the timeline |

### The settings tabs

The panel on the right has five tabs. The defaults are fine for most people; every setting is
saved automatically.

| Tab | What it controls | Defaults |
|---|---|---|
| **Target** | How big the file may be: a size (MB or MiB), a % of the original, a total bitrate, or constant quality with no size limit. *How to hit the target*: a slider between keeping smoothness (fps) and keeping detail (resolution), one between cleaner frames and more pixels, and *Smart analysis*, which measures how hard each clip is to compress. *Accuracy*: safety margin, how many attempts it may make, and what to do with files that are already small enough. | 10 MB, safety margin 2%, 3 attempts, smart analysis on, files already small enough are copied |
| **Res / FPS** | Resolution and framerate: *Auto (calculated)*, *Lock to source* or *Fixed*, with lower and upper limits, the framerates Auto may choose from, and whether to prefer even divisions (60 → 30 rather than 60 → 48, which avoids judder). Heights mean the short side, so portrait phone videos work as expected. | Auto, 360p to 2160p, 24 to 240 fps |
| **Encoder** | Codec and encoder, speed preset (1 fastest ... 7 slowest), VBR or CBR, NVENC multipass and lookahead, adaptive quantisation, 10-bit output, decoder (CPU or NVDEC), scaler, and converting HDR phone clips to normal colours. | H.265 NVENC, speed 4, VBR, quarter-resolution multipass, spatial + temporal AQ on, HDR → SDR on |
| **Audio** | Keep the first audio track, **mix all tracks into one** (e.g. OBS game + mic), keep all, or drop audio; AAC, Opus or copy; bitrate; downmix to mono. | First track, AAC 128 kbps, lowered automatically when the size budget is tiny |
| **Output** | Where files go (next to the original or a folder of your choice), the file name pattern (`{name} {target} {res} {fps} {codec}`), MP4 or MKV, overwrite or number duplicates, strip metadata; how many files to encode at once and low process priority; a sound and/or opening the folder when a run finishes; the **Send to** menu entry; update checks. | Next to the original, `{name}_{target}`, MP4, 2 files at once, low priority on, sound on |

Settings live in `%APPDATA%\Video Compressor\settings.json`, together with a log file
(`video-compressor.log`) that helps when reporting a problem. For a portable copy, put a
`settings.json` next to `Video Compressor.exe` and the app keeps its settings there instead.

### Send to

**Send to → Video Compressor** in Explorer's right-click menu adds the selected videos or folders
to the queue. You can switch it on or off at any time under **Output → Explorer → Add to the
right-click Send to menu**; that is the same entry the installer creates, so there is never a
second one.

### Choosing a codec

| Codec | Quality at the same file size | Plays on |
|---|---|---|
| **H.264** | lowest of the three | Everything: every browser, phone and Discord client |
| **H.265** (default) | better than H.264 | Phones, Macs, and PCs with a hardware HEVC decoder. Some browsers and very old PCs can't play it |
| **AV1** | generally the best | Discord desktop and Chrome (decoded in software if needed). Older phones, especially iPhones, may not play it |

If the people watching might be on old devices, use H.264.

### Speed and accuracy

Measured on one PC (RTX 4070 SUPER, H.265 NVENC, Turbo, command line, one file per run,
default settings, 1.0.0 with fresh settings) on 2026-12-12, while other programs were also
using the PC and the graphics card's encoder. Read the columns against each other; the seconds
would be lower on an idle PC. Time is the whole run; size is the output as a % of the target;
*encodes* is how many full encodes it took.

| Source | Target | 1.0.0 time · size · encodes | 2.0.0 time · size · encodes | VMAF 1.0.0 → 2.0.0 |
|---|---|---|---|---|
| 4K60 AV1 recording, 100 s | 10 MB | 43.5 s · 95.6% · 2 | 21.7 s · 96.8% · 1 | 81.1 → 85.2 |
| 4K60 AV1 clip, 40 s | 10 MB | 15.2 s · 91.9% · 1 | 12.1 s · 98.0% · 1 | 68.0 → 72.7 |
| 4K60 H.264 recording, 3.5 min (1.9 GB) | 50 MB | 122.5 s · 94.1% · 2 | 46.8 s · 97.7% · 1 | not measured |

Times are medians of 2 runs (1.0.0) and 3 runs (2.0.0); the 1.9 GB file was run once with
each. VMAF is from one run, computed on every 12th frame.
The 2.0.0 column was measured a few hours before the final build. The final build, timed
against that one on three cases (3 runs each, idle PC), writes identical files and takes
0.1-0.4 s longer per run, because it lets the check of the NVIDIA encoders finish before the
analysis uses them (16.4 → 16.8 s on the first row's case, 9.9 → 10.0 s on the second's).

What this shows:

- **Turbo with H.265 is 2x to 2.6x faster than 1.0.0** where 1.0.0 needed a second encode (its
  first one came out over the target), and 1.26x faster where it also needed only one. Three
  things add up: 2.0.0 hits the size on the first encode, its Turbo runs the H.265 encoder at a
  faster preset, and it starts encoding sooner.
- **Normal mode** was compared on an idle PC on 2026-12-11 with an earlier 2.0.0 build: 1.7-1.8x
  faster where 1.0.0 needed two encodes (the 100 s recording at 10 MB: 21.5 s against 36.8 s)
  and the same time where it needed one (the 40 s clip: 11.9 s both). Since then normal mode
  produces the same files for these sources and starts about 2 s sooner per run.
- **Size**: with the H.265 and H.264 NVENC encoders every measured file came out at 96.5-98.2%
  of the target after one encode, never over (16 cases: sources of 12 s to 3.5 min, targets of
  10 to 100 MB). A wider check of the final engine (342 cases: the 40 s clip, the 100 s
  recording, a 40 s cut of the 3.5 min recording and a 1440p H.265 copy of that cut, whole or
  cut to 3-40 s, targets of 2-50 MB, all three NVENC encoders, Turbo and normal mode) found no
  file over the target, and
  H.265 and H.264 on clips of 10 s and longer at 93.2-98.9% (156 cases). Outside that:
  - **AV1 on NVENC can land far under the target** on low-bitrate 4K content: its encoder
    leaves part of the requested bitrate unused. The 100 s recording at 50 MB came out at
    64.4% in Turbo and 61.9% in normal mode, a 20 s cut of it at 10 MB at 64.0% and 61.5%,
    the whole recording at 10 MB at 91.5% and 94.0%, and the 40 s clip at 10 MB at 96.8%
    (Turbo). 12 of the 78 AV1 cases of 10 s and longer were under 90%. Making it use the bits
    (no B-frames) lowered the picture quality in every case checked, so it stays this way;
    pick H.265 when the size matters.
  - **Clips of a few seconds** vary more, because the encoder's start is a bigger part of
    them. 3 s and 6 s cuts (18 each, one encode each): H.265 normal 92.9-99.4%, H.265 Turbo
    91.6-97.6%, H.264 normal 94.3-98.4%, H.264 Turbo 95.2-98.0%, AV1 normal 79.1-98.7%, AV1
    Turbo 83.1-97.8%.
  - **Clips under 3 s** (cuts of the 40 s clip and the 100 s recording at about 2 and 8 Mbps):
    H.265 in normal mode needed a second or third encode for 21 of 40 cuts of 1-2.5 s, which
    ended at 89.4-99.9% (3 under 90%); cuts under 1 s get one encode and are never over, but
    landed at 77.9-95.4% (ten 0.5 s cuts, 8 under 90%). H.265 Turbo landed at 78.1-98.8%
    with one encode each on 40 cuts of 0.5-2 s, 10 of them under 90% (5 of those were the
    0.5 s cuts).
- **Speed** in Turbo was about 4.5 times real time for the two 4K recordings and 3.3 times
  for the 40 s clip, on the busy PC.
- **Before the encode starts**, a command-line run spends about 4 s on the 4K AV1 sources
  (3.8-4.1 s over 10 runs) on checking which encoders work, reading the file and smart analysis
  (5 short sample encodes). The app checks the encoders only once, when it starts.

These are numbers from one PC and a handful of clips; other cards, sources and targets will
differ. Intel, AMD and CPU encoders were not measured.

Speed tips:

- **The graphics card's encoder is shared.** OBS's replay buffer, ShadowPlay or a stream running
  in the background take part of it. If every encoder session is busy, a file waits (up to about
  30 seconds, shown as *Waiting for a free GPU encoder*) instead of failing.
- **Parallel jobs** (Output tab) runs several files at once; the default is 2.
- **⚡ Turbo** was about twice as fast as normal mode in four of the five cases measured with
  H.265 on a busy PC, and no faster on one clip on an idle PC (see the Turbo paragraph above).

Good to know:

- **Two paused helper processes.** While the app or `vidcomp` is open, Task Manager shows one
  suspended `ffmpeg.exe` and one `ffprobe.exe` under it, about 2 MB each. They are there on
  purpose: on Windows the first start of these large programs takes about 0.7 s and later starts
  0.06 s while one is already loaded, so every analysis and encode begins sooner. They never
  run and they end with the app. They do keep `ffmpeg.exe` and `ffprobe.exe` in use, so close
  the app before replacing or updating an FFmpeg of your own. Setting the environment variable
  `VIDCOMP_NO_WARM=1` switches them off.
- **Variable frame rate.** A recording whose frames don't come at a steady rate is encoded at
  its nominal constant rate (a frame is repeated where the source has none), because the
  encoder can only hit a size at a steady rate. Without this, two test files with half their
  frames missing came out at 52-55% of the target; now they come out like a steady-rate file.

## Updates

When the app starts, at most once an hour, it asks GitHub whether a newer version has been released. You
can switch this off under **Output → Updates → Check for updates on startup**, or check by hand
with **Check now**.

The check is a single request to GitHub's public release list. It sends nothing about you or your
PC: no app version, no Windows version, no ID, only a generic "video-compressor-updater" label
(like any web request, GitHub sees your IP address).

When there is a new version, a banner offers **Update now**, **What's new** and **Skip this
version**. *Update now* downloads the installer from GitHub, checks that its size and SHA-256
checksum match what GitHub publishes for the file, asks you, then closes the app, updates it
(you only see a progress bar, no setup questions) and starts it again. It never interrupts a
compression running in the app: it offers to update when the run has finished. A `vidcomp`
command still encoding from the install folder is not protected, so let it finish first: the
update closes it. If the update fails, the app is not restarted; the next time you start it, it
tells you the update did not finish and where setup's log is. Copies that weren't installed with
the installer get a *Download* button that opens the release page instead.

## What's new in 2.1.0

- **A cut editor** with a preview, sound and a timeline: set a start and an end, cut pieces out of
  the middle and have the rest joined, save without quality loss (*Cut only*) or compressed. It
  also has simple effects: blur, text and zoom, with fades and optional keyframes. See
  [The cut editor](#the-cut-editor).
- **An Edit button** in every row of the queue, and double-clicking a file, open the editor. Typing a trim is now in the right-click
  menu. Finished files still open their result in Explorer.
- **The Bicubic and Bilinear scalers do what they say on NVIDIA cards.** Bicubic was really
  bilinear, and Bilinear was nearest neighbour, the roughest one. Lanczos, the default, was right.

## What's new in 2.0.2

- **The app looks for updates at most once an hour instead of once a day.** When it starts, it
  asks GitHub for a newer version if the last check was an hour or more ago. With the daily
  limit, a release published after that day's check only showed up the next day, or after
  clicking *Check now*.

## What's new in 2.0.1

- **Portrait phone videos compress much faster with NVIDIA cards.** Videos that a phone stores
  sideways with a rotation flag were decoded on the CPU; now the graphics card decodes and
  turns them, as it already did for other H.265 files. An 80 s 4K H.265 clip from a Samsung
  Galaxy S24 Ultra (609 MB, H.265 NVENC, median of 3 runs on a busy PC) went from 158 s to
  19 s at 10 MB, 168 s to 22 s at 10 MB in Turbo, and 170 s to 29-39 s at 50 MB (Turbo and
  normal mode), as fast as the same video without the rotation flag (18 s at 10 MB). The
  output files are identical to 2.0.0's: same orientation, size and picture. This covers
  ordinary 4:2:0 videos, which is what phones record; rotated videos with other color layouts
  (4:4:4, 4:2:2) keep the old way. So do 10-bit videos unless 10-bit output is on: reduced to
  8 bits on the graphics card, a rotated 10-bit test clip came out very slightly darker and
  less accurate (0.18 dB PSNR).
- **The Turbo button's tooltip** now says what Turbo trades: faster encodes for some quality,
  mostly visible in fast-moving scenes.

## What's new in 2.0

- **Rewritten from the ground up in Rust.** One native program instead of a bundled Python
  and Qt runtime. The app itself (without FFmpeg, which is the same in both) is about 19 MB
  instead of 107 MB, and the installer is about 89 MB instead of 111 MB.
- **New window drawn on the graphics card**, with an automatic fallback that draws on the CPU when
  no graphics driver works. If the graphics driver stops working while the app is open, it
  restarts itself in CPU mode and keeps the files that weren't finished.
- **Lands right under the target, on the first try.** In the H.265 and H.264 NVENC measurements
  above every file came out at 96.5-98.2% of the target after one encode (AV1 and clips of a
  few seconds vary more, see [Speed and accuracy](#speed-and-accuracy)); 1.0.0 often overshot
  on its first encode and had to encode again (ending at 94-96%). The default safety margin is
  now 2% (was 3%), and quarter-resolution multipass is now the default for non-Turbo NVENC
  encodes.
- **Faster Turbo with H.265 on NVIDIA cards**: 2x to 2.6x faster than 1.0.0 on the two long
  recordings measured, with a higher VMAF at the same size (see
  [Speed and accuracy](#speed-and-accuracy)).
- **Starts encoding sooner**: the check of which encoders work runs while the first file is
  read and analysed, and FFmpeg is kept loaded between steps.
- **Variable-frame-rate recordings** are no longer encoded far under the target size (two test
  files came out at 52-55% of it).
- **Very short clips** (3-10 s) vary less in size: 18 cuts of 3-9 s came out at 94.3-98.6% of
  the target with H.265 Turbo, where the same cuts gave 91.0-99.4% before, two of the 18 after a
  second encode; with H.265 in normal mode, 18 cuts of 3 and 6 s went from 79.9-97.8% to
  92.9-99.4%. Clips under 3 s still vary widely (see [Speed and accuracy](#speed-and-accuracy)).
- **Your 1.x settings are carried over** and converted to the new defaults where they were still
  on the old ones. What 1.x had learned about your encoder's file sizes is reset once, because it
  described the old rate control.
- **Busy graphics card**: an encode waits up to about 30 seconds for a free NVENC session instead
  of failing.
- **No more name clashes**: two files in one run never get the same output name.
- **Correct length for recordings with a data or timecode track** that is longer than the video.
- **Built-in update checker** (see [Updates](#updates)).
- **Send to** can be switched on and off inside the app (Output tab).
- **Command line**: `vidcomp.exe` is installed with the app and now shows each result as a % of
  the target and, when it needed more than one, how many attempts it took.

## Command line

`vidcomp.exe` is installed next to the app, in `%LOCALAPPDATA%\Programs\Video Compressor`. It uses
the same engine and defaults as the app (not the app's saved settings), and shares what the app
has learned about your encoder.

```bat
cd "%LOCALAPPDATA%\Programs\Video Compressor"
vidcomp clip.mp4 -s 10                          :: 10 MB, everything automatic
vidcomp clips\ -s 50 -o compressed\             :: a whole folder
vidcomp clip.mp4 -s 25 --lock-res               :: keep the resolution, lower the fps instead
vidcomp clip.mp4 -s 25 --fps 30                 :: fixed 30 fps, resolution automatic
vidcomp clip.mp4 -s 10 --encoder av1_nvenc --turbo
vidcomp clip.mp4 -s 8 --start 0:12 --end 0:40 --audio mix
vidcomp clip.mp4 -s 10 --dry-run                :: only print the plan
```

Other targets: `--mib`, `--percent 25`, `--bitrate 3000` (total kbps), `--cq 28`. Run
`vidcomp --help` for every option.

## Building from source

You need:

- **Rust** (stable, MSVC toolchain; developed with 1.100) from [rustup.rs](https://rustup.rs),
  with the Visual Studio Build Tools' *Desktop development with C++* workload (the linker, and
  the Windows SDK's `rc.exe`, which puts the icon into the exe).
- **FFmpeg** on your PATH. Getting it is up to you: the app looks for `ffmpeg.exe` and
  `ffprobe.exe` in an `ffmpeg` folder next to its exe first, then on PATH. For NVENC support use
  a build with NVIDIA support, e.g. a [BtbN](https://github.com/BtbN/FFmpeg-Builds/releases)
  `win64-gpl` build (a static one if you want to package it).
- **[Inno Setup 6](https://jrsoftware.org/isinfo.php)**, only to build the installer
  (`winget install JRSoftware.InnoSetup`).

```bat
git clone https://github.com/Kanibal02/video-compressor.git
cd video-compressor
cargo build --release              :: target\release\video-compressor.exe and vidcomp.exe
cargo test
cargo run --release -p vidcomp-gui
```

**Installer**: `powershell -NoProfile -ExecutionPolicy Bypass -File packaging\build.ps1` builds
the release exes with the C runtime linked in (in `target\x86_64-pc-windows-msvc\release`, so a
plain `cargo build --release` is not disturbed), collects them with FFmpeg and the licence notices in
`target\package\Video Compressor`, and writes `dist\VideoCompressor-Setup-<version>.exe` (see
[packaging/README.md](packaging/README.md)).

Project layout:

```
crates/core     vidcomp-core    the engine: probing, content analysis, planning, ffmpeg command
                                lines, the encode loop that hits the target size, settings
crates/queue    vidcomp-queue   the job queue, independent of any window
crates/gui      vidcomp-gui     the desktop app (egui; GPU drawing via wgpu with a CPU fallback)
crates/cli      vidcomp-cli     the command line (vidcomp.exe)
crates/shell    vidcomp-shell   Windows integration: single instance, Send to, clipboard, shortcuts
crates/update   vidcomp-update  the update checker and installer download
packaging/                      installer script (Inno Setup) and build script
```

## Licence

[MIT](LICENSE). The bundled third-party software keeps its own licence:

- **FFmpeg** (GPL v3), run as a separate program. Its licence, exact version and source links are
  in the `ffmpeg` folder of the installed app.
- **Rust libraries** compiled into the app (egui, wgpu, winit and others, mostly MIT / Apache-2.0)
  are listed with their licences in `THIRD-PARTY-NOTICES.txt` in the installed app.
