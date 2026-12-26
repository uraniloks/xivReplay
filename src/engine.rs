use crate::{
    audio::{Audio, Levels},
    config::{self, Config},
};
use anyhow::{Context, Result};
#[path = "capture_backend.rs"]
mod capture_backend;
use capture_backend::{AmdConversion, Backend, Source};
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub enum Command {
    Start(Config),
    Buffer(Config),
    Duration(u32),
    Stop,
    Replay,
    Record(Config),
    Shutdown,
    PrepareUpdate(mpsc::SyncSender<bool>),
    #[cfg(test)]
    SimulateDisplayLoss,
    #[cfg(test)]
    SimulateEncoderFailure,
    #[cfg(test)]
    SimulateAudioTimeout,
}
#[derive(Clone, Default)]
pub struct Status {
    pub active: bool,
    pub connecting: bool,
    pub encoder_label: &'static str,
    pub software: bool,
    pub recovering: bool,
    pub paused: bool,
    pub buffering: bool,
    pub recording: bool,
    pub finishing: bool,
    pub saving_replay: bool,
    pub buffered: f64,
    pub recorded: f64,
    // UI only. Never count an open file as recoverable history.
    pub live_tail: f64,
    pub bytes: u64,
    pub audio_unavailable: (bool, bool),
}
pub enum Event {
    Info(String),
    Warning(String),
    Error(String),
    Saved(PathBuf),
}
pub struct Engine {
    pub commands: Sender<Command>,
    pub events: mpsc::Receiver<Event>,
    latest: Arc<Mutex<Status>>,
    thread: Option<thread::JoinHandle<()>>,
}
#[derive(Clone, Debug)]
struct Segment {
    path: PathBuf,
    start: f64,
    end: f64,
    bytes: u64,
}
fn parse_segment(root: &Path, line: &str) -> Option<Segment> {
    let (name, times) = line.split_once(',')?;
    let (start, end) = times.split_once(',')?;
    let name = name.trim_matches('"');
    let number = name.strip_prefix("part-")?.strip_suffix(".ts")?;
    if number.len() != 9 || !number.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let start: f64 = start.parse().ok()?;
    let end: f64 = end.trim_end().parse().ok()?;
    if !start.is_finite() || !end.is_finite() || end <= start {
        return None;
    }
    Some(Segment {
        path: root.join(name),
        start,
        end,
        bytes: 0,
    })
}
fn read_segments(root: &Path) -> Vec<Segment> {
    let text = fs::read_to_string(root.join("segments.csv")).unwrap_or_default();
    manifest_lines(&text)
        .filter_map(|line| parse_segment(root, line))
        .collect()
}
fn manifest_lines(text: &str) -> impl Iterator<Item = &str> {
    text.split_inclusive('\n')
        .take_while(|line| line.ends_with('\n'))
}
fn manifest_delta(manifest: &Path, offset: u64) -> std::io::Result<String> {
    let mut file = fs::File::open(manifest)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut text = String::new();
    file.take(64 * 1024).read_to_string(&mut text)?;
    Ok(text)
}
fn retained(segments: &VecDeque<Segment>, seconds: f64) -> Vec<Segment> {
    let cutoff = segments.back().map_or(0.0, |s| s.end - seconds);
    segments
        .iter()
        .filter(|s| s.end > cutoff + 0.000001)
        .cloned()
        .collect()
}
fn pin(segments: &[Segment], dir: &Path) -> Result<Vec<Segment>> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    // A snapshot must never write through an existing hard link from another job.
    fs::create_dir(dir)?;
    let pinned: Result<Vec<_>> = segments
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let path = dir.join(format!("clip-{i:09}.ts"));
            if fs::hard_link(&s.path, &path).is_err() {
                fs::copy(&s.path, &path)?;
            }
            Ok(Segment {
                path,
                start: s.start,
                end: s.end,
                bytes: s.bytes,
            })
        })
        .collect();
    if pinned.is_err() {
        // The live buffer still owns the original fragments.
        let _ = fs::remove_dir_all(dir);
    }
    pinned
}
fn clip_name(label: &str) -> String {
    let mut time = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut time) };
    format!(
        "{label}-{:04}-{:02}-{:02}_{:02}-{:02}-{:02}-{:03}.mp4",
        time.wYear,
        time.wMonth,
        time.wDay,
        time.wHour,
        time.wMinute,
        time.wSecond,
        time.wMilliseconds
    )
}

fn replay_tracks(cfg: &Config) -> &'static [&'static str] {
    match (Audio::separate_replay(cfg), cfg.replay_two_tracks) {
        (false, false) => &["0:a:0?"],
        (true, false) => &["0:a:1"],
        (false, true) => &["0:a:0", "0:a:1"],
        (true, true) => &["0:a:1", "0:a:2"],
    }
}

fn map_mixes(cmd: &mut std::process::Command, pairs: usize) {
    if pairs == 1 {
        cmd.args(["-map", "[v]", "-map", "0:a:0"]);
        return;
    }
    let mut filters = format!("[0:a]asplit={pairs}");
    for i in 0..pairs {
        filters.push_str(&format!("[a{i}]"));
    }
    for i in 0..pairs {
        filters.push_str(&format!(
            ";[a{i}]pan=stereo|FL=c{}|FR=c{}[mix{i}]",
            2 * i,
            2 * i + 1
        ));
    }
    cmd.args(["-filter_complex", &filters, "-map", "[v]"]);
    for i in 0..pairs {
        cmd.args(["-map", &format!("[mix{i}]")]);
    }
}

// The concat demuxer only accepts per-file options in unrestricted
// mode. Keep the protocol local and generate every filename ourselves.
fn concat_list(segments: &[Segment], fast: bool) -> Result<String> {
    use std::fmt::Write as _;
    let mut lines = String::new();
    for (i, s) in segments.iter().enumerate() {
        let name = format!("clip-{i:09}.ts");
        anyhow::ensure!(
            s.path.file_name() == Some(name.as_ref())
                && s.path.parent() == segments[0].path.parent(),
            "Некорректный фрагмент"
        );
        writeln!(lines, "file '{name}'")?;
        // Probe both ends normally: FFmpeg uses them to infer frame rate
        // and the duration of the last packet. The encoder starts each TS
        // with a keyframe and repeats the same stream descriptors.
        if fast && i > 0 && i + 1 < segments.len() {
            lines.push_str("option probesize 262144\noption analyzeduration 100000\noption skip_estimate_duration_from_pts 1\n");
        }
        writeln!(lines, "duration {:.9}", s.end - s.start)?;
    }
    Ok(lines)
}

fn export(segments: &[Segment], folder: &Path, label: &str, audio_map: &[&str]) -> Result<PathBuf> {
    anyhow::ensure!(
        !segments.is_empty(),
        "Буфер ещё пуст. Подожди несколько секунд."
    );
    fs::create_dir_all(folder).context("Не удалось создать папку клипов")?;
    let job = segments[0].path.parent().unwrap();
    let fast = label == "Replay" && segments.len() > 2;
    let mut output = folder.join(clip_name(label));
    if output.try_exists()? || output.with_extension("partial.mp4").try_exists()? {
        output = folder.join(format!("{label}-{}.mp4", config::unique()));
    }
    let partial = folder.join(format!("{label}-{}.partial.mp4", config::unique()));
    let mux_clip = |quick: bool, path: &Path| -> Result<std::process::Output> {
        let manifest = job.join("concat.txt");
        fs::write(&manifest, concat_list(segments, quick)?)?;
        let mut mux = config::command("ffmpeg.exe");
        mux.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-n",
            "-f",
            "concat",
            "-protocol_whitelist",
            "file",
            "-safe",
            if quick { "0" } else { "1" },
            "-i",
        ])
        .arg(&manifest)
        .args(["-map", "0:v:0"]);
        for stream in audio_map {
            mux.args(["-map", stream]);
        }
        if audio_map.len() == 2 {
            mux.args([
                "-disposition:a:0",
                "default",
                "-disposition:a:1",
                "0",
                "-metadata:s:a:0",
                "handler_name=Mic ON",
                "-metadata:s:a:1",
                "handler_name=Mic OFF",
                "-metadata:s:a:0",
                "title=Mic ON",
                "-metadata:s:a:1",
                "title=Mic OFF",
            ]);
        }
        mux.args(["-c", "copy", "-avoid_negative_ts", "make_zero"]);
        if quick {
            // Reserve room for MP4 sample tables before writing media. Moving
            // the index afterwards would read and rewrite every byte on the HDD.
            let seconds = segments.iter().map(|s| s.end - s.start).sum::<f64>().ceil() as u64;
            let reserve = 65536 + seconds.min(3600) * 4096;
            mux.arg("-moov_size").arg(reserve.to_string());
        } else if segments.iter().map(|s| s.bytes).sum::<u64>() < 128 * 1024 * 1024 {
            mux.args(["-movflags", "+faststart"]);
        }
        Ok(mux.arg(path).output()?)
    };
    let mut result = mux_clip(fast, &partial)?;
    let mut partial = partial;
    if fast
        && !result.status.success()
        && !String::from_utf8_lossy(&result.stderr)
            .to_ascii_lowercase()
            .contains("no space left")
    {
        // Unusual TS headers or an underestimated index: retry with full
        // probing, never touching the original TS files or a completed MP4.
        let fallback = folder.join(format!("{label}-{}.partial.mp4", config::unique()));
        result = mux_clip(false, &fallback)?;
        if result.status.success() {
            let _ = fs::remove_file(&partial);
        }
        partial = fallback;
    }
    anyhow::ensure!(
        result.status.success(),
        "Ошибка сборки MP4. {}",
        String::from_utf8_lossy(&result.stderr)
    );
    fs::rename(&partial, &output).with_context(|| {
        format!(
            "Готовый файл не удалось переименовать. Он лежит в {}",
            partial.display()
        )
    })?;
    Ok(output)
}

struct PendingReplay {
    seconds: u32,
    reset_buffer: bool,
}

// Scanners and indexers may briefly lock a TS file on Windows. The logical
// buffer can advance independently, with cleanup retried on the next segment.
#[derive(Default)]
struct DeferredDeletes(VecDeque<PathBuf>);

impl DeferredDeletes {
    fn remove(&mut self, path: PathBuf) -> Result<()> {
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) if self.0.len() >= 32 => {
                Err(error).context("Не удаётся освободить место на диске для буфера")
            }
            Err(_) => {
                self.0.push_back(path);
                Ok(())
            }
        }
    }

    fn retry(&mut self) -> Result<()> {
        for _ in 0..self.0.len() {
            if let Some(path) = self.0.pop_front() {
                self.remove(path)?;
            }
        }
        Ok(())
    }
}
struct Recording {
    dir: PathBuf,
    segments: Vec<Segment>,
    finishing: bool,
}
fn shader_error(log: &str) -> bool {
    log.lines().any(|line| {
        line.contains("xiv_nv12")
            || line.contains("CreateSurfaceFromDX11Native() failed")
            || line.contains("Could not create the texture")
            || line.contains("Error opening encoder")
    })
}

fn desktop_access_lost(log: &str) -> bool {
    log.lines()
        .any(|line| line.contains("ddagrab") && line.to_ascii_lowercase().contains("887a0026"))
}

fn report_audio(tx: &Sender<Event>, audio: &Audio) {
    for (warning, message) in audio.notices.try_iter() {
        let path = config::data_dir().join("audio.log");
        let truncate = fs::metadata(&path).is_ok_and(|entry| entry.len() > 256 * 1024);
        if let Ok(mut log) = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!truncate)
            .truncate(truncate)
            .open(path)
        {
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let _ = writeln!(log, "{seconds} {message}");
        }
        let _ = tx.send(if warning {
            Event::Warning(message)
        } else {
            Event::Info(message)
        });
    }
}
// Short successful runs reset the startup backoff, but must not hide
// repeated failures of the same monitor source.
#[derive(Default, Clone, Copy)]
struct FaultHistory(Option<Instant>);

impl FaultHistory {
    fn record(&mut self, failure: Failure, lost: bool, now: Instant) -> bool {
        failure.change_video(lost) && self.repeated(now)
    }
    fn repeated(&mut self, now: Instant) -> bool {
        self.0
            .replace(now)
            .is_some_and(|then| now.duration_since(then) < Duration::from_secs(60))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Failure {
    AudioPipe,
    Video,
}
impl Failure {
    // The audio socket can close before try_wait observes a failed video
    // worker. Preserve the actual cause when the driver reported one.
    fn classify(self, lost: bool, conversion: AmdConversion, log: &str) -> Self {
        if lost || (conversion == AmdConversion::Shader && shader_error(log)) {
            Self::Video
        } else {
            self
        }
    }

    // An audio timeout alone does not imply the desktop API failed.
    fn change_video(self, access_lost: bool) -> bool {
        self == Self::Video || access_lost
    }
}

// GDI copies desktop pixels through the CPU. Reserve it for consecutive
// startup failures, never two interrupted but productive workers.
fn needs_gdi(repeated: bool, frame_seen: bool, attempts: u32) -> bool {
    repeated && !frame_seen && attempts >= 2
}

#[test]
fn repeated_interruptions_of_a_running_capture_do_not_force_gdi() {
    assert!(!needs_gdi(true, true, 0));
    assert!(!needs_gdi(true, true, 3));
    assert!(!needs_gdi(true, false, 1));
    assert!(needs_gdi(true, false, 2));
    assert!(!needs_gdi(false, false, 3));
}

#[test]
fn audio_timeouts_do_not_poison_display_recovery() {
    let mut faults = FaultHistory::default();
    let start = Instant::now();
    for offset in [
        0, 45, 259, 371, 424, 480, 693, 891, 1417, 1445, 1498, 1634, 1672,
    ] {
        assert!(!faults.record(
            Failure::AudioPipe,
            false,
            start + Duration::from_secs(offset)
        ));
    }
    assert!(faults.0.is_none());
    assert!(!faults.record(Failure::Video, false, start + Duration::from_secs(1680)));
    assert!(faults.record(Failure::AudioPipe, true, start + Duration::from_secs(1690)));
}

fn fault_detail(log: &str) -> String {
    log.lines()
        .rev()
        .filter(|s| {
            !s.is_empty()
                && !s.contains("Guessed Channel Layout")
                && !s.contains("B-frame")
                && !s.contains('\\')
                && !s.contains(":/")
        })
        .take(4)
        .map(|s| s.chars().take(180).collect::<String>())
        .collect::<Vec<_>>()
        .join(" | ")
}

// Check a tiny sample of a completed video segment off the capture thread.
// Only try the other API if it produces real pixels for the same live HWND.
fn has_picture(gray: &[u8]) -> bool {
    gray.iter().filter(|&&y| y > 20).take(12).count() >= 12
}

fn window_sample(mut cmd: std::process::Command) -> Option<bool> {
    cmd.args([
        "-an",
        "-sn",
        "-map",
        "0:v:0",
        "-frames:v",
        "1",
        "-vf",
        "scale=64:36:flags=area,format=gray",
        "-threads",
        "1",
        "-f",
        "rawvideo",
        "pipe:1",
    ]);
    let mut child = cmd
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .spawn()
        .ok()?;
    // One 2304-byte frame fits inside the Windows anonymous pipe.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(code)) if code.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut gray = [0; 64 * 36];
    child.stdout.take()?.read_exact(&mut gray).ok()?;
    Some(has_picture(&gray))
}

fn window_needs_fallback(path: &Path, target: &crate::window::Target) -> bool {
    let mut sample = config::command("ffmpeg.exe");
    sample
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-threads",
            "1",
            "-skip_frame",
            "nokey",
            "-f",
            "mpegts",
            "-i",
        ])
        .arg(path);
    if window_sample(sample) != Some(false) || target.ready().is_err() {
        return false;
    }
    // Loading a game or fading in from black must not force a permanent
    // switch based on one dark keyframe. Recheck inside the same segment.
    let mut later = config::command("ffmpeg.exe");
    later
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-threads",
            "1",
            "-f",
            "mpegts",
            "-i",
        ])
        .arg(path)
        .args(["-ss", "0.65"]);
    if window_sample(later) != Some(false) || target.ready().is_err() {
        return false;
    }
    let mut alternate = config::command("ffmpeg.exe");
    alternate.args([
        "-nostdin",
        "-loglevel",
        "error",
        "-f",
        "gdigrab",
        "-draw_mouse",
        "0",
        "-show_region",
        "0",
        "-i",
        &format!("hwnd={}", target.hwnd),
    ]);
    window_sample(alternate) == Some(true) && target.ready().is_ok()
}

#[test]
fn black_check_ignores_noise_and_accepts_real_content() {
    let mut pixels = [4; 64 * 36];
    pixels[0] = 255;
    assert!(!has_picture(&pixels));
    pixels[100..136].fill(72);
    assert!(has_picture(&pixels));
}

// Read FFmpeg's own counters. No wall-clock drift while a game is paused,
// and no progress file growing on disk during a long capture.
#[derive(Default)]
struct VideoProgress {
    frames: AtomicUsize,
    #[cfg(test)]
    duplicates: AtomicUsize,
}
impl VideoProgress {
    fn watch(child: &mut Child) -> Arc<Self> {
        use std::io::{BufRead, BufReader};
        let pipe = child.stdout.take().expect("piped encoder progress");
        let counters = Arc::new(Self::default());
        let target = counters.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(pipe);
            let mut line = String::new();
            while let Ok(1..) = reader.read_line(&mut line) {
                if let Some(value) = line
                    .strip_prefix("frame=")
                    .and_then(|v| v.trim().parse().ok())
                {
                    target.frames.store(value, Ordering::Relaxed);
                }
                #[cfg(test)]
                if let Some(value) = line
                    .strip_prefix("dup_frames=")
                    .and_then(|v| v.trim().parse().ok())
                {
                    target.duplicates.store(value, Ordering::Relaxed);
                }
                line.clear();
            }
        });
        counters
    }
    fn tail(&self, fps: u32, closed_until: f64, active: bool) -> f64 {
        if !active {
            return 0.;
        }
        (self.frames.load(Ordering::Relaxed) as f64 / fps as f64 - closed_until).clamp(0., 2.)
    }
}

struct Session {
    config: Config,
    monitor: crate::monitors::Monitor,
    backend: Backend,
    root: PathBuf,
    child: Child,
    progress: Arc<VideoProgress>,
    closed_until: f64,
    audio: Option<Audio>,
    closed: VecDeque<Segment>,
    deferred_deletes: DeferredDeletes,
    manifest_offset: u64,
    buffer_bytes: u64,
    recording: Option<Recording>,
    replay_pending: Option<PendingReplay>,
    replay_jobs: Arc<AtomicUsize>,
    source: Source,
    input_size: Option<(i32, i32)>,
    window_check: Option<mpsc::Receiver<bool>>,
    window_checks: u8,
    prior_roots: VecDeque<PathBuf>,
    timeline: f64,
    attempts: u32,
    faults: FaultHistory,
    resume_at: Option<Instant>,
    paused: bool,
    last_progress: Instant,
    frame_seen: bool,
    buffering: bool,
}
impl Session {
    fn start(config: Config, levels: Arc<Levels>) -> Result<Self> {
        let monitor = crate::monitors::enumerate()?
            .into_iter()
            .find(|m| m.adapter == config.adapter && m.output == config.output)
            .context("Выбранный монитор недоступен. Обнови список и выбери подключённый экран.")?;
        let backend = Backend::select(config.encoder, monitor.vendor_id);
        Self::start_with(config, levels, monitor, backend)
    }

    fn start_with(
        config: Config,
        levels: Arc<Levels>,
        monitor: crate::monitors::Monitor,
        backend: Backend,
    ) -> Result<Self> {
        let source = Source::new(&monitor, &config);
        Self::launch(config, levels, monitor, backend, source)
    }
    fn launch(
        mut config: Config,
        levels: Arc<Levels>,
        monitor: crate::monitors::Monitor,
        backend: Backend,
        mut source: Source,
    ) -> Result<Self> {
        if config.window_mode {
            config
                .window
                .as_ref()
                .context("Выбери окно приложения для захвата.")?
                .ready()?;
        }
        let input_size = if config.bitblt_window() {
            Some(
                config
                    .window
                    .as_ref()
                    .and_then(|w| w.client_size())
                    .context("Не удалось определить размер окна. Разверни его и попробуй снова.")?,
            )
        } else {
            None
        };
        config.mbps = config.bitrate(&monitor, backend.software());
        anyhow::ensure!(
            Path::new(&config.folder).is_absolute(),
            "Укажи полный путь к папке клипов"
        );
        anyhow::ensure!(
            (15..=120).contains(&config.fps)
                && (2..=100).contains(&config.mbps)
                && (10..=600).contains(&config.seconds),
            "Параметры записи вне допустимого диапазона"
        );
        fs::create_dir_all(&config.folder).context("Папка клипов недоступна")?;
        let root = config::data_dir().join("cache").join(config::unique());
        levels
            .mic_denoise
            .store(config.mic_denoise, Ordering::Relaxed);
        #[cfg(test)]
        let synthetic = levels.synthetic_video.load(Ordering::Relaxed);
        let audio = Audio::start(&config, levels)?;
        let pairs = Audio::pairs(&config);
        fs::create_dir_all(&root)?;
        source.select_conversion(backend, &monitor, &config);
        let spawn = |mut cmd: std::process::Command, source: Source| -> std::io::Result<Child> {
            let log = fs::File::create(root.join("ffmpeg.log"))?;
            cmd.current_dir(&root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(log);
            cmd.args(["-hide_banner", "-loglevel", "warning", "-y"])
                .args([
                    "-probesize",
                    "32",
                    "-analyzeduration",
                    "0",
                    "-f",
                    "f32le",
                    "-ar",
                    "48000",
                    "-ac",
                ])
                .arg((pairs * 2).to_string())
                .arg("-i")
                .arg(&audio.address);
            // A live desktop source and packet-driven audio must not share the
            // same filter graph. An audio read would also stall DXGI acquisition.
            #[cfg(not(test))]
            let video = backend.video(&mut cmd, &monitor, &config, source);
            #[cfg(test)]
            let video = if synthetic {
                // Keep the entire transport, muxing and recovery path real. Never
                // open an actual desktop capture input in the fault injection test.
                assert!(!source.gdi && backend != Backend::GdiCpu);
                assert!(!config.desktop_on && !config.mic_on);
                backend.direct_filter_threads(&mut cmd);
                let fps = backend.fps(config.fps);
                if backend == Backend::Amd {
                    let (flags, filter) = if source.amd == AmdConversion::Shader {
                        (",SHADER=1", "xiv_nv12")
                    } else {
                        ("", "vpp_amf=format=nv12")
                    };
                    cmd.arg("-init_hw_device")
                        .arg(format!("d3d11va=cap:{}{flags}", monitor.adapter))
                        .args(["-filter_hw_device", "cap"]);
                    format!("testsrc2=s=640x360:r={fps},realtime,format=bgra,setparams=range=full:colorspace=gbr:color_primaries=bt709:color_trc=iec61966-2-1,hwupload,{filter}[v]")
                } else {
                    format!("testsrc2=s=640x360:r={fps},realtime,format=nv12[v]")
                }
            } else {
                backend.video(&mut cmd, &monitor, &config, source)
            };
            cmd.arg("-filter_complex").arg(video);
            map_mixes(&mut cmd, pairs);
            cmd.args(["-stats_period", "0.1", "-progress", "pipe:1", "-nostats"]);
            backend.encoder(&mut cmd, &config);
            segment_args(&mut cmd);
            cmd.spawn()
        };
        // A missing, quarantined or incompatible optional worker must not
        // prevent recording. Reuse the same audio listener on spawn failure.
        let accelerated = if source.amd == AmdConversion::Shader {
            config::amd_capture_command().and_then(|cmd| spawn(cmd, source).ok())
        } else {
            None
        };
        let mut child = if let Some(child) = accelerated {
            child
        } else {
            if source.amd == AmdConversion::Shader {
                source.amd = AmdConversion::Stock;
            }
            match spawn(config::command("ffmpeg.exe"), source) {
                Ok(child) => child,
                Err(error) => {
                    let _ = fs::remove_dir_all(&root);
                    return Err(error).context(
                        "Не удалось запустить FFmpeg. Нужен tools/ffmpeg.exe рядом с программой",
                    );
                }
            }
        };
        Ok(Self {
            config,
            monitor,
            backend,
            root,
            progress: VideoProgress::watch(&mut child),
            closed_until: 0.,
            child,
            audio: Some(audio),
            closed: VecDeque::new(),
            deferred_deletes: DeferredDeletes::default(),
            manifest_offset: 0,
            buffer_bytes: 0,
            recording: None,
            replay_pending: None,
            replay_jobs: Default::default(),
            source,
            input_size,
            window_check: None,
            window_checks: 0,
            prior_roots: VecDeque::new(),
            timeline: 0.,
            attempts: 0,
            faults: FaultHistory::default(),
            resume_at: None,
            paused: false,
            last_progress: Instant::now(),
            frame_seen: false,
            buffering: true,
        })
    }
    // The logical session owns the timeline. Only its FFmpeg worker restarts.
    fn transfer_from(&mut self, old: &mut Session) {
        debug_assert!(old.audio.is_none());
        self.closed = std::mem::take(&mut old.closed);
        self.buffer_bytes = old.buffer_bytes;
        self.deferred_deletes = std::mem::take(&mut old.deferred_deletes);
        self.recording = old.recording.take();
        self.buffering = old.buffering;
        self.replay_pending = old.replay_pending.take();
        self.replay_jobs = old.replay_jobs.clone();
        self.timeline = self.closed.back().map_or(0., |s| s.end).max(
            self.recording
                .as_ref()
                .and_then(|r| r.segments.last())
                .map_or(0., |s| s.end),
        );
        self.prior_roots = std::mem::take(&mut old.prior_roots);
        if self
            .closed
            .back()
            .is_some_and(|s| s.path.starts_with(&old.root))
        {
            self.prior_roots.push_back(std::mem::take(&mut old.root));
        }
        self.attempts = old.attempts;
        self.faults = old.faults;
    }
    fn has_history(&self) -> bool {
        !self.closed.is_empty()
            || self
                .recording
                .as_ref()
                .is_some_and(|r| !r.segments.is_empty())
    }
    fn reconnect(&mut self, levels: Arc<Levels>) -> Result<()> {
        let monitor = crate::monitors::enumerate()?
            .into_iter()
            .find(|m| m.adapter == self.config.adapter && m.output == self.config.output)
            .context("Выбранный монитор пока недоступен")?;
        if !self.config.window_mode {
            anyhow::ensure!(
                self.monitor.label.split_whitespace().next()
                    == monitor.label.split_whitespace().next(),
                "Жду исходный монитор"
            );
        }
        let mut next = Self::launch(
            self.config.clone(),
            levels,
            monitor,
            self.backend,
            self.source,
        )?;
        next.transfer_from(self);
        *self = next;
        Ok(())
    }
    fn hidden(&self) -> bool {
        self.config
            .window
            .as_ref()
            .is_some_and(|t| t.alive() && t.hidden())
    }
    fn recover_video(&mut self, lost: bool, repeated: bool) -> bool {
        if self.config.window_mode && !self.config.bitblt_window() && (!self.frame_seen || repeated)
        {
            self.config.window_method = config::WindowMethod::BitBlt;
        } else if lost
            && !self.config.window_mode
            && !self.source.gdi
            && self.backend != Backend::GdiCpu
            && self.attempts < 3
        {
            // An exclusive fullscreen transition temporarily invalidates DXGI.
            // Reopen the same display with the same encoder after the mode settles.
            return true;
        } else if self.source.amd == AmdConversion::Shader && !lost {
            // Conversion failed. Keep AMF, FPS and the accumulated timeline.
            self.source.amd = AmdConversion::Stock;
        } else if !self.frame_seen && !self.has_history() {
            // Only switch encoders before the first segment. An existing
            // recording must retain its resolution and encoder parameters.
            if lost && !self.config.window_mode && self.backend != Backend::GdiCpu {
                self.backend = Backend::GdiCpu;
            } else if let Some(backend) = self
                .backend
                .fallback()
                .filter(|b| !self.config.window_mode || *b != Backend::GdiCpu)
            {
                self.backend = backend;
            } else {
                return false;
            }
        } else if !self.config.window_mode && self.backend != Backend::GdiCpu {
            // On any further video failure leave the emergency GDI path.
            if !self.source.gdi && needs_gdi(repeated, self.frame_seen, self.attempts) {
                self.source.gdi = true;
            } else if self.source.gdi {
                self.source.gdi = false;
            }
        }
        true
    }
    fn schedule(&mut self) {
        self.attempts = self.attempts.saturating_add(1);
        let delay = match self.attempts {
            1 => 220,
            2 => 500,
            3 => 1000,
            4 => 2000,
            5 => 4000,
            _ => 10000,
        };
        self.resume_at = Some(Instant::now() + Duration::from_millis(delay));
    }
    fn suspend(&mut self, tx: &Sender<Event>, jobs: &Arc<AtomicUsize>) -> Result<()> {
        self.stop_process();
        self.ingest(tx, jobs)?;
        self.flush_replay(tx, jobs);
        if self.recording.as_ref().is_some_and(|r| r.finishing) {
            self.finish_recording(tx, jobs);
        }
        Ok(())
    }
    fn log_fault(&self, reason: &str) {
        let path = config::data_dir().join("capture.log");
        let truncate = fs::metadata(&path).is_ok_and(|m| m.len() > 128 * 1024);
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(truncate)
            .append(!truncate)
            .open(path)
        {
            let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
            unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
            let _ = writeln!(
                file,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} v{} {:?} {} {:?} retry={} buffered={:.1}s {}",
                t.wYear,
                t.wMonth,
                t.wDay,
                t.wHour,
                t.wMinute,
                t.wSecond,
                env!("CARGO_PKG_VERSION"),
                self.backend,
                if self.config.bitblt_window() {
                    "window-bitblt"
                } else if self.config.window_mode {
                    "window-wgc"
                } else if self.source.gdi || self.backend == Backend::GdiCpu {
                    "monitor-gdi"
                } else {
                    "monitor"
                },
                self.source,
                self.attempts,
                self.status().buffered,
                reason
            );
        }
    }
    fn ingest(&mut self, tx: &Sender<Event>, jobs: &Arc<AtomicUsize>) -> Result<()> {
        let manifest = self.root.join("segments.csv");
        let Ok(metadata) = fs::metadata(&manifest) else {
            return Ok(());
        };
        if metadata.len() <= self.manifest_offset {
            return Ok(());
        }
        let Ok(text) = manifest_delta(&manifest, self.manifest_offset) else {
            return Ok(());
        };
        let mut lines = manifest_lines(&text).peekable();
        while let Some(line) = lines.next() {
            let Some(mut segment) = parse_segment(&self.root, line) else {
                self.manifest_offset += line.len() as u64;
                continue;
            };
            let metadata = match fs::metadata(&segment.path) {
                Ok(meta) => meta,
                // The newest entry can race the filesystem. Once FFmpeg has
                // published another segment, a missing predecessor must not
                // block the cursor and trigger a false capture timeout.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && lines.peek().is_some() => {
                    self.manifest_offset += line.len() as u64;
                    self.timeline -= segment.end - segment.start;
                    self.log_fault("Пропущен отсутствующий фрагмент буфера");
                    continue;
                }
                Err(_) => break,
            };
            segment.bytes = metadata.len();
            if segment.bytes == 0 {
                self.timeline -= segment.end - segment.start;
                self.manifest_offset += line.len() as u64;
                continue;
            }
            if self.config.window_mode
                && !self.config.bitblt_window()
                && self.window_checks < 2
                && self.window_check.is_none()
                && self.audio.is_some()
            {
                if let Some(target) = self.config.window.clone() {
                    let path = segment.path.clone();
                    let (probe_tx, probe_rx) = mpsc::channel();
                    self.window_check = Some(probe_rx);
                    self.window_checks += 1;
                    thread::spawn(move || {
                        let _ = probe_tx.send(window_needs_fallback(&path, &target));
                    });
                }
            }
            self.closed_until = segment.end;
            segment.start += self.timeline;
            segment.end += self.timeline;
            if !self.frame_seen && self.attempts > 0 {
                let _ = tx.send(Event::Info("Захват продолжен".into()));
            }
            self.attempts = 0;
            self.last_progress = Instant::now();
            if !self.frame_seen
                && self.buffering
                && self.recording.is_none()
                && self.replay_pending.is_none()
            {
                let _ = tx.send(Event::Info(
                    "Буфер работает. Уже можно сохранять откаты".into(),
                ));
            }
            self.frame_seen = true;
            if let Some(rec) = &mut self.recording {
                let dst = rec.dir.join(format!("clip-{:09}.ts", rec.segments.len()));
                if fs::hard_link(&segment.path, &dst).is_err() {
                    fs::copy(&segment.path, &dst)
                        .context("Не удалось сохранить фрагмент записи")?;
                }
                rec.segments.push(Segment {
                    path: dst,
                    start: segment.start,
                    end: segment.end,
                    bytes: segment.bytes,
                });
            }
            self.buffer_bytes += segment.bytes;
            self.closed.push_back(segment);
            self.manifest_offset += line.len() as u64;
            self.flush_replay(tx, jobs);
            if self.recording.as_ref().is_some_and(|r| r.finishing) {
                self.finish_recording(tx, jobs);
            }
            self.prune()?;
        }
        Ok(())
    }
    fn prune(&mut self) -> Result<()> {
        let keep = if self.buffering {
            self.config.seconds
        } else {
            0
        };
        let keep = self
            .replay_pending
            .as_ref()
            .map_or(keep, |r| r.seconds.max(keep));
        self.trim_buffer(keep)
    }

    fn trim_buffer(&mut self, seconds: u32) -> Result<()> {
        self.deferred_deletes.retry()?;
        let cutoff = self.closed.back().map_or(0.0, |s| s.end - seconds as f64);
        while self
            .closed
            .front()
            .is_some_and(|s| s.end <= cutoff + 0.000001)
        {
            let old = self.closed.pop_front().unwrap();
            self.buffer_bytes -= old.bytes;
            self.deferred_deletes.remove(old.path)?;
        }
        while self.prior_roots.front().is_some_and(|root| {
            self.closed
                .front()
                .is_none_or(|s| !s.path.starts_with(root))
        }) {
            let _ = fs::remove_dir_all(self.prior_roots.pop_front().unwrap());
        }
        Ok(())
    }

    fn toggle_buffer(&mut self) -> Result<()> {
        self.buffering = !self.buffering;
        if let Some(request) = &mut self.replay_pending {
            // The interval ending at the hotkey may still be open in FFmpeg.
            request.reset_buffer = true;
            Ok(())
        } else {
            self.trim_buffer(0)
        }
    }

    fn request_replay(&mut self) -> Result<()> {
        anyhow::ensure!(self.buffering, "Сначала включи буфер отката");
        anyhow::ensure!(self.replay_pending.is_none(), "Откат уже сохраняется");
        self.replay_pending = Some(PendingReplay {
            seconds: self.config.seconds,
            reset_buffer: false,
        });
        Ok(())
    }

    fn flush_replay(&mut self, tx: &Sender<Event>, jobs: &Arc<AtomicUsize>) {
        let Some(request) = self.replay_pending.take() else {
            return;
        };
        if let Err(error) = self.save_replay(request.seconds, tx, jobs) {
            let _ = tx.send(Event::Error(format!("{error:#}")));
        }
        if request.reset_buffer {
            if let Err(error) = self.trim_buffer(0) {
                let _ = tx.send(Event::Error(format!("{error:#}")));
            }
        }
    }

    fn save_replay(&self, seconds: u32, tx: &Sender<Event>, jobs: &Arc<AtomicUsize>) -> Result<()> {
        let chosen = retained(&self.closed, seconds as f64);
        anyhow::ensure!(
            !chosen.is_empty(),
            "Захват завершился до первого кадра. Откат не сохранён."
        );
        let dir = config::data_dir().join("jobs").join(config::unique());
        let segments = pin(&chosen, &dir)?;
        spawn_export(
            segments,
            PathBuf::from(&self.config.folder),
            "Replay",
            replay_tracks(&self.config),
            Some(ExportGuard::new(self.replay_jobs.clone())),
            tx.clone(),
            jobs.clone(),
        );
        Ok(())
    }
    fn toggle_record(&mut self, tx: &Sender<Event>) -> Result<()> {
        if let Some(rec) = &mut self.recording {
            if !rec.finishing {
                rec.finishing = true;
                let _ = tx.send(Event::Info(
                    "Завершаю запись на ближайшей границе фрагмента…".into(),
                ));
            }
        } else {
            let dir = config::data_dir()
                .join("jobs")
                .join(format!("record-{}", config::unique()));
            fs::create_dir_all(dir.parent().unwrap())?;
            fs::create_dir(&dir)?;
            self.recording = Some(Recording {
                dir,
                segments: Vec::new(),
                finishing: false,
            });
            let _ = tx.send(Event::Info("Идёт запись".into()));
        }
        Ok(())
    }
    fn finish_recording(&mut self, tx: &Sender<Event>, jobs: &Arc<AtomicUsize>) {
        if let Some(rec) = self.recording.take() {
            if rec.segments.is_empty() {
                let _ = fs::remove_dir(&rec.dir);
                let _ = tx.send(Event::Error(
                    "Запись слишком короткая: нет готовых кадров".into(),
                ));
            } else {
                spawn_export(
                    rec.segments,
                    PathBuf::from(&self.config.folder),
                    "Recording",
                    &["0:a:0?"],
                    None,
                    tx.clone(),
                    jobs.clone(),
                );
            }
        }
    }
    fn status(&self) -> Status {
        let buffer_visible =
            self.buffering && !self.replay_pending.as_ref().is_some_and(|r| r.reset_buffer);
        Status {
            active: self.audio.is_some(),
            connecting: self.audio.is_some()
                && !self.frame_seen
                && self.progress.frames.load(Ordering::Relaxed) == 0,
            live_tail: self.progress.tail(
                self.backend.fps(self.config.fps),
                self.closed_until,
                self.audio.is_some() && self.resume_at.is_none() && !self.paused,
            ),
            encoder_label: self.backend.label(),
            software: self.backend.software(),
            recovering: self.resume_at.is_some() || self.attempts > 0,
            paused: self.paused,
            buffering: self.buffering,
            recording: self.recording.is_some(),
            finishing: self.recording.as_ref().is_some_and(|r| r.finishing),
            saving_replay: self.replay_pending.is_some()
                || self.replay_jobs.load(Ordering::Acquire) > 0,
            buffered: self
                .closed
                .back()
                .zip(self.closed.front())
                .filter(|_| buffer_visible)
                .map_or(0.0, |(b, f)| b.end - f.start),
            recorded: self
                .recording
                .as_ref()
                .and_then(|r| r.segments.last().zip(r.segments.first()))
                .map_or(0.0, |(b, f)| b.end - f.start),
            bytes: if buffer_visible { self.buffer_bytes } else { 0 },
            audio_unavailable: self
                .audio
                .as_ref()
                .map_or((false, false), Audio::unavailable),
        }
    }
    fn finish(&mut self, tx: &Sender<Event>, jobs: &Arc<AtomicUsize>) {
        self.stop_process();
        if let Err(error) = self.ingest(tx, jobs) {
            let _ = tx.send(Event::Error(format!("{error:#}")));
        }
        // A bad or locked final fragment must not strand the earlier recording.
        self.flush_replay(tx, jobs);
        self.finish_recording(tx, jobs);
    }

    fn stop_process(&mut self) {
        if self.audio.is_none() {
            return;
        }
        if let Some(stdin) = &mut self.child.stdin {
            let _ = stdin.write_all(b"q\n");
        }
        let deadline = Instant::now()
            + if self.hidden() {
                Duration::from_millis(450)
            } else {
                Duration::from_secs(3)
            };
        loop {
            if self.child.try_wait().ok().flatten().is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.audio.take();
    }
    fn error_log(&self) -> String {
        let text = fs::read_to_string(self.root.join("ffmpeg.log")).unwrap_or_default();
        // FFmpeg can append more than 12 shutdown messages after access loss.
        if desktop_access_lost(&text)
            || (self.source.amd == AmdConversion::Shader && shader_error(&text))
        {
            return text;
        }
        text.lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop_process();
        // This directory is always generated under our own cache root.
        if !self.root.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.root);
        }
        for root in &self.prior_roots {
            let _ = fs::remove_dir_all(root);
        }
    }
}
fn segment_args(cmd: &mut std::process::Command) {
    // Append CSV entries so FFmpeg never needs to replace an open file on Windows.
    cmd.args([
        "-f",
        "segment",
        "-segment_time",
        "2",
        // Match forced keyframes at 0.5, 2.5, 4.5 ... without doubling the
        // number of files to remux for a long replay.
        "-segment_time_delta",
        "1.5",
        "-segment_format",
        "mpegts",
        "-reset_timestamps",
        "1",
        "-segment_list",
        "segments.csv",
        "-segment_list_type",
        "csv",
        "-segment_list_size",
        "0",
        "part-%09d.ts",
    ]);
}
struct ExportGuard(Arc<AtomicUsize>);

impl ExportGuard {
    fn new(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}
impl Drop for ExportGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn spawn_export(
    segments: Vec<Segment>,
    folder: PathBuf,
    label: &'static str,
    audio_map: &'static [&'static str],
    replay_guard: Option<ExportGuard>,
    tx: Sender<Event>,
    jobs: Arc<AtomicUsize>,
) {
    let dir = segments[0].path.parent().unwrap().to_path_buf();
    let recovery_path = dir.display().to_string();
    let guard = ExportGuard::new(jobs);
    let worker_tx = tx.clone();
    let worker = thread::Builder::new()
        .name("clip-export".into())
        .spawn(move || {
            let _guard = guard;
            let result = export(&segments, &folder, label, audio_map);
            drop(replay_guard);
            let event = match result {
                Ok(path) => {
                    let _ = worker_tx.send(Event::Saved(path));
                    let _ = fs::remove_dir_all(dir);
                    return;
                }
                Err(error) => Event::Error(format!(
                    "Не удалось сохранить клип. Исходные фрагменты лежат в {}. {error:#}",
                    dir.display()
                )),
            };
            let _ = worker_tx.send(event);
        });
    if let Err(error) = worker {
        let _ = tx.send(Event::Error(format!(
            "Не удалось запустить сохранение. Фрагменты лежат в {recovery_path}. {error}"
        )));
    }
}
impl Engine {
    pub fn start(levels: Arc<Levels>) -> Self {
        let (commands, rx) = mpsc::channel();
        let (tx, events) = mpsc::channel();
        // A minimized UI needs only the latest status, never a growing backlog.
        let latest = Arc::new(Mutex::new(Status::default()));
        let status = latest.clone();
        let thread = thread::spawn(move || {
            let mut session: Option<Session> = None;

            let jobs = Arc::new(AtomicUsize::new(0));
            let mut last_status = Instant::now();
            loop {
                let mut shutdown = false;
                let mut fatal = false;
                let mut capture_failed = None;
                let result: Result<()> = (|| {
                    let command = if let Some(current) = session.as_ref() {
                        let ms = if !current.frame_seen && current.audio.is_some() {
                            40
                        } else {
                            150
                        };
                        rx.recv_timeout(Duration::from_millis(ms))
                    } else {
                        rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                    };
                    let state_changed = command.is_ok();
                    match command {
                        Ok(Command::PrepareUpdate(reply)) => {
                            // Serialize with hotkeys. A late reply after a UI timeout
                            // cannot shut down the worker (zero-capacity channel).
                            let idle = session.is_none() && jobs.load(Ordering::Acquire) == 0;
                            shutdown = reply.send(idle).is_ok() && idle;
                            return Ok(());
                        }
                        Ok(Command::Start(cfg)) => {
                            anyhow::ensure!(
                                session.as_ref().is_none_or(|s| s.recording.is_none()),
                                "Сначала останови запись"
                            );

                            if let Some(mut old) = session.take() {
                                old.finish(&tx, &jobs);
                                *status.lock().unwrap() = Status::default();
                            }
                            let _ = tx.send(Event::Info("Подключаю захват экрана…".into()));
                            session = Some(Session::start(cfg, levels.clone())?);
                        }
                        Ok(Command::Buffer(cfg)) => {
                            if let Some(s) = &mut session {
                                s.toggle_buffer()?;
                                let _ = tx.send(Event::Info(if s.buffering {
                                    "Буфер включён. Можно сохранять откат сразу, не дожидаясь заполнения.".into()
                                } else { "Буфер выключен".into() }));
                            } else {
                                session = Some(Session::start(cfg, levels.clone())?);
                            }
                        }
                        Ok(Command::Duration(seconds)) => {
                            anyhow::ensure!(
                                (10..=600).contains(&seconds),
                                "Недопустимая длительность отката"
                            );
                            if let Some(s) = &mut session {
                                s.config.seconds = seconds;
                                s.prune()?;
                            }
                        }
                        Ok(cmd @ (Command::Stop | Command::Shutdown)) => {
                            shutdown = matches!(cmd, Command::Shutdown);

                            if let Some(mut s) = session.take() {
                                s.finish(&tx, &jobs);
                            }
                            let _ = tx.send(Event::Info("Буфер выключен".into()));
                            *status.lock().unwrap() = Status::default();
                        }
                        Ok(Command::Replay) => {
                            anyhow::ensure!(
                                jobs.load(Ordering::Relaxed) < 2,
                                "Подожди завершения сохранения клипов"
                            );
                            let Some(s) = session.as_mut().filter(|s| s.buffering) else {
                                let _ = tx.send(Event::Info("Сначала включи буфер".into()));
                                return Ok(());
                            };
                            if s.status().recovering
                                || (!s.closed.is_empty()
                                    && s.last_progress.elapsed() > Duration::from_secs(3))
                            {
                                if s.closed.is_empty() {
                                    let _ = tx.send(Event::Info("Буфер пока пуст".into()));
                                    return Ok(());
                                }
                                s.save_replay(s.config.seconds, &tx, &jobs)?;
                                return Ok(());
                            }
                            s.request_replay()?;
                            let _ = tx.send(Event::Info(
                                "Сохраняю откат… Буфер продолжает работать.".into(),
                            ));
                        }
                        Ok(Command::Record(cfg)) => {
                            if let Some(s) = session.as_mut().filter(|s| s.status().recovering) {
                                anyhow::ensure!(
                                    s.recording.is_some(),
                                    "Дождись возобновления захвата."
                                );
                                s.finish_recording(&tx, &jobs);
                            } else {
                                if session.is_none() {
                                    let mut s = Session::start(cfg, levels.clone())?;
                                    s.buffering = false;
                                    session = Some(s);
                                }
                                session
                                    .as_mut()
                                    .context("Не удалось запустить запись")?
                                    .toggle_record(&tx)?;
                            }
                        }
                        #[cfg(test)]
                        Ok(Command::SimulateAudioTimeout) => {
                            let audio = session
                                .as_mut()
                                .and_then(|s| s.audio.as_mut())
                                .context("Expected active audio")?;
                            let (errors, receiver) = mpsc::channel();
                            audio.errors = receiver;
                            errors.send("FFmpeg не принял аудиоданные за 5 секунд".into())?;
                        }
                        #[cfg(test)]
                        Ok(Command::SimulateEncoderFailure) => {
                            let s = session.as_mut().context("Expected running capture")?;
                            anyhow::ensure!(!s.frame_seen, "Encoder already produced a segment");
                            s.child.kill()?;
                            s.child.wait()?;
                            writeln!(
                                fs::OpenOptions::new()
                                    .append(true)
                                    .open(s.root.join("ffmpeg.log"))?,
                                "Error opening encoder"
                            )?;
                        }
                        #[cfg(test)]
                        Ok(Command::SimulateDisplayLoss) => {
                            let s = session.as_mut().context("Expected running capture")?;
                            s.child.kill()?;
                            s.child.wait()?;
                            let mut log = fs::OpenOptions::new()
                                .append(true)
                                .open(s.root.join("ffmpeg.log"))?;
                            writeln!(log, "[Parsed_ddagrab_0] AcquireNextFrame failed: 887a0026")?;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            shutdown = true;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if shutdown {
                        return Ok(());
                    }
                    if session.as_ref().is_some_and(|s| {
                        !s.buffering && s.recording.is_none() && s.replay_pending.is_none()
                    }) {
                        if let Some(mut s) = session.take() {
                            s.finish(&tx, &jobs);
                        }
                        *status.lock().unwrap() = Status::default();
                        return Ok(());
                    }
                    fatal = true;
                    if let Some(s) = session.as_mut() {
                        if let Some(target) = &s.config.window {
                            anyhow::ensure!(target.alive(), "Окно закрыто. Захват остановлен.");
                        }
                        if s.hidden() {
                            if !s.paused {
                                s.suspend(&tx, &jobs)?;
                                s.paused = true;
                                s.resume_at = Some(Instant::now());
                                let _ = tx.send(Event::Info(
                                    "Окно свёрнуто. Захват продолжится при возврате.".into(),
                                ));
                            }
                            *status.lock().unwrap() = s.status();
                            return Ok(());
                        }
                        // gdigrab fixes the client rectangle at open. Wait for the
                        // resize to settle before reopening the same HWND.
                        if let (Some(old), Some(window)) = (s.input_size, s.config.window.as_ref())
                        {
                            if let Some(size) = window.client_size().filter(|size| *size != old) {
                                if s.audio.is_some() {
                                    s.suspend(&tx, &jobs)?;
                                }
                                s.input_size = Some(size);
                                s.resume_at = Some(Instant::now() + Duration::from_millis(300));
                            }
                        }
                        if let Some(at) = s.resume_at {
                            if Instant::now() >= at {
                                s.paused = false;
                                s.attempts = s.attempts.max(1);
                                if let Err(err) = s.reconnect(levels.clone()) {
                                    s.log_fault(&format!("restart: {err:#}"));
                                    if s.attempts >= 8 && !s.has_history() {
                                        return Err(err);
                                    }
                                    s.schedule();
                                }
                            }
                            *status.lock().unwrap() = s.status();
                            return Ok(());
                        }
                        s.ingest(&tx, &jobs)?;
                        let mut switch = false;
                        if let Some(rx) = &s.window_check {
                            match rx.try_recv() {
                                Ok(true) => {
                                    s.window_check = None;
                                    s.config.window_method = config::WindowMethod::BitBlt;
                                    switch = true;
                                }
                                Ok(false) | Err(mpsc::TryRecvError::Disconnected) => {
                                    s.window_check = None
                                }
                                Err(mpsc::TryRecvError::Empty) => {}
                            }
                        }
                        if switch {
                            s.suspend(&tx, &jobs)?;
                            s.resume_at = Some(Instant::now());
                            *status.lock().unwrap() = s.status();
                            return Ok(());
                        }
                        if let Some(audio) = &s.audio {
                            report_audio(&tx, audio);
                        }
                        if let Some(code) = s.child.try_wait()? {
                            capture_failed = Some(Failure::Video);
                            anyhow::bail!(
                                "Захват остановился ({code}). Подробности в last-ffmpeg.log."
                            );
                        }
                        if let Some(audio) = &s.audio {
                            if let Ok(e) = audio.errors.try_recv() {
                                capture_failed = Some(Failure::AudioPipe);
                                anyhow::bail!("{e}");
                            }
                        }
                        let limit = if s.frame_seen { 20 } else { 8 };
                        if s.last_progress.elapsed() >= Duration::from_secs(limit) {
                            capture_failed = Some(Failure::Video);
                            anyhow::bail!("Захват не выдаёт кадры более {limit} секунд");
                        }
                        if state_changed
                            || !s.frame_seen
                            || last_status.elapsed() >= Duration::from_millis(150)
                        {
                            *status.lock().unwrap() = s.status();
                            last_status = Instant::now();
                        }
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    let failure = format!("{e:#}");
                    if fatal {
                        if let Some(mut s) = session.take() {
                            let missing = s.status().audio_unavailable;
                            let stalled_ms = s.last_progress.elapsed().as_millis();
                            let stopped = s.suspend(&tx, &jobs);
                            let log = s.error_log();
                            let lost = desktop_access_lost(&log);
                            let disk_full =
                                log.to_ascii_lowercase().contains("no space left on device");
                            let _ = fs::copy(
                                s.root.join("ffmpeg.log"),
                                config::data_dir().join("last-ffmpeg.log"),
                            );
                            let kind = capture_failed.unwrap_or(Failure::Video).classify(
                                lost,
                                s.source.amd,
                                &log,
                            );
                            let repeated = s.faults.record(kind, lost, Instant::now());
                            let reason = if lost {
                                "Потерян доступ к монитору (DXGI 0x887A0026)"
                            } else if kind == Failure::Video
                                && capture_failed == Some(Failure::AudioPipe)
                            {
                                "Ошибка видеозахвата AMD"
                            } else {
                                &failure
                            };
                            s.log_fault(&format!(
                                "{reason} kind={kind:?} stalled_ms={stalled_ms} desktop={} mic={} unavailable={missing:?} ffmpeg={}",
                                s.config.desktop_on,
                                s.config.mic_on,
                                fault_detail(&log)
                            ));
                            let alive = s.config.window.as_ref().is_none_or(|t| t.alive());
                            let mut retry = (capture_failed.is_some() || lost)
                                && alive
                                && !disk_full
                                && stopped.is_ok()
                                && !shutdown
                                && (s.buffering || s.recording.is_some());
                            if kind == Failure::AudioPipe
                                && !lost
                                && !s.has_history()
                                && s.attempts >= 8
                            {
                                retry = false;
                            }
                            if retry && kind.change_video(lost) {
                                retry = s.recover_video(lost, repeated);
                            }
                            if retry {
                                if s.attempts == 0 {
                                    let _ = tx.send(if s.buffering {
                                        Event::Info("Восстанавливаю буфер. Накопленный откат можно сохранить.".into())
                                    } else {
                                        Event::Warning("Восстанавливаю захват. Уже записанные фрагменты сохранены.".into())
                                    });
                                }
                                s.schedule();
                                if lost && !s.config.window_mode {
                                    s.resume_at = s.resume_at.map(|at| {
                                        at.max(Instant::now() + Duration::from_millis(650))
                                    });
                                }
                                *status.lock().unwrap() = s.status();
                                session = Some(s);
                                continue;
                            }
                            if let Err(err) = stopped {
                                let _ = tx.send(Event::Error(format!("{err:#}")));
                            }
                            s.flush_replay(&tx, &jobs);
                            s.finish_recording(&tx, &jobs);
                        }
                        *status.lock().unwrap() = Status::default();
                    }
                    let _ = tx.send(Event::Error(failure));
                }
                if shutdown {
                    if let Some(mut s) = session.take() {
                        s.finish(&tx, &jobs);
                    }
                    while jobs.load(Ordering::Relaxed) > 0 {
                        thread::sleep(Duration::from_millis(50));
                    }
                    break;
                }
            }
        });
        Self {
            commands,
            events,
            latest,
            thread: Some(thread),
        }
    }
}
impl Engine {
    pub fn prepare_update(&self) -> bool {
        let (reply, result) = mpsc::sync_channel(0);
        self.commands.send(Command::PrepareUpdate(reply)).is_ok()
            && result
                .recv_timeout(Duration::from_millis(200))
                .unwrap_or(false)
    }

    pub fn status(&self) -> Status {
        self.latest.lock().unwrap().clone()
    }
    pub fn status_source(&self) -> Arc<Mutex<Status>> {
        self.latest.clone()
    }
}
#[cfg(test)]
impl Engine {
    pub fn for_layout() -> Self {
        Self {
            commands: mpsc::channel().0,
            events: mpsc::channel().1,
            latest: Default::default(),
            thread: None,
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn self_test() -> Result<()> {
    let root = config::data_dir().join("test").join(config::unique());
    fs::create_dir_all(&root)?;
    let cfg = Config::default();
    let mut c = config::command("ffmpeg.exe");
    c.current_dir(&root).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1280x720:rate=60",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000",
        "-t",
        "8",
        "-vf",
        "format=nv12",
    ]);
    let backend = Backend::for_vendor(crate::monitors::enumerate()?[0].vendor_id);
    backend.encoder(&mut c, &cfg);
    segment_args(&mut c);
    let output = c.output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}: {}",
        backend.label(),
        String::from_utf8_lossy(&output.stderr)
    );
    let segments = read_segments(&root);
    anyhow::ensure!(
        segments.len() >= 4,
        "Ожидалось 4 сегмента, получено {}",
        segments.len()
    );
    let pinned = pin(&segments, &root.join("snapshot"))?;
    let output = export(&pinned, &root, "test", &["0:a:0?"])?;
    let probe = config::command("ffprobe.exe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(&output)
        .output()?;
    anyhow::ensure!(probe.status.success(), "ffprobe failed");
    let json: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
    let streams = json["streams"].as_array().context("Нет потоков")?;
    anyhow::ensure!(
        streams.iter().any(|s| s["codec_name"] == "h264")
            && streams.iter().any(|s| s["codec_name"] == "aac"),
        "Нет H264/AAC"
    );
    let duration: f64 = json["format"]["duration"]
        .as_str()
        .context("Нет длительности")?
        .parse()?;
    anyhow::ensure!(
        (7.8..8.5).contains(&duration),
        "Неверная длительность {duration}"
    );
    fs::write(
        config::data_dir().join("self-test.txt"),
        format!(
            "PASS: {} H264 + AAC; {} segments; {duration:.3}s; {}\n{}",
            backend.label(),
            segments.len(),
            output.display(),
            String::from_utf8_lossy(&probe.stdout)
        ),
    )?;
    Ok(())
}

pub fn capture_test() -> Result<()> {
    let forced_backend = if std::env::args().any(|arg| arg == "--gdi") {
        Some(Backend::GdiCpu)
    } else if std::env::args().any(|arg| arg == "--cpu") {
        Some(Backend::DesktopCpu)
    } else {
        None
    };
    let monitors = crate::monitors::enumerate()?;
    let root = config::data_dir()
        .join("test")
        .join(format!("capture-{}", config::unique()));
    fs::create_dir_all(&root)?;
    let (tx, rx) = mpsc::channel();
    let jobs = Arc::new(AtomicUsize::new(0));
    let levels = Arc::new(Levels::default());
    levels.set(0.8, 0.8);
    let mut report = String::new();
    for monitor in monitors {
        let cfg = Config {
            adapter: monitor.adapter,
            output: monitor.output,
            folder: root.to_string_lossy().into(),
            seconds: 10,
            ..Config::default()
        };
        let backend = forced_backend.unwrap_or_else(|| Backend::for_vendor(monitor.vendor_id));
        let mut s = Session::start_with(cfg, levels.clone(), monitor.clone(), backend)?;
        s.toggle_record(&tx)?;
        let started = Instant::now();
        let mut replay_requested = false;
        while started.elapsed() < Duration::from_secs(12) {
            s.ingest(&tx, &jobs)?;
            if let Some(status) = s.child.try_wait()? {
                anyhow::bail!("Capture {}: {status}: {}", monitor.label, s.error_log());
            }
            if let Some(audio) = &s.audio {
                if let Ok(e) = audio.errors.try_recv() {
                    anyhow::bail!("{e}");
                }
            }
            if started.elapsed() > Duration::from_secs(7) && !replay_requested {
                s.request_replay()?;
                replay_requested = true;
            }
            thread::sleep(Duration::from_millis(100));
        }
        s.stop_process();
        s.ingest(&tx, &jobs)?;
        let status = s.status();
        anyhow::ensure!(
            status.buffered >= 8.0 && status.buffered <= 12.5,
            "Buffer duration: {}. {}",
            status.buffered,
            s.error_log()
        );
        s.finish_recording(&tx, &jobs);
        while jobs.load(Ordering::Relaxed) != 0 {
            thread::sleep(Duration::from_millis(100));
        }
        let mut count = 0;
        for event in rx.try_iter() {
            match event {
                Event::Saved(path) => {
                    let p = config::command("ffprobe.exe")
                        .args([
                            "-v",
                            "error",
                            "-show_streams",
                            "-show_format",
                            "-of",
                            "json",
                        ])
                        .arg(&path)
                        .output()?;
                    let json: serde_json::Value = serde_json::from_slice(&p.stdout)?;
                    let streams = json["streams"].as_array().context("No streams")?;
                    anyhow::ensure!(
                        streams.iter().any(|x| x["codec_name"] == "h264")
                            && streams.iter().any(|x| x["codec_name"] == "aac"),
                        "Missing video/audio"
                    );
                    let video = streams.iter().find(|x| x["codec_type"] == "video").unwrap();
                    let audio = streams.iter().find(|x| x["codec_type"] == "audio").unwrap();
                    let vd: f64 = video["duration"]
                        .as_str()
                        .context("No video duration")?
                        .parse()?;
                    let ad: f64 = audio["duration"]
                        .as_str()
                        .context("No audio duration")?
                        .parse()?;
                    anyhow::ensure!(
                        (vd - ad).abs() < 0.3,
                        "A/V duration mismatch: video {vd} audio {ad}"
                    );
                    report.push_str(&format!(
                        "PASS {} ({}): {}x{}, video {vd:.3}s, audio {ad:.3}s, {}\n",
                        monitor.label,
                        backend.label(),
                        video["width"],
                        video["height"],
                        path.display()
                    ));
                    count += 1;
                }
                Event::Error(e) => anyhow::bail!("{e}"),
                _ => {}
            }
        }
        anyhow::ensure!(count == 2, "Expected replay + recording, got {count}");
    }
    fs::write(config::data_dir().join("capture-test.txt"), report)?;
    Ok(())
}

pub fn behavior_test() -> Result<()> {
    fn wait_state(e: &Engine, predicate: impl Fn(&Status) -> bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if predicate(&e.status()) {
                return Ok(());
            }
            if let Ok(Event::Error(err)) = e.events.try_recv() {
                anyhow::bail!("{err}");
            }
            anyhow::ensure!(Instant::now() < deadline, "State transition timed out");
            thread::sleep(Duration::from_millis(50));
        }
    }
    fn wait_clip(e: &Engine) -> Result<PathBuf> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match e.events.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Saved(p)) => return Ok(p),
                Ok(Event::Error(err)) => anyhow::bail!("{err}"),
                _ => {}
            }
            anyhow::ensure!(Instant::now() < deadline, "Clip save timed out");
        }
    }
    fn probe(path: &Path) -> Result<f64> {
        let output = config::command("ffprobe.exe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(path)
            .output()?;
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let streams = json["streams"].as_array().context("No streams")?;
        let duration = |kind: &str| -> Result<f64> {
            Ok(streams
                .iter()
                .find(|s| s["codec_type"] == kind)
                .context("Missing stream")?["duration"]
                .as_str()
                .context("No duration")?
                .parse()?)
        };
        let (v, a) = (duration("video")?, duration("audio")?);
        anyhow::ensure!((v - a).abs() < 0.3, "A/V mismatch: {v} vs {a}");
        let decode = config::command("ffmpeg.exe")
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(path)
            .args(["-f", "null", "-"])
            .output()?;
        anyhow::ensure!(
            decode.status.success() && decode.stderr.is_empty(),
            "Decode: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
        Ok(v)
    }
    let root = config::data_dir()
        .join("test")
        .join(format!("behavior-{}", config::unique()));
    fs::create_dir_all(&root)?;
    let cfg = Config {
        seconds: 600,
        replay_music_duck: std::env::args()
            .any(|arg| matches!(arg.as_str(), "--spotify-mix" | "--music-mix")),
        folder: root.to_string_lossy().into(),
        ..Config::default()
    };
    let levels = Arc::new(Levels::default());
    levels.set(0.8, 0.8);
    let engine = Engine::start(levels.clone());
    engine.commands.send(Command::Record(cfg.clone()))?;
    wait_state(&engine, |s| s.active && s.recording && !s.buffering)?;
    thread::sleep(Duration::from_secs(5));
    engine.commands.send(Command::Record(cfg.clone()))?;
    let standalone = wait_clip(&engine)?;
    wait_state(&engine, |s| !s.active)?;
    engine.commands.send(Command::Buffer(cfg.clone()))?;
    wait_state(&engine, |s| s.buffering && s.buffered >= 4.0)?;
    engine.commands.send(Command::Replay)?;
    let early = wait_clip(&engine)?;
    engine.commands.send(Command::Record(cfg.clone()))?;
    wait_state(&engine, |s| s.recording && s.buffering)?;
    engine.commands.send(Command::Buffer(cfg.clone()))?;
    wait_state(&engine, |s| s.recording && !s.buffering)?;
    engine.commands.send(Command::Buffer(cfg.clone()))?;
    wait_state(&engine, |s| s.recording && s.buffering && s.buffered >= 2.0)?;
    engine.commands.send(Command::Duration(60))?;
    engine.commands.send(Command::Duration(300))?;
    engine.commands.send(Command::Duration(600))?;
    engine.commands.send(Command::Record(cfg.clone()))?;
    let simultaneous = wait_clip(&engine)?;
    wait_state(&engine, |s| s.active && s.buffering && !s.recording)?;
    engine.commands.send(Command::Buffer(cfg.clone()))?;
    wait_state(&engine, |s| !s.active)?;
    drop(engine);
    let mut report = String::new();
    for (label, path) in [
        ("standalone recording", standalone),
        ("early replay with 10-minute limit", early),
        ("recording with independent buffer toggle", simultaneous),
    ] {
        let duration = probe(&path)?;
        anyhow::ensure!(
            (1.0..15.0).contains(&duration),
            "Unexpected clip duration {duration}"
        );
        report.push_str(&format!(
            "PASS: {label}, {duration:.3}s, H264/AAC, full decode\n"
        ));
    }
    let e = Engine::start(levels);
    e.commands.send(Command::Record(cfg.clone()))?;
    wait_state(&e, |s| s.recording)?;
    thread::sleep(Duration::from_secs(3));
    drop(e);
    let count = fs::read_dir(&root)?
        .filter_map(|p| p.ok())
        .filter(|p| p.path().extension().is_some_and(|x| x == "mp4"))
        .count();
    anyhow::ensure!(
        count == 4,
        "Closing the app did not finish standalone recording"
    );
    report
        .push_str("PASS: closing finishes standalone recording; RNNoise enabled in capture path\n");
    fs::write(config::data_dir().join("behavior-test.txt"), report)?;
    Ok(())
}

pub fn soak_test() -> Result<()> {
    let quick = std::env::args().any(|a| a == "--worker-test");
    let monitors = crate::monitors::enumerate()?;
    let root = config::data_dir()
        .join("test")
        .join(format!("soak-{}", config::unique()));
    fs::create_dir_all(&root)?;
    let first = &monitors[0];
    let mut cfg = Config {
        adapter: first.adapter,
        output: first.output,
        folder: root.to_string_lossy().into(),
        ..Config::default()
    };
    if quick {
        cfg.seconds = 10;
    }
    let levels = Arc::new(Levels::default());
    levels.set(0.8, 0.8);
    let engine = Engine::start(levels);
    engine.commands.send(Command::Start(cfg.clone()))?;
    let start = Instant::now();
    let (mut recording, mut finishing, mut replay, mut switched) = (false, false, false, false);
    let mut clips = Vec::new();
    let mut max_buffer = 0.0f64;
    while start.elapsed() < Duration::from_secs(if quick { 24 } else { 203 }) {
        let elapsed = start.elapsed().as_secs();
        if elapsed >= (if quick { 2 } else { 5 }) && !recording {
            engine.commands.send(Command::Record(cfg.clone()))?;
            recording = true;
        }
        if elapsed >= (if quick { 9 } else { 185 }) && !replay {
            engine.commands.send(Command::Replay)?;
            replay = true;
        }
        if elapsed >= (if quick { 12 } else { 188 }) && !finishing {
            engine.commands.send(Command::Record(cfg.clone()))?;
            finishing = true;
        }
        if elapsed >= (if quick { 16 } else { 194 }) && !switched {
            if let Some(m) = monitors.get(1) {
                cfg.adapter = m.adapter;
                cfg.output = m.output;
            }
            engine.commands.send(Command::Start(cfg.clone()))?;
            switched = true;
        }
        max_buffer = max_buffer.max(engine.status().buffered);
        match engine.events.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Saved(path)) => clips.push(path),
            Ok(Event::Error(e)) => anyhow::bail!("{e}"),
            _ => {}
        }
    }
    engine.commands.send(Command::Stop)?;
    drop(engine);
    anyhow::ensure!(
        (if quick { 9.0..=12.1 } else { 179.0..=182.1 }).contains(&max_buffer),
        "Buffer grew incorrectly: {max_buffer}"
    );
    anyhow::ensure!(clips.len() == 2, "Expected 2 clips; got {}", clips.len());
    let mut report = format!("PASS: {}-second engine run; max buffer {max_buffer:.3}s; monitor switch; concurrent replay/recording; clean shutdown.\n", if quick { 24 } else { 203 });
    for path in clips {
        let result = config::command("ffprobe.exe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&path)
            .output()?;
        let json: serde_json::Value = serde_json::from_slice(&result.stdout)?;
        let streams = json["streams"].as_array().context("No streams")?;
        let duration = |kind: &str| -> Result<f64> {
            Ok(streams
                .iter()
                .find(|s| s["codec_type"] == kind)
                .context("Missing stream")?["duration"]
                .as_str()
                .context("No duration")?
                .parse()?)
        };
        let (vd, ad) = (duration("video")?, duration("audio")?);
        anyhow::ensure!((vd - ad).abs() < 0.3, "A/V drift: video {vd}, audio {ad}");
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("Replay")
        {
            anyhow::ensure!(
                (if quick { 8.0..=12.5 } else { 179.0..=182.5 }).contains(&vd),
                "Replay duration {vd}"
            );
        }
        let decode = config::command("ffmpeg.exe")
            .args(["-hide_banner", "-v", "error", "-nostdin", "-i"])
            .arg(&path)
            .args(["-f", "null", "-"])
            .output()?;
        anyhow::ensure!(
            decode.status.success() && decode.stderr.is_empty(),
            "Decode errors: {}",
            String::from_utf8_lossy(&decode.stderr)
        );
        report.push_str(&format!(
            "PASS decode: video {vd:.3}s / audio {ad:.3}s; {}\n",
            path.display()
        ));
    }
    fs::write(
        config::data_dir().join(if quick {
            "worker-test.txt"
        } else {
            "soak-test.txt"
        }),
        report,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires AMD and xiv-amd-v1, synthetic video and silent audio"]
    fn amd_conversion_failure_keeps_recording_and_two_track_replay() -> Result<()> {
        let m = crate::monitors::enumerate()?
            .into_iter()
            .find(|m| m.vendor_id == 0x1002)
            .context("AMD adapter required")?;
        let root = config::data_dir().join("test").join(config::unique());
        let cfg = Config {
            adapter: m.adapter,
            output: m.output,
            desktop_on: false,
            mic_on: false,
            replay_two_tracks: true,
            folder: root.to_string_lossy().into(),
            ..Default::default()
        };
        let levels = Arc::new(Levels::default());
        levels.synthetic_video.store(true, Ordering::Relaxed);
        let mut s = Session::start(cfg, levels.clone())?;
        assert_eq!(s.source.amd, AmdConversion::Shader);
        let (tx, rx) = mpsc::channel();
        let jobs = Arc::new(AtomicUsize::new(0));
        s.toggle_record(&tx)?;
        let wait = |s: &mut Session, additional: usize| -> Result<()> {
            let count = s.closed.len() + additional;
            let deadline = Instant::now() + Duration::from_secs(12);
            while s.closed.len() < count {
                thread::sleep(Duration::from_millis(75));
                s.ingest(&tx, &jobs)?;
                anyhow::ensure!(
                    s.child.try_wait()?.is_none() && Instant::now() < deadline,
                    "No segments. {}",
                    s.error_log()
                );
            }
            Ok(())
        };
        wait(&mut s, 2)?;
        let prior = s.status().buffered;
        // Only kill our synthetic child. No real desktop or audio source.
        s.child.kill()?;
        s.child.wait()?;
        s.suspend(&tx, &jobs)?;
        assert!(s.recover_video(false, false));
        assert_eq!(s.backend, Backend::Amd);
        assert_eq!(s.source.amd, AmdConversion::Stock);
        s.reconnect(levels)?;
        assert_eq!(s.source.amd, AmdConversion::Stock);
        assert!(s.status().buffered >= prior && s.status().recording);
        wait(&mut s, 2)?;
        assert!(s.status().buffered > prior + 2.);
        s.request_replay()?;
        s.finish(&tx, &jobs);
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut seen = [false; 2];
        while seen != [true, true] {
            anyhow::ensure!(Instant::now() < deadline, "Missing saved file");
            let path = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Error(e)) => anyhow::bail!("{e}"),
                Ok(Event::Saved(path)) => path,
                _ => continue,
            };
            let replay = path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("Replay-");
            let probe = config::command("ffprobe.exe")
                .args(["-v", "error", "-show_streams", "-of", "json"])
                .arg(&path)
                .output()?;
            let info: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
            let streams = info["streams"].as_array().context("missing streams")?;
            assert_eq!(streams.len(), if replay { 3 } else { 2 });
            let duration = streams[0]["duration"]
                .as_str()
                .context("missing video")?
                .parse::<f64>()?;
            assert!(duration > prior + 2.);
            for audio in &streams[1..] {
                assert_eq!(audio["codec_name"], "aac");
                let seconds = audio["duration"]
                    .as_str()
                    .context("missing audio")?
                    .parse::<f64>()?;
                assert!((duration - seconds).abs() < 0.18);
            }
            let check = config::command("ffmpeg.exe")
                .args(["-v", "error", "-xerror", "-i"])
                .arg(&path)
                .args(["-map", "0", "-f", "null", "-"])
                .output()?;
            anyhow::ensure!(
                check.status.success(),
                "{}",
                String::from_utf8_lossy(&check.stderr)
            );
            println!(
                "{} {:.3}s with {} audio track(s)",
                path.display(),
                duration,
                streams.len() - 1
            );
            seen[usize::from(replay)] = true;
        }
        Ok(())
    }

    #[test]
    fn distinguish_shader_failure_from_audio_timeout_or_display_loss() {
        let dxgi = "[Parsed_ddagrab_0] AcquireNextFrame failed: 887a0026";
        assert_eq!(
            Failure::AudioPipe.classify(desktop_access_lost(dxgi), AmdConversion::Stock, dxgi),
            Failure::Video
        );
        let shader = "[Parsed_xiv_nv12_1] D3D11 texture view: 80070057";
        assert_eq!(
            Failure::AudioPipe.classify(false, AmdConversion::Shader, shader),
            Failure::Video
        );
        assert_eq!(
            Failure::AudioPipe.classify(false, AmdConversion::Shader, "Connection reset"),
            Failure::AudioPipe
        );
        assert!(shader_error(
            "[Parsed_xiv_nv12_1] D3D11 texture view: 80070057"
        ));
        assert!(shader_error("Could not create the texture (80070057)"));
        assert!(!shader_error("FFmpeg не принял аудиоданные за 5 секунд"));
        assert!(!shader_error(
            "[Parsed_ddagrab_0] AcquireNextFrame failed: 887a0026"
        ));
    }

    #[test]
    #[ignore = "accelerated 20 minute buffer with synthetic video, no screen or microphone"]
    fn twenty_minutes_of_segments_keep_the_last_ten() -> Result<()> {
        let m = crate::monitors::enumerate()?.remove(0);
        let root = config::data_dir().join("test").join(config::unique());
        let cfg = Config {
            seconds: 600,
            desktop_on: false,
            mic_on: false,
            folder: root.to_string_lossy().into(),
            adapter: m.adapter,
            output: m.output,
            ..Default::default()
        };
        let levels = Arc::new(Levels::default());
        levels.synthetic_video.store(true, Ordering::Relaxed);
        let mut session = Session::start(cfg, levels.clone())?;
        let (tx, _rx) = mpsc::channel();
        let jobs = Arc::new(AtomicUsize::new(0));
        let deadline = Instant::now() + Duration::from_secs(12);
        while session.closed.len() < 2 {
            thread::sleep(Duration::from_millis(100));
            session.ingest(&tx, &jobs)?;
            anyhow::ensure!(Instant::now() < deadline, "{}", session.error_log());
        }
        session.suspend(&tx, &jobs)?;
        let sample = session.root.join("two-seconds.ts");
        fs::copy(&session.closed[1].path, &sample)?;
        session.trim_buffer(0)?;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(session.root.join("segments.csv"))?;
        for i in 0..600 {
            let name = format!("part-{:09}.ts", 1000 + i);
            fs::hard_link(&sample, session.root.join(&name))?;
            writeln!(file, "{name},{},{}", i * 2, i * 2 + 2)?;
            if i % 20 == 19 {
                session.ingest(&tx, &jobs)?;
                assert_eq!(session.closed.len(), (i + 1).min(300));
            }
        }
        drop(file);
        assert_eq!(session.closed.front().unwrap().start, 600.);
        assert_eq!(session.closed.back().unwrap().end, 1200.);
        assert_eq!(session.status().buffered, 600.);
        session.reconnect(levels)?;
        assert_eq!(session.status().buffered, 600.);
        assert!(session.closed.iter().all(|s| s.path.is_file()));
        assert!(!session.source.gdi);
        Ok(())
    }

    #[test]
    #[ignore = "runs FFmpeg with generated video and silent audio"]
    fn repeated_audio_timeouts_keep_source_and_replay() -> Result<()> {
        let root = config::data_dir().join("test").join(config::unique());
        let m = crate::monitors::enumerate()?.remove(0);
        let cfg = Config {
            adapter: m.adapter,
            output: m.output,
            seconds: 600,
            desktop_on: false,
            mic_on: false,
            replay_two_tracks: true,
            folder: root.to_string_lossy().into(),
            ..Default::default()
        };
        let levels = Arc::new(Levels::default());
        levels.synthetic_video.store(true, Ordering::Relaxed);
        let engine = Engine::start(levels);
        engine.commands.send(Command::Buffer(cfg))?;
        let wait = |predicate: &dyn Fn(&Status) -> bool| -> Result<Status> {
            let until = Instant::now() + Duration::from_secs(12);
            loop {
                let s = engine.status();
                if predicate(&s) {
                    return Ok(s);
                }
                anyhow::ensure!(
                    Instant::now() < until,
                    "timed out at {}s, recovering={}",
                    s.buffered,
                    s.recovering
                );
                if let Ok(Event::Error(e)) = engine.events.recv_timeout(Duration::from_millis(25)) {
                    anyhow::bail!("{e}");
                }
            }
        };
        let mut previous = wait(&|s| s.buffered > 2.)?.buffered;
        for fault in [
            Command::SimulateAudioTimeout,
            Command::SimulateAudioTimeout,
            Command::SimulateAudioTimeout,
            Command::SimulateDisplayLoss,
            Command::SimulateDisplayLoss,
        ] {
            engine.commands.send(fault)?;
            let held = wait(&|s| s.recovering && !s.active)?;
            assert!(held.buffering && held.buffered >= previous);
            let restored =
                wait(&|s| s.active && !s.recovering && s.buffered > held.buffered + 0.4)?;
            println!(
                "restart: {previous:.2}s -> {:.2}s -> {:.2}s",
                held.buffered, restored.buffered
            );
            previous = restored.buffered;
        }
        engine.commands.send(Command::Replay)?;
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            anyhow::ensure!(Instant::now() < until, "export timed out");
            match engine.events.recv_timeout(Duration::from_millis(50)) {
                Ok(Event::Error(e)) => anyhow::bail!("{e}"),
                Ok(Event::Saved(path)) => {
                    let decoded = config::command("ffmpeg.exe")
                        .args(["-nostdin", "-v", "error", "-xerror", "-i"])
                        .arg(&path)
                        .args([
                            "-map", "0:v:0", "-map", "0:a:0", "-map", "0:a:1", "-f", "null", "-",
                        ])
                        .output()?;
                    anyhow::ensure!(
                        decoded.status.success(),
                        "{}",
                        String::from_utf8_lossy(&decoded.stderr)
                    );
                    let probe = config::command("ffprobe.exe")
                        .args([
                            "-v",
                            "error",
                            "-show_entries",
                            "stream=duration",
                            "-of",
                            "csv=p=0",
                        ])
                        .arg(&path)
                        .output()?;
                    let durations = String::from_utf8(probe.stdout)?
                        .lines()
                        .map(str::parse::<f64>)
                        .collect::<Result<Vec<_>, _>>()?;
                    println!("durations after recovery: {durations:?}");
                    assert_eq!(durations.len(), 3);
                    assert!(
                        durations[0] >= previous - 0.25
                            && durations.iter().all(|d| (d - durations[0]).abs() < 0.45)
                    );
                    break;
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[test]
    fn open_segment_clock_counts_frames_and_stops_on_pause() {
        let progress = VideoProgress::default();
        for fps in [15, 30, 60, 120] {
            for i in 0..=12 {
                let t = i as f64;
                let end = if i == 0 {
                    0.
                } else {
                    0.52 + 2. * ((t - 0.52) / 2.).floor()
                };
                progress.frames.store(i * fps, Ordering::Relaxed);
                assert_eq!((end + progress.tail(fps as u32, end, true)).floor(), t);
                assert_eq!(progress.tail(fps as u32, end, false), 0.);
                assert_eq!(progress.tail(fps as u32, t + 0.01, true), 0.);
            }
        }
    }

    #[test]
    #[ignore = "uses the local encoder with generated video and silent audio only"]
    fn first_chunk_smoke() -> Result<()> {
        let cfg = Config {
            mic_on: false,
            desktop_on: false,
            ..Default::default()
        };
        let root = config::data_dir().join("test").join(config::unique());
        fs::create_dir_all(&root)?;
        let backend = Backend::for_vendor(crate::monitors::enumerate()?[0].vendor_id);
        let mut cmd = config::command("ffmpeg.exe");
        cmd.current_dir(&root)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=1280x720:r=60",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-vf",
                "realtime,format=nv12",
                "-t",
                "5",
                "-stats_period",
                "0.1",
                "-progress",
                "pipe:1",
                "-nostats",
            ])
            .stdout(Stdio::piped());
        backend.encoder(&mut cmd, &cfg);
        segment_args(&mut cmd);
        let start = Instant::now();
        let mut child = cmd.spawn()?;
        let progress = VideoProgress::watch(&mut child);
        let mut first = None;
        let mut ticks = Vec::new();
        let mut chunk = None;
        loop {
            let time = start.elapsed();
            let frames = progress.frames.load(Ordering::Relaxed);
            if frames > 0 {
                first.get_or_insert(time);
            }
            let seconds = frames / backend.fps(cfg.fps) as usize;
            if ticks.last() != Some(&seconds) {
                ticks.push(seconds);
            }
            if chunk.is_none() && !read_segments(&root).is_empty() {
                chunk = Some(time);
            }
            if let Some(result) = child.try_wait()? {
                anyhow::ensure!(result.success());
                break;
            }
            if time > Duration::from_secs(15) {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("encoder timeout");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let segments = read_segments(&root);
        println!("{backend:?} first progress={first:?} first chunk={chunk:?} ticks={ticks:?}");
        assert!(ticks.starts_with(&[0, 1, 2, 3, 4]));
        assert!(first.is_some() && chunk.is_some());
        assert_eq!(segments.len(), 4);
        assert!(segments[0].end < 0.7);
        for n in [1, segments.len()] {
            let pinned = pin(&segments[..n], &root.join(format!("snapshot-{n}")))?;
            let out = export(&pinned, &root, "Replay", &["0:a:0"])?;
            let ok = config::command("ffmpeg.exe")
                .args(["-v", "error", "-xerror", "-i"])
                .arg(out)
                .args(["-map", "0", "-f", "null", "-"])
                .status()?;
            anyhow::ensure!(ok.success());
        }
        Ok(())
    }

    #[test]
    fn short_restarts_count_but_isolated_failures_do_not() {
        let start = Instant::now();
        let mut history = FaultHistory::default();
        assert!(!history.repeated(start));
        let mut next = history;
        assert!(next.repeated(start + Duration::from_secs(12)));
        assert!(!next.repeated(start + Duration::from_secs(75)));
        assert_eq!(
            fault_detail(
                "Guessed Channel Layout: stereo\n[ddagrab] error 887a0026\nC:\\clips\\1.ts"
            ),
            "[ddagrab] error 887a0026"
        );
    }

    #[test]
    fn fast_list_only_accepts_generated_names() {
        let mut parts: Vec<_> = (0..5)
            .map(|i| Segment {
                path: PathBuf::from(format!("clip-{i:09}.ts")),
                start: i as f64 * 2.,
                end: i as f64 * 2. + 2.,
                bytes: 0,
            })
            .collect();
        let data = concat_list(&parts, true).unwrap();
        assert_eq!(data.matches("option probesize").count(), 3);
        assert!(data.starts_with("file 'clip-000000000.ts'\nduration "));
        assert!(data.contains("file 'clip-000000004.ts'\nduration "));
        assert!(!concat_list(&parts, false).unwrap().contains("option"));
        parts[2].path = PathBuf::from("other.ts");
        assert!(concat_list(&parts, true).is_err());
    }

    #[test]
    #[ignore = "requires a local TS benchmark fixture and a fresh output directory"]
    fn replay_benchmark() -> Result<()> {
        let dir = PathBuf::from(std::env::var_os("XIV_BENCH_TS").context("fixture")?);
        let output = PathBuf::from(std::env::var_os("XIV_BENCH_OUT").context("destination")?);
        fs::create_dir(&output)?;
        let segments = read_segments(&dir);
        anyhow::ensure!(!segments.is_empty(), "no TS");
        let start = Instant::now();
        let parts = pin(&segments, &dir.join(config::unique()))?;
        let pinned = start.elapsed();
        let file = export(&parts, &output, "Replay", &["0:a:0?"])?;
        println!(
            "{} segments, pin {:?}, total {:?}, {} bytes",
            parts.len(),
            pinned,
            start.elapsed(),
            file.metadata()?.len()
        );
        fs::remove_dir_all(parts[0].path.parent().unwrap())?;
        Ok(())
    }

    #[test]
    #[ignore = "requires bundled ffmpeg"]
    fn audio_tracks_smoke() -> Result<()> {
        for duck in [false, true] {
            for dual in [false, true] {
                let root = config::data_dir().join("test").join(config::unique());
                fs::create_dir_all(&root)?;
                let cfg = Config {
                    replay_music_duck: duck,
                    replay_two_tracks: dual,
                    ..Default::default()
                };
                let pairs = Audio::pairs(&cfg);
                let mut pcm = vec![0; 48000 * 7 * 8 * pairs];
                let wave = |i: usize, hz: f32| {
                    (std::f32::consts::TAU * hz * (i % 48000) as f32 / 48000.).sin()
                };
                for (i, frame) in pcm.chunks_exact_mut(pairs * 8).enumerate() {
                    let game = wave(i, 440.) * 0.25;
                    let voice = wave(i, 920.) * 0.3;
                    let music = wave(i, 660.) * 0.2;
                    let split = duck.then_some(([game; 2], [music; 2], 0.3, 1.));
                    crate::audio::write_mixes(frame, [game + music; 2], voice, split, duck, dual);
                }
                fs::write(root.join("audio.raw"), pcm)?;
                let mut cmd = config::command("ffmpeg.exe");
                cmd.current_dir(&root).args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-f",
                    "f32le",
                    "-ar",
                    "48000",
                    "-ac",
                    &(pairs * 2).to_string(),
                    "-i",
                    "audio.raw",
                    "-filter_complex",
                    "color=s=128x72:r=30:d=7[v]",
                ]);
                // Exercise the same filter thread limits with every mix layout.
                Backend::Amd.direct_filter_threads(&mut cmd);
                map_mixes(&mut cmd, pairs);
                Backend::DesktopCpu.encoder(&mut cmd, &cfg);
                segment_args(&mut cmd);
                let result = cmd.output()?;
                anyhow::ensure!(
                    result.status.success(),
                    "{}",
                    String::from_utf8_lossy(&result.stderr)
                );
                let parts = pin(&read_segments(&root), &root.join("snapshot"))?;
                assert!(parts.len() > 2);
                let output = export(&parts, &root, "Replay", replay_tracks(&cfg))?;
                for track in 0..=usize::from(dual) {
                    let result = config::command("ffmpeg.exe")
                        .args(["-v", "error", "-nostdin", "-i"])
                        .arg(&output)
                        .args([
                            "-map",
                            &format!("0:a:{track}"),
                            "-af",
                            "pan=mono|c0=c0",
                            "-ar",
                            "48000",
                            "-f",
                            "f32le",
                            "-",
                        ])
                        .output()?;
                    anyhow::ensure!(result.status.success(), "decode failed");
                    let samples = result.stdout.as_chunks::<4>().0;
                    let level = |hz: f32| {
                        let (mut x, mut y) = (0f64, 0f64);
                        for (i, s) in samples[24000..72000].iter().enumerate() {
                            let v = f32::from_le_bytes(*s) as f64;
                            x += v * wave(i, hz) as f64;
                            y += v * (std::f64::consts::TAU * hz as f64 * i as f64 / 48000.).cos();
                        }
                        x.hypot(y) / 24000.
                    };
                    let (game, voice, music) = (level(440.), level(920.), level(660.));
                    println!("duck {duck}, dual {dual}, track {track}: desktop {game:.4}, mic {voice:.4}, music {music:.4}");
                    assert!(game > 0.20);
                    assert!(if track == 0 {
                        voice > 0.24
                    } else {
                        voice < 0.003
                    });
                    assert!(if duck {
                        (0.04..0.08).contains(&music)
                    } else {
                        music > 0.16
                    });
                }
                fs::remove_dir_all(&root)?;
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a Windows desktop and FFmpeg"]
    fn monitor_source_smoke() -> Result<()> {
        for m in crate::monitors::enumerate()? {
            let cfg = Config {
                fps: 30,
                ..Default::default()
            };
            let backend = Backend::for_vendor(m.vendor_id);
            let src = Source::new(&m, &cfg);
            for src in [
                src,
                Source {
                    size: (960, 540),
                    ..src
                },
                Source {
                    size: (960, 540),
                    gdi: true,
                    ..src
                },
            ] {
                let mut cmd = config::command("ffmpeg.exe");
                cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
                if src.gdi {
                    cmd.args(["-f", "lavfi", "-i", "anullsrc"]);
                }
                let graph = backend.video(&mut cmd, &m, &cfg, src);
                cmd.args(["-filter_complex", &graph, "-map", "[v]"]);
                backend.encoder(&mut cmd, &cfg);
                cmd.args(["-frames:v", "60", "-progress", "pipe:1", "-f", "null", "-"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = cmd.spawn()?;
                let deadline = Instant::now() + Duration::from_secs(15);
                while child.try_wait()?.is_none() {
                    if Instant::now() > deadline {
                        child.kill()?;
                        child.wait()?;
                        anyhow::bail!("timeout on {:?}", src);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                let out = child.wait_with_output()?;
                println!("{src:?} {backend:?}");
                anyhow::ensure!(
                    out.status.success()
                        && String::from_utf8_lossy(&out.stdout).contains("frame=60"),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Windows Graphics Capture and a desktop"]
    fn window_capture_smoke() -> Result<()> {
        exercise_window(config::WindowMethod::BitBlt)
    }
    #[test]
    #[ignore = "requires Windows Graphics Capture and a desktop"]
    fn game_window_capture_smoke() -> Result<()> {
        exercise_window(config::WindowMethod::GraphicsCapture)
    }
    fn exercise_window(method: config::WindowMethod) -> Result<()> {
        // The WinForms fixture opens two real windows. Never launch them
        // implicitly as part of a general batch of ignored tests.
        anyhow::ensure!(
            std::env::var("XIVREPLAY_INTERACTIVE_QA").as_deref() == Ok("1"),
            "Interactive test may take focus. Use XIVREPLAY_INTERACTIVE_QA=1 on an idle test desktop."
        );
        static FIXTURE: Mutex<()> = Mutex::new(());
        let _exclusive = FIXTURE.lock().unwrap();
        let root = config::data_dir().join("test").join(config::unique());
        fs::create_dir_all(&root)?;
        let fixture=config::command("powershell.exe").args(["-NoProfile","-NonInteractive","-Command",r#"
            Add-Type -AssemblyName System.Windows.Forms
            $f=New-Object Windows.Forms.Form
            $f.Text="xivReplay QA"
            $f.ClientSize=New-Object Drawing.Size(640,360)
            $f.BackColor=[Drawing.Color]::DarkBlue
            $o=New-Object Windows.Forms.Form
            $o.Text="xivReplay QA overlay"
            $o.ClientSize=New-Object Drawing.Size(340,200)
            $o.BackColor=[Drawing.Color]::Red
            $o.StartPosition="Manual"
            $f.add_Shown({
                $o.Location=New-Object Drawing.Point(($f.Left+150),($f.Top+80))
                $o.Show($f)
            })
            $t=New-Object Windows.Forms.Timer
            $t.Interval=40
            $t.add_Tick({$f.BackColor=[Drawing.Color]::FromArgb(20,([DateTime]::Now.Millisecond % 180),110)})
            $t.Start()
            [void]$f.ShowDialog()
        "#]).spawn()?;
        struct Guard(Child);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let pid = fixture.id();
        let _guard = Guard(fixture);
        let start = Instant::now();
        let target = loop {
            if let Some(t) = crate::window::enumerate()
                .into_iter()
                .find(|t| t.pid == pid && t.title == "xivReplay QA")
            {
                break t;
            }
            anyhow::ensure!(start.elapsed().as_secs() < 10, "test window unavailable");
            thread::sleep(Duration::from_millis(100));
        };
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            let dest = CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                windows_sys::w!("Preview test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                800,
                600,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            assert!(!dest.is_null());
            let preview =
                crate::window::Preview::new(dest as usize, &target).expect("register preview");
            let r = eframe::egui::Rect::from_min_size(
                eframe::egui::pos2(16., 40.),
                eframe::egui::vec2(350., 220.),
            );
            assert!(preview.show(r, r.shrink(5.), 1.25));
            drop(preview);
            DestroyWindow(dest);
        }
        let cfg = Config {
            window_mode: true,
            window_method: method,
            window: Some(Box::new(target)),
            desktop_on: false,
            mic_on: false,
            replay_two_tracks: true,
            folder: root.to_string_lossy().into(),
            ..Default::default()
        };
        let m = crate::monitors::enumerate()?.remove(0);
        let mut cmd = config::command("ffmpeg.exe");
        let graph = Backend::Nvidia.video(&mut cmd, &m, &cfg, Source::new(&m, &cfg));
        let hwnd = cfg.window.as_ref().unwrap().hwnd;
        let id = cfg.window.as_ref().unwrap().identity().unwrap();
        assert_eq!(crate::window::restore(&id).unwrap().hwnd, hwnd);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_ne!(hwnd, 0);
        assert!(!args.contains(&"desktop"));
        if cfg.bitblt_window() {
            assert!(args.contains(&format!("hwnd={hwnd}").as_str()));
            assert!(!graph.contains("gfxcapture"));
        } else {
            assert!(graph.starts_with(&format!("gfxcapture=hwnd={hwnd}:")));
        }
        let black = root.join("black.ts");
        let result = config::command("ffmpeg.exe")
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=128x72:r=30:d=1",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-f",
                "mpegts",
            ])
            .arg(&black)
            .output()?;
        anyhow::ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(window_needs_fallback(&black, cfg.window.as_ref().unwrap()));
        let fade = root.join("intro.ts");
        let result = config::command("ffmpeg.exe")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=white:s=128x72:r=30:d=1,fade=in:st=0:d=0.4",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-f",
                "mpegts",
            ])
            .arg(&fade)
            .output()?;
        anyhow::ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!window_needs_fallback(&fade, cfg.window.as_ref().unwrap()));
        let persisted = serde_json::to_string(&cfg)?;
        assert!(!persisted.contains("xivReplay QA"));
        let restored: Config = serde_json::from_str(&persisted)?;
        assert!(restored.window_mode && restored.window.is_none());
        assert!(Session::start(restored, Arc::new(Levels::default())).is_err());
        let mut session = Session::start(cfg, Arc::new(Levels::default()))?;
        let (tx, rx) = mpsc::channel();
        let jobs = Arc::new(AtomicUsize::new(0));
        session.toggle_record(&tx)?;
        thread::sleep(Duration::from_secs(6));
        session.ingest(&tx, &jobs)?;
        println!("{}", session.error_log());
        anyhow::ensure!(session.frame_seen, "no frames");
        assert!(!window_needs_fallback(
            &session.closed.front().unwrap().path,
            session.config.window.as_ref().unwrap()
        ));
        session.request_replay()?;
        session.finish(&tx, &jobs);
        let mut count = 0;
        while count < 2 {
            match rx.recv_timeout(Duration::from_secs(10))? {
                Event::Error(e) => anyhow::bail!("{e}"),
                Event::Saved(path) => {
                    let center = config::command("ffmpeg.exe")
                        .args(["-nostdin", "-v", "error", "-ss", "1", "-i"])
                        .arg(&path)
                        .args([
                            "-an",
                            "-frames:v",
                            "1",
                            "-vf",
                            "crop=80:80,scale=1:1,format=rgb24",
                            "-f",
                            "rawvideo",
                            "-",
                        ])
                        .output()?;
                    println!(
                        "{method:?} center RGB behind red window: {:?}",
                        center.stdout
                    );
                    assert!(
                        center.status.success()
                            && center.stdout.len() == 3
                            && center.stdout[0] < 60
                            && center.stdout[2] > 75
                    );
                    println!("{}", path.display());
                    let result = config::command("ffprobe.exe")
                        .args(["-v", "error", "-show_streams", "-of", "json"])
                        .arg(&path)
                        .output()?;
                    let streams: serde_json::Value = serde_json::from_slice(&result.stdout)?;
                    let streams = streams["streams"].as_array().unwrap();
                    let replay = path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("Replay");
                    assert_eq!(streams.len(), if replay { 3 } else { 2 });
                    assert_eq!(streams[0]["width"], 640);
                    assert_eq!(streams[0]["height"], 360);
                    if replay {
                        assert_eq!(streams[1]["tags"]["handler_name"], "Mic ON");
                        assert_eq!(streams[2]["tags"]["handler_name"], "Mic OFF");
                        assert_eq!(streams[1]["disposition"]["default"], 1);
                        assert_eq!(streams[2]["disposition"]["default"], 0);
                    }
                    count += 1;
                }
                _ => {}
            }
        }
        if method != config::WindowMethod::BitBlt {
            return Ok(());
        }
        // Accelerated rolling-buffer test: reuse one valid TS, advance
        // through 25 minutes of CSV entries and lose one file at minute 20.
        let seed = session.root.join("seed.ts");
        fs::copy(&session.closed.front().unwrap().path, &seed)?;
        session.trim_buffer(0)?;
        let mut csv = fs::OpenOptions::new()
            .append(true)
            .open(session.root.join("segments.csv"))?;
        for n in 0..750 {
            let name = format!("part-{:09}.ts", 1000 + n);
            if n != 600 {
                fs::hard_link(&seed, session.root.join(&name))?;
            }
            writeln!(csv, "{name},{},{}", 2 * n, 2 * n + 2)?;
            if n % 25 == 0 || n == 749 {
                session.ingest(&tx, &jobs)?;
                assert!(session.closed.len() <= 90);
            }
        }
        drop(csv);
        assert_eq!(session.closed.len(), 90);
        assert_eq!(session.status().buffered, 180.);
        assert_eq!(session.closed.back().unwrap().end, 1498.);
        assert_eq!(session.buffer_bytes, 90 * fs::metadata(&seed)?.len());
        println!(
            "25 min accelerated, missing segment at 20 min, {}s retained",
            session.status().buffered
        );
        let cfg = session.config.clone();
        drop(session);
        let engine = Engine::start(Arc::new(Levels::default()));
        engine.commands.send(Command::Record(cfg.clone()))?;
        let hwnd = cfg.window.as_ref().unwrap().hwnd;
        let id = cfg.window.as_ref().unwrap().identity().unwrap();
        assert_eq!(crate::window::restore(&id).unwrap().hwnd, hwnd);
        let wait = |predicate: &dyn Fn(&Status) -> bool| -> Result<Status> {
            let until = Instant::now() + Duration::from_secs(17);
            loop {
                let current = engine.status();
                if predicate(&current) {
                    return Ok(current);
                }
                anyhow::ensure!(
                    Instant::now() < until,
                    "State timeout: buffered={} recorded={} active={} recovering={}",
                    current.buffered,
                    current.recorded,
                    current.active,
                    current.recovering
                );
                if let Ok(Event::Error(e)) = engine.events.recv_timeout(Duration::from_millis(40)) {
                    anyhow::bail!("{e}");
                }
            }
        };
        let saved_duration = || -> Result<f64> {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                anyhow::ensure!(Instant::now() < deadline, "Save timeout");
                match engine.events.recv_timeout(Duration::from_millis(100)) {
                    Ok(Event::Error(e)) => anyhow::bail!("{e}"),
                    Ok(Event::Saved(path)) => {
                        let output = config::command("ffmpeg.exe")
                            .args(["-nostdin", "-v", "error", "-xerror", "-i"])
                            .arg(&path)
                            .args(["-map", "0", "-f", "null", "-"])
                            .output()?;
                        anyhow::ensure!(
                            output.status.success(),
                            "{}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                        let probe = config::command("ffprobe.exe")
                            .args([
                                "-v",
                                "error",
                                "-show_entries",
                                "stream=duration",
                                "-of",
                                "csv=p=0",
                            ])
                            .arg(&path)
                            .output()?;
                        let times: Vec<f64> = String::from_utf8(probe.stdout)?
                            .lines()
                            .map(|s| s.trim().parse::<f64>().unwrap())
                            .collect();
                        println!("{} {times:?}", path.display());
                        assert!(times.iter().all(|d| (d - times[0]).abs() < 0.45));
                        return Ok(times[0]);
                    }
                    _ => {}
                }
            }
        };
        engine.commands.send(Command::Buffer(cfg.clone()))?;
        let initial = wait(&|s| s.recording && s.buffered >= 3.9)?;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            ShowWindowAsync, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
        };
        unsafe {
            ShowWindowAsync(hwnd as _, SW_SHOWMINNOACTIVE);
        }
        let paused = wait(&|s| s.paused && s.buffering && s.recording)?;
        assert!(paused.buffered >= initial.buffered);
        engine.commands.send(Command::Replay)?;
        assert!(saved_duration()? >= initial.buffered - 0.2);
        thread::sleep(Duration::from_secs(21));
        let held = engine.status();
        assert!(
            held.paused && held.buffered == paused.buffered,
            "paused={} hidden={} buffered={} expected={} recovering={}",
            held.paused,
            cfg.window.as_ref().unwrap().hidden(),
            held.buffered,
            paused.buffered,
            held.recovering
        );
        unsafe {
            ShowWindowAsync(hwnd as _, SW_SHOWNOACTIVATE);
        }
        let restored =
            wait(&|s| !s.recovering && s.recording && s.buffered >= paused.buffered + 1.9)?;
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::*;
            anyhow::ensure!(
                SetWindowPos(
                    hwnd as _,
                    std::ptr::null_mut(),
                    0,
                    0,
                    793,
                    483,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOZORDER
                ) != 0
            );
        }
        wait(&|s| s.recording && s.recovering)?;
        wait(&|s| s.recording && !s.recovering && s.buffered >= restored.buffered + 1.9)?;
        for _ in 0..2 {
            let prev = engine.status().buffered;
            engine.commands.send(Command::SimulateDisplayLoss)?;
            let lost = wait(&|s| s.recovering)?;
            assert!(lost.buffered >= prev && lost.recording);
            engine.commands.send(Command::Replay)?;
            assert!(saved_duration()? >= prev - 0.2);
            wait(&|s| s.recording && !s.recovering && s.buffered >= prev + 1.9)?;
        }
        engine.commands.send(Command::Replay)?;
        assert!(saved_duration()? > restored.buffered + 3.);
        engine.commands.send(Command::Record(cfg.clone()))?;
        assert!(saved_duration()? > restored.buffered + 3.);
        engine.commands.send(Command::Buffer(cfg.clone()))?;
        wait(&|s| !s.active && !s.buffering)?;
        engine.commands.send(Command::Record(cfg.clone()))?;
        thread::sleep(Duration::from_secs(4));
        assert!(engine.status().recording);
        drop(_guard);
        let end = Instant::now() + Duration::from_secs(10);
        let mut saved = false;
        while Instant::now() < end {
            if let Ok(Event::Saved(_)) = engine.events.recv_timeout(Duration::from_millis(100)) {
                saved = true;
                break;
            }
        }
        assert!(saved && !engine.status().active && !engine.status().recovering);
        assert!(Session::start(cfg, Arc::new(Levels::default())).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires a Windows desktop and 7 minutes of capture"]
    fn long_recording_restores_cadence_after_audio_stall() -> Result<()> {
        check_long_recording(false)
    }

    #[test]
    #[ignore = "7 minutes of synthetic frames and silent PCM, no desktop or microphone"]
    fn synthetic_long_recording_after_stall() -> Result<()> {
        check_long_recording(true)
    }

    fn check_long_recording(synthetic: bool) -> Result<()> {
        let root = config::data_dir().join("test").join(config::unique());
        let mut cfg = Config {
            seconds: 300,
            replay_music_duck: true,
            folder: root.to_string_lossy().to_string(),
            ..Config::default()
        };
        let levels = Arc::new(Levels::default());
        if synthetic {
            let monitor = crate::monitors::enumerate()?.remove(0);
            cfg.adapter = monitor.adapter;
            cfg.output = monitor.output;
            cfg.quality = crate::quality::Quality::Custom;
            cfg.mbps = 3;
            cfg.mic_on = false;
            cfg.desktop_on = false;
            cfg.replay_two_tracks = true;
            levels.synthetic_video.store(true, Ordering::Relaxed);
        }
        levels.set(0.8, 0.8);
        let mut session = Session::start(cfg, levels.clone())?;
        let (tx, rx) = mpsc::channel();
        let jobs = Arc::new(AtomicUsize::new(0));
        session.buffering = synthetic;
        session.toggle_record(&tx)?;
        let start = Instant::now();
        let mut baseline = None;
        let mut injected = false;
        let mut report_at = 30;
        while start.elapsed() < Duration::from_secs(430) {
            session.ingest(&tx, &jobs)?;
            anyhow::ensure!(
                session.child.try_wait()?.is_none(),
                "{}",
                session.error_log()
            );
            let secs = start.elapsed().as_secs();
            if !injected && secs >= 366 {
                levels.stall_ms.store(520, Ordering::Relaxed);
                injected = true;
            }
            if secs >= report_at {
                let frames = session.progress.frames.load(Ordering::Relaxed);
                let dup = session.progress.duplicates.load(Ordering::Relaxed);
                println!(
                    "{secs}s frames={frames} repeated={dup}, segments={}",
                    session.recording.as_ref().unwrap().segments.len()
                );
                if secs >= 375 && baseline.is_none() {
                    baseline = Some((frames, dup));
                    if synthetic {
                        session.request_replay()?;
                    }
                }
                if secs >= 420 {
                    let (prior, repeats) = baseline.context("Missing recovery stats")?;
                    anyhow::ensure!(
                        frames - prior > 2300 && (dup - repeats) * 10 < frames - prior,
                        "sustained frame duplication"
                    );
                }
                report_at = match report_at {
                    360 => 375,
                    375 => 390,
                    n => n + 30,
                };
            }
            thread::sleep(Duration::from_millis(100));
        }
        if synthetic {
            assert!((299.0..=302.1).contains(&session.status().buffered));
        }
        session.finish(&tx, &jobs);
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut saved_replay = !synthetic;
        let mut saved_recording = false;
        while !saved_replay || !saved_recording {
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(Event::Error(e)) => anyhow::bail!("{e}"),
                Ok(Event::Saved(file)) => {
                    let probe = config::command("ffprobe.exe")
                        .args(["-v", "error", "-show_streams", "-of", "json"])
                        .arg(&file)
                        .output()?;
                    let info: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
                    let duration = |i: usize| -> Result<f64> {
                        Ok(info["streams"][i]["duration"]
                            .as_str()
                            .context("missing stream")?
                            .parse()?)
                    };
                    let (v, a) = (duration(0)?, duration(1)?);
                    println!("Saved {}, video {v}, audio {a}", file.display());
                    if file
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("Replay-")
                    {
                        anyhow::ensure!(
                            (299.0..302.5).contains(&v)
                                && (v - a).abs() < 0.2
                                && (v - duration(2)?).abs() < 0.2,
                            "Replay A/V mismatch"
                        );
                        saved_replay = true;
                    } else {
                        anyhow::ensure!(
                            (425.0..435.0).contains(&v) && (v - a).abs() < 0.2,
                            "Recording A/V mismatch"
                        );
                        saved_recording = true;
                    }
                }
                _ => {}
            }
            anyhow::ensure!(Instant::now() < deadline, "export timeout");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a Windows desktop and FFmpeg"]
    fn early_replay_survives_immediate_buffer_disable() -> Result<()> {
        let monitor = crate::monitors::enumerate()?.remove(0);
        let folder = config::data_dir().join("test").join(config::unique());
        let cfg = Config {
            adapter: monitor.adapter,
            output: monitor.output,
            desktop_on: false,
            mic_on: false,
            folder: folder.to_string_lossy().into_owned(),
            ..Config::default()
        };
        let engine = Engine::start(Arc::new(Levels::default()));
        engine.commands.send(Command::Buffer(cfg.clone()))?;
        engine.commands.send(Command::Replay)?;
        engine.commands.send(Command::Buffer(cfg))?;
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut saved = None;
        while saved.is_none() || engine.status().active {
            match engine.events.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Error(error)) => anyhow::bail!("{error}"),
                Ok(Event::Saved(path)) => saved = Some(path),
                _ => {}
            }
            anyhow::ensure!(Instant::now() < deadline, "Early replay did not finish");
        }
        drop(engine);
        let result = config::command("ffmpeg.exe")
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(saved.unwrap())
            .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
            .output()?;
        anyhow::ensure!(
            result.status.success() && result.stderr.is_empty(),
            "Invalid early clip"
        );
        Ok(())
    }

    #[test]
    fn windows_cleanup_retries_a_locked_fragment_and_tolerates_missing_files() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("replay-lock-{}.ts", config::unique()));
        let locked = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(&path)?;
        let mut cleanup = DeferredDeletes::default();
        cleanup.remove(path.clone())?;
        assert_eq!(cleanup.0.len(), 1);
        drop(locked);
        cleanup.retry()?;
        assert!(!path.try_exists()?);
        cleanup.remove(path)?;
        assert!(cleanup.0.is_empty());
        Ok(())
    }

    #[test]
    fn failed_snapshot_removes_only_its_own_partial_links() -> Result<()> {
        let root = std::env::temp_dir().join(format!("replay-rollback-{}", config::unique()));
        fs::create_dir(&root)?;
        let first = root.join("first.ts");
        fs::write(&first, b"preserve me")?;
        let segments = [first.clone(), root.join("missing.ts")].map(|path| Segment {
            path,
            start: 0.0,
            end: 2.0,
            bytes: 0,
        });
        let job = root.join("snapshot");
        assert!(pin(&segments, &job).is_err());
        assert!(!job.try_exists()?);
        assert_eq!(fs::read(&first)?, b"preserve me");
        fs::create_dir(&job)?;
        fs::write(job.join("clip-000000000.ts"), b"existing")?;
        assert!(pin(&segments, &job).is_err());
        assert_eq!(fs::read(job.join("clip-000000000.ts"))?, b"existing");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires a hardware video encoder, synthetic frames and silent PCM"]
    fn encoder_startup_failure_falls_back_and_keeps_recording() -> Result<()> {
        let monitor = crate::monitors::enumerate()?.remove(0);
        anyhow::ensure!(
            matches!(monitor.vendor_id, 0x1002 | 0x10de | 0x8086),
            "Expected a supported GPU"
        );
        let folder = config::data_dir().join("test").join(config::unique());
        let cfg = Config {
            adapter: monitor.adapter,
            output: monitor.output,
            desktop_on: false,
            mic_on: false,
            folder: folder.to_string_lossy().into_owned(),
            ..Config::default()
        };
        let levels = Arc::new(Levels::default());
        levels.synthetic_video.store(true, Ordering::Relaxed);
        let mut source = Source::new(&monitor, &cfg);
        source.select_conversion(Backend::for_vendor(monitor.vendor_id), &monitor, &cfg);
        let stock_amd =
            source.amd == AmdConversion::Shader && config::amd_capture_command().is_some();
        let engine = Engine::start(levels);
        engine.commands.send(Command::Record(cfg.clone()))?;
        engine.commands.send(Command::SimulateEncoderFailure)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw_recovery = false;
        loop {
            let status = engine.status();
            saw_recovery |= status.recovering;
            let expected = if stock_amd {
                status.encoder_label == Backend::Amd.label()
            } else {
                [Backend::DesktopCpu.label(), Backend::NvidiaNv12.label()]
                    .contains(&status.encoder_label)
            };
            if expected
                && saw_recovery
                && !status.recovering
                && status.recording
                && !status.connecting
            {
                break;
            }
            if let Ok(Event::Error(error)) = engine.events.recv_timeout(Duration::from_millis(100))
            {
                anyhow::bail!("{error}");
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "Encoder fallback did not keep the recording"
            );
        }
        engine.commands.send(Command::Record(cfg))?;
        loop {
            match engine.events.recv_timeout(Duration::from_millis(100)) {
                Ok(Event::Saved(path)) => {
                    let result = config::command("ffmpeg.exe")
                        .args(["-v", "error", "-i"])
                        .arg(path)
                        .args(["-f", "null", "-"])
                        .output()?;
                    anyhow::ensure!(
                        result.status.success() && result.stderr.is_empty(),
                        "Invalid recording after fallback"
                    );
                    return Ok(());
                }
                Ok(Event::Error(error)) => anyhow::bail!("{error}"),
                _ => {}
            }
            anyhow::ensure!(Instant::now() < deadline, "Encoder fallback clip timed out");
        }
    }

    #[test]
    #[ignore = "requires a Windows desktop and FFmpeg"]
    fn repeated_dxgi_loss_reopens_same_monitor_and_saves_replay() -> Result<()> {
        let monitor = crate::monitors::enumerate()?.remove(0);
        let cfg = Config {
            adapter: monitor.adapter,
            output: monitor.output,
            desktop_on: false,
            mic_on: false,
            folder: config::data_dir()
                .join("test")
                .join(config::unique())
                .to_string_lossy()
                .into(),
            ..Config::default()
        };
        let engine = Engine::start(Arc::new(Levels::default()));
        engine.commands.send(Command::Buffer(cfg))?;
        engine.commands.send(Command::SimulateDisplayLoss)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut interrupted_restart = false;
        let mut requested = false;
        loop {
            let current = engine.status();
            if current.active && current.recovering && !interrupted_restart {
                engine.commands.send(Command::SimulateDisplayLoss)?;
                interrupted_restart = true;
            }
            if interrupted_restart && current.buffered >= 2.0 && !requested {
                engine.commands.send(Command::Replay)?;
                requested = true;
            }
            match engine.events.recv_timeout(Duration::from_millis(50)) {
                Ok(Event::Error(error)) => anyhow::bail!("{error}"),
                Ok(Event::Saved(path)) => {
                    let decoded = config::command("ffmpeg.exe")
                        .args(["-v", "error", "-nostdin", "-i"])
                        .arg(path)
                        .args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-"])
                        .output()?;
                    anyhow::ensure!(decoded.status.success() && decoded.stderr.is_empty());
                    return Ok(());
                }
                _ => {}
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "No clip after two display interruptions"
            );
        }
    }

    #[test]
    #[ignore = "requires a Windows desktop, WASAPI and an AMD encoder"]
    fn desktop_loss_restarts_the_buffer_even_if_the_microphone_is_missing() -> Result<()> {
        let monitor = crate::monitors::enumerate()?.remove(0);
        let folder = config::data_dir().join("test").join(config::unique());
        let cfg = Config {
            adapter: monitor.adapter,
            output: monitor.output,
            fps: 30,
            mic: Some("xivReplay test: missing microphone".into()),
            folder: folder.to_string_lossy().into_owned(),
            ..Config::default()
        };
        let levels = Arc::new(Levels::default());
        levels.set(cfg.desktop_gain, cfg.mic_gain);
        let engine = Engine::start(levels);
        engine.commands.send(Command::Buffer(cfg))?;
        let mut microphone_warning = false;
        let mut display_warning = false;
        let mut await_state = |check: &dyn Fn(&Status) -> bool| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                while let Ok(event) = engine.events.try_recv() {
                    match event {
                        Event::Error(error) => anyhow::bail!("{error}"),
                        Event::Warning(message) | Event::Info(message) => {
                            microphone_warning |= message.contains("Микрофон");
                            display_warning |= message.contains("Восстанавливаю буфер");
                        }
                        _ => {}
                    }
                }
                if check(&engine.status()) {
                    return Ok(());
                }
                anyhow::ensure!(Instant::now() < deadline, "Capture state timed out");
                thread::sleep(Duration::from_millis(50));
            }
        };
        await_state(&|s| s.buffered >= 2.0)?;
        engine.commands.send(Command::SimulateDisplayLoss)?;
        await_state(&|s| s.recovering && s.buffering)?;
        await_state(&|s| {
            s.active && !s.recovering && s.buffered >= 2.0 && s.audio_unavailable == (false, true)
        })?;
        anyhow::ensure!(
            microphone_warning && display_warning,
            "Expected both fault reports"
        );
        engine.commands.send(Command::Replay)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let saved = loop {
            match engine.events.recv_timeout(Duration::from_millis(150)) {
                Ok(Event::Saved(path)) => break path,
                Ok(Event::Error(error)) => anyhow::bail!("{error}"),
                _ => {}
            }
            anyhow::ensure!(Instant::now() < deadline, "Replay save timed out");
        };
        let probe = config::command("ffprobe.exe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "csv=p=0",
            ])
            .arg(saved)
            .output()?;
        let streams = String::from_utf8_lossy(&probe.stdout);
        anyhow::ensure!(
            probe.status.success() && streams.contains("video") && streams.contains("audio"),
            "Missing video or audio track: {streams}"
        );
        Ok(())
    }
    #[test]
    fn partial_buffer_can_be_saved_before_ten_minutes_and_float_boundary_is_stable() {
        let q: VecDeque<_> = (0..91)
            .map(|i| Segment {
                path: PathBuf::from(format!("part-{i:09}.ts")),
                start: if i == 0 {
                    0.0
                } else {
                    i as f64 * 2.0 + 0.021333
                },
                end: (i + 1) as f64 * 2.0 + 0.021333,
                bytes: 0,
            })
            .collect();
        assert_eq!(retained(&q, 180.0).len(), 90);
        assert_eq!(retained(&q, 600.0).len(), 91);
    }
    #[test]
    fn buffer_keeps_only_overlapping_segments() {
        let q = (0..100)
            .map(|i| Segment {
                path: PathBuf::from(format!("part-{i:09}.ts")),
                start: i as f64 * 2.0,
                end: (i + 1) as f64 * 2.0,
                bytes: 0,
            })
            .collect();
        let r = retained(&q, 180.0);
        assert_eq!(r.len(), 90);
        assert_eq!(r[0].start, 20.0);
        assert_eq!(r.last().unwrap().end, 200.0);
    }
    #[test]
    fn incomplete_csv_and_foreign_paths_are_ignored() {
        let root = std::env::temp_dir().join(format!("replay-test-{}", config::unique()));
        fs::create_dir_all(&root).unwrap();
        let manifest = root.join("segments.csv");
        let partial = "part-000000000.ts,0,2\n../other.ts,2,4\npart-000000001.ts,2,NaN\npart-000000002.ts,4,6";
        fs::write(&manifest, partial).unwrap();
        let s = read_segments(&root);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].end, 2.0);
        let offset = manifest_lines(partial).map(str::len).sum::<usize>() as u64;
        fs::OpenOptions::new()
            .append(true)
            .open(&manifest)
            .unwrap()
            .write_all(b"\npart-000000003.ts,6,8\n")
            .unwrap();
        let delta = manifest_delta(&manifest, offset).unwrap();
        let ends: Vec<_> = manifest_lines(&delta)
            .filter_map(|line| parse_segment(&root, line).map(|segment| segment.end))
            .collect();
        assert_eq!(ends, [6.0, 8.0]);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn pinned_clip_survives_buffer_pruning() {
        let root = std::env::temp_dir().join(format!("replay-pin-{}", config::unique()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("part-000000000.ts");
        fs::write(&path, b"video fragment").unwrap();
        let snapshot = pin(
            &[Segment {
                path: path.clone(),
                start: 0.0,
                end: 2.0,
                bytes: 0,
            }],
            &root.join("job"),
        )
        .unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(fs::read(&snapshot[0].path).unwrap(), b"video fragment");
        fs::remove_dir_all(root).unwrap();
    }
}
