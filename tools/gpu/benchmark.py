"""Headless A/B measurement using repeated D3D11 textures. No display or audio capture."""
# SPDX-License-Identifier: LGPL-2.1-or-later
import argparse
from pathlib import Path
import re
from statistics import median
import subprocess as sp


def encoder(fast):
    opts = ["-c:v", "h264_nvenc", "-preset", "p2", "-tune", "ll", "-rc", "cbr",
            "-rc-lookahead", "0", "-forced-idr", "1", "-b:v", "24M", "-maxrate", "24M",
            "-bufsize", "48M", "-g", "60", "-bf", "0", "-force_key_frames",
            "expr:gte(t,n_forced-0.75)"]
    if fast:
        opts += ["-delay:v", "2"]
    return opts


def prepare(worker, stock, adapter, path, fast):
    # Match the actual pre/post-change conversion and filter thread settings.
    cmd = [worker if fast else stock, "-hide_banner", "-nostats", "-nostdin", "-v", "verbose"]
    if path == "hybrid":
        cmd += ["-init_hw_device", "cuda=enc:0"]
    device = f"d3d11va=cap:{adapter}" + (",SHADER=1" if fast else "")
    cmd += ["-init_hw_device", device, "-filter_hw_device", "cap"]
    if fast or path == "direct":
        cmd += ["-filter_threads", "1", "-filter_complex_threads", "1"]
    if path == "direct":
        post = ",xiv_nv12=mode=nvenc" if fast else ""
    else:
        post = (",xiv_nv12=mode=hybrid" if fast else
                ",hwdownload,format=bgra,pad=ceil(iw/2)*2:ceil(ih/2)*2,format=nv12")
    return cmd, post


def run(cmd, data=None, timeout=60):
    job = sp.run(cmd, input=data, capture_output=True, timeout=timeout,
                 creationflags=sp.CREATE_NO_WINDOW)
    err = job.stderr.decode("utf-8", errors="replace")
    if job.returncode:
        raise RuntimeError(err[-3200:])
    return job.stdout, err


def measure(args, fast, count, frames, paced):
    cmd, post = prepare(args.worker, args.tools / "ffmpeg.exe", args.adapter, args.path, fast)
    # Rotate through four already uploaded textures (or just one for a still).
    # No per-frame CPU image generation, presentation, game, or disk access.
    source = (f"testsrc2=s={args.size}:r=60,format=bgra,setparams=range=full:colorspace=gbr:"
              "color_primaries=bt709:color_trc=iec61966-2-1,hwupload,"
              f"loop=loop=-1:size={count}:start=0,setpts=N")
    if paced:
        source += ",realtime"
    opts = ["-c:v", "wrapped_avframe"] if args.path == "readback" else encoder(fast)
    _, err = run(cmd + ["-benchmark", "-filter_complex", source + post + "[v]",
                        "-map", "[v]", "-frames:v", str(frames), "-r", "60", "-fps_mode", "cfr",
                        *opts, "-f", "null", "-"])
    if not re.search(rf"frame=\s*{frames}\s", err):
        raise RuntimeError("Unexpected frame count\n" + err[-1300:])
    if fast:
        pairs = re.findall(r"Converted (\d+), reused (\d+) frames", err)
        converted, reused = map(int, pairs[-1])
        if (converted + reused < frames or (count == 1 and converted != 1)
                or (count > 1 and reused != 0)):
            raise RuntimeError(f"Conversion mismatch: {converted}, {reused}")
    info = re.search(r"bench: utime=([\d.]+)s stime=([\d.]+)s rtime=([\d.]+)s", err)
    if not info:
        raise RuntimeError(err[-1100:])
    user, kernel, real = map(float, info.groups())
    return ((user + kernel) * 1000 / frames, real * 1000 / frames)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("worker", type=Path)
    parser.add_argument("--tools", type=Path, default=Path("tools"))
    parser.add_argument("--adapter", type=int, default=0, help="DXGI output adapter index")
    parser.add_argument("--path", choices=["readback", "direct", "hybrid"], required=True,
                        help="readback tests conversion only. direct and hybrid require NVENC")
    parser.add_argument("--size", choices=["1280x720", "1920x1080", "2560x1440", "3840x2160"],
                        default="1920x1080")
    parser.add_argument("--runs", type=int, default=4)
    parser.add_argument("--frames", type=int, default=240)
    args = parser.parse_args()
    if args.runs < 1 or not 60 <= args.frames <= 1800:
        parser.error("Use positive runs and 60 to 1800 frames")
    if args.path == "readback":
        print("Hybrid readback only, no encoding, no NVENC results", flush=True)
    else:
        print("H.264 NVENC enabled for", args.path, flush=True)
    print(args.size, args.runs, "pairs of", args.frames, "frames", flush=True)
    for fast in [False, True]:
        measure(args, fast, 4, 60, False)
    for count, paced in [(4, False), (4, True), (1, True)]:
        print("textures", count, "paced" if paced else "unpaced", flush=True)
        results = {False: [], True: []}
        for j in range(args.runs):
            for fast in ([True, False] if j % 2 else [False, True]):
                cpu, wall = measure(args, fast, count, args.frames, paced)
                results[fast].append((cpu, wall))
                print(f"{j+1} {'new' if fast else 'old'} CPU {cpu:.4f} wall {wall:.4f} ms/frame",
                      flush=True)
        for i, key in enumerate(["CPU", "wall"]):
            before, after = [median(row[i] for row in rows) for rows in results.values()]
            change = f"{(after / before - 1) * 100:+.1f}%" if before > 0 else "n/a"
            print(f"median {key} {before:.4f} -> {after:.4f} ms/frame ({change})", flush=True)


if __name__ == "__main__":
    main()
