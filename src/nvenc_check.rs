//! Optional local A/B test. The input is generated before entering the real GPU graph.
use super::capture_backend::Backend;
use crate::{
    config::{self, Config, Encoder},
    monitors::{self, Monitor},
};
use anyhow::{Context, Result};
use std::{
    fs,
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const FRAMES: usize = 360;
const WARMUP: usize = 60;
const INPUT: &str = "testsrc2=s=1920x1080:r=60,format=bgra,setparams=range=full:colorspace=gbr:color_primaries=bt709:color_trc=iec61966-2-1,hwupload,loop=loop=-1:size=4:start=0,setpts=N";

#[derive(Clone, Copy, Debug)]
struct Times {
    elapsed: f64,
    cpu: f64,
}

fn parse(log: &str, frames: usize) -> Result<Times> {
    let count = log.lines().rev().find_map(|line| {
        line.strip_prefix("frame=")?
            .split_whitespace()
            .next()?
            .parse::<usize>()
            .ok()
    });
    anyhow::ensure!(
        count == Some(frames),
        "Кодировщик не выдал все {frames} кадров."
    );
    let stats = log
        .lines()
        .find(|line| line.starts_with("bench: utime="))
        .context("FFmpeg не вернул время обработки.")?;
    let time = |key: &str| {
        stats
            .split_whitespace()
            .find_map(|v| v.strip_prefix(key)?.strip_suffix('s')?.parse::<f64>().ok())
            .filter(|t| t.is_finite() && *t >= 0.)
            .context("Не удалось прочитать время обработки.")
    };
    let elapsed = time("rtime=")?;
    anyhow::ensure!(elapsed > 0., "Недостаточная точность таймера.");
    Ok(Times {
        elapsed,
        cpu: time("utime=")? + time("stime=")?,
    })
}

fn sample(m: &Monitor, backend: Backend, fast: bool, frames: usize) -> Result<Times> {
    let mut cmd = if fast {
        config::gpu_capture_command()
            .context("Нет модуля xiv-gpu-v2.exe. Переустанови полную сборку.")?
    } else {
        config::command("ffmpeg.exe")
    };
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-benchmark",
        "-v",
        "info",
    ]);
    backend.init_devices(&mut cmd, m, fast, false);
    let graph = backend.native_graph(&mut cmd, INPUT, fast);
    cmd.args([
        "-filter_complex",
        &graph,
        "-map",
        "[v]",
        "-frames:v",
        &frames.to_string(),
    ]);
    let cfg = Config {
        fps: 60,
        mbps: 24,
        ..Default::default()
    };
    backend.video_encoder(&mut cmd, &cfg, fast);
    if frames == WARMUP {
        // Decode the actual transport stream before timing. A black or
        // truncated recording should never produce a flattering speed result.
        cmd.args(["-f", "mpegts", "pipe:1"]);
        let (video, log) = run_ffmpeg(cmd, None)?;
        let mut decoder = config::command("ffmpeg.exe");
        decoder.args([
            "-v",
            "error",
            "-xerror",
            "-nostdin",
            "-f",
            "mpegts",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-vf",
            "scale=24:12:flags=area,format=rgb24",
            "-threads:v",
            "1",
            "-c:v",
            "rawvideo",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let (rgb, _) = run_ffmpeg(decoder, Some(video))?;
        validate_video(&rgb)?;
        parse(&log, frames)
    } else {
        cmd.args(["-f", "null", "-"]);
        let (_, log) = run_ffmpeg(cmd, None)?;
        parse(&log, frames)
    }
}

fn validate_video(rgb: &[u8]) -> Result<()> {
    const STRIDE: usize = 24 * 12 * 3;
    anyhow::ensure!(rgb.len() == WARMUP * STRIDE, "Неполное тестовое видео.");
    // testsrc2 has red, green and blue bars on every frame. Avoid a
    // pixel-perfect threshold across hardware H.264 implementations.
    for frame in rgb.as_chunks::<STRIDE>().0 {
        let mut primaries = [false; 3];
        for p in frame.as_chunks::<3>().0 {
            for c in 0..3 {
                primaries[c] |= p[c] > 160 && p[(c + 1) % 3] < 95 && p[(c + 2) % 3] < 95;
            }
        }
        anyhow::ensure!(
            primaries == [true; 3],
            "Пустой кадр или искажённые цвета в тестовом видео."
        );
    }
    Ok(())
}

fn read_pipe(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).map(|_| bytes)
    })
}

fn run_ffmpeg(mut cmd: Command, input: Option<Vec<u8>>) -> Result<(Vec<u8>, String)> {
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Consume both pipes concurrently. A full buffer can stall either process.
    let output = read_pipe(child.stdout.take().context("Нет видеопотока FFmpeg.")?);
    let errors = read_pipe(child.stderr.take().context("Нет журнала FFmpeg.")?);
    let writer = input
        .zip(child.stdin.take())
        .map(|(data, mut pipe)| thread::spawn(move || pipe.write_all(&data)));
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(result)) => break result,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                other?;
                anyhow::bail!("Кодировщик не завершил тест за 30 секунд.");
            }
        }
    };
    let bytes = errors
        .join()
        .map_err(|_| anyhow::anyhow!("Не удалось прочитать журнал."))??;
    let log = String::from_utf8_lossy(&bytes);
    let video = output
        .join()
        .map_err(|_| anyhow::anyhow!("Не удалось прочитать видео."))??;
    let written = writer.map(|w| w.join());
    if !status.success() {
        let cause = log
            .lines()
            .find(|line| {
                line.contains("Cannot load")
                    || line.contains("failed")
                    || line.contains("Error")
                    || line.contains("required nvenc API")
            })
            .unwrap_or("Проверь драйвер и поддержку аппаратного H.264.");
        anyhow::bail!("FFmpeg завершил работу с ошибкой. {cause}");
    }
    if let Some(result) = written {
        result.map_err(|_| anyhow::anyhow!("Не удалось передать тестовое видео."))??;
    }
    Ok((video, log.into_owned()))
}

fn metric(name: &str, mut before: [f64; 4], mut after: [f64; 4]) -> String {
    let median = |times: &mut [f64; 4]| {
        times.sort_by(f64::total_cmp);
        1000. * (times[1] + times[2]) / (2. * FRAMES as f64)
    };
    let a = median(&mut before);
    let b = median(&mut after);
    if a == 0. || b == 0. {
        return format!("{name} — недостаточная точность таймера");
    }
    format!(
        "{name} — {a:.3} → {b:.3} мс на кадр ({:+.1}%)",
        (b / a - 1.) * 100.
    )
}

fn compare(m: &Monitor, backend: Backend) -> Result<String> {
    let measure = |fast, n| {
        sample(m, backend, fast, n).context(if fast {
            "Новый режим недоступен"
        } else {
            "Прежний режим недоступен"
        })
    };
    // Equal warm-up, then alternate the order to limit first-run and clock bias.
    for fast in [false, true] {
        measure(fast, WARMUP)?;
    }
    let mut runs = [[Times {
        elapsed: 0.,
        cpu: 0.,
    }; 4]; 2];
    for (i, first) in [false, true, false, true].into_iter().enumerate() {
        for fast in [first, !first] {
            runs[usize::from(fast)][i] = measure(fast, FRAMES)?;
        }
    }
    let [old, new] = runs;
    let elapsed = metric(
        "Время обработки",
        old.map(|t| t.elapsed),
        new.map(|t| t.elapsed),
    );
    let cpu = metric("Время процессора", old.map(|t| t.cpu), new.map(|t| t.cpu));
    Ok(format!(
        "xivReplay {} · {} · адаптер экрана {}\n\
        Тестовое видео 1920 × 1080, 60 кадров/с, H.264, 24 Мбит/с.\n\
        Оба тестовых ролика декодированы. Проверено по {WARMUP} кадров.\n\
        Медиана четырёх прогонов по {FRAMES} кадров без ограничения скорости.\n\n\
        Прежний режим → новый режим\n{elapsed}\n{cpu}\n\n\
        Меньше — лучше. Тест измеряет подготовку кадров и кодирование.\n\
        Частота кадров в игре и скорость записи на диск здесь не измеряются.\n",
        env!("CARGO_PKG_VERSION"),
        backend.label(),
        m.adapter
    ))
}

pub(crate) fn run() -> Result<()> {
    let dir = config::data_dir();
    fs::create_dir_all(&dir)?;
    let path = dir.join("nvenc-test.txt");
    let result = (|| {
        anyhow::ensure!(
            monitors::has_nvidia_adapter()?,
            "Windows не обнаружила видеокарту NVIDIA. Замер NVENC пропущен."
        );
        let displays = monitors::enumerate()?;
        let cfg = Config::load();
        let m = displays
            .iter()
            .find(|m| (m.adapter, m.output) == (cfg.adapter, cfg.output))
            .or_else(|| displays.first())
            .context("Монитор не найден.")?;
        anyhow::ensure!(
            matches!(m.vendor_id, 0x10de | 0x1002 | 0x8086),
            "Адаптер монитора не поддерживается."
        );
        compare(m, Backend::select(Encoder::Nvidia, m.vendor_id))
    })();
    match result {
        Ok(report) => fs::write(path, report)?,
        Err(e) => {
            fs::write(path, format!("Тест не выполнен. {e:#}\n"))?;
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_missing_or_black_frames_before_reporting_speed() {
        let mut rgb = [255, 0, 0, 0, 255, 0, 0, 0, 255].repeat(WARMUP * 24 * 12 / 3);
        assert!(validate_video(&rgb).is_ok());
        assert!(validate_video(&rgb[3..]).is_err());
        rgb[..24 * 12 * 3].fill(0);
        assert!(validate_video(&rgb).is_err());
        rgb[..24 * 12 * 3].fill(255);
        assert!(validate_video(&rgb).is_err());
    }

    #[test]
    fn bench_requires_all_frames_and_valid_measurements() {
        let log="frame=  360 fps=300\nbench: utime=0.120s stime=0.080s rtime=0.900s\nbench: maxrss=10KiB\n";
        let result = parse(log, 360).unwrap();
        assert_eq!((result.elapsed, result.cpu), (0.9, 0.2));
        assert!(parse(log, 361).is_err());
        assert!(parse(&log.replace("0.900", "NaN"), 360).is_err());
        assert!(parse(&log.replace("0.900", "0.0"), 360).is_err());
        assert!(metric("time", [1., 1., 0.9, 4.], [0.8; 4]).contains("-20.0%"));
        assert!(metric("time", [0.; 4], [0.8; 4]).contains("точность"));
    }

    #[test]
    #[ignore = "requires AMD, validates benchmark transport without NVIDIA or capture"]
    fn check_benchmark_transport_with_amf() -> Result<()> {
        let m = monitors::enumerate()?
            .into_iter()
            .find(|m| m.vendor_id == 0x1002)
            .context("AMD adapter required")?;
        let report = compare(&m, Backend::Amd)?;
        println!("{report}");
        assert!(report.contains("AMD AMF") && report.contains("мс на кадр"));
        Ok(())
    }
}
