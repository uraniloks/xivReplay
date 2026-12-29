use crate::audio::{clean_sample, PcmBuffer, Stereo, BLOCK, MAX_QUEUED};
use anyhow::{Context, Result};
use std::{
    collections::HashSet,
    mem, ptr,
    sync::{mpsc::Sender, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use wasapi::{
    AudioCaptureClient, AudioClient, Direction, Handle, SampleType, StreamMode, WaveFormat,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{CreateEventW, SetEvent, WaitForMultipleObjects},
    },
};

type Notice = (bool, String);

#[derive(Default)]
pub struct Ducking {
    voiced_blocks: u8,
    hold: u8,
    amount: f32,
}

impl Ducking {
    pub fn gain(&mut self, voice: bool) -> (f32, f32) {
        self.voiced_blocks = if voice {
            self.voiced_blocks.saturating_add(1)
        } else {
            0
        };
        if self.voiced_blocks >= 3 {
            self.hold = 40;
        } else {
            self.hold = self.hold.saturating_sub(1);
        }
        let previous = 1.0 - self.amount;
        self.amount = if self.hold > 0 {
            (self.amount + 0.14).min(0.7)
        } else {
            (self.amount - 0.025).max(0.0)
        };
        (previous, 1.0 - self.amount)
    }
}

pub struct ReplayAudio {
    pub other: Stereo,
    pub music: Stereo,
    pub discord: [f32; BLOCK],
    pub discord_connected: bool,
}

struct ProcessLoopback {
    client: AudioClient,
    capture: AudioCaptureClient,
    event: Handle,
    packet: Vec<u8>,
    staged: Vec<[f32; 2]>,
    discontinuity: bool,
}

impl ProcessLoopback {
    fn open(pid: u32, include: bool) -> Result<Self> {
        let mut client = AudioClient::new_application_loopback_client(pid, include)?;
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 200_000,
        };
        let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
        client.initialize_client(&format, Direction::Capture, mode, None)?;
        let event = client.set_get_eventhandle()?;
        let capture = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Self {
            client,
            capture,
            event,
            packet: Vec::with_capacity(BLOCK * 8 * 4),
            staged: Vec::with_capacity(MAX_QUEUED),
            discontinuity: false,
        })
    }

    fn read_packets(&mut self) -> Result<()> {
        self.staged.clear();
        self.discontinuity = false;
        for _ in 0..16 {
            let size = self.capture.get_next_packet_size()?.unwrap_or(0) as usize;
            if size == 0 {
                break;
            }
            anyhow::ensure!(size <= 48_000, "Слишком большой пакет WASAPI: {size}");
            self.packet.resize(size * 8, 0);
            let (received, info) = self.capture.read_from_device(&mut self.packet)?;
            if info.flags.data_discontinuity {
                self.discontinuity = true;
                self.staged.clear();
            }
            let received = received as usize;
            let keep = received.min(MAX_QUEUED);
            let excess = (self.staged.len() + keep).saturating_sub(MAX_QUEUED);
            self.staged.drain(..excess);
            if info.flags.silent {
                // Preserve the packet's duration without converting 2x zero PCM.
                self.staged.resize(self.staged.len() + keep, [0.; 2]);
                continue;
            }
            self.staged.extend(
                self.packet[(received - keep) * 8..received * 8]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|pair| {
                        [
                            clean_sample(f32::from_le_bytes(pair[..4].try_into().unwrap())),
                            clean_sample(f32::from_le_bytes(pair[4..].try_into().unwrap())),
                        ]
                    }),
            );
        }
        Ok(())
    }

    fn publish(&self, fifo: &mut PcmBuffer, now: Instant) {
        if self.discontinuity {
            fifo.clear();
        }
        fifo.push(&self.staged, now);
    }
}

impl Drop for ProcessLoopback {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

use crate::config::Player;

// Process32NextW supplies UTF-16. Compare common ASCII executable names
// directly in that buffer instead of allocating two strings per process.
fn ascii_exe(name: &[u16], exe: &str) -> bool {
    name.len() == exe.len()
        && exe.bytes().zip(name).all(|(expected, &actual)| {
            u8::try_from(actual).is_ok_and(|c| c.eq_ignore_ascii_case(&expected))
        })
}

fn player_name(name: &[u16]) -> Option<Player> {
    if !(11..=20).contains(&name.len()) {
        return None;
    }
    if name[0] < 128 {
        return match (name[0] as u8).to_ascii_lowercase() {
            b's' if ascii_exe(name, "spotify.exe") => Some(Player::Spotify),
            b'y' if [
                "yandex music.exe",
                "yandexmusic.exe",
                "yandex-music.exe",
                "yandex.music.exe",
            ]
            .iter()
            .any(|exe| ascii_exe(name, exe)) =>
            {
                Some(Player::Yandex)
            }
            _ => None,
        };
    }
    match String::from_utf16_lossy(name).to_lowercase().as_str() {
        "яндекс музыка.exe" | "яндекс.музыка.exe" | "яндексмузыка.exe" => {
            Some(Player::Yandex)
        }
        _ => None,
    }
}

fn choose_player(
    player: Player,
    yandex: Option<u32>,
    spotify: Option<u32>,
) -> Option<(u32, Player)> {
    let y = yandex.map(|pid| (pid, Player::Yandex));
    let s = spotify.map(|pid| (pid, Player::Spotify));
    match player {
        Player::Yandex => y,
        Player::Spotify => s,
        Player::Auto => y.or(s),
    }
}

struct Sources {
    music: Option<(u32, Player)>,
    discord: Option<u32>,
}
// Prefer alternative clients in auto mode: stock Discord is frequently
// still running in the tray. Explicit selection never falls back to another app.
pub const VOICE_APPS: &[(&str, &str)] = &[
    ("Vesktop", "vesktop.exe"),
    ("Legcord", "legcord.exe"),
    ("ArmCord", "armcord.exe"),
    ("Discord Canary", "discordcanary.exe"),
    ("Discord PTB", "discordptb.exe"),
    ("Discord", "discord.exe"),
];

fn voice_priority(name: &[u16], selected: Option<&str>) -> Option<usize> {
    if let Some(exe) = selected {
        let exe = exe.trim();
        if exe.is_ascii() && name.iter().all(|&c| c < 128) {
            return (!exe.is_empty() && ascii_exe(name, exe)).then_some(0);
        }
        return (!exe.is_empty()
            && String::from_utf16_lossy(name).to_lowercase() == exe.to_lowercase())
        .then_some(0);
    }
    VOICE_APPS.iter().position(|(_, exe)| ascii_exe(name, exe))
}

fn find_roots(player: Player, selected: Option<&str>) -> Result<Sources> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error()).context("Список процессов Windows");
        }
        let mut process: PROCESSENTRY32W = mem::zeroed();
        process.dwSize = mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut spotify = Vec::new();
        let mut yandex = Vec::new();
        let mut discord = Vec::new();
        let mut best = usize::MAX;
        if Process32FirstW(snapshot, &mut process) != 0 {
            loop {
                let length = process
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(process.szExeFile.len());
                let name = &process.szExeFile[..length];
                let entry = (process.th32ProcessID, process.th32ParentProcessID);
                match player_name(name) {
                    Some(Player::Yandex) => yandex.push(entry),
                    Some(Player::Spotify) => spotify.push(entry),
                    _ => {
                        if let Some(rank) = voice_priority(name, selected) {
                            if rank < best {
                                discord.clear();
                                best = rank;
                            }
                            if rank == best {
                                discord.push(entry);
                            }
                        }
                    }
                }
                if Process32NextW(snapshot, &mut process) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        Ok(Sources {
            music: choose_player(player, root_pid(&yandex), root_pid(&spotify)),
            discord: root_pid(&discord),
        })
    }
}

fn root_pid(processes: &[(u32, u32)]) -> Option<u32> {
    let ids: HashSet<_> = processes.iter().map(|&(id, _)| id).collect();
    processes
        .iter()
        .filter(|&&(_, parent)| !ids.contains(&parent))
        .map(|&(id, _)| id)
        .min()
}

struct MusicCapture {
    pid: u32,
    player: Player,
    isolated: ProcessLoopback,
    other: ProcessLoopback,
}

impl MusicCapture {
    fn open(pid: u32, player: Player) -> Result<Self> {
        Ok(Self {
            pid,
            player,
            isolated: ProcessLoopback::open(pid, true)?,
            other: ProcessLoopback::open(pid, false)?,
        })
    }
}

struct MixerCapture {
    music: Option<MusicCapture>,
    discord: Option<(u32, ProcessLoopback)>,
    warned: [bool; 2],
    retry: [Option<(u32, Instant)>; 2],
}

impl MixerCapture {
    fn refresh(&mut self, player: Player, voice_app: Option<&str>, notices: &Sender<Notice>) {
        let Ok(Sources { music, discord }) = find_roots(player, voice_app) else {
            return;
        };
        if self.music.as_ref().map(|s| (s.pid, s.player)) != music {
            self.music = music
                .filter(|&(pid, _)| self.can_connect(0, pid))
                .and_then(|(pid, p)| {
                    self.connect(0, pid, p.label(), MusicCapture::open(pid, p), notices)
                });
        }
        let discord = discord.filter(|_| self.music.is_some());
        if self.discord.as_ref().map(|&(pid, _)| pid) != discord {
            self.discord = discord
                .filter(|&pid| self.can_connect(1, pid))
                .and_then(|pid| {
                    self.connect(1, pid, "Discord", ProcessLoopback::open(pid, true), notices)
                        .map(|stream| (pid, stream))
                });
        }
    }

    fn can_connect(&self, index: usize, pid: u32) -> bool {
        self.retry[index].is_none_or(|(old, retry_at)| old != pid || Instant::now() >= retry_at)
    }

    fn connect<T>(
        &mut self,
        index: usize,
        pid: u32,
        name: &str,
        result: Result<T>,
        notices: &Sender<Notice>,
    ) -> Option<T> {
        match result {
            Ok(capture) => {
                self.retry[index] = None;
                if mem::take(&mut self.warned[index]) {
                    let _ = notices.send((false, format!("Захват {name} восстановлен.")));
                }
                Some(capture)
            }
            Err(error) => {
                self.warn(index, pid, name, &error, notices);
                None
            }
        }
    }

    fn warn(
        &mut self,
        index: usize,
        pid: u32,
        name: &str,
        error: &anyhow::Error,
        notices: &Sender<Notice>,
    ) {
        self.retry[index] = Some((pid, Instant::now() + Duration::from_secs(5)));
        if !mem::replace(&mut self.warned[index], true) {
            let fallback = if index == 0 {
                "Откат пока сохраняет обычный звук."
            } else {
                "Пока музыка реагирует только на микрофон."
            };
            let _ = notices.send((
                true,
                format!("Раздельный захват {name} недоступен. {fallback} {error:#}"),
            ));
        }
    }

    fn sync_sources(&self, buffers: &mut SplitBuffers) {
        let music = self.music.as_ref().map(|source| source.pid);
        if music != buffers.music_pid {
            buffers.music_pid = music;
            buffers.music.clear();
            buffers.other.clear();
        }
        let discord = self.discord.as_ref().map(|(pid, _)| *pid);
        if discord != buffers.discord_pid {
            buffers.discord_pid = discord;
            buffers.discord.clear();
        }
    }

    fn available_handles(&self, handles: &mut [HANDLE; 4]) -> u32 {
        let Some(music) = &self.music else { return 1 };
        handles[1] = music.isolated.event.as_handle().0;
        handles[2] = music.other.event.as_handle().0;
        if let Some((_, stream)) = &self.discord {
            handles[3] = stream.event.as_handle().0;
            4
        } else {
            3
        }
    }

    fn read_ready(&mut self, index: u32, buffers: &Mutex<SplitBuffers>, notices: &Sender<Notice>) {
        if index == 3 {
            let Some((pid, discord)) = &mut self.discord else {
                return;
            };
            if let Err(error) = discord.read_packets() {
                let pid = *pid;
                self.discord = None;
                self.warn(1, pid, "Discord", &error, notices);
                self.sync_sources(&mut buffers.lock().unwrap());
            } else {
                discord.publish(&mut buffers.lock().unwrap().discord, Instant::now());
            }
            return;
        }
        if let Some(music) = &mut self.music {
            let stream = if index == 1 {
                &mut music.isolated
            } else {
                &mut music.other
            };
            if let Err(error) = stream.read_packets() {
                let pid = music.pid;
                let player = music.player;
                self.music = None;
                self.discord = None;
                self.warn(0, pid, player.label(), &error, notices);
                self.sync_sources(&mut buffers.lock().unwrap());
            } else {
                let mut buffers = buffers.lock().unwrap();
                let target = if index == 1 {
                    &mut buffers.music
                } else {
                    &mut buffers.other
                };
                stream.publish(target, Instant::now());
            }
        }
    }
}

#[derive(Default)]
struct SplitBuffers {
    music_pid: Option<u32>,
    discord_pid: Option<u32>,
    music: PcmBuffer,
    other: PcmBuffer,
    discord: PcmBuffer,
}

struct StopEvent(usize);

impl StopEvent {
    fn new() -> std::io::Result<Self> {
        // The worker borrows the handle through an Arc. Either thread may signal
        // it, and the final Arc closes it only after the wait has returned.
        let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(handle as usize))
    }

    fn handle(&self) -> HANDLE {
        self.0 as HANDLE
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle()) };
    }
}

pub struct SplitCapture {
    stop: Arc<StopEvent>,
    buffer: Arc<Mutex<SplitBuffers>>,
}

impl SplitCapture {
    pub fn start(
        notices: Sender<Notice>,
        player: Player,
        voice_app: Option<String>,
    ) -> Result<Self> {
        let stop = Arc::new(StopEvent::new()?);
        let buffer = Arc::new(Mutex::new(SplitBuffers::default()));
        let worker_buffer = buffer.clone();
        let worker_stop = stop.clone();
        thread::Builder::new()
            .name("replay-app-audio".into())
            .spawn(move || {
                if let Err(error) = wasapi::initialize_mta().ok() {
                    let _ = notices.send((
                        true,
                        format!(
                            "Раздельный захват недоступен. Откат сохраняет обычный звук. {error}"
                        ),
                    ));
                    return;
                }
                let mut capture = MixerCapture {
                    music: None,
                    discord: None,
                    warned: [false; 2],
                    retry: [None; 2],
                };
                let mut handles = [
                    worker_stop.handle(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                ];
                let mut refresh_at = Instant::now();
                loop {
                    let wait = refresh_at.saturating_duration_since(Instant::now());
                    let count = capture.available_handles(&mut handles);
                    // WASAPI signals the stream that actually has packets. The stop
                    // event is first so close wins even when audio is also ready.
                    let result = unsafe {
                        WaitForMultipleObjects(
                            count,
                            handles.as_ptr(),
                            0,
                            wait.as_millis() as u32 + 1,
                        )
                    };
                    match result {
                        WAIT_OBJECT_0 => break,
                        WAIT_FAILED => {
                            let error = std::io::Error::last_os_error();
                            let _ = notices.send((
                                true,
                                format!(
                            "Раздельный захват недоступен. Откат сохраняет обычный звук. {error}"
                        ),
                            ));
                            break;
                        }
                        index if (1..count).contains(&index) => {
                            capture.read_ready(index, &worker_buffer, &notices)
                        }
                        _ => {}
                    }
                    if Instant::now() >= refresh_at {
                        capture.refresh(player, voice_app.as_deref(), &notices);
                        capture.sync_sources(&mut worker_buffer.lock().unwrap());
                        refresh_at = Instant::now() + Duration::from_secs(1);
                    }
                }
                *worker_buffer.lock().unwrap() = SplitBuffers::default();
                drop(capture);
                wasapi::deinitialize();
            })
            .context("Не удалось запустить раздельный захват")?;
        Ok(Self { stop, buffer })
    }

    pub fn block(&mut self, now: Instant) -> Option<ReplayAudio> {
        let mut buffer = self.buffer.lock().unwrap();
        buffer.music_pid?;
        let mut music = [[0.0; 2]; BLOCK];
        let mut other = [[0.0; 2]; BLOCK];
        let mut voice = [[0.0; 2]; BLOCK];
        let had_music = buffer.music.read(&mut music, now);
        let had_other = buffer.other.read(&mut other, now);
        let discord_connected = buffer.discord_pid.is_some();
        buffer.discord.read(&mut voice, now);
        drop(buffer);
        // The ordinary device mix is a safe fallback when both split streams
        // are late or disconnected. Never sum it with split inputs.
        if !had_music && !had_other {
            return None;
        }
        // A live player (including its silent WASAPI packets) cannot stand in
        // for the game and chat if the exclusion stream missed a block.
        // The chat sidechain is only a signal, never an extra audio source.
        let audible = |block: &Stereo| block.iter().any(|[l, r]| l.abs().max(r.abs()) > 0.0001);
        if (!had_other && (audible(&voice) || !audible(&music))) || (!had_music && !audible(&other))
        {
            return None;
        }
        // The sidechain never goes to the output. Avoid cancelling opposed
        // stereo channels when the client uses spatial voice processing.
        let discord = voice.map(|[left, right]| {
            if left.abs() >= right.abs() {
                left
            } else {
                right
            }
        });
        Some(ReplayAudio {
            discord_connected,
            other,
            music,
            discord,
        })
    }
}

impl Drop for SplitCapture {
    fn drop(&mut self) {
        // An async COM activation may still be waiting on the Windows audio service.
        // The worker releases its own streams once that call returns.
        unsafe { SetEvent(self.stop.handle()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::TICK;

    #[test]
    fn chat_clients_are_matched_exactly_and_manual_choice_is_respected() {
        let detect = |name: &str, selected: Option<&str>| {
            voice_priority(&name.encode_utf16().collect::<Vec<_>>(), selected)
        };
        assert!(detect("Vesktop.exe", None).unwrap() < detect("Discord.exe", None).unwrap());
        for (_, exe) in VOICE_APPS {
            assert!(detect(&exe.to_uppercase(), None).is_some());
        }
        assert!(detect("Vesktop Setup.exe", None).is_none());
        assert!(detect("chrome.exe", None).is_none());
        assert!(detect("Discord.exe", Some("vesktop.exe")).is_none());
        assert!(detect("MyClient.exe", Some(" myclient.EXE ")).is_some());
        assert!(detect("other.exe", Some("myclient.exe")).is_none());
        assert_eq!(detect("Голос.exe", Some(" ГОЛОС.EXE ")), Some(0));
        assert_eq!(detect("Discord.exe", Some("  ")), None);
        assert_eq!(detect("Discord.exe.bak", Some("discord.exe")), None);
    }

    #[test]
    fn chat_stereo_does_not_cancel_or_leak_into_the_mix() -> Result<()> {
        let now = Instant::now();
        let mut buf = SplitBuffers {
            music_pid: Some(1),
            discord_pid: Some(2),
            ..Default::default()
        };
        buf.music.push(&[[0.33, 0.33]; BLOCK * 2], now);
        buf.other.push(&[[0.11, 0.11]; BLOCK * 2], now);
        buf.discord.push(&[[0.08, -0.08]; BLOCK * 2], now);
        let mut split = SplitCapture {
            stop: Arc::new(StopEvent::new()?),
            buffer: Arc::new(Mutex::new(buf)),
        };
        let block = split.block(now).unwrap();
        assert!(block.discord_connected && block.discord.iter().all(|s| s.abs() == 0.08));
        assert_eq!(block.music[0], [0.33; 2]);
        assert_eq!(block.other[0], [0.11; 2]);
        Ok(())
    }

    #[test]
    fn missing_game_packets_fall_back_instead_of_losing_chat() -> Result<()> {
        let now = Instant::now();
        let mut buf = SplitBuffers {
            music_pid: Some(1),
            discord_pid: Some(2),
            ..Default::default()
        };
        buf.music.push(&[[0.33; 2]; BLOCK * 4], now);
        buf.discord.push(&[[0.08, -0.08]; BLOCK * 2], now);
        let mut split = SplitCapture {
            stop: Arc::new(StopEvent::new()?),
            buffer: Arc::new(Mutex::new(buf)),
        };
        assert!(split.block(now).is_none());
        split
            .buffer
            .lock()
            .unwrap()
            .other
            .push(&[[0.11; 2]; BLOCK * 2], now);
        let recovered = split.block(now).unwrap();
        assert_eq!(recovered.other[0], [0.11; 2]);
        assert_eq!(recovered.music[0], [0.33; 2]);
        // Music by itself remains eligible for ducking on microphone speech.
        assert!(split.block(now).is_some());
        assert!(split.block(now).is_some());
        let mut b = split.buffer.lock().unwrap();
        b.music.push(&[[0.; 2]; BLOCK * 2], now);
        drop(b);
        assert!(split.block(now).is_none());
        Ok(())
    }

    #[test]
    fn music_process_selection() {
        let detect = |s: &str| player_name(&s.encode_utf16().collect::<Vec<_>>());
        for exe in [
            "Яндекс Музыка.exe",
            "ЯНДЕКС.МУЗЫКА.EXE",
            "Yandex Music.exe",
            "YandexMusic.exe",
            "YANDEX-MUSIC.EXE",
            "yandex.music.exe",
            "ЯндексМузыка.exe",
        ] {
            assert_eq!(detect(exe), Some(Player::Yandex));
        }
        assert_eq!(detect("Spotify.exe"), Some(Player::Spotify));
        for other in ["Yandex.exe", "browser.exe", "Яндекс Музыка Setup.exe"] {
            assert_eq!(detect(other), None);
        }
        assert_eq!(root_pid(&[(45, 23), (23, 1), (57, 45)]), Some(23));
        assert_eq!(
            choose_player(Player::Auto, Some(23), Some(12)),
            Some((23, Player::Yandex))
        );
        assert_eq!(
            choose_player(Player::Auto, None, Some(12)),
            Some((12, Player::Spotify))
        );
        assert_eq!(
            choose_player(Player::Spotify, Some(23), Some(12)),
            Some((12, Player::Spotify))
        );
        assert_eq!(choose_player(Player::Yandex, None, Some(12)), None);
    }

    #[test]
    #[ignore = "run the test EXE under the desktop player's name on Windows"]
    fn yandex_process_loopback() -> Result<()> {
        wasapi::initialize_mta().ok()?;
        let result = (|| -> Result<()> {
            let sources = find_roots(Player::Yandex, None)?;
            let (pid, player) = sources.music.context("No Yandex process")?;
            anyhow::ensure!(pid == std::process::id());
            let _split = MusicCapture::open(pid, player)?;
            Ok(())
        })();
        wasapi::deinitialize();
        result
    }

    #[test]
    fn ducking_ignores_a_single_blip_and_recovers_after_speech() {
        let mut d = Ducking::default();
        assert_eq!(d.gain(true), (1.0, 1.0));
        assert_eq!(d.gain(false), (1.0, 1.0));
        for _ in 0..10 {
            d.gain(true);
        }
        assert!((d.gain(false).1 - 0.3).abs() < 0.001);
        for _ in 0..75 {
            d.gain(false);
        }
        assert_eq!(d.gain(false), (1.0, 1.0));
    }

    #[test]
    #[ignore = "requires Windows process loopback and a VB-CABLE endpoint"]
    fn windows_can_capture_and_exclude_the_same_process_without_double_counting() -> Result<()> {
        wasapi::initialize_mta().ok()?;
        let result = (|| -> Result<()> {
            let pid = std::process::id();
            let mut include =
                ProcessLoopback::open(pid, true).context("Include process loopback")?;
            let mut exclude =
                ProcessLoopback::open(pid, false).context("Exclude process loopback")?;
            let device = wasapi::DeviceEnumerator::new()?
                .get_device_collection(Direction::Render)?
                .get_device_with_name("CABLE Input (VB-Audio Virtual Cable)")?;
            let mut client = device.get_iaudioclient()?;
            let mode = StreamMode::PollingShared {
                autoconvert: true,
                buffer_duration_hns: 400_000,
            };
            let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
            client.initialize_client(&format, Direction::Render, mode, None)?;
            let render = client.get_audiorenderclient()?;
            let mut sample_no = 0;
            let mut send_tone = || -> Result<()> {
                let frames = client.get_available_space_in_frames()? as usize;
                let mut waveform = Vec::with_capacity(frames * 8);
                for _ in 0..frames {
                    let phase =
                        (sample_no % 48_000) as f32 * (std::f32::consts::TAU * 997.0 / 48_000.0);
                    let bytes = (0.04 * phase.sin()).to_le_bytes();
                    waveform.extend_from_slice(&bytes);
                    waveform.extend_from_slice(&bytes);
                    sample_no += 1;
                }
                render.write_to_device(&waveform, None)?;
                Ok(())
            };
            send_tone()?;
            client.start_stream()?;
            include
                .event
                .wait_for_event(3000)
                .context("The capture event signals incoming audio")?;
            let mut included = 0.0f32;
            let mut excluded = 0.0f32;
            let mut include_fifo = PcmBuffer::default();
            let mut exclude_fifo = PcmBuffer::default();
            let mut samples = [[0.0; 2]; BLOCK];
            for _ in 0..50 {
                thread::sleep(TICK);
                send_tone()?;
                let now = Instant::now();
                include.read_packets()?;
                include.publish(&mut include_fifo, now);
                include_fifo.read(&mut samples, now);
                for x in samples {
                    included += x[0] * x[0];
                }
                exclude.read_packets()?;
                exclude.publish(&mut exclude_fifo, now);
                exclude_fifo.read(&mut samples, now);
                for x in samples {
                    excluded += x[0] * x[0];
                }
            }
            client.stop_stream()?;
            anyhow::ensure!(
                included > 1.0 && excluded < included / 25.0,
                "Unexpected loopback energies, include={included} exclude={excluded}"
            );
            println!("Windows loopback energies: include={included:.3} exclude={excluded:.3}");
            let Sources { music, discord } = find_roots(Player::Auto, None)?;
            if let Some((pid, p)) = music {
                let _music = MusicCapture::open(pid, p).context("Music process tree")?;
            }
            if let Some(pid) = discord {
                let _discord = ProcessLoopback::open(pid, true).context("Discord process tree")?;
            }
            Ok(())
        })();
        wasapi::deinitialize();
        result
    }
}
