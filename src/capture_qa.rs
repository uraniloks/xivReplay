//! End-to-end tests with a generated picture and silent PCM. No UI, hotkeys or devices.
use super::*;
use anyhow::ensure;

#[test]
fn retry_direct_only_if_fallback_video_blocked_the_audio_pipe() {
    let log = "[fc#0] [vo0->#0:0] More than 10000 frames duplicated";
    assert!(Failure::AudioPipe.stalled_gdi(true, 4943, log));
    assert!(!Failure::AudioPipe.stalled_gdi(false, 4943, log));
    assert!(!Failure::AudioPipe.stalled_gdi(true, 200, log));
    assert!(!Failure::AudioPipe.stalled_gdi(true, 4943, "Connection reset"));
    assert!(!Failure::Video.stalled_gdi(true, 4943, log));
}

#[test]
fn export_checks_the_final_duration_and_clock_continuity() {
    assert!(mux_duration_ok(
        b"out_time_us=N/A\r\nout_time_us=180032000\r\nprogress=end\r\n",
        180.
    ));
    assert!(!mux_duration_ok(
        b"out_time_us=172000000\nprogress=end\n",
        180.
    ));
    assert!(!mux_duration_ok(b"out_time_us=0\nprogress=end\n", 0.1));
    assert!(!mux_duration_ok(b"progress=end\n", 180.));
    assert!(!follows(0., 0.));
    assert!(!follows(70.25, 0.));
    assert!(!follows(70.25, 71.25));
    assert!(follows(70.25, 70.250001));
}

fn synthetic_config(folder: &Path) -> Result<(Config, Arc<Levels>)> {
    let m = crate::monitors::enumerate()?.remove(0);
    let cfg = Config {
        adapter: m.adapter,
        output: m.output,
        quality: crate::quality::Quality::Custom,
        mbps: 6,
        fps: 60,
        mic_on: false,
        desktop_on: false,
        replay_two_tracks: true,
        folder: folder.to_string_lossy().into(),
        ..Default::default()
    };
    let levels = Arc::new(Levels::default());
    levels.synthetic_video.store(true, Ordering::Relaxed);
    Ok((cfg, levels))
}

fn saved(engine: &Engine) -> Result<PathBuf> {
    let stop = Instant::now() + Duration::from_secs(12);
    loop {
        match engine
            .events
            .recv_timeout(stop.saturating_duration_since(Instant::now()))?
        {
            Event::Saved(path) => return Ok(path),
            Event::Error(e) => anyhow::bail!("{e}"),
            _ => {}
        }
    }
}

fn check_clip(path: &Path, tracks: usize) -> Result<f64> {
    let probe = config::command("ffprobe.exe")
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(path)
        .output()?;
    ensure!(probe.status.success(), "ffprobe failed");
    let info: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
    let streams = info["streams"].as_array().context("missing streams")?;
    ensure!(streams.len() == tracks + 1);
    let length = |stream: &serde_json::Value| -> Result<f64> {
        Ok(stream["duration"]
            .as_str()
            .context("missing duration")?
            .parse()?)
    };
    let video = length(&streams[0])?;
    ensure!(streams[0]["codec_name"] == "h264" && video > 0.);
    for stream in &streams[1..] {
        let audio = length(stream)?;
        ensure!(
            stream["codec_name"] == "aac" && (video - audio).abs() < 0.15,
            "A/V mismatch {video:.3} vs {audio:.3}"
        );
    }
    // A restart can leave a sub-frame offset. Check the original time base
    // instead of rounding two distinct PTS to one tick of the null encoder.
    let decode = config::command("ffmpeg.exe")
        .args(["-v", "error", "-nostdin", "-xerror", "-i"])
        .arg(path)
        .args([
            "-map",
            "0",
            "-fps_mode",
            "passthrough",
            "-enc_time_base:v",
            "demux",
            "-f",
            "null",
            "-",
        ])
        .output()?;
    ensure!(
        decode.status.success() && decode.stderr.is_empty(),
        "failed to decode {path:?}: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
    Ok(video)
}

fn wait_for(engine: &Engine, ready: impl Fn(&Status) -> bool) -> Result<Status> {
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        let state = engine.status();
        if ready(&state) {
            return Ok(state);
        }
        ensure!(
            Instant::now() < until,
            "timeout: buffered={}, recorded={}, exporting={}",
            state.buffered,
            state.recorded,
            state.saving_replay
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn decoded_frames(path: &Path) -> Result<Vec<String>> {
    let out = config::command("ffmpeg.exe")
        .args(["-v", "error", "-nostdin", "-xerror", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-f",
            "framemd5",
            "-",
        ])
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .filter(|s| !s.starts_with('#'))
        .filter_map(|s| s.rsplit_once(',').map(|(_, hash)| hash.trim().to_owned()))
        .collect())
}

#[test]
#[ignore = "generated picture, compares every frame of four replays with one recording"]
fn consecutive_replays_are_disjoint_and_recording_is_whole() -> Result<()> {
    let dir = config::data_dir().join("test").join(config::unique());
    let (mut cfg, levels) = synthetic_config(&dir)?;
    cfg.seconds = 600;
    let engine = Engine::start(levels);
    engine.commands.send(Command::Record(cfg.clone()))?;
    engine.commands.send(Command::Buffer(cfg.clone()))?;
    let mut clips = Vec::new();
    for seconds in [600, 60, 180, 300] {
        engine.commands.send(Command::Duration(seconds))?;
        let target = if clips.is_empty() { 2. } else { 1. };
        let initial = wait_for(&engine, |s| s.buffered >= target && s.recording)?;
        engine.commands.send(Command::Replay)?;
        clips.push(saved(&engine)?);
        let reset = wait_for(&engine, |s| !s.saving_replay && s.buffered < 1.0)?;
        ensure!(reset.buffering && reset.recording && reset.recorded >= initial.recorded);
        ensure!(reset.bytes == 0);
    }
    engine.commands.send(Command::Record(cfg))?;
    let full = saved(&engine)?;
    drop(engine);
    let mut prefix = Vec::new();
    let recording = decoded_frames(&full)?;
    for path in clips {
        let frames = decoded_frames(&path)?;
        ensure!(!frames.is_empty());
        println!(
            "replay starts at {} and contains {} frames",
            prefix.len(),
            frames.len()
        );
        prefix.extend(frames);
        ensure!(
            recording.starts_with(&prefix),
            "repeated or missing frame at the cut"
        );
        check_clip(&path, 2)?;
    }
    println!(
        "compared {} of {} recording frames",
        prefix.len(),
        recording.len()
    );
    check_clip(&full, 1)?;
    Ok(())
}

#[test]
#[ignore = "synthetic capture, failed MP4, retry, and delayed export completion"]
fn replay_error_and_late_completion_preserve_history() -> Result<()> {
    let root = config::data_dir().join("test").join(config::unique());
    let (cfg, levels) = synthetic_config(&root)?;
    let mut session = Session::start(cfg, levels)?;
    let (tx, rx) = mpsc::channel();
    let jobs = Arc::new(AtomicUsize::new(0));
    let wait = |s: &mut Session, count: usize| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while s.closed.len() < count {
            s.ingest(&tx, &jobs)?;
            ensure!(Instant::now() < deadline, "{}", s.error_log());
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    };
    wait(&mut session, 2)?;
    let original = session.status();
    let blocked = root.join("not-a-directory");
    fs::write(&blocked, b"preserve")?;
    session.config.folder = blocked.to_string_lossy().into();
    session.save_replay(600, &tx, &jobs)?;
    ensure!(session.status().buffered == 0. && session.request_replay().is_err());
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now()))? {
            Event::Error(e) => {
                ensure!(e.contains("MP4") || e.contains("папку"));
                break;
            }
            Event::Saved(_) => anyhow::bail!("unexpected save"),
            _ => {}
        }
    }
    session.settle_replay()?;
    ensure!(!session.status().saving_replay);
    ensure!(
        session.status().buffered == original.buffered && session.status().bytes == original.bytes
    );
    ensure!(fs::read(blocked)? == b"preserve");
    session.config.folder = root.to_string_lossy().into();
    session.save_replay(600, &tx, &jobs)?;
    let saved = loop {
        match rx.recv_timeout(Duration::from_secs(8))? {
            Event::Saved(path) => break path,
            Event::Error(e) => anyhow::bail!("{e}"),
            _ => {}
        }
    };
    session.settle_replay()?;
    ensure!(session.closed.is_empty());
    ensure!((check_clip(&saved, 2)? - original.buffered).abs() < 0.15);
    // Hold the acknowledgement while capture continues and the prefix is pruned.
    wait(&mut session, 2)?;
    let (ack, saved) = mpsc::channel();
    session.replay_export = Some(ReplayExport {
        hidden: session.closed.len(),
        bytes: session.buffer_bytes,
        saved,
        retired: Vec::new(),
    });
    let old_len = session.closed.len();
    wait(&mut session, old_len + 1)?;
    session.discard_prefix(1)?;
    let new_duration = session.status().buffered;
    let new_bytes = session.status().bytes;
    ensure!(new_duration > 0. && new_bytes > 0);
    ack.send(())?;
    session.settle_replay()?;
    ensure!(session.status().buffered == new_duration && session.status().bytes == new_bytes);
    ensure!(session.buffer_bytes == new_bytes);
    Ok(())
}

#[test]
#[ignore = "timing benchmark with synthetic video, no real audio or desktop"]
fn capture_latency() -> Result<()> {
    // Sample different phases of the encoder GOP. Measure from the request until the
    // Saved event, excluding validation. Offsets start at the first encoded frame.
    let offsets = std::env::var("XIV_TEST_OFFSETS").unwrap_or_else(|_| "1150,1590,2240".into());
    for offset in offsets.split(',') {
        let delay = Duration::from_millis(offset.parse()?);
        for recording in [false, true] {
            let dir = config::data_dir().join("test").join(config::unique());
            let (cfg, levels) = synthetic_config(&dir)?;
            let engine = Engine::start(levels);
            let start = Instant::now();
            engine.commands.send(if recording {
                Command::Record(cfg.clone())
            } else {
                Command::Buffer(cfg.clone())
            })?;
            let mut first = None;
            let mut chunk = None;
            let (frame, closed) = loop {
                let state = engine.status();
                let now = start.elapsed();
                ensure!(
                    now < Duration::from_secs(12) && !state.recovering,
                    "startup failure"
                );
                if state.live_tail > 0. || state.buffered + state.recorded > 0. {
                    first.get_or_insert(now);
                }
                if state.buffered + state.recorded > 0. {
                    chunk.get_or_insert(now);
                }
                if let (Some(frame), Some(closed)) = (first, chunk) {
                    if now >= frame + delay {
                        break (frame, closed);
                    }
                }
                thread::sleep(Duration::from_millis(4));
            };
            let pressed = Instant::now();
            engine.commands.send(if recording {
                Command::Record(cfg)
            } else {
                Command::Replay
            })?;
            let file = saved(&engine)?;
            let latency = pressed.elapsed();
            drop(engine);
            let duration = check_clip(&file, if recording { 1 } else { 2 })?;
            ensure!(
                duration + 0.15 >= delay.as_secs_f64(),
                "missing tail {duration}s"
            );
            let mode = if recording { "record" } else { "replay" };
            println!(
                "BENCH {mode} {offset} {} {} {} {duration:.3}",
                frame.as_millis(),
                closed.as_millis(),
                latency.as_millis()
            );
            fs::remove_file(file)?;
            fs::remove_dir(dir)?;
        }
    }
    Ok(())
}

#[test]
#[ignore = "generated video with a deliberately long AAC tail, no devices"]
fn audio_flush_cannot_extend_the_last_frame() -> Result<()> {
    let dir = config::data_dir().join("test").join(config::unique());
    fs::create_dir_all(&dir)?;
    let result = config::command("ffmpeg.exe")
        .current_dir(&dir)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=60:d=1.5",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=stereo:d=1.92",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast",
            "-g",
            "60",
            "-bf",
            "0",
            "-c:a",
            "aac",
            "-f",
            "segment",
            "-segment_time",
            "1",
            "-segment_format",
            "mpegts",
            "-segment_format_options",
            "mpegts_flags=+initial_discontinuity",
            "-reset_timestamps",
            "0",
            "-segment_list",
            "segments.csv",
            "-segment_list_type",
            "csv",
            "part-%09d.ts",
        ])
        .output()?;
    ensure!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut parts = read_segments(&dir);
    ensure!(parts.len() == 2 && parts[1].continuous);
    let mut reference = Vec::new();
    for part in &parts {
        reference.extend(decoded_frames(&part.path)?);
    }
    ensure!(reference.len() == 90);
    for direct in [true, false] {
        parts[1].continuous = direct;
        let mp4 = export(&parts, &dir, "Replay", &["0:a:0"])?;
        let duration = check_clip(&mp4, 1)?;
        ensure!((duration - 1.5).abs() < 0.01);
        ensure!(
            decoded_frames(&mp4)? == reference,
            "frame loss, fast={direct}"
        );
    }
    // Two capture workers. Without bounding the old audio, ~400ms of
    // AAC packets collide with the new worker's timestamps at the seam.
    parts[1].continuous = true;
    let mut restarted = parts.clone();
    for part in &mut restarted {
        part.start += 1.521333;
        part.end += 1.521333;
    }
    parts.extend(restarted);
    let joined = export(&parts, &dir, "Recording", &["0:a:0"])?;
    ensure!(
        decoded_frames(&joined)?
            == reference
                .iter()
                .chain(&reference)
                .cloned()
                .collect::<Vec<_>>()
    );
    check_clip(&joined, 1)?;
    let probe = config::command("ffprobe.exe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(joined)
        .output()?;
    ensure!(probe.status.success());
    let stamps: Vec<f64> = String::from_utf8(probe.stdout)?
        .lines()
        .map(|line| line.trim().parse())
        .collect::<std::result::Result<_, _>>()?;
    ensure!(
        stamps.len() > 135 && stamps.windows(2).all(|p| p[1] - p[0] > 0.005),
        "overlapping AAC timestamps"
    );
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        ensure!(!name.starts_with("tail-") && !name.starts_with("concat-"));
    }
    Ok(())
}

#[test]
fn export_lease_protects_closed_fragments() -> Result<()> {
    let path = std::env::temp_dir().join(format!("xiv-cache-test-{}", config::unique()));
    fs::create_dir(&path)?;
    let session = Arc::new(CacheDir { path: path.clone() });
    let part = path.join("part-000000000.ts");
    fs::write(&part, b"closed")?;
    let reader = session.clone();
    drop(session);
    ensure!(fs::read(&part)? == b"closed");
    drop(reader);
    ensure!(!path.try_exists()?);
    Ok(())
}
