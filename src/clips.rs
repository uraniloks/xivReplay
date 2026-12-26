//! Clip library. All media operations work on a path snapshot; no open
//! file is retained by an idle thumbnail, paused player or finished export.
use crate::config;
use anyhow::{ensure, Context, Result};
use eframe::egui::ColorImage;
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Clone, Debug)]
pub struct Clip {
    pub path: PathBuf,
    pub size: u64,
    pub changed: SystemTime,
}
impl Clip {
    pub fn from_path(path: PathBuf) -> Result<Self> {
        let m = fs::symlink_metadata(&path)?;
        ensure!(m.is_file() && m.len() > 0, "Файл недоступен");
        Ok(Self {
            path,
            size: m.len(),
            changed: m.modified()?,
        })
    }
    pub fn name(&self) -> String {
        self.path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
    pub fn kind(&self) -> usize {
        let name = self.name();
        if name.starts_with("Replay-") {
            1
        } else if name.starts_with("Recording-") {
            2
        } else if name.starts_with("Trim-") {
            3
        } else {
            0
        }
    }
    pub fn unchanged(&self) -> Result<()> {
        let now = Self::from_path(self.path.clone()).context("Клип перемещён или удалён")?;
        ensure!(
            self.size == now.size && self.changed == now.changed,
            "Файл изменён. Обнови галерею."
        );
        Ok(())
    }
}

pub fn scan(dir: &Path) -> Result<Vec<Clip>> {
    ensure!(dir.is_absolute(), "Проверь папку клипов в настройках");
    if !dir.try_exists()? {
        return Ok(Vec::new());
    }
    let mut list = Vec::new();
    for file in fs::read_dir(dir)
        .context("Не удалось открыть папку клипов")?
        .flatten()
    {
        let name = file.file_name().to_string_lossy().to_lowercase();
        if name.ends_with(".mp4") && !name.ends_with(".partial.mp4") {
            if let Ok(clip) = Clip::from_path(file.path()) {
                list.push(clip);
            }
        }
    }
    list.sort_unstable_by_key(|c| std::cmp::Reverse(c.changed));
    Ok(list)
}

#[derive(Clone, Debug)]
pub struct Meta {
    pub duration: f64,
    pub width: usize,
    pub height: usize,
    pub audio: Vec<String>,
}

pub fn probe(path: &Path) -> Result<Meta> {
    let out = config::command("ffprobe.exe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-f",
            "mov",
            "-show_entries",
            "stream=codec_type,width,height,duration:stream_tags=handler_name:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output()?;
    ensure!(out.status.success(), "Не удалось прочитать видео");
    let info: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let streams = info["streams"].as_array().context("Нет потоков")?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .context("Нет видео")?;
    let duration = video["duration"]
        .as_str()
        .or_else(|| info["format"]["duration"].as_str())
        .context("Неизвестная длительность")?
        .parse::<f64>()?;
    let width = video["width"].as_u64().unwrap_or(0) as usize;
    let height = video["height"].as_u64().unwrap_or(0) as usize;
    ensure!(
        duration.is_finite() && duration > 0. && width > 0 && height > 0,
        "Некорректное видео"
    );
    let audio = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .enumerate()
        .map(|(i, a)| match a["tags"]["handler_name"].as_str() {
            Some("Mic ON" | "С микрофоном") => "С микрофоном".to_owned(),
            Some("Mic OFF" | "Без микрофона") => "Без микрофона".to_owned(),
            _ => format!("Дорожка {}", i + 1),
        })
        .collect();
    Ok(Meta {
        duration,
        width,
        height,
        audio,
    })
}

// Seek via the MP4 sample index, without decoding the entire file.
pub fn keyframe(path: &Path, time: f64) -> Result<f64> {
    if time <= 0.0001 {
        return Ok(0.);
    }
    let out = config::command("ffprobe.exe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-f",
            "mov",
            "-select_streams",
            "v:0",
            "-read_intervals",
            &format!("{time:.6}%+#1"),
            "-show_entries",
            "packet=pts_time,flags",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (pts, flags) = text.trim().split_once(',').context("Нет ключевого кадра")?;
    let pts = pts.parse::<f64>()?;
    ensure!(
        out.status.success() && flags.starts_with('K') && pts.is_finite() && pts <= time + 0.12,
        "Не удалось определить точку обрезки"
    );
    Ok(pts.max(0.))
}

#[cfg(test)]
pub const PREVIEW: [usize; 2] = [768, 432];
pub fn video_cmd(path: &Path, time: f64) -> std::process::Command {
    let mut cmd = config::command("ffmpeg.exe");
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "2",
        "-filter_threads",
        "1",
        "-ss",
        &format!("{time:.6}"),
        "-protocol_whitelist",
        "file",
        "-f",
        "mov",
        "-i",
    ])
    .arg(path);
    cmd
}
pub fn scale([w, h]: [usize; 2]) -> String {
    format!("scale={w}:{h}:force_original_aspect_ratio=decrease:flags=fast_bilinear,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1")
}
pub fn still(path: &Path, time: f64, size: [usize; 2]) -> Result<ColorImage> {
    let out = video_cmd(path, time)
        .args([
            "-an",
            "-sn",
            "-map",
            "0:v:0",
            "-vf",
            &scale(size),
            "-frames:v",
            "1",
            "-c:v",
            "rawvideo",
            "-threads",
            "1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()?;
    ensure!(
        out.status.success() && out.stdout.len() == size[0] * size[1] * 3,
        "Кадр недоступен"
    );
    Ok(ColorImage::from_rgb(size, &out.stdout))
}

pub fn trim(
    clip: &Clip,
    meta: &Meta,
    start: f64,
    end: f64,
    track: Option<usize>,
) -> Result<PathBuf> {
    clip.unchanged()?;
    ensure!(
        start >= 0. && end <= meta.duration + 0.001 && end - start >= 0.1,
        "Выбери отрезок от 0,1 с"
    );
    ensure!(
        track.is_none_or(|i| i < meta.audio.len()),
        "Нет такой дорожки"
    );
    let actual = keyframe(&clip.path, start)?;
    ensure!(
        (actual - start).abs() < 0.01,
        "Начало должно совпадать с ключевым кадром"
    );
    let dir = clip.path.parent().context("Нет папки")?;
    let id = config::unique();
    let tmp = dir.join(format!("Trim-{id}.partial.mp4"));
    let name = clip.name();
    let stem = name.strip_prefix("Trim-").unwrap_or(&name);
    let stem: String = stem.chars().take(56).collect();
    let dest = dir.join(format!(
        "Trim-{stem}-{}.mp4",
        &id[id.len().saturating_sub(8)..]
    ));
    ensure!(
        !tmp.try_exists()? && !dest.try_exists()?,
        "Имя занято. Попробуй ещё раз."
    );
    let run = || -> Result<()> {
        let map = track.map_or_else(|| "0:a?".to_owned(), |i| format!("0:a:{i}"));
        let out = video_cmd(&clip.path, start)
            .args([
                "-n",
                "-t",
                &format!("{:.6}", end - start),
                "-map",
                "0:v:0",
                "-map",
                &map,
                "-c",
                "copy",
                "-movflags",
                "+faststart",
            ])
            .arg(&tmp)
            .output()?;
        ensure!(
            out.status.success(),
            "Не удалось сохранить копию. Проверь место на диске и права записи."
        );
        let result = probe(&tmp)?;
        ensure!(
            (result.width, result.height) == (meta.width, meta.height)
                && result.audio.len() == track.map_or(meta.audio.len(), |_| 1)
                && (result.duration - (end - start)).abs() < 0.4,
            "Длительность или дорожки не совпали. Оригинал сохранён."
        );
        clip.unchanged()?;
        ensure!(!dest.try_exists()?, "Имя копии занято");
        fs::rename(&tmp, &dest)?;
        Ok(())
    };
    if let Err(e) = run() {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    Ok(dest)
}

// Use an absolute shell item, so punctuation in a filename can't be
// interpreted as Explorer command-line options. Called on a worker thread.
fn with_shell_item(
    path: &Path,
    use_item: impl FnOnce(
        *const windows::Win32::UI::Shell::Common::ITEMIDLIST,
    ) -> windows::core::Result<()>,
) -> Result<()> {
    use windows::{
        core::HSTRING,
        Win32::{System::Com::*, UI::Shell::*},
    };
    ensure!(
        path.is_absolute() && path.is_file(),
        "Клип перемещён или удалён"
    );
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let mut item = std::ptr::null_mut();
        let result = SHParseDisplayName(&HSTRING::from(path.as_os_str()), None, &mut item, 0, None)
            .and_then(|_| use_item(item));
        if !item.is_null() {
            CoTaskMemFree(Some(item.cast()));
        }
        CoUninitialize();
        result.context("Не удалось выделить файл в Проводнике")
    }
}

pub fn reveal(path: &Path) -> Result<()> {
    with_shell_item(path, |item| unsafe {
        windows::Win32::UI::Shell::SHOpenFolderAndSelectItems(item, None, 0)
    })
}

pub fn recycle(clip: &Clip) -> Result<()> {
    use windows::{
        core::HSTRING,
        Win32::{System::Com::*, UI::Shell::*},
    };
    clip.unchanged()?;
    // Give the last thumbnail or preview decoder time to release the file.
    use std::os::windows::fs::OpenOptionsExt;
    for attempt in 0..21 {
        match fs::OpenOptions::new()
            .access_mode(0x10000)
            .share_mode(7)
            .open(&clip.path)
        {
            Ok(_) => break,
            Err(e) if e.raw_os_error() == Some(32) && attempt < 20 => {
                std::thread::sleep(std::time::Duration::from_millis(100))
            }
            Err(e) => {
                return Err(e)
                    .context("Не удалось освободить файл. Закрой внешний плеер и повтори попытку")
            }
        }
    }
    clip.unchanged()?;
    // Never use a permanent delete as a fallback. Let the shell handle
    // confirmation for destinations where the recycle bin isn't available.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| -> Result<()> {
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            op.SetOperationFlags(
                FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO | FOF_NOERRORUI | FOF_SILENT,
            )?;
            let item: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(clip.path.as_os_str()), None)?;
            op.DeleteItem(&item, None)?;
            op.PerformOperations()?;
            ensure!(
                !op.GetAnyOperationsAborted()?.as_bool() && !clip.path.try_exists()?,
                "Файл занят или удаление отменено"
            );
            Ok(())
        })();
        CoUninitialize();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shell_resolves_exact_clip_without_opening_explorer() -> Result<()> {
        let path = std::env::temp_dir().join(format!("Откат, тест & {}.mp4", config::unique()));
        fs::write(&path, b"fixture")?;
        let result = with_shell_item(&path, |item| {
            let mut buf = [0u16; 260];
            unsafe { windows::Win32::UI::Shell::SHGetPathFromIDListW(item, &mut buf).ok()? };
            let found = String::from_utf16_lossy(&buf[..buf.iter().position(|v| *v == 0).unwrap()]);
            assert_eq!(
                Path::new(&found).canonicalize().unwrap(),
                path.canonicalize().unwrap()
            );
            Ok(())
        });
        fs::remove_file(&path)?;
        assert!(with_shell_item(&path, |_| panic!("missing clip")).is_err());
        result
    }

    #[test]
    fn library_excludes_unfinished_files_and_guards_changed_paths() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("gallery-{}", config::unique()));
        fs::create_dir(&dir)?;
        for name in ["Replay-1.MP4", "Trim-5.partial.mp4", "temp.txt", "a.mp4"] {
            fs::write(dir.join(name), b"data")?;
        }
        let list = scan(&dir)?;
        assert_eq!(list.len(), 2);
        let c = list.iter().find(|c| c.kind() == 1).unwrap();
        fs::write(&c.path, b"new contents")?;
        assert!(c.unchanged().is_err());
        for name in ["Replay-1.MP4", "Trim-5.partial.mp4", "temp.txt", "a.mp4"] {
            fs::remove_file(dir.join(name))?;
        }
        fs::remove_dir(dir)?;
        Ok(())
    }

    fn packet_hashes(path: &Path, selector: &str) -> Result<Vec<String>> {
        let out = config::command("ffprobe.exe")
            .args([
                "-v",
                "error",
                "-select_streams",
                selector,
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                "packet=data_hash",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()?;
        ensure!(out.status.success());
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                line.split_once("SHA256:")
                    .map(|(_, hash)| hash.split(',').next().unwrap().to_owned())
            })
            .collect())
    }

    #[test]
    #[ignore = "requires FFmpeg, synthetic audio/video only"]
    fn gallery_export_smoke() -> Result<()> {
        let root = config::data_dir()
            .join("test")
            .join(format!("тест клипов {}", config::unique()));
        fs::create_dir_all(&root)?;
        let file = root.join("Replay-2026-12-21_12-00-00-000.mp4");
        let out = config::command("ffmpeg.exe")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=480x270:r=30:d=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=10:sample_rate=48000",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=220:duration=10:sample_rate=48000",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-metadata:s:a:0",
                "handler_name=Mic ON",
                "-metadata:s:a:1",
                "handler_name=Mic OFF",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-threads",
                "2",
                "-g",
                "60",
                "-c:a",
                "aac",
                "-n",
            ])
            .arg(&file)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let original = fs::read(&file)?;
        let clip = Clip::from_path(file.clone())?;
        let meta = probe(&file)?;
        assert_eq!(meta.audio, ["С микрофоном", "Без микрофона"]);
        assert_eq!(still(&file, 0.5, PREVIEW)?.size, PREVIEW);
        let start = keyframe(&file, 5.25)?;
        assert_eq!(start, 4.);
        assert!(trim(&clip, &meta, 5.25, 8., None).is_err());
        assert!(trim(&clip, &meta, start, 3., None).is_err());
        let dual = trim(&clip, &meta, start, 7.4, None)?;
        let second = trim(&clip, &meta, start, 7.4, Some(1))?;
        let dual_meta = probe(&dual)?;
        assert_eq!(dual_meta.audio, meta.audio);
        assert_eq!(probe(&second)?.audio, ["Без микрофона"]);
        println!("output duration {:.3}s", dual_meta.duration);
        for (src, dst, stream) in [
            ("v:0", &dual, "v:0"),
            ("a:0", &dual, "a:0"),
            ("a:1", &dual, "a:1"),
            ("a:1", &second, "a:0"),
        ] {
            let before = packet_hashes(&file, src)?;
            let after = packet_hashes(dst, stream)?;
            assert!(after.len() > 90);
            let first = before.windows(after.len()).position(|p| p == after);
            assert!(first.is_some(), "changed packets for {src}");
            if src == "v:0" {
                assert_eq!(first, Some(120));
            }
            println!("{} identical packets {src}", after.len());
        }
        assert_eq!(scan(&root)?.len(), 3);
        assert_eq!(fs::read(&file)?, original);
        let mut player = crate::playback::Player::new(&file, 1., 2., None, [1280, 720])?;
        let mut cursor = 1.;
        let mut frames = 0;
        let mut ticks = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while cursor < 2. && std::time::Instant::now() < deadline {
            ticks += 1;
            if let Some(frame) = player.tick(&mut cursor)? {
                assert_eq!(frame.size, [1280, 720]);
                frames += 1;
            }
            std::thread::sleep(player.next_tick());
        }
        assert_eq!(cursor, 2.);
        println!("{ticks} preview ticks including startup");
        assert!(frames > 12);
        drop(player);
        fs::rename(&file, root.join("renamed.mp4"))?;
        println!("{frames} preview frames, released and renamed");
        Ok(())
    }
}
