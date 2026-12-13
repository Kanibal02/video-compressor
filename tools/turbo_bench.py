"""Turbo vs normal speed benchmark for the vidcomp CLI (whole run, launch to exit).

Runs every clip at every target size in both modes, interleaved (turbo, normal, turbo, ...),
with a fresh settings folder per run, and prints a table of medians plus the average speed-up.
Run it on a QUIET PC: other programs using the GPU encoder make the numbers meaningless
(a run on a busy PC gave 102 s and 372 s for the same case). Before each run it waits until
the NVIDIA encoder is idle; a run that had to start anyway is marked "busy" in the results.

    python tools/turbo_bench.py --vidcomp "path\\to\\vidcomp.exe" --out bench-out \\
        --targets 10,25,50,100 --reps 3 clip1.mp4 clip2.mp4

Targets at or above a clip's own size are skipped (the app would just copy the file).
Nothing is written next to the clips; outputs go to --out and are deleted after each run.
Results: <out>/res.jsonl (one line per run) and <out>/summary.txt.
"""
import argparse
import json
import os
import re
import shutil
import statistics
import subprocess
import time

NO_WINDOW = 0x08000000 if os.name == "nt" else 0

ap = argparse.ArgumentParser()
ap.add_argument("clips", nargs="+")
ap.add_argument("--vidcomp", required=True)
ap.add_argument("--out", required=True)
ap.add_argument("--targets", default="10,25,50,100")
ap.add_argument("--reps", type=int, default=3)
ap.add_argument("--encoder", default="hevc_nvenc")
ap.add_argument("--quiet-wait", type=float, default=180, help="max seconds to wait for an idle encoder before a run")
a = ap.parse_args()

os.makedirs(a.out, exist_ok=True)
res = open(os.path.join(a.out, "res.jsonl"), "a", encoding="utf-8")
targets = [int(t) for t in a.targets.split(",")]


def encoder_state():
    """(encoder %, sessions) from nvidia-smi, or None when there is no NVIDIA tool."""
    try:
        o = subprocess.run(["nvidia-smi", "--query-gpu=utilization.encoder,encoder.stats.sessionCount",
                            "--format=csv,noheader,nounits"], capture_output=True, text=True,
                           creationflags=NO_WINDOW, timeout=10).stdout
        util, sessions = [int(x.strip()) for x in o.strip().splitlines()[0].split(",")]
        return util, sessions
    except Exception:
        return None


def wait_quiet():
    """True when the encoder was idle for 3 checks in a row, False when the wait ran out."""
    start, calm = time.time(), 0
    while time.time() - start < a.quiet_wait:
        s = encoder_state()
        if s is None:
            return True
        calm = calm + 1 if s[0] <= 3 and s[1] == 0 else 0
        if calm >= 3:
            return True
        time.sleep(1)
    return False


def run(clip, target, turbo, rep):
    cfg, out = os.path.join(a.out, "cfg"), os.path.join(a.out, "enc")
    for d in (cfg, out):
        shutil.rmtree(d, ignore_errors=True)
        os.makedirs(d)
    cmd = [a.vidcomp, clip, "-s", str(target), "--encoder", a.encoder, "-o", out, "--name", "b"]
    if turbo:
        cmd.append("--turbo")
    quiet = wait_quiet()
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace",
                       env=dict(os.environ, VIDCOMP_CONFIG_DIR=cfg), creationflags=NO_WINDOW)
    wall = time.perf_counter() - t0
    m = re.search(r"\(([\d.]+)% of target\)\s+([\d.]+)s", p.stdout + p.stderr)
    rec = {"clip": os.path.basename(clip), "target": target, "mode": "turbo" if turbo else "normal", "rep": rep,
           "wall": round(wall, 2), "rc": p.returncode, "pct": float(m.group(1)) if m else None,
           "encode_s": float(m.group(2)) if m else None, "quiet": quiet}
    res.write(json.dumps(rec) + "\n")
    res.flush()
    shutil.rmtree(out, ignore_errors=True)
    return rec


rows = []
for clip in a.clips:
    size_mb = os.path.getsize(clip) / 1e6
    for t in [t for t in targets if t < size_mb]:
        for rep in range(a.reps):
            for turbo in (True, False):
                rows.append(run(clip, t, turbo, rep))

lines = [f"Turbo vs normal, {a.encoder}, whole run, interleaved; median [min-max] seconds", "",
         "| Clip | Target | Turbo | Normal | Turbo faster by | Size turbo / normal |", "|---|---|---|---|---|---|"]
ratios, per_clip = [], {}
for clip in dict.fromkeys(r["clip"] for r in rows):
    for t in dict.fromkeys(r["target"] for r in rows if r["clip"] == clip):
        sel = lambda mode: [r for r in rows if r["clip"] == clip and r["target"] == t and r["mode"] == mode and r["rc"] == 0]
        T, N = sel("turbo"), sel("normal")
        if not T or not N:
            lines.append(f"| {clip} | {t} MB | failed | failed | - | - |")
            continue
        tw, nw = [r["wall"] for r in T], [r["wall"] for r in N]
        ratio = statistics.median(nw) / statistics.median(tw)
        ratios.append(ratio)
        per_clip.setdefault(clip, []).append(ratio)
        lines.append(f"| {clip} | {t} MB | {statistics.median(tw):.1f} [{min(tw):.1f}-{max(tw):.1f}] | "
                     f"{statistics.median(nw):.1f} [{min(nw):.1f}-{max(nw):.1f}] | {ratio:.2f}x | {T[0]['pct']}% / {N[0]['pct']}% |")
lines.append("")
for clip, v in per_clip.items():
    lines.append(f"Average speed-up, {clip}: {statistics.mean(v):.2f}x over {len(v)} targets")
if ratios:
    lines.append(f"Average over all {len(ratios)} cases: {statistics.mean(ratios):.2f}x (min {min(ratios):.2f}x, max {max(ratios):.2f}x)")
busy = sum(1 for r in rows if not r["quiet"])
lines.append(f"Runs: {len(rows)}, failed: {sum(1 for r in rows if r['rc'] != 0)}, started while the encoder was busy: {busy}")
if busy:
    lines.append("WARNING: some runs started on a busy encoder; treat the result as indicative only.")
open(os.path.join(a.out, "summary.txt"), "w", encoding="utf-8").write("\n".join(lines) + "\n")
print("\n".join(lines))
