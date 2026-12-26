//! Preview-only decoding. Bounded queues prevent RAM growth on long recordings.
// Pause, seek and page close explicitly release both decoders and the audio device.
use crate::clips::{scale, video_cmd};
use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::ColorImage;
use std::{
    io::Read,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const FPS: usize = 24;

// Schedule against the same clock as tick(), not the time of the last UI
// refresh. Input events may cause extra refreshes between two video frames.
fn frame_delay(frame: usize, elapsed: Duration, length: f64) -> Duration {
    let deadline = Duration::from_secs_f64((frame as f64 / FPS as f64).min(length));
    deadline
        .checked_sub(elapsed)
        .filter(|delay| !delay.is_zero())
        .unwrap_or(Duration::from_millis(10))
}
struct Decoder(Child);
impl Drop for Decoder {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn pipe(
    cmd: &mut Command,
    bytes: usize,
    capacity: usize,
    primed: Arc<AtomicBool>,
) -> Result<(Decoder, Receiver<Vec<u8>>)> {
    let mut child = Decoder(cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?);
    let mut input = child.0.stdout.take().context("Нет видеопотока")?;
    let (tx, rx) = mpsc::sync_channel(capacity);
    thread::Builder::new()
        .name("clip-preview".into())
        .spawn(move || {
            loop {
                let mut data = vec![0; bytes];
                let mut filled = 0;
                while filled < bytes {
                    let Ok(n) = input.read(&mut data[filled..]) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                if filled == 0 {
                    break;
                }
                data.truncate(filled);
                if tx.send(data).is_err() {
                    break;
                }
                primed.store(true, Ordering::Release);
                if filled < bytes {
                    break;
                }
            }
            primed.store(true, Ordering::Release);
        })?;
    Ok((child, rx))
}

struct Sound {
    stream: cpal::Stream,
    _decoder: Decoder,
    failed: Arc<AtomicBool>,
}

fn audio_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    rx: Receiver<Vec<u8>>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = config.channels as usize;
    let mut data = Vec::new();
    let mut i = 0;
    Ok(device.build_output_stream(
        config,
        move |samples: &mut [T], _| {
            samples.fill(T::from_sample(0.));
            for frame in samples.chunks_exact_mut(channels) {
                if i + 8 > data.len() {
                    let Ok(block) = rx.try_recv() else { break };
                    data = block;
                    i = 0;
                    if data.len() < 8 {
                        break;
                    }
                }
                let l = f32::from_le_bytes(data[i..i + 4].try_into().unwrap()).clamp(-1., 1.);
                let r = f32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap()).clamp(-1., 1.);
                i += 8;
                if channels == 1 {
                    frame[0] = T::from_sample((l + r) * 0.5);
                } else {
                    frame[0] = T::from_sample(l);
                    frame[1] = T::from_sample(r);
                }
            }
        },
        move |_| failed.store(true, Ordering::Relaxed),
        None,
    )?)
}

fn sound(
    path: &Path,
    from: f64,
    until: f64,
    track: usize,
    ready: Arc<AtomicBool>,
) -> Result<Sound> {
    let device = cpal::default_host()
        .default_output_device()
        .context("Нет устройства вывода")?;
    let supported = device.default_output_config()?;
    let cfg = supported.config();
    let rate = cfg.sample_rate.0;
    let mut cmd = video_cmd(path, from);
    cmd.args([
        "-t",
        &format!("{:.6}", until - from),
        "-vn",
        "-sn",
        "-map",
        &format!("0:a:{track}"),
        "-ac",
        "2",
        "-ar",
        &rate.to_string(),
        "-f",
        "f32le",
        "pipe:1",
    ]);
    let (child, rx) = pipe(&mut cmd, (rate / 40) as usize * 8, 10, ready)?;
    let failed = Arc::new(AtomicBool::new(false));
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => audio_stream::<f32>(&device, &cfg, rx, failed.clone())?,
        cpal::SampleFormat::I16 => audio_stream::<i16>(&device, &cfg, rx, failed.clone())?,
        cpal::SampleFormat::U16 => audio_stream::<u16>(&device, &cfg, rx, failed.clone())?,
        cpal::SampleFormat::I32 => audio_stream::<i32>(&device, &cfg, rx, failed.clone())?,
        _ => anyhow::bail!("Формат выхода не поддерживается"),
    };
    Ok(Sound {
        stream,
        _decoder: child,
        failed,
    })
}

pub struct Player {
    size: [usize; 2],
    audio: Option<Sound>,
    _video: Decoder,
    rx: Receiver<Vec<u8>>,
    primed: Arc<AtomicBool>,
    created: Instant,
    started: Option<Instant>,
    from: f64,
    pub until: f64,
    frame: usize,
    pub silent: bool,
}

impl Player {
    pub fn new(
        path: &Path,
        from: f64,
        until: f64,
        track: Option<usize>,
        size: [usize; 2],
    ) -> Result<Self> {
        anyhow::ensure!(
            from.is_finite() && until.is_finite() && from >= 0. && from < until,
            "Некорректный отрезок для просмотра"
        );
        let mut cmd = video_cmd(path, from);
        cmd.args([
            "-t",
            &format!("{:.6}", until - from),
            "-an",
            "-sn",
            "-map",
            "0:v:0",
            "-vf",
            &format!("fps={FPS},{}", scale(size)),
            "-c:v",
            "rawvideo",
            "-threads",
            "1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let (video, rx) = pipe(&mut cmd, size[0] * size[1] * 3, 3, Default::default())?;
        let primed = Arc::new(AtomicBool::new(false));
        let audio = track.and_then(|i| sound(path, from, until, i, primed.clone()).ok());
        let silent = track.is_some() && audio.is_none();
        Ok(Self {
            audio,
            _video: video,
            size,
            rx,
            primed,
            created: Instant::now(),
            started: None,
            from,
            until,
            frame: 0,
            silent,
        })
    }

    pub fn next_tick(&self) -> Duration {
        match self.started {
            Some(start) => frame_delay(self.frame, start.elapsed(), self.until - self.from),
            None => Duration::from_millis(10),
        }
    }

    pub fn tick(&mut self, cursor: &mut f64) -> Result<Option<ColorImage>> {
        if self.started.is_none()
            && self.audio.is_some()
            && !self.primed.load(Ordering::Acquire)
            && self.created.elapsed() < Duration::from_secs(2)
        {
            return Ok(None);
        }
        let elapsed = self
            .started
            .map_or(0., |start| start.elapsed().as_secs_f64());
        *cursor = (self.from + elapsed).min(self.until);
        let target = (elapsed * FPS as f64) as usize;
        let mut image = None;
        while self.frame <= target {
            match self.rx.try_recv() {
                Ok(data) if data.len() == self.size[0] * self.size[1] * 3 => {
                    if self.started.is_none() {
                        self.started = Some(Instant::now());
                        if let Some(s) = &self.audio {
                            self.silent = s.stream.play().is_err();
                        }
                    }
                    self.frame += 1;
                    image = Some(data);
                }
                Err(TryRecvError::Empty) => break,
                _ if self.frame == 0 => anyhow::bail!("Не удалось воспроизвести видео"),
                _ => break,
            }
        }
        if self
            .audio
            .as_ref()
            .is_some_and(|s| s.failed.load(Ordering::Relaxed))
        {
            self.silent = true;
        }
        if self.started.is_none() && self.created.elapsed() > Duration::from_secs(10) {
            anyhow::bail!("Время ожидания видео истекло");
        }
        Ok(image.map(|rgb| ColorImage::from_rgb(self.size, &rgb)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_wakes_on_frame_boundaries_and_retries_a_late_decoder() {
        let mut elapsed = Duration::ZERO;
        for frame in 1..=FPS {
            let delay = frame_delay(frame, elapsed, 3.);
            assert!((41..=42).contains(&delay.as_millis()));
            elapsed += delay;
        }
        assert_eq!(elapsed, Duration::from_secs(1));
        let ms = Duration::from_millis;
        assert_eq!(frame_delay(3, ms(102), 3.), ms(23));
        assert_eq!(frame_delay(3, ms(102), 0.11), ms(8));
        assert_eq!(frame_delay(3, ms(126), 3.), ms(10));
        assert_eq!(frame_delay(0, Duration::ZERO, 3.), ms(10));
    }
}
