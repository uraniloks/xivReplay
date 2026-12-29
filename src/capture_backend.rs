use crate::{
    config::{Config, Encoder},
    monitors::Monitor,
};
use std::process::Command;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Backend {
    Amd,
    Nvidia,
    NvidiaNv12,
    Intel,
    DesktopCpu,
    GdiCpu,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Conversion {
    #[default]
    Auto,
    Shader,
    // Keep using the stock worker for this session after a driver failure.
    Stock,
}

// Keep the encoded frame size constant across full-screen mode changes and restarts.
#[derive(Clone, Copy, Debug)]
pub(super) struct Source {
    pub size: (i32, i32),
    pub gdi: bool,
    pub conversion: Conversion,
}
impl Source {
    pub fn new(m: &Monitor, cfg: &Config) -> Self {
        let [l, t, r, b] = m.rect;
        let (w, h) = cfg
            .window
            .as_ref()
            .and_then(|w| w.client_size())
            .unwrap_or((r - l, b - t));
        Self {
            size: (w.max(2) & !1, h.max(2) & !1),
            gdi: false,
            conversion: Conversion::Auto,
        }
    }

    pub fn select_conversion(&mut self, backend: Backend, m: &Monitor, cfg: &Config) {
        if self.conversion == Conversion::Stock {
            return;
        }
        let [l, t, r, b] = m.rect;
        // Re-evaluate the size on every reconnect. If a game switches display
        // modes, use the regular scaling graph until the original size returns.
        let supported = matches!(
            (backend, m.vendor_id),
            (Backend::Amd, 0x1002)
                | (Backend::Nvidia, 0x10de)
                // Never retry the shader when the direct NVIDIA path failed
                // and we are trying a compatibility upload on that same GPU.
                | (Backend::NvidiaNv12, 0x8086 | 0x1002)
        );
        self.conversion = if supported
            && !cfg.window_mode
            && !self.gdi
            && self.size == (r - l, b - t)
            && (self.size.0 | self.size.1) & 1 == 0
        {
            Conversion::Shader
        } else {
            Conversion::Auto
        };
    }
}
impl Backend {
    // The direct GPU paths have no CPU video scaling. A pool per filter
    // graph (one worker per logical core) is wasted on routing audio and
    // GPU surfaces. Leave the encoder and any CPU conversion paths alone.
    pub(super) fn direct_filter_threads(self, cmd: &mut Command, shader: bool) {
        if shader || matches!(self, Self::Amd | Self::Nvidia) {
            cmd.args(["-filter_complex_threads", "1", "-filter_threads", "1"]);
        }
    }

    pub(super) fn select(preference: Encoder, vendor: u32) -> Self {
        match preference {
            Encoder::Auto => Self::for_vendor(vendor),
            Encoder::Nvidia if vendor == 0x10de => Self::Nvidia,
            Encoder::Nvidia => Self::NvidiaNv12,
            Encoder::Cpu => Self::DesktopCpu,
        }
    }

    pub(super) fn for_vendor(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 => Self::Amd,
            0x10de => Self::Nvidia,
            0x8086 => Self::Intel,
            _ => Self::DesktopCpu,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Amd => "AMD AMF",
            Self::Nvidia => "NVIDIA NVENC",
            Self::NvidiaNv12 => "NVIDIA NVENC · NV12",
            Self::Intel => "Intel Quick Sync",
            Self::DesktopCpu | Self::GdiCpu => "CPU · H.264",
        }
    }

    pub(super) fn fallback(self) -> Option<Self> {
        match self {
            Self::Nvidia => Some(Self::NvidiaNv12),
            Self::Amd | Self::NvidiaNv12 | Self::Intel => Some(Self::DesktopCpu),
            Self::DesktopCpu => Some(Self::GdiCpu),
            Self::GdiCpu => None,
        }
    }

    pub(super) fn fps(self, requested: u32) -> u32 {
        match self {
            Self::DesktopCpu | Self::GdiCpu => requested.min(30),
            _ => requested,
        }
    }

    pub(super) fn software(self) -> bool {
        matches!(self, Self::DesktopCpu | Self::GdiCpu)
    }

    pub(super) fn video(
        self,
        cmd: &mut Command,
        monitor: &Monitor,
        cfg: &Config,
        source: Source,
    ) -> String {
        let fps = self.fps(cfg.fps);
        let [left, top, right, bottom] = monitor.rect;
        let (width, height) = (right - left, bottom - top);
        let (w, h) = source.size;
        // A monitor always uses Desktop Duplication or emergency GDI.
        // WGC is only for an explicitly selected HWND, never for a monitor.
        let gdi = cfg.bitblt_window() || (!cfg.window_mode && (source.gdi || self == Self::GdiCpu));
        let resized = if cfg.bitblt_window() {
            cfg.window.as_ref().and_then(|target| target.client_size()) != Some((w, h))
        } else {
            !cfg.window_mode && (width, height) != (w, h)
        };
        let shader = source.conversion == Conversion::Shader;
        self.init_devices(cmd, monitor, shader, gdi);
        let source = if gdi {
            cmd.args([
                "-f",
                "gdigrab",
                "-show_region",
                "0",
                "-framerate",
                &fps.to_string(),
            ]);
            if cfg.window_mode {
                // A zero HWND means the entire desktop to GDI. Never accept it.
                let hwnd = cfg.window.as_ref().expect("checked window").hwnd;
                assert_ne!(hwnd, 0);
                cmd.args(["-i", &format!("hwnd={hwnd}")]);
            } else {
                cmd.args([
                    "-offset_x",
                    &left.to_string(),
                    "-offset_y",
                    &top.to_string(),
                    "-video_size",
                    &format!("{width}x{height}"),
                    "-i",
                    "desktop",
                ]);
            }
            "[1:v]".to_owned()
        } else {
            if cfg.window_mode {
                let hwnd = cfg.window.as_ref().expect("checked window").hwnd;
                format!("gfxcapture=hwnd={hwnd}:max_framerate={fps}:width={w}:height={h}:resize_mode=scale_aspect:capture_cursor=1:display_border=0:output_fmt=bgra")
            } else {
                format!(
                    "ddagrab=output_idx={}:framerate={fps}:draw_mouse=1:output_fmt=bgra",
                    monitor.output
                )
            }
        };
        if gdi || resized {
            // Keep the original frame size and aspect ratio when an exclusive
            // game changes the desktop resolution between two FFmpeg workers.
            let input = if gdi {
                source
            } else {
                format!("{source},hwdownload,format=bgra,")
            };
            let fit = if resized {
                format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,")
            } else {
                String::new()
            };
            let output = if self.software() {
                Self::CPU_SCALE
            } else {
                "format=nv12"
            };
            return format!("{input}{fit}{output}[v]");
        }
        self.native_graph(cmd, &source, shader)
    }

    const CPU_SCALE: &str = "scale=w='min(iw,1920)':h='min(ih,1080)':force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,format=yuv420p";

    pub(super) fn init_devices(
        self,
        cmd: &mut Command,
        monitor: &Monitor,
        shader: bool,
        gdi: bool,
    ) {
        if self == Self::NvidiaNv12 {
            cmd.args(["-init_hw_device", "cuda=enc:0"]);
        }
        if !gdi {
            let flags = if shader { ",SHADER=1" } else { "" };
            cmd.arg("-init_hw_device")
                .arg(format!("d3d11va=cap:{}{flags}", monitor.adapter))
                .args(["-filter_hw_device", "cap"]);
        }
    }

    // Shared with the synthetic video tests. The native NVIDIA graph passes
    // D3D11 textures to NVENC. Only the cross-adapter graph downloads NV12.
    pub(super) fn native_graph(self, cmd: &mut Command, source: &str, shader: bool) -> String {
        self.direct_filter_threads(cmd, shader);
        let filter = match self {
            Self::Amd if shader => "xiv_nv12",
            Self::Nvidia if shader => "xiv_nv12=mode=nvenc",
            Self::NvidiaNv12 if shader => "xiv_nv12=mode=hybrid",
            Self::Amd => "vpp_amf=format=nv12",
            Self::Nvidia => return format!("{source}[v]"),
            Self::Intel | Self::NvidiaNv12 => {
                "hwdownload,format=bgra,pad=ceil(iw/2)*2:ceil(ih/2)*2,format=nv12"
            }
            Self::DesktopCpu | Self::GdiCpu => {
                return format!("{source},hwdownload,format=bgra,{}[v]", Self::CPU_SCALE)
            }
        };
        format!("{source},{filter}[v]")
    }

    pub(super) fn encoder(self, cmd: &mut Command, cfg: &Config) {
        self.video_encoder(cmd, cfg, true);
        cmd.args(["-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2"]);
    }

    pub(super) fn video_encoder(self, cmd: &mut Command, cfg: &Config, short_queue: bool) {
        let fps = self.fps(cfg.fps);
        cmd.arg("-r")
            .arg(fps.to_string())
            .args(["-fps_mode", "cfr", "-c:v"]);
        match self {
            Self::Amd => cmd.args([
                "h264_amf",
                "-forced_idr",
                "1",
                "-async_depth",
                "4",
                "-usage",
                "transcoding",
                "-quality",
                "speed",
                "-rc",
                "cbr",
            ]),
            Self::Nvidia | Self::NvidiaNv12 => cmd.args([
                "h264_nvenc",
                "-preset",
                "p2",
                "-tune",
                "ll",
                "-rc",
                "cbr",
                "-rc-lookahead",
                "0",
                // Every forced segment boundary must decode independently.
                "-forced-idr",
                "1",
            ]),
            Self::Intel => cmd.args([
                "h264_qsv",
                "-preset",
                "veryfast",
                "-async_depth",
                "2",
                "-forced_idr",
                "1",
            ]),
            Self::DesktopCpu | Self::GdiCpu => cmd.args([
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-threads:v",
                "4",
                "-pix_fmt",
                "yuv420p",
            ]),
        };
        // The benchmark also exercises the original default queue.
        if short_queue && matches!(self, Self::Nvidia | Self::NvidiaNv12) {
            cmd.args(["-delay:v", "2"]);
        }
        cmd.arg("-b:v")
            .arg(format!("{}M", cfg.mbps))
            .arg("-maxrate")
            .arg(format!("{}M", cfg.mbps))
            .arg("-bufsize")
            .arg(format!("{}M", cfg.mbps * 2))
            .arg("-g")
            .arg(fps.to_string())
            .args([
                "-bf",
                "0",
                "-force_key_frames",
                // Match segment_args: a short first chunk, then one IDR per second.
                "expr:gte(t,n_forced-0.75)",
            ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_preference_keeps_the_gpu_path_and_cpu_fallback_is_bounded() {
        for (vendor, expected) in [
            (0x1002, Backend::Amd),
            (0x10de, Backend::Nvidia),
            (0x8086, Backend::Intel),
        ] {
            let backend = Backend::for_vendor(vendor);
            assert_eq!(backend, expected);
            assert_eq!(backend.fps(60), 60);
            let fallback = if backend == Backend::Nvidia {
                Backend::NvidiaNv12
            } else {
                Backend::DesktopCpu
            };
            assert_eq!(backend.fallback(), Some(fallback));
        }
        assert_eq!(Backend::for_vendor(0), Backend::DesktopCpu);
        assert_eq!(Backend::DesktopCpu.fps(60), 30);
        assert_eq!(Backend::DesktopCpu.fallback(), Some(Backend::GdiCpu));
        assert_eq!(Backend::GdiCpu.fallback(), None);
    }

    #[test]
    fn amd_shader_only_runs_on_the_original_desktop_size_and_adapter() {
        let mut cfg = Config::default();
        let mut m = Monitor {
            adapter: 2,
            output: 1,
            rect: [-1366, 0, 0, 768],
            vendor_id: 0x1002,
            label: String::new(),
        };
        let mut src = Source::new(&m, &cfg);
        for backend in [
            Backend::Intel,
            Backend::Nvidia,
            Backend::DesktopCpu,
            Backend::GdiCpu,
        ] {
            src.select_conversion(backend, &m, &cfg);
            assert_eq!(src.conversion, Conversion::Auto);
        }
        src.select_conversion(Backend::Amd, &m, &cfg);
        assert_eq!(src.conversion, Conversion::Shader);
        let mut cmd = Command::new("xiv-gpu-v2");
        let graph = Backend::Amd.video(&mut cmd, &m, &cfg, src);
        assert!(graph.starts_with("ddagrab=output_idx=1:"));
        assert!(graph.contains("draw_mouse=1"));
        assert!(graph.ends_with(",xiv_nv12[v]"));
        assert!(!graph.contains("hwdownload"));
        assert!(cmd.get_args().any(|arg| arg == "d3d11va=cap:2,SHADER=1"));

        cfg.window_mode = true;
        src.select_conversion(Backend::Amd, &m, &cfg);
        assert_eq!(src.conversion, Conversion::Auto);
        cfg.window_mode = false;
        src.gdi = true;
        src.select_conversion(Backend::Amd, &m, &cfg);
        assert_eq!(src.conversion, Conversion::Auto);
        src.gdi = false;
        m.rect[0] = -1280;
        src.select_conversion(Backend::Amd, &m, &cfg);
        assert_eq!(src.conversion, Conversion::Auto);
        m.rect[0] = -1366;
        src.select_conversion(Backend::Amd, &m, &cfg);
        assert_eq!(src.conversion, Conversion::Shader);
        m.vendor_id = 0x10de;
        src.select_conversion(Backend::Amd, &m, &cfg);
        assert_eq!(src.conversion, Conversion::Auto);
        m.vendor_id = 0x1002;
        src.conversion = Conversion::Stock;
        src.select_conversion(Backend::Amd, &m, &cfg);
        assert_eq!(src.conversion, Conversion::Stock);
        let mut cmd = Command::new("ffmpeg");
        let legacy = Backend::Amd.video(&mut cmd, &m, &cfg, src);
        assert!(legacy.ends_with(",vpp_amf=format=nv12[v]"));
        assert!(!cmd
            .get_args()
            .any(|arg| arg.to_string_lossy().contains("SHADER=")));
    }

    #[test]
    fn default_screen_capture_avoids_wgc_even_on_resize_or_fallback() {
        let cfg = Config::default();
        let m = Monitor {
            adapter: 0,
            output: 1,
            rect: [-1920, 0, 0, 1080],
            vendor_id: 0x10de,
            label: String::new(),
        };
        for backend in [
            Backend::Amd,
            Backend::Nvidia,
            Backend::NvidiaNv12,
            Backend::Intel,
            Backend::DesktopCpu,
            Backend::GdiCpu,
        ] {
            for gdi in [false, true] {
                for size in [(1920, 1080), (1280, 1024)] {
                    let mut cmd = Command::new("ffmpeg");
                    let graph = backend.video(
                        &mut cmd,
                        &m,
                        &cfg,
                        Source {
                            size,
                            gdi,
                            conversion: Conversion::Auto,
                        },
                    );
                    assert!(!graph.contains("gfxcapture"));
                    let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
                    let direct = matches!(backend, Backend::Amd | Backend::Nvidia)
                        && !gdi
                        && size == (1920, 1080);
                    for flag in ["-filter_threads", "-filter_complex_threads"] {
                        assert_eq!(args.windows(2).any(|p| p == [flag, "1"]), direct);
                    }
                    if gdi || backend == Backend::GdiCpu {
                        assert!(args.contains(&"gdigrab"));
                        assert!(args.windows(2).any(|p| p == ["-show_region", "0"]));
                        assert!(args.windows(2).any(|p| p == ["-offset_x", "-1920"]));
                    } else {
                        assert!(graph.starts_with("ddagrab=output_idx=1:"));
                    }
                    if size.0 == 1280 {
                        assert!(graph.contains("pad=1280:1024"));
                    }
                }
            }
        }
    }

    #[test]
    fn nvenc_native_and_hybrid_use_correct_adapter_and_keep_idr_settings() {
        for (vendor, mode) in [(0x10de, "nvenc"), (0x8086, "hybrid"), (0x1002, "hybrid")] {
            let mut monitor = Monitor {
                adapter: 2,
                output: 1,
                rect: [-1366, 0, 0, 768],
                vendor_id: vendor,
                label: String::new(),
            };
            let mut cfg = Config {
                encoder: Encoder::Nvidia,
                fps: 60,
                ..Default::default()
            };
            let backend = Backend::select(cfg.encoder, vendor);
            let mut src = Source::new(&monitor, &cfg);
            src.select_conversion(backend, &monitor, &cfg);
            assert_eq!(src.conversion, Conversion::Shader);
            let mut cmd = Command::new("xiv-gpu-v2");
            let graph = backend.video(&mut cmd, &monitor, &cfg, src);
            backend.encoder(&mut cmd, &cfg);
            assert!(graph.starts_with("ddagrab=output_idx=1:"));
            assert!(graph.ends_with(&format!(",xiv_nv12=mode={mode}[v]")));
            assert!(!graph.contains("hwdownload") && !graph.contains("scale="));
            let args: Vec<_> = cmd.get_args().map(|x| x.to_str().unwrap()).collect();
            for pair in [
                ["-init_hw_device", "d3d11va=cap:2,SHADER=1"],
                ["-filter_hw_device", "cap"],
                ["-filter_complex_threads", "1"],
                ["-filter_threads", "1"],
                ["-c:v", "h264_nvenc"],
                ["-preset", "p2"],
                ["-delay:v", "2"],
                ["-rc-lookahead", "0"],
                ["-forced-idr", "1"],
                ["-g", "60"],
                ["-bf", "0"],
                ["-r", "60"],
            ] {
                assert!(args.windows(2).any(|p| p == pair), "{pair:?}");
            }
            assert_eq!(args.contains(&"cuda=enc:0"), mode == "hybrid");
            cfg.window_mode = true;
            src.select_conversion(backend, &monitor, &cfg);
            assert_eq!(src.conversion, Conversion::Auto);
            cfg.window_mode = false;
            src.gdi = true;
            src.select_conversion(backend, &monitor, &cfg);
            assert_eq!(src.conversion, Conversion::Auto);
            src.gdi = false;
            monitor.rect[0] = -1280;
            src.select_conversion(backend, &monitor, &cfg);
            let resized = backend.video(&mut Command::new("ffmpeg"), &monitor, &cfg, src);
            assert!(resized.contains("pad=1366:768") && !resized.contains("xiv_nv12"));
            assert_eq!(src.conversion, Conversion::Auto);
            monitor.rect[0] = -1366;
            src.select_conversion(backend, &monitor, &cfg);
            assert_eq!(src.conversion, Conversion::Shader);
            src.conversion = Conversion::Stock;
            src.select_conversion(backend, &monitor, &cfg);
            assert_eq!(src.conversion, Conversion::Stock);
            let mut stock = Command::new("ffmpeg");
            let graph = backend.video(&mut stock, &monitor, &cfg, src);
            assert!(!graph.contains("xiv_nv12"));
            assert_eq!(graph.contains("hwdownload,format=bgra"), mode == "hybrid");
            assert!(!stock
                .get_args()
                .any(|a| a.to_string_lossy().contains("SHADER=")));
        }
    }

    #[test]
    fn nvenc_compatibility_and_unknown_adapters_avoid_the_shader() {
        for vendor in [0x10de, 0, 0x1414] {
            let m = Monitor {
                adapter: 0,
                output: 0,
                rect: [0, 0, 1920, 1080],
                vendor_id: vendor,
                label: String::new(),
            };
            let cfg = Config::default();
            let mut src = Source::new(&m, &cfg);
            src.select_conversion(Backend::NvidiaNv12, &m, &cfg);
            assert_eq!(src.conversion, Conversion::Auto);
        }
        for backend in [
            Backend::Intel,
            Backend::Amd,
            Backend::DesktopCpu,
            Backend::GdiCpu,
        ] {
            let mut cmd = Command::new("ffmpeg");
            backend.encoder(&mut cmd, &Config::default());
            assert!(!cmd.get_args().any(|a| a == "-delay:v"));
        }
    }

    #[test]
    fn nvenc_can_use_a_separate_device_while_capturing_the_selected_screen() {
        assert_eq!(
            Backend::select(Encoder::Nvidia, 0x8086),
            Backend::NvidiaNv12
        );
        assert_eq!(Backend::select(Encoder::Nvidia, 0x10de), Backend::Nvidia);
        assert_eq!(Backend::select(Encoder::Auto, 0x10de), Backend::Nvidia);
        assert_eq!(Backend::select(Encoder::Cpu, 0x10de), Backend::DesktopCpu);
        let monitor = Monitor {
            adapter: 2,
            output: 1,
            label: String::new(),
            rect: [0, 0, 1366, 768],
            vendor_id: 0x8086,
        };
        let cfg = Config::default();
        let mut direct = Command::new("ffmpeg");
        let source = Source::new(&monitor, &cfg);
        let graph = Backend::Nvidia.video(&mut direct, &monitor, &cfg, source);
        assert!(graph.starts_with("ddagrab=output_idx=1:"));
        assert!(!graph.contains("hwdownload"));
        assert!(!direct.get_args().any(|arg| arg == "cuda=enc:0"));

        let compatible = Backend::Nvidia.fallback().unwrap();
        let mut cmd = Command::new("ffmpeg");
        let graph = compatible.video(&mut cmd, &monitor, &cfg, source);
        compatible.encoder(&mut cmd, &cfg);
        assert!(graph.contains("ddagrab=output_idx=1:"));
        assert!(graph.contains("hwdownload,format=bgra"));
        assert!(graph.ends_with("format=nv12[v]"));
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        for expected in [
            ["-init_hw_device", "cuda=enc:0"],
            ["-init_hw_device", "d3d11va=cap:2"],
            ["-filter_hw_device", "cap"],
            ["-c:v", "h264_nvenc"],
            ["-forced-idr", "1"],
        ] {
            assert!(args.windows(2).any(|pair| pair == expected));
        }
        assert_eq!(compatible.fps(60), 60);
        assert_eq!(compatible.fallback(), Some(Backend::DesktopCpu));
    }
}
