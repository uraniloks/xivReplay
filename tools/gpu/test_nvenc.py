"""Test both NVIDIA conversion modes using generated pixels. No desktop or audio input."""
# SPDX-License-Identifier: LGPL-2.1-or-later
import argparse
import json
from pathlib import Path
import tempfile

from benchmark import encoder, prepare, run


# Exercising partial workgroups and edges catches over/underwrites on laptop displays.
W, H = 528, 170
PIXELS = W * H
PALETTE = [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255),
           (0, 0, 0), (128, 128, 128), (155, 10, 75), (50, 150, 250)]
SOURCE = ["-f", "rawvideo", "-s", f"{W}x{H}", "-pix_fmt", "bgra", "-framerate", "60",
          "-colorspace", "rgb", "-color_primaries", "bt709", "-color_trc", "iec61966-2-1",
          "-color_range", "pc", "-i", "pipe:0"]
REPEAT = "hwupload,loop=loop=59:size=1:start=0,setpts=N"
RED_WHITE = bytes((0, 0, 255, 255)) * PIXELS + bytes((255, 255, 255, 255)) * PIXELS
TIMING = ["-r", "60", "-fps_mode", "cfr"]


def reference(rgb, limited):
    r, g, b = rgb
    y = .299 * r + .587 * g + .114 * b
    u = -.168736 * r - .331264 * g + .5 * b
    v = .5 * r - .418688 * g - .081312 * b
    if limited:
        y, u, v = 16 + y * 219 / 255, u * 224 / 255, v * 224 / 255
    return tuple(min(255, max(0, round(c))) for c in (y, 128 + u, 128 + v))


def check_texture_recycling(cmd, post, direct):
    # Eleven live textures exceed the binding cache. Also supply new pixels
    # after the loop so that recycled texture addresses must be read again.
    sequence = [(i * 13, 253 - i * 11, i * 9) for i in range(19)]
    source = b"".join(bytes((b, g, r, 255)) * PIXELS for r, g, b in sequence)
    raw, log = run(cmd + SOURCE + [
        "-vf", "hwupload,loop=loop=3:size=11:start=0,setpts=N" + post,
        *TIMING, "-c:v", "rawvideo", "-threads:v", "1", "-f", "rawvideo", "pipe:1"], source)
    expected = sequence[:11] * 4 + sequence[11:]
    stride = PIXELS * 3 // 2
    assert len(raw) == stride * len(expected)
    assert f"Converted {len(expected)}, reused 0 frames" in log
    for i, rgb in enumerate(expected):
        frame = raw[i * stride:(i + 1) * stride]
        for samples, value in zip([frame[:PIXELS], frame[PIXELS::2], frame[PIXELS + 1::2]],
                                  reference(rgb, direct), strict=True):
            assert min(samples) >= value - 1 and max(samples) <= value + 1, (i, rgb)
    print(f"Texture cycling: all {len(expected)} frames in order")


def check_conversion(args, direct):
    mode = "nvenc" if direct else "hybrid"
    # Operate without a CUDA device here. hwdownload is test instrumentation
    # only in the direct case; the real encoder consumes this texture in place.
    cmd, _ = prepare(args.worker, None, args.adapter, "readback", True)
    post = f",xiv_nv12=mode={mode}" + (",hwdownload,format=nv12" if direct else "")
    check_texture_recycling(cmd, post, direct)
    cmd += SOURCE + ["-vf", REPEAT + post, *TIMING, "-c:v", "rawvideo", "-threads:v", "1",
                     "-f", "rawvideo", "pipe:1"]
    stripe = W // len(PALETTE)
    line = b"".join(bytes((b, g, r, 255)) * stripe for r, g, b in PALETTE)
    frame = line * H
    raw, log = run(cmd, frame + bytes((255, 255, 255, 255)) * PIXELS)
    stride = PIXELS * 3 // 2
    assert len(raw) == stride * 61 and "Converted 2, reused 59 frames" in log, log[-1800:]
    assert raw[:stride] * 60 == raw[:stride * 60]
    white = reference((255, 255, 255), direct)
    assert raw[-stride:] == bytes([white[0]]) * PIXELS + bytes([128]) * (PIXELS // 2)
    palette = [reference(rgb, direct) for rgb in PALETTE]
    ys = b"".join(bytes([y]) * stripe for y, _, _ in palette)
    uv = b"".join(bytes([u, v]) * (stripe // 2) for _, u, v in palette)
    expected = ys * H + uv * (H // 2)
    delta = max(abs(a - b) for a, b in zip(raw[:stride], expected, strict=True))
    assert delta <= 1, (mode, delta)
    print(f"{mode}: 61 frames, 59 reused, max error {delta}/255, final white frame OK")


def check_nvenc(args):
    with tempfile.TemporaryDirectory() as temp:
        for fast in [False, True]:
            cmd, post = prepare(args.worker, args.tools / "ffmpeg.exe", args.adapter, args.nvenc, fast)
            path = Path(temp) / f"{int(fast)}.mp4"
            _, log = run(cmd + SOURCE + ["-vf", REPEAT + post, *TIMING, *encoder(fast), path],
                         RED_WHITE)
            if fast:
                assert "Converted 2, reused 59 frames" in log, log[-1800:]
            data, _ = run([args.tools / "ffprobe.exe", "-v", "error", "-show_streams",
                           "-show_packets", "-of", "json", path])
            meta = json.loads(data)
            video, = meta["streams"]
            assert video["codec_name"] == "h264" and video["avg_frame_rate"] == "60/1"
            assert int(video["nb_frames"]) == 61 and len(meta["packets"]) == 61
            if fast:
                assert video["color_range"] == ("tv" if args.nvenc == "direct" else "pc"), video
                assert video["color_space"] == "bt470bg", video
            for i, p in enumerate(meta["packets"]):
                assert abs(float(p["pts_time"]) - i / 60) < .0001 and p["pts"] == p["dts"]
                if i in (0, 15):
                    assert "K" in p["flags"], p
            rgb, _ = run([args.tools / "ffmpeg.exe", "-v", "error", "-nostdin", "-xerror",
                          "-i", path, "-vf", "scale=8:8", "-pix_fmt", "rgb24",
                          "-f", "rawvideo", "pipe:1"])
            assert len(rgb) == 61 * 8 * 8 * 3
            for i in range(61):
                r, g, b = rgb[i * 192 + 108:i * 192 + 111]
                assert r >= 228 and (max(g, b) <= 24 if i < 60 else min(g, b) >= 228), (i, r, g, b)
            print("NVENC", args.nvenc, "new" if fast else "old", "OK: colors, timestamps, IDRs")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("worker", type=Path)
    parser.add_argument("--tools", type=Path, default=Path("tools"))
    parser.add_argument("--adapter", type=int, default=0, help="DXGI output adapter index")
    parser.add_argument("--nvenc", choices=["direct", "hybrid"],
                        help="Also require actual H.264 NVENC output for this adapter layout")
    args = parser.parse_args()
    check_conversion(args, True)
    check_conversion(args, False)
    if args.nvenc:
        check_nvenc(args)
    else:
        print("NVENC encoding NOT tested. Use --nvenc direct or --nvenc hybrid on real hardware.")


if __name__ == "__main__":
    main()
