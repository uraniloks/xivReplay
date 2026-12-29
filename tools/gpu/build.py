"""Build the optional xivReplay GPU capture worker and its corresponding source."""
# SPDX-License-Identifier: LGPL-2.1-or-later
import argparse
import os
from pathlib import Path
import shutil
import subprocess as sp
import tarfile

HERE = Path(__file__).resolve().parent
FFMPEG = "74e4393595cf2b5857f0da925c4e0dd74ea306e5"  # n9.1
AMF = "57ee0cfb0e1a08d9041f77435653794c1b012be0"     # v1.5.3
NV_HEADERS = "1889e62e2d35ff7aa9baca2bceb14f053785e6f1"  # n12.1.14.0
NAME = "xiv-gpu-v2"
FILES = ["build.py", "compile_shader.c", "xiv_nv12.hlsl", "vf_xiv_nv12.c",
         "README.md", "test_worker.py", "test_nvenc.py", "benchmark.py"]
CONFIG = """
--disable-autodetect --enable-amf --enable-d3d11va --enable-ffnvcodec --enable-nvenc --disable-everything
--disable-ffplay --disable-ffprobe --disable-doc --disable-debug --disable-avdevice
--enable-ffmpeg --enable-network --enable-protocol=file,pipe,tcp,fd
--enable-demuxer=pcm_f32le,rawvideo --enable-decoder=pcm_f32le,rawvideo
--enable-encoder=h264_amf,h264_nvenc,aac,wrapped_avframe,rawvideo
--enable-muxer=segment,mpegts,null,mp4,rawvideo
--enable-filter=ddagrab,xiv_nv12,asplit,pan,aresample,aformat,format,hwupload,loop,setpts,realtime,testsrc2,scale,hwdownload,setparams
--enable-bsf=h264_mp4toannexb --extra-cflags=-I../include
--cc=gcc --cxx=g++ --target-os=mingw32 --arch=x86_64 --enable-w32threads
--disable-pthreads --enable-x86asm --extra-version=xiv2
""".split()


def export(repo, revision, dest):
    dest.mkdir(parents=True)
    archive = dest.with_suffix(".tar")
    sp.run(["git", "-C", repo, "archive", "--format=tar", "-o", archive,
            revision], check=True)
    with tarfile.open(archive, "r") as source:
        source.extractall(dest, filter="data")
    archive.unlink()


def register(ff):
    # Only register a new filter. Leave upstream capture and encoding intact.
    for file, anchor, line in [
        ("configure", 'scale_d3d11_filter_deps="d3d11va"', 'xiv_nv12_filter_deps="d3d11va"'),
        ("libavfilter/allfilters.c", "extern const FFFilter ff_vf_scale_d3d11;",
         "extern const FFFilter ff_vf_xiv_nv12;"),
        ("libavfilter/Makefile",
         "OBJS-$(CONFIG_SCALE_D3D11_FILTER)            += vf_scale_d3d11.o scale_eval.o",
         "OBJS-$(CONFIG_XIV_NV12_FILTER)               += vf_xiv_nv12.o"),
    ]:
        path = ff / file
        raw = path.read_text(encoding="utf-8")
        if raw.count(anchor) != 1 or line in raw:
            raise RuntimeError(f"Expected clean FFmpeg n9.1 in {file}")
        path.write_text(raw.replace(anchor, anchor + "\n" + line), encoding="utf-8", newline="\n")
    (ff / "FF_VERSION").write_text("9.1\n", encoding="ascii")
    shutil.copyfile(HERE / "vf_xiv_nv12.c", ff / "libavfilter/vf_xiv_nv12.c")


def sources(work, vendor):
    # Include the exact dependency sources, even when building offline.
    bundle = work / (NAME + "-source.tar.xz")
    with tarfile.open(bundle, "w:xz", preset=4) as archive:
        for name in FILES:
            archive.add(HERE / name, arcname=NAME + "/" + name)
        archive.add(vendor, arcname=NAME + "/vendor")
    license_file = work / (NAME + "-notice.txt")
    notices = []
    for path in sorted((vendor / "nv-codec-headers/include/ffnvcodec").glob("*.h")):
        text = path.read_text(encoding="utf-8")
        if not text.lstrip().startswith("/*") or "*/" not in text:
            raise RuntimeError(f"Missing license in {path}")
        notices.append(path.name + "\n" + text.split("*/", 1)[0] + "*/")
    license_file.write_text(
        "xivReplay GPU capture worker (AMD and NVIDIA). Modified FFmpeg n9.1, LGPL-2.1-or-later.\n"
        "The xiv_nv12 filter was added to FFmpeg. FFmpeg is a project of its contributors.\n"
        "Full corresponding source, changes and rebuild instructions: " + bundle.name + "\n"
        "https://ffmpeg.org/ | https://github.com/GPUOpen-LibrariesAndSDKs/AMF\n"
        "https://github.com/FFmpeg/nv-codec-headers\n\n"
        + (vendor / "ffmpeg/COPYING.LGPLv2.1").read_text(encoding="utf-8")
        + "\n\nAMF header notices\n\n" + (vendor / "amf/LICENSE.txt").read_text(encoding="utf-8")
        + "\n\nNVIDIA header notices\n\n" + "\n\n".join(notices),
        encoding="utf-8")
    return bundle, license_file


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ffmpeg", type=Path, help="Local FFmpeg git checkout")
    parser.add_argument("--amf", type=Path, help="Local AMF git checkout")
    parser.add_argument("--nv-headers", type=Path, help="Local nv-codec-headers git checkout")
    parser.add_argument("--work", type=Path, required=True, help="New, empty build directory")
    parser.add_argument("--out", type=Path, required=True, help="Worker output directory")
    parser.add_argument("--jobs", type=int, default=4)
    args = parser.parse_args()
    work = args.work.resolve()
    out = args.out.resolve()
    vendor = HERE / "vendor"
    paths = (args.ffmpeg, args.amf, args.nv_headers)
    if not all(paths) and (any(paths) or not vendor.is_dir()):
        parser.error("Pass --ffmpeg, --amf and --nv-headers, or use the extracted source bundle")
    if args.jobs < 1:
        parser.error("Use a positive job count")
    for tool in ("gcc", "sh", "make", "nasm", "pkg-config"):
        if not shutil.which(tool):
            parser.error(f"{tool} missing from PATH")
    work.mkdir(parents=True)
    if args.ffmpeg:
        vendor = work / "vendor"
        export(args.ffmpeg, FFMPEG, vendor / "ffmpeg")
        export(args.nv_headers, NV_HEADERS, vendor / "nv-codec-headers")
        # Export the header subtree directly. Archiving the entire commit can
        # fetch hundreds of MB of unrelated assets in a partial AMF clone.
        export(args.amf, AMF + ":amf/public/include", vendor / "amf/amf/public/include")
        (vendor / "amf/LICENSE.txt").write_bytes(
            sp.check_output(["git", "-C", args.amf, "show", AMF + ":LICENSE.txt"]))
    ff = work / "ff"
    shutil.copytree(vendor / "ffmpeg", ff)
    shutil.copytree(vendor / "amf/amf/public/include", work / "include/AMF")
    headers = vendor / "nv-codec-headers"
    shutil.copytree(headers / "include/ffnvcodec", work / "include/ffnvcodec")
    pc = (headers / "ffnvcodec.pc.in").read_text(encoding="utf-8")
    (work / "ffnvcodec.pc").write_text(pc.replace("@@PREFIX@@", work.as_posix()),
                                       encoding="utf-8", newline="\n")
    register(ff)
    shader = work / "compile_shader.exe"
    sp.run(["gcc", "-O2", HERE / "compile_shader.c", "-ld3dcompiler", "-o", shader], check=True)
    with (ff / "libavfilter/xiv_shader.h").open("wb") as stream:
        sp.run([shader], cwd=HERE, stdout=stream, check=True)
    env = dict(os.environ, SHELL=Path(shutil.which("sh")).as_posix(),
               PKG_CONFIG_PATH=work.as_posix(), PKG_CONFIG_LIBDIR=work.as_posix(),
               TMPDIR=work.as_posix(), TMP=work.as_posix(), TEMP=work.as_posix())
    sp.run([env["SHELL"], "./configure", *CONFIG], cwd=ff, env=env, check=True)
    sp.run([env["SHELL"], "-c", f"make V=1 -j{args.jobs} ffmpeg.exe"], cwd=ff, env=env, check=True)
    built = ff / "ffmpeg.exe"
    filters = sp.check_output([built, "-hide_banner", "-filters"])
    for required in (b"ddagrab", b"xiv_nv12", b"pan", b"asplit"):
        if required not in filters:
            raise RuntimeError("Missing filter " + required.decode())
    encoders = sp.check_output([built, "-hide_banner", "-encoders"])
    for required in (b"h264_amf", b"h264_nvenc", b"aac"):
        if required not in encoders:
            raise RuntimeError("Missing encoder " + required.decode())
    bundle, license_file = sources(work, vendor)
    out.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(bundle, out / bundle.name)
    shutil.copyfile(license_file, out / license_file.name)
    shutil.copyfile(built, out / (NAME + ".exe"))
    print("Built", out / (NAME + ".exe"))


if __name__ == "__main__":
    main()
