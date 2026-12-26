use crate::{
    app_audio::{Ducking, SplitCapture},
    config::Config,
};
use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    collections::VecDeque,
    io::{self, ErrorKind, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Levels {
    inputs: Mutex<std::sync::Weak<Inputs>>,
    #[cfg(test)]
    pub stall_ms: AtomicU32,
    #[cfg(test)]
    pub synthetic_video: AtomicBool,
    pub desktop_gain: AtomicU32,
    pub mic_gain: AtomicU32,
    pub desktop_peak: AtomicU32,
    pub mic_peak: AtomicU32,
    pub mic_denoise: AtomicBool,
    pub duck_status: AtomicU32,
}
impl Levels {
    fn inputs(&self, cfg: &Config) -> Result<Arc<Inputs>> {
        let mut slot = self.inputs.lock().unwrap();
        if let Some(inputs) = slot.upgrade().filter(|i| i.matches(cfg)) {
            *inputs.used.lock().unwrap() = Instant::now();
            return Ok(inputs);
        }
        let inputs = Inputs::start(cfg)?;
        *slot = Arc::downgrade(&inputs);
        Ok(inputs)
    }

    pub fn preview(&self, cfg: &Config) -> (f32, f32, (bool, bool)) {
        if !cfg.desktop_on && !cfg.mic_on {
            return (0., 0., (false, false));
        }
        let Ok(inputs) = self.inputs(cfg) else {
            return (0., 0., (cfg.desktop_on, cfg.mic_on));
        };
        // Old preview warnings must not pop up when a recording starts later.
        // Leave the active mixer's events alone during UI status transitions.
        if inputs.desktop.lock().unwrap().meter_only {
            for _ in inputs.notices.lock().unwrap().try_iter() {}
        }
        let peak = |queue: &Queue| queue.lock().unwrap().meter();
        (
            peak(&inputs.desktop) * cfg.desktop_gain,
            peak(&inputs.mic) * cfg.mic_gain,
            inputs.unavailable(),
        )
    }

    pub fn set(&self, desktop: f32, mic: f32) {
        self.desktop_gain
            .store(desktop.to_bits(), Ordering::Relaxed);
        self.mic_gain.store(mic.to_bits(), Ordering::Relaxed);
    }
}
pub(crate) const BLOCK: usize = 480;
pub(crate) const TICK: Duration = Duration::from_millis(10);
pub(crate) const MAX_QUEUED: usize = 8 * BLOCK;
const PRIME_TIMEOUT: Duration = Duration::from_millis(25);
type Frame = [f32; 2];
pub(crate) type Stereo = [Frame; BLOCK];
type Queue = Arc<Mutex<PcmBuffer>>;

/// Short jitter buffer. The producer queues real packets and the mixer alone
/// decides which samples or silence belong in each 10 ms output block.
#[derive(Default)]
pub(crate) struct PcmBuffer {
    frames: VecDeque<Frame>,
    primed: bool,
    meter_only: bool,
    peak: f32,
    last_packet: Option<Instant>,
    arrived_at: Option<Instant>,
}

impl PcmBuffer {
    pub(crate) fn push(&mut self, frames: &[Frame], now: Instant) {
        if frames.is_empty() {
            return;
        }
        self.last_packet = Some(now);
        if self.meter_only {
            for [l, r] in frames {
                self.peak = self.peak.max(l.abs()).max(r.abs());
            }
            return;
        }
        if self.frames.capacity() == 0 {
            self.frames.reserve_exact(MAX_QUEUED);
        }
        if self.frames.is_empty() {
            self.arrived_at = Some(now);
        }
        let frames = &frames[frames.len().saturating_sub(MAX_QUEUED)..];
        let excess = (self.frames.len() + frames.len()).saturating_sub(MAX_QUEUED);
        self.frames.drain(..excess);
        self.frames.extend(frames);
    }

    pub(crate) fn read(&mut self, output: &mut Stereo, now: Instant) -> bool {
        if self.frames.is_empty() {
            self.primed = false;
            self.arrived_at = None;
            output.fill([0.0; 2]);
            return false;
        }
        if self.primed && self.frames.len() < BLOCK {
            self.primed = false;
            self.arrived_at = Some(now);
        }
        let waiting = self
            .arrived_at
            .is_some_and(|arrival| now.saturating_duration_since(arrival) < PRIME_TIMEOUT);
        if !self.primed && self.frames.len() < 2 * BLOCK && waiting {
            output.fill([0.0; 2]);
            return false;
        }
        self.primed = true;
        let count = self.frames.len().min(BLOCK);
        let (first, second) = self.frames.as_slices();
        let first = &first[..first.len().min(count)];
        output[..first.len()].copy_from_slice(first);
        output[first.len()..count].copy_from_slice(&second[..count - first.len()]);
        output[count..].fill([0.0; 2]);
        self.frames.drain(..count);
        true
    }

    fn meter(&mut self) -> f32 {
        let peak = self.peak;
        self.peak *= 0.62;
        peak
    }

    fn set_meter_only(&mut self, value: bool) {
        self.clear();
        self.peak = 0.;
        self.meter_only = value;
    }

    pub(crate) fn clear(&mut self) {
        self.frames.clear();
        self.primed = false;
        self.arrived_at = None;
    }
}

struct MicDenoiser {
    state: Option<Box<nnnoiseless::DenoiseState<'static>>>,
    input: [f32; BLOCK],
    output: [f32; BLOCK],
}
impl MicDenoiser {
    fn new() -> Self {
        Self {
            state: None,
            input: [0.0; BLOCK],
            output: [0.0; BLOCK],
        }
    }
    fn process(&mut self, samples: &mut [f32; BLOCK], filter: bool, detect_voice: bool) -> bool {
        if !filter && !detect_voice {
            self.state = None;
            return false;
        }
        let mut energy = 0.0;
        for (out, sample) in self.input.iter_mut().zip(samples.iter()) {
            *out = sample.clamp(-1.0, 1.0) * 32768.0;
            energy += *out * *out;
        }
        let audible = energy >= BLOCK as f32 * 45.0 * 45.0;
        if !filter && !audible {
            return false;
        }
        let state = self
            .state
            .get_or_insert_with(nnnoiseless::DenoiseState::new);
        let probability = state.process_frame(&mut self.output, &self.input);
        if filter {
            for (sample, out) in samples.iter_mut().zip(self.output.iter()) {
                *sample = (*out / 32768.0).clamp(-1.0, 1.0);
            }
        }
        detect_voice && audible && probability >= 0.58
    }
}
// RNNoise can miss quiet, already compressed chat audio. Only the
// isolated chat process may trigger this fallback, never the game or mic.
#[derive(Default)]
struct ChatActivity(u16);
impl ChatActivity {
    fn update(&mut self, samples: &[f32; BLOCK], speech: bool) -> bool {
        let energy = samples.iter().map(|x| x * x).sum::<f32>();
        let signal = energy >= BLOCK as f32 * 0.0007_f32.powi(2);
        self.0 = ((self.0 << 1) | u16::from(signal)) & 0x3ff;
        speech || self.0.count_ones() >= 7
    }
}

pub fn devices(input: bool) -> Vec<String> {
    let host = cpal::default_host();
    let ds = if input {
        host.input_devices()
    } else {
        host.output_devices()
    };
    ds.map(|ds| ds.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}
fn capture(
    input: bool,
    selected: &Option<String>,
    queue: Queue,
    errors: std::sync::mpsc::Sender<String>,
) -> Result<(cpal::Stream, Option<String>)> {
    let host = cpal::default_host();
    let device = if let Some(name) = selected {
        let mut ds = if input {
            host.input_devices()?
        } else {
            host.output_devices()?
        };
        ds.find(|d| d.name().ok().as_ref() == Some(name))
            .with_context(|| format!("Устройство недоступно: {name}"))?
    } else {
        if input {
            host.default_input_device()
        } else {
            host.default_output_device()
        }
        .context("Нет звукового устройства по умолчанию")?
    };
    let supported = if input {
        device.default_input_config()?
    } else {
        device.default_output_config()?
    };
    let config: cpal::StreamConfig = supported.clone().into();
    let err = move |e| {
        let _ = errors.send(format!("Ошибка аудиоустройства: {e}"));
    };
    // An output endpoint opened as an input is WASAPI loopback in CPAL.
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build::<f32>(&device, &config, queue, err)?,
        cpal::SampleFormat::U8 => build::<u8>(&device, &config, queue, err)?,
        cpal::SampleFormat::I16 => build::<i16>(&device, &config, queue, err)?,
        cpal::SampleFormat::I32 => build::<i32>(&device, &config, queue, err)?,
        cpal::SampleFormat::I64 => build::<i64>(&device, &config, queue, err)?,
        cpal::SampleFormat::U16 => build::<u16>(&device, &config, queue, err)?,
        f => anyhow::bail!("Неподдерживаемый формат аудио: {f:?}"),
    };
    stream.play()?;
    Ok((stream, device.name().ok()))
}
fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    queue: Queue,
    err: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = config.channels as usize;
    let rate = config.sample_rate.0 as usize;
    anyhow::ensure!(
        channels > 0 && (1_000..=768_000).contains(&rate),
        "Некорректный формат аудиоустройства"
    );
    let step = rate as f64 / 48_000.0;
    let source_limit = MAX_QUEUED * rate / 48_000;
    let mut phase = 0.0f64;
    let mut previous = [0.0f32; 2];
    let mut initialized = false;
    let mut pending = Vec::with_capacity(MAX_QUEUED);
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            let input = data.chunks_exact(channels);
            let skipped = input.len().saturating_sub(source_limit);
            let estimated = ((input.len() - skipped) * 48_000)
                .div_ceil(rate)
                .min(MAX_QUEUED);
            let excess = (pending.len() + estimated).saturating_sub(MAX_QUEUED);
            pending.drain(..excess);
            if skipped > 0 {
                phase = 0.0;
                initialized = false;
            }
            let input = input.skip(skipped).map(|frame| {
                [
                    clean_sample(frame[0].to_sample::<f32>()),
                    clean_sample(frame[usize::from(channels > 1)].to_sample::<f32>()),
                ]
            });
            if rate == 48_000 {
                pending.extend(input);
            } else {
                for current in input {
                    if !initialized {
                        previous = current;
                        initialized = true;
                    }
                    while phase < 1.0 {
                        let f = phase as f32;
                        pending.push([
                            previous[0] + (current[0] - previous[0]) * f,
                            previous[1] + (current[1] - previous[1]) * f,
                        ]);
                        phase += step;
                    }
                    phase -= 1.0;
                    previous = current;
                }
            }
            // Conversion and resampling happen outside the lock. If the mixer is
            // copying a block now, carry this (bounded) packet into the next callback.
            if let Ok(mut queue) = queue.try_lock() {
                queue.push(&pending, Instant::now());
                pending.clear();
            }
        },
        err,
        None,
    )?)
}
pub(crate) fn clean_sample(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}
struct Source {
    input: bool,
    label: &'static str,
    selected: Option<String>,
    queue: Queue,
    stream: Option<(cpal::Stream, std::sync::mpsc::Receiver<String>)>,
    retry_at: Option<Instant>,
    interrupted: bool,
    opened: Instant,
    next_check: Instant,
    device: Option<String>,
}

impl Source {
    fn new(input: bool, enabled: bool, selected: Option<String>, queue: Queue) -> Self {
        Self {
            input,
            label: if input {
                "Микрофон"
            } else {
                "Звук компьютера"
            },
            selected,
            queue,
            device: None,
            opened: Instant::now(),
            next_check: Instant::now(),
            stream: None,
            retry_at: enabled.then(Instant::now),
            interrupted: false,
        }
    }

    fn update(&mut self, notices: &std::sync::mpsc::Sender<(bool, String)>) {
        if let Some((_, rx)) = &self.stream {
            let now = Instant::now();
            let error = match rx.try_recv() {
                Ok(error) => Some(error),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some("Аудиопоток закрыт".into())
                }
                Err(_)
                    if self.input
                        && mic_stalled(
                            self.opened,
                            self.queue.lock().unwrap().last_packet,
                            now,
                        ) =>
                {
                    Some("Нет пакетов от микрофона".into())
                }
                _ => None,
            };
            let mut changed = false;
            if error.is_none() && self.selected.is_none() && now >= self.next_check {
                self.next_check = now + Duration::from_secs(2);
                let host = cpal::default_host();
                let default = if self.input {
                    host.default_input_device()
                } else {
                    host.default_output_device()
                };
                changed = default
                    .and_then(|d| d.name().ok())
                    .is_some_and(|name| Some(name) != self.device);
            }
            if error.is_none() && !changed {
                return;
            }
            self.stream.take();
            self.queue.lock().unwrap().clear();
            if let Some(error) = error {
                self.interrupt(error, notices);
            } else {
                let _ = notices.send((false, format!("{} — смена устройства Windows", self.label)));
            }
            self.retry_at = Some(Instant::now());
        }
        if self.retry_at.is_none_or(|when| Instant::now() < when) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        match capture(self.input, &self.selected, self.queue.clone(), tx) {
            Ok((stream, device)) => {
                self.opened = Instant::now();
                self.next_check = self.opened + Duration::from_secs(2);
                self.device = device;
                self.stream = Some((stream, rx));
                self.retry_at = None;
                if std::mem::take(&mut self.interrupted) {
                    let _ = notices.send((false, format!("{} снова записывается", self.label)));
                }
            }
            Err(error) => self.interrupt(format!("{error:#}"), notices),
        }
    }

    fn interrupt(&mut self, error: String, notices: &std::sync::mpsc::Sender<(bool, String)>) {
        self.retry_at = Some(Instant::now() + Duration::from_secs(3));
        if !std::mem::replace(&mut self.interrupted, true) {
            let _ = notices.send((
                true,
                format!(
                    "{} временно недоступен: {error}. Повторяю подключение.",
                    self.label
                ),
            ));
        }
    }
}

// Silence still produces microphone packets. A silent WASAPI loopback
// endpoint, on the other hand, may legitimately deliver no packets at all.
fn mic_stalled(opened: Instant, packet: Option<Instant>, now: Instant) -> bool {
    now.saturating_duration_since(packet.unwrap_or(opened).max(opened)) >= Duration::from_secs(4)
}

// One owner for CPAL streams. Opening and reconnecting an endpoint must never
// block the 10 ms mixer. Preview and FFmpeg use the same device handles.
struct Inputs {
    cfg: Config,
    desktop: Queue,
    mic: Queue,
    missing: AtomicU32,
    used: Mutex<Instant>,
    notices: Mutex<std::sync::mpsc::Receiver<(bool, String)>>,
}

impl Inputs {
    fn matches(&self, cfg: &Config) -> bool {
        self.cfg.desktop_on == cfg.desktop_on
            && self.cfg.mic_on == cfg.mic_on
            && self.cfg.desktop == cfg.desktop
            && self.cfg.mic == cfg.mic
    }

    fn start(cfg: &Config) -> Result<Arc<Self>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let meter = || {
            Arc::new(Mutex::new(PcmBuffer {
                meter_only: true,
                ..Default::default()
            }))
        };
        let inputs = Arc::new(Self {
            cfg: cfg.clone(),
            desktop: meter(),
            mic: meter(),
            used: Mutex::new(Instant::now()),
            missing: AtomicU32::new(0),
            notices: Mutex::new(rx),
        });
        // Disabled sources cannot reconnect during this session. Keep the
        // normal PCM clock, but don't start a device watcher just for silence.
        if !cfg.desktop_on && !cfg.mic_on {
            return Ok(inputs);
        }
        let mut state = inputs.clone();
        thread::Builder::new()
            .name("replay-inputs".into())
            .spawn(move || {
                let mut desktop = Source::new(
                    false,
                    state.cfg.desktop_on,
                    state.cfg.desktop.clone(),
                    state.desktop.clone(),
                );
                let mut mic = Source::new(
                    true,
                    state.cfg.mic_on,
                    state.cfg.mic.clone(),
                    state.mic.clone(),
                );
                loop {
                    // An active Audio holds a strong reference. Preview renews a
                    // short lease so a hidden UI cannot keep the microphone open.
                    if Arc::strong_count(&state) == 1
                        && state.used.lock().unwrap().elapsed() >= Duration::from_millis(850)
                    {
                        match Arc::try_unwrap(state) {
                            Ok(_) => break,
                            Err(still_needed) => state = still_needed,
                        }
                    }
                    desktop.update(&tx);
                    mic.update(&tx);
                    let missing =
                        u32::from(desktop.interrupted) | (u32::from(mic.interrupted) << 1);
                    state.missing.store(missing, Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(100));
                }
            })
            .context("Не удалось запустить аудиоустройства")?;
        Ok(inputs)
    }

    fn meter_only(&self, value: bool) {
        for queue in [&self.desktop, &self.mic] {
            queue.lock().unwrap().set_meter_only(value);
        }
        *self.used.lock().unwrap() = Instant::now();
    }

    fn unavailable(&self) -> (bool, bool) {
        let flags = self.missing.load(Ordering::Relaxed);
        (flags & 1 != 0, flags & 2 != 0)
    }
}

pub struct Audio {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    pub address: String,
    pub errors: std::sync::mpsc::Receiver<String>,
    pub notices: std::sync::mpsc::Receiver<(bool, String)>,
    inputs: Arc<Inputs>,
}

fn write_pcm(writer: &mut impl Write, mut bytes: &[u8], stop: &AtomicBool) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !bytes.is_empty() && !stop.load(Ordering::Relaxed) {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "FFmpeg не принял аудиоданные за 5 секунд",
            ));
        }
        match writer.write(bytes) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

// FFmpeg timestamps raw PCM by sample count, while DXGI uses elapsed time.
// Never rebase the sample clock after a stall. Only the newest MAX_QUEUED
// samples could still exist. Supply silence before them for the lost interval.
fn bridge_gap(
    next: &mut Instant,
    now: Instant,
    writer: &mut impl Write,
    packet: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<()> {
    let overdue = now.saturating_duration_since(*next).as_millis() / TICK.as_millis();
    let missing = overdue.saturating_sub((MAX_QUEUED / BLOCK - 1) as u128);
    if missing == 0 {
        return Ok(());
    }
    if missing > 2000 {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            "Звук был приостановлен более 20 секунд",
        ));
    }
    packet.fill(0);
    for _ in 0..missing {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        write_pcm(writer, packet, stop)?;
        *next += TICK;
    }
    Ok(())
}

fn replay_sample(other: f32, music: f32, duck: f32, desktop_gain: f32, mic: f32) -> f32 {
    ((other + music * duck) * desktop_gain + mic).clamp(-1.0, 1.0)
}

// Each pair is a complete stereo mix. Never subtract the mic after clipping.
type MusicFrame = ([f32; 2], [f32; 2], f32, f32);
pub(crate) fn write_mixes(
    frame: &mut [u8],
    desktop: [f32; 2],
    mic: f32,
    split: Option<MusicFrame>,
    duck: bool,
    dual: bool,
) {
    let mut pairs = frame.as_chunks_mut::<8>().0.iter_mut();
    let mut write = |samples: [f32; 2]| {
        let out = pairs.next().expect("PCM pair");
        out[..4].copy_from_slice(&samples[0].to_le_bytes());
        out[4..].copy_from_slice(&samples[1].to_le_bytes());
    };
    let ordinary = desktop.map(|x| (x + mic).clamp(-1., 1.));
    write(ordinary);
    let replay = |voice: f32| match split {
        Some((other, music, gain, dg)) => {
            std::array::from_fn(|i| replay_sample(other[i], music[i], gain, dg, voice))
        }
        None => desktop.map(|x| (x + voice).clamp(-1., 1.)),
    };
    if duck {
        // Without a connected player both pairs have exactly the same mix.
        write(if split.is_some() {
            replay(mic)
        } else {
            ordinary
        });
    }
    if dual {
        write(replay(0.));
    }
}

impl Audio {
    pub fn pairs(config: &Config) -> usize {
        1 + usize::from(Self::separate_replay(config)) + usize::from(config.replay_two_tracks)
    }

    pub fn separate_replay(config: &Config) -> bool {
        config.desktop_on && config.replay_music_duck
    }

    pub fn start(config: &Config, levels: Arc<Levels>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        // Give the local FFmpeg reader room for two seconds of PCM bursts
        // while the GPU or muxer catches up. No prefill or unbounded queue.
        let frame_bytes = Self::pairs(config) * 8;
        let address = format!(
            "tcp://{}?tcp_nodelay=1&recv_buffer_size={}",
            listener.local_addr()?,
            frame_bytes * 48000 * 2
        );
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let cfg = config.clone();
        let separate_replay = Self::separate_replay(config);
        let (error_tx, errors) = std::sync::mpsc::channel();
        let (notice_tx, notices) = std::sync::mpsc::channel();
        let inputs = levels.inputs(config)?;
        let active = inputs.clone();
        levels.desktop_peak.store(0, Ordering::Relaxed);
        levels.mic_peak.store(0, Ordering::Relaxed);
        let thread = thread::Builder::new()
            .name("replay-audio".into())
            .spawn(move || {
                let mut socket = loop {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(e) => {
                            let _ = error_tx.send(e.to_string());
                            return;
                        }
                    }
                };
                // DXGI is already starting. Count time spent opening WASAPI devices
                // too, or even a slow first connection can stall video scheduling.
                let mut next = Instant::now();
                // Keep writes interruptible even on platforms where accept resets the mode.
                if let Err(error) = socket.set_nonblocking(true) {
                    let _ =
                        error_tx.send(format!("Не удалось настроить аудиоканал FFmpeg: {error}"));
                    return;
                }
                let _ = socket.set_nodelay(true);
                active.meter_only(false);
                let mut split = if separate_replay {
                    match SplitCapture::start(notice_tx.clone(), cfg.player, cfg.voice_app.clone())
                    {
                        Ok(capture) => Some(capture),
                        Err(error) => {
                            let _ = notice_tx.send((
                                true,
                                format!(
                            "Раздельный захват недоступен. Откат сохраняет обычный звук. {error:#}"
                        ),
                            ));
                            None
                        }
                    }
                } else {
                    None
                };
                let mut bytes = [0; BLOCK * 24];
                let bytes = &mut bytes[..BLOCK * frame_bytes];
                let mut denoiser = MicDenoiser::new();
                let mut discord_detector = separate_replay.then(MicDenoiser::new);
                let mut chat = ChatActivity::default();
                let (mut chat_hold, mut music_hold) = (0u8, 0u8);
                levels.duck_status.store(0, Ordering::Relaxed);
                let mut ducking = Ducking::default();
                let mut desktop_frames = [[0.0f32; 2]; BLOCK];
                let mut mic_frames = [[0.0f32; 2]; BLOCK];
                let mut mic_frame = [0.0f32; BLOCK];
                while !flag.load(Ordering::Relaxed) {
                    for event in active.notices.lock().unwrap().try_iter() {
                        let _ = notice_tx.send(event);
                    }
                    let mic_live = cfg.mic_on && !active.unavailable().1;
                    let dg = f32::from_bits(levels.desktop_gain.load(Ordering::Relaxed));
                    let mg = f32::from_bits(levels.mic_gain.load(Ordering::Relaxed));
                    #[cfg(test)]
                    {
                        let stall = levels.stall_ms.swap(0, Ordering::Relaxed);
                        if stall > 0 {
                            thread::sleep(Duration::from_millis(stall as u64));
                        }
                    }
                    let now = Instant::now();
                    if let Err(e) = bridge_gap(&mut next, now, &mut socket, bytes, &flag) {
                        if !flag.load(Ordering::Relaxed) {
                            let _ = error_tx.send(format!("Не удалось синхронизировать звук: {e}"));
                        }
                        break;
                    }
                    // Disabled inputs stay zero for the lifetime of this mixer.
                    // A missing or muted device is different: keep draining it.
                    if cfg.desktop_on {
                        active
                            .desktop
                            .lock()
                            .unwrap()
                            .read(&mut desktop_frames, now);
                    }
                    if cfg.mic_on {
                        active.mic.lock().unwrap().read(&mut mic_frames, now);
                        for (mono, [left, right]) in mic_frame.iter_mut().zip(&mic_frames) {
                            *mono = (left + right) * 0.5;
                        }
                    }
                    let mut replay = split.as_mut().and_then(|capture| capture.block(now));
                    let mic_voice = denoiser.process(
                        &mut mic_frame,
                        levels.mic_denoise.load(Ordering::Relaxed) && mic_live,
                        replay.is_some() && mg > 0.0 && mic_live,
                    );
                    let discord_voice = match (&mut replay, &mut discord_detector) {
                        (Some(block), Some(detector)) if block.discord_connected => {
                            let speech = detector.process(&mut block.discord, false, true);
                            chat.update(&block.discord, speech)
                        }
                        _ => {
                            chat = ChatActivity::default();
                            false
                        }
                    };
                    let (gain_from, gain_to) = ducking.gain(mic_voice || discord_voice);
                    if separate_replay {
                        let connected = replay.as_ref().is_some_and(|b| b.discord_connected);
                        let music = replay.as_ref().is_some_and(|b| {
                            b.music.iter().any(|[l, r]| l.abs().max(r.abs()) > 0.0001)
                        });
                        music_hold = if music {
                            50
                        } else {
                            music_hold.saturating_sub(1)
                        };
                        chat_hold = if discord_voice {
                            50
                        } else {
                            chat_hold.saturating_sub(1)
                        };
                        let flags = u32::from(music_hold > 0)
                            | (u32::from(connected) << 1)
                            | (u32::from(chat_hold > 0) << 2)
                            | (u32::from(gain_to < 0.99 && music_hold > 0) << 3);
                        levels.duck_status.store(flags, Ordering::Relaxed);
                    }
                    if cfg.mic_on || cfg.desktop_on {
                        let (mut dp, mut mp) = (0.0f32, 0.0f32);
                        for (i, frame) in bytes.chunks_exact_mut(frame_bytes).enumerate() {
                            let mv = mic_frame[i] * mg;
                            mp = mp.max(mv.abs());
                            let desktop = desktop_frames[i].map(|x| x * dg);
                            dp = dp.max(desktop[0].abs()).max(desktop[1].abs());
                            let split = replay.as_ref().map(|block| {
                                let gain = gain_from
                                    + (gain_to - gain_from) * (i + 1) as f32 / BLOCK as f32;
                                (block.other[i], block.music[i], gain, dg)
                            });
                            write_mixes(
                                frame,
                                desktop,
                                mv,
                                split,
                                separate_replay,
                                cfg.replay_two_tracks,
                            );
                        }
                        for (meter, peak) in [(&levels.desktop_peak, dp), (&levels.mic_peak, mp)] {
                            let previous = f32::from_bits(meter.load(Ordering::Relaxed));
                            meter.store(peak.max(previous * 0.93).to_bits(), Ordering::Relaxed);
                        }
                    }
                    if let Err(e) = write_pcm(&mut socket, bytes, &flag) {
                        if !flag.load(Ordering::Relaxed) {
                            let _ =
                                error_tx.send(format!("Потеряна связь с FFmpeg (аудиоканал): {e}"));
                        }
                        break;
                    }
                    next += TICK;
                    if let Some(wait) = next.checked_duration_since(Instant::now()) {
                        thread::sleep(wait);
                    }
                }
            })
            .context("Не удалось запустить захват звука")?;
        Ok(Self {
            stop,
            thread: Some(thread),
            address,
            errors,
            notices,
            inputs,
        })
    }

    pub fn unavailable(&self) -> (bool, bool) {
        self.inputs.unavailable()
    }
}
impl Drop for Audio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.inputs.meter_only(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_inputs_send_silent_blocks_without_a_device_worker() -> Result<()> {
        use std::{io::Read, net::TcpStream};
        for dual in [false, true] {
            let cfg = Config {
                desktop_on: false,
                mic_on: false,
                replay_music_duck: true,
                replay_two_tracks: dual,
                ..Default::default()
            };
            let levels = Arc::new(Levels::default());
            let inputs = levels.inputs(&cfg)?;
            assert_eq!(Arc::strong_count(&inputs), 1);
            let audio = Audio::start(&cfg, levels)?;
            let address = audio
                .address
                .strip_prefix("tcp://")
                .unwrap()
                .split('?')
                .next()
                .unwrap();
            let mut reader = TcpStream::connect(address)?;
            reader.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut bytes = vec![1; 3 * BLOCK * 8 * if dual { 2 } else { 1 }];
            reader.read_exact(&mut bytes)?;
            assert!(bytes.iter().all(|&b| b == 0));
            assert_eq!(audio.unavailable(), (false, false));
            assert!(audio.errors.try_recv().is_err());
        }
        Ok(())
    }

    #[test]
    fn preview_reuses_inputs_then_releases_them_without_ui_updates() -> Result<()> {
        let cfg = Config {
            desktop_on: false,
            mic_on: false,
            ..Default::default()
        };
        let levels = Levels::default();
        let first = levels.inputs(&cfg)?;
        assert!(Arc::ptr_eq(&first, &levels.inputs(&cfg)?));
        let weak = Arc::downgrade(&first);
        drop(first);
        let until = Instant::now() + Duration::from_secs(3);
        while weak.upgrade().is_some() && Instant::now() < until {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(weak.upgrade().is_none());
        Ok(())
    }

    #[test]
    fn preview_keeps_only_levels_and_never_feeds_old_audio_to_mix() {
        let now = Instant::now();
        let mut queue = PcmBuffer::default();
        queue.set_meter_only(true);
        queue.push(&[[0.1, -0.75]; BLOCK], now);
        assert!(queue.frames.is_empty());
        assert_eq!(queue.meter(), 0.75);
        assert!(queue.meter() < 0.75);
        queue.set_meter_only(false);
        queue.push(&[[0.1, 0.2]; BLOCK * 2], now);
        let mut block = [[0.; 2]; BLOCK];
        assert!(queue.read(&mut block, now));
        assert_eq!(block, [[0.1, 0.2]; BLOCK]);
        queue.set_meter_only(true);
        assert!(queue.frames.is_empty());
        assert_eq!(queue.meter(), 0.);
    }

    #[test]
    fn stalled_microphone_is_distinct_from_silent_samples() {
        let now = Instant::now();
        let later = now + Duration::from_secs(5);
        let mut queue = PcmBuffer::default();
        assert!(mic_stalled(now, None, later));
        queue.push(&[[0., 0.]; BLOCK], later);
        assert!(!mic_stalled(now, queue.last_packet, later));
        assert!(!mic_stalled(later, Some(now), later));
    }

    #[test]
    fn volume_updates_affect_normal_and_replay_pairs_independently() {
        let levels = Levels::default();
        for (dg, mg) in [(0., 1.), (1., 0.), (0.5, 1.5), (1.5, 0.5)] {
            levels.set(dg, mg);
            let d = f32::from_bits(levels.desktop_gain.load(Ordering::Relaxed));
            let m = f32::from_bits(levels.mic_gain.load(Ordering::Relaxed));
            let mut frame = [0; 24];
            write_mixes(
                &mut frame,
                [0.3 * d; 2],
                0.2 * m,
                Some(([0.1; 2], [0.2; 2], 0.3, d)),
                true,
                true,
            );
            for (pair, want) in frame.as_chunks::<8>().0.iter().zip([
                0.3 * dg + 0.2 * mg,
                0.16 * dg + 0.2 * mg,
                0.16 * dg,
            ]) {
                assert!((f32::from_le_bytes(pair[..4].try_into().unwrap()) - want).abs() < 0.00001);
            }
        }
    }

    #[test]
    fn quiet_compressed_chat_triggers_both_replay_tracks_but_not_ordinary_recording() {
        let mut activity = ChatActivity::default();
        let mut duck = Ducking::default();
        let quiet = [0.0009; BLOCK];
        let silent = [0.; BLOCK];
        let mut gain = 1.0;
        for i in 0..30 {
            gain = duck
                .gain(activity.update(if i % 5 == 0 { &silent } else { &quiet }, false))
                .1;
        }
        assert!((gain - 0.3).abs() < 0.001);
        let mut frame = [0; 24];
        write_mixes(
            &mut frame,
            [0.6; 2],
            0.1,
            Some(([0.1; 2], [0.5; 2], gain, 1.)),
            true,
            true,
        );
        for (pair, want) in frame.as_chunks::<8>().0.iter().zip([0.7, 0.35, 0.25]) {
            assert!((f32::from_le_bytes(pair[..4].try_into().unwrap()) - want).abs() < 0.0001);
        }
        for _ in 0..95 {
            gain = duck.gain(activity.update(&silent, false)).1;
        }
        assert_eq!(gain, 1.);
        for i in 0..25 {
            assert!(!activity.update(if i == 1 { &quiet } else { &silent }, false));
        }
    }

    #[test]
    fn audio_stalls_leave_no_unaccounted_time() {
        for channels in [2, 4, 6] {
            let start = Instant::now();
            let mut next = start;
            let mut packet = vec![42u8; channels * BLOCK * 4];
            let flag = AtomicBool::new(false);
            let mut written = Vec::new();
            for millis in [0, 11, 101, 643, 1752, 2401] {
                let now = start + Duration::from_millis(millis);
                bridge_gap(&mut next, now, &mut written, &mut packet, &flag).unwrap();
                assert!(now.duration_since(next) < TICK * 8);
                assert_eq!(next - start, TICK * (written.len() / packet.len()) as u32);
            }
            assert!(written.iter().all(|&b| b == 0));
            assert_eq!(written.len(), 233 * packet.len());
            assert!(bridge_gap(
                &mut next,
                start + Duration::from_secs(3600),
                &mut written,
                &mut packet,
                &flag
            )
            .is_err());
        }
    }

    #[test]
    fn clean_pair_never_contains_mic_even_after_clipping_or_duck_fallback() {
        for duck in [false, true] {
            for dual in [false, true] {
                let cfg = Config {
                    replay_music_duck: duck,
                    replay_two_tracks: dual,
                    ..Default::default()
                };
                let mut frame = vec![0; Audio::pairs(&cfg) * 8];
                for split in [None, duck.then_some(([0.5, -0.5], [0.25, 0.25], 0.5, 1.))] {
                    write_mixes(&mut frame, [0.75, -0.25], 0.75, split, duck, dual);
                    let mut expected = vec![1., 0.5];
                    if duck {
                        expected.extend(if split.is_some() {
                            [1., 0.375]
                        } else {
                            [1., 0.5]
                        });
                    }
                    if dual {
                        expected.extend(if split.is_some() {
                            [0.625, -0.375]
                        } else {
                            [0.75, -0.25]
                        });
                    }
                    assert_eq!(
                        frame
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .map(|b| f32::from_le_bytes(*b))
                            .collect::<Vec<_>>(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn only_music_is_reduced_in_replay() {
        let mut d = crate::app_audio::Ducking::default();
        for _ in 0..10 {
            d.gain(true);
        }
        let gain = d.gain(true).1;
        let voices = replay_sample(0.25, 0., gain, 0.8, 0.1);
        assert!((voices - 0.3).abs() < 0.0001);
        let full = replay_sample(0.25, 0.5, 1.0, 0.8, 0.1);
        let quiet = replay_sample(0.25, 0.5, gain, 0.8, 0.1);
        assert!(((quiet - voices) / (full - voices) - 0.30).abs() < 0.0001);
        assert!(!Audio::separate_replay(&Config {
            desktop_on: false,
            replay_music_duck: true,
            ..Default::default()
        }));
    }
    #[test]
    fn jitter_buffer_waits_for_a_late_packet_without_discarding_its_first_samples() {
        let start = Instant::now();
        let mut fifo = PcmBuffer::default();
        let mut block = [[0.0; 2]; BLOCK];
        fifo.push(&[[0.25, 0.5]; BLOCK / 2], start);
        assert!(!fifo.read(&mut block, start + TICK));
        fifo.push(&[[0.75, 1.0]; BLOCK * 3 / 2], start + TICK);
        assert!(fifo.read(&mut block, start + TICK * 2));
        assert_eq!(block[..BLOCK / 2], [[0.25, 0.5]; BLOCK / 2]);
        assert_eq!(block[BLOCK / 2..], [[0.75, 1.0]; BLOCK / 2]);
        assert!(fifo.read(&mut block, start + TICK * 3));
        assert_eq!(block, [[0.75, 1.0]; BLOCK]);
        assert!(!fifo.read(&mut block, start + TICK * 4));
        assert_eq!(block, [[0.0; 2]; BLOCK]);
    }

    #[test]
    fn jitter_buffer_preserves_short_sounds_and_bounds_the_backlog() {
        let start = Instant::now();
        let mut fifo = PcmBuffer::default();
        let mut block = [[0.0; 2]; BLOCK];
        fifo.push(&[[0.25, 0.5]; 32], start);
        assert!(fifo.read(&mut block, start + PRIME_TIMEOUT));
        assert_eq!(block[..32], [[0.25, 0.5]; 32]);
        assert_eq!(block[32..], [[0.0; 2]; BLOCK - 32]);
        fifo.push(&[[0.25, 0.5]; BLOCK], start);
        fifo.push(&vec![[0.75, 1.0]; MAX_QUEUED + BLOCK], start);
        assert_eq!(fifo.frames.len(), MAX_QUEUED);
        assert!(fifo.read(&mut block, start + PRIME_TIMEOUT));
        assert_eq!(block, [[0.75, 1.0]; BLOCK]);
    }

    #[test]
    fn pcm_write_resumes_at_the_unsent_byte_after_backpressure() {
        #[derive(Default)]
        struct BackpressuredWriter {
            calls: usize,
            data: Vec<u8>,
        }

        impl Write for BackpressuredWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                let accepted = match self.calls {
                    1 => &bytes[..2],
                    2 => return Err(ErrorKind::WouldBlock.into()),
                    3 => return Err(ErrorKind::TimedOut.into()),
                    _ => bytes,
                };
                self.data.extend_from_slice(accepted);
                Ok(accepted.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = BackpressuredWriter::default();
        let pcm = [1, 2, 3, 4, 5, 6, 7, 8];
        write_pcm(&mut writer, &pcm, &AtomicBool::new(false)).unwrap();
        assert_eq!(writer.data, pcm);
        assert_eq!(writer.calls, 4);
    }

    #[test]
    fn rnnoise_attenuates_steady_background_noise_and_bypasses_exactly() {
        let mut filter = MicDenoiser::new();
        let mut seed = 12345u32;
        let (mut before, mut after) = (0.0f64, 0.0f64);
        for frame in 0..300 {
            let mut input = [0.0f32; 480];
            for x in &mut input {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *x = ((seed >> 8) as f32 / 16777216.0 - 0.5) * 0.04;
            }
            let mut output = input;
            filter.process(&mut output, true, false);
            assert!(output.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
            if frame >= 100 {
                before += input.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                after += output.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
            }
        }
        assert!(
            after < before * 0.25,
            "Noise energy ratio: {}",
            after / before
        );
        let mut frame = [0.123f32; 480];
        filter.process(&mut frame, false, false);
        assert!(frame.iter().all(|x| *x == 0.123));
    }
}
