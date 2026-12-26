"""Synthetic AMD checks. No screen, game, microphone or playback device is opened."""
# SPDX-License-Identifier: LGPL-2.1-or-later
import argparse
import json
from pathlib import Path
import random
import subprocess as sp
import tempfile

W, H = 518, 170  # intentionally not multiples of a thread group
PIXELS = W * H


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("worker", type=Path)
    parser.add_argument("--tools", type=Path, default=Path("tools"))
    parser.add_argument("--adapter", type=int, default=0)
    args = parser.parse_args()
    stock = args.tools / "ffmpeg.exe"
    probe = args.tools / "ffprobe.exe"

    def command(fast):
        device = f"d3d11va=cap:{args.adapter}" + (",SHADER=1" if fast else "")
        # Match the BGRA tags that ddagrab supplies, including sRGB transfer.
        return [args.worker if fast else stock, "-v", "error", "-nostdin",
                "-init_hw_device", device, "-filter_hw_device", "cap",
                "-filter_threads", "1", "-f", "rawvideo", "-s", f"{W}x{H}",
                "-pix_fmt", "bgra", "-framerate", "60", "-colorspace", "rgb",
                "-color_primaries", "bt709", "-color_trc", "iec61966-2-1",
                "-color_range", "pc", "-i", "pipe:0"]

    noise = random.Random(434533).randbytes(PIXELS * 4)
    gradient = b"".join(bytes((x % 256, y, (x + y) % 256, 255))
                        for y in range(H) for x in range(W))
    red, green, blue, white = (bytes(p) for p in [(0, 0, 255, 255), (0, 255, 0, 255),
                                                (255, 0, 0, 255), (255, 255, 255, 255)])
    checker = ((red + green) * (W // 2) + (blue + white) * (W // 2)) * (H // 2)
    frames = noise + gradient + checker + noise

    def nv12(fast):
        conversion = "xiv_nv12" if fast else "vpp_amf=format=nv12"
        return sp.check_output(command(fast) + [
            "-vf", f"hwupload,{conversion},hwdownload,format=nv12",
            "-f", "rawvideo", "pipe:1"], input=frames, timeout=15)

    old, new = nv12(False), nv12(True)
    stride = PIXELS * 3 // 2
    assert len(old) == len(new) == stride * 4
    assert new[:stride] == new[-stride:]
    assert new[stride:2 * stride] != new[:stride]
    maximum = max(abs(a - b) for a, b in zip(old, new))
    assert maximum <= 1, f"NV12 conversion mismatch: {maximum}"
    print(f"NV12: {len(new)} samples, maximum difference {maximum}")

    # Reference one texture for 60 ticks, then submit a different one. Check
    # actual decoded pixels as well as timestamps and encoder surface reuse.
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / "repeat.mp4"
        cmd = command(True) + [
            "-loglevel", "verbose", "-vf",
            "hwupload,loop=loop=59:size=1:start=0,setpts=N/(60*TB),xiv_nv12",
            "-r", "60", "-fps_mode", "cfr", "-c:v", "h264_amf", "-quality", "speed",
            "-b:v", "8M", "-bf", "0", "-async_depth", "4", path]
        data = red * PIXELS + white * PIXELS
        result = sp.run(cmd, input=data, stderr=sp.PIPE, timeout=20)
        assert not result.returncode, result.stderr[-2048:]
        assert b"Converted 2, reused 59 frames" in result.stderr, result.stderr[-2048:]
        meta = json.loads(sp.check_output([probe, "-v", "error", "-show_streams",
                                         "-show_packets", "-of", "json", path], timeout=10))
        video, = meta["streams"]
        assert video["color_range"] == "pc" and video["color_space"] == "bt709"
        assert video["avg_frame_rate"] == "60/1" and int(video["nb_frames"]) == 61
        assert all(abs(float(p["pts_time"]) - i / 60) < 0.00001
                   for i, p in enumerate(meta["packets"]))
        decoded = sp.check_output([stock, "-v", "error", "-xerror", "-i", path,
                                   "-f", "rawvideo", "pipe:1"], timeout=15)
        assert len(decoded) == 61 * stride
        assert all(abs(decoded[i * stride] - 54) < 4 for i in range(60))
        assert decoded[60 * stride] >= 250
        print("H.264: 61 frames, 59 reused, correct colors and 60 fps timestamps")


if __name__ == "__main__":
    main()
