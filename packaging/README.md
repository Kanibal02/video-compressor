# Packaging

`build.ps1` builds the Windows installer of the Rust app (2.x):

```bat
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\build.ps1
```

| Switch | Effect |
|---|---|
| `-SkipBuild` | use the exes already in `target\x86_64-pc-windows-msvc\release` from an earlier run of this script |
| `-SkipInstaller` | stop after staging `target\package\Video Compressor` |
| `-DynamicCrt` | test builds only: do not link the C runtime statically (the exes then need `VCRUNTIME140.dll`) |
| `-FfmpegDir <folder>` | bundle `ffmpeg.exe` / `ffprobe.exe` from this folder instead of PATH |
| `-Iscc <path>` | Inno Setup compiler to use |

What it does, in order: reads the version from the Cargo workspace (`[workspace.package] version`),
builds `vidcomp-gui` and `vidcomp-cli` in release mode with `-C target-feature=+crt-static` and
an explicit `--target x86_64-pc-windows-msvc` (so the output lands in
`target\x86_64-pc-windows-msvc\release`: switching between this and a plain `cargo build --release`
never rebuilds or overwrites `target\release`, and build scripts and proc macros are built
normally; the first run compiles everything once, about 1.5 min on a 20-thread CPU) and with
`--remap-path-prefix` for the cargo home, the rustup home and the repository (the exes keep the
source path of every panic location, which would otherwise publish the build PC's user name and
folders; they now read `/cargo/...`, `/rustup/...` and `/src/...`), checks
the exes (GUI subsystem, icon and version resources, no `selftest` code, no VC++ runtime import,
no local path or user-profile path in them),
stages the app folder, copies FFmpeg with its licence and a `README.txt` (version, source link,
build configuration), writes `THIRD-PARTY-NOTICES.txt`, runs `installer.iss` through Inno Setup and
prints the installer's path, size and SHA-256.

Installed layout (`%LOCALAPPDATA%\Programs\Video Compressor`):

```
Video Compressor.exe        the app (cargo builds it as video-compressor.exe; the installed
                            name must not change: shortcuts, Send to and the updater use it)
vidcomp.exe                 the command line
LICENSE.txt
THIRD-PARTY-NOTICES.txt     Rust crates, adapted code, the Rust standard library
ffmpeg\ffmpeg.exe, ffprobe.exe, LICENSE.txt, README.txt
unins000.exe, unins000.dat  Inno Setup's uninstaller (the app's updater looks for unins000.exe
                            to know it is an installed copy)
```

## Third-party notices

Generated on every build from `cargo metadata`: every package reachable from the two binaries
through normal dependencies (build and dev dependencies and proc macros are left out, as they
are not linked in), with its licence expression, authors, repository and the licence files
shipped in the crate. Identical texts are printed once. Crates that ship no licence file (egui,
eframe, accesskit, clipboard-win, ... at the time of writing) get the standard text from
`licenses\<SPDX id>.txt`; the build fails with a clear message if a new dependency needs a text
that is not there. Code copied into `crates\` with its own licence files must be listed in
`$Vendored` in `build.ps1` (currently `crates\gui\src\host\soft`); the build fails on any
unlisted `LICENSE*` / `COPYING*` / `NOTICE*` file under `crates\`.

The walk uses `cargo metadata`'s resolve graph, which unifies features more widely than the real
build, so the list can name a few crates that end up not linked; it errs on the side of crediting
too much. For 2.0.0 it listed 207 crates: all 198 that `cargo tree -e normal,no-proc-macro` shows
for the two binaries, plus 9 unused ones (fax, quick-error, termcolor, tiff, weezl, winapi-util,
zlib-rs, zune-core, zune-jpeg).

`licenses\` holds unmodified standard texts: `Apache-2.0.txt` (from the serde crate),
`BSL-1.0.txt` (from the ryu crate), `MIT.txt` (the template without a copyright line; the notices
add the copyright holders from Cargo.toml).

## Releasing

1. Bump `version` under `[workspace.package]` in `Cargo.toml`.
2. Run `build.ps1`.
3. Test the installer: a fresh install, an install over the previous version, and the in-app
   update from the previous version (the silent path must restart the app).
4. **FFmpeg source (GPL v3).** The installer distributes a GPL build of FFmpeg, so the exact
   source it was built from has to stay available for as long as the installer is offered.
   `ffmpeg\README.txt` in the staged folder names the FFmpeg commit, the builder and the build
   date, but BtbN deletes its daily releases after a while and its scripts change every day, so
   those links alone do not guarantee that. Before publishing, save the source of that build
   (the FFmpeg tree at that commit, plus the BtbN scripts at the revision of the build date,
   which name every library revision) and attach it to the GitHub release or keep it where a
   request can be answered from. This is not automated and is the publisher's decision.
5. Create a GitHub release with tag `v<version>`, upload `dist\VideoCompressor-Setup-<version>.exe`
   under exactly that name, and publish it as the latest release (not a pre-release: the app
   asks GitHub for `releases/latest`). GitHub's SHA-256 digest of the asset is what the app
   verifies the download against, so never re-upload a different file under the same name.

The installer is reproducible: compiling the same staged folder twice gave byte-identical setup
files (same SHA-256), so the hash printed by `build.ps1` is the one GitHub will show.

Inno Setup 6.7.3 prints "Non-commercial use only" when compiling; check Inno Setup's licence
terms if the project's use ever changes.
