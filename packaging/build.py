"""Build the Windows installer: dist/VideoCompressor-Setup-<version>.exe

    python packaging/build.py

Needs ffmpeg + ffprobe on PATH (they get bundled) and Inno Setup 6
(`winget install JRSoftware.InnoSetup`). PyInstaller and PySide6 are installed into a
private venv in build/, because PyInstaller refuses to run with several Qt bindings
installed side by side.
"""
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BUILD = os.path.join(ROOT, "build")
DIST = os.path.join(ROOT, "dist")
APP = "Video Compressor"
VENV_PY = os.path.join(BUILD, "venv", "Scripts", "python.exe")


def run(*cmd, **kw):
    print(">", " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True, **kw)


def version() -> str:
    with open(os.path.join(ROOT, "vidcomp", "__init__.py"), encoding="utf-8") as fh:
        return re.search(r'__version__ = "(.+?)"', fh.read()).group(1)


def find_iscc() -> str:
    candidates = [shutil.which("iscc") or ""]
    for base in (os.environ.get("LOCALAPPDATA", "") + r"\Programs",
                 os.environ.get("ProgramFiles(x86)", ""), os.environ.get("ProgramFiles", "")):
        candidates.append(os.path.join(base, "Inno Setup 6", "ISCC.exe"))
    for c in candidates:
        if c and os.path.exists(c):
            return c
    sys.exit("Inno Setup 6 not found - run: winget install JRSoftware.InnoSetup")


def bundle_ffmpeg(target: str) -> None:
    ffmpeg, ffprobe = shutil.which("ffmpeg"), shutil.which("ffprobe")
    if not ffmpeg or not ffprobe:
        sys.exit("ffmpeg/ffprobe not found on PATH")
    os.makedirs(target, exist_ok=True)
    shutil.copy2(ffmpeg, os.path.join(target, "ffmpeg.exe"))
    shutil.copy2(ffprobe, os.path.join(target, "ffprobe.exe"))

    info = subprocess.run([ffmpeg, "-hide_banner", "-version"], capture_output=True, text=True).stdout
    ver = re.search(r"ffmpeg version (\S+)", info).group(1)
    commit = re.search(r"-g([0-9a-f]+)", ver)
    source = f"https://github.com/FFmpeg/FFmpeg/commit/{commit.group(1)}" if commit else "https://ffmpeg.org/download.html"

    license_file = os.path.join(os.path.dirname(os.path.dirname(ffmpeg)), "LICENSE")
    if os.path.exists(license_file):
        shutil.copy2(license_file, os.path.join(target, "LICENSE.txt"))
    else:
        sys.exit(f"ffmpeg license text not found at {license_file}")

    with open(os.path.join(target, "README.txt"), "w", encoding="utf-8") as fh:
        fh.write(f"""FFmpeg (ffmpeg.exe, ffprobe.exe) is bundled unmodified with Video Compressor, which runs
it as a separate program. It is licensed under the GNU GPL v3, see LICENSE.txt.

Version: {ver}
Source code: {source}
Third-party libraries and build scripts: https://github.com/BtbN/FFmpeg-Builds

Full version and build configuration:

{info}""")


def main():
    os.makedirs(BUILD, exist_ok=True)
    if not os.path.exists(VENV_PY):
        run(sys.executable, "-m", "venv", os.path.join(BUILD, "venv"))
        run(VENV_PY, "-m", "pip", "install", "--quiet", "--upgrade", "pip")
        run(VENV_PY, "-m", "pip", "install", "--quiet", "pyinstaller", "PySide6-Essentials")

    iscc = find_iscc()
    shutil.rmtree(os.path.join(DIST, APP), ignore_errors=True)
    assets = os.path.join(ROOT, "vidcomp", "assets")
    run(VENV_PY, "-m", "PyInstaller", "--noconfirm", "--clean", "--onedir", "--windowed",
        "--name", APP, "--icon", os.path.join(assets, "icon.ico"),
        "--add-data", f"{assets}{os.pathsep}vidcomp/assets",
        "--distpath", DIST, "--workpath", os.path.join(BUILD, "pyinstaller"), "--specpath", BUILD,
        os.path.join(ROOT, f"{APP}.pyw"))

    bundle_ffmpeg(os.path.join(DIST, APP, "ffmpeg"))
    shutil.copy2(os.path.join(ROOT, "LICENSE"), os.path.join(DIST, APP, "LICENSE.txt"))

    ver = version()
    run(iscc, "/Qp", f"/DAppVersion={ver}", f"/DRootDir={ROOT}", os.path.join(ROOT, "packaging", "installer.iss"))
    out = os.path.join(DIST, f"VideoCompressor-Setup-{ver}.exe")
    print(f"\nBuilt {out} ({os.path.getsize(out) / 1e6:.0f} MB)")


if __name__ == "__main__":
    main()
