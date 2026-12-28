//! Updates come exclusively from the public, stable GitHub Releases channel.
use crate::config;
use anyhow::{ensure, Context, Result};
use eframe::egui;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

const REPO: &str = include_str!("../distribution/release-repo.txt");
const ASSET: &str = "xivReplay-Setup.exe";
const LIMIT: u64 = 256 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    prerelease: bool,
    draft: bool,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    state: String,
    digest: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Update {
    pub version: Version,
    size: u64,
    sha256: String,
}

fn parse(bytes: &[u8], current: &str) -> Result<Option<Update>> {
    let release: Release = serde_json::from_slice(bytes).context("Непонятный ответ GitHub")?;
    let tag = release.tag_name;
    let version =
        Version::parse(tag.strip_prefix('v').unwrap_or(&tag)).context("Неверный номер релиза")?;
    if release.draft
        || release.prerelease
        || !version.pre.is_empty()
        || !version.build.is_empty()
        || version <= Version::parse(current)?
    {
        return Ok(None);
    }
    ensure!(tag == format!("v{version}"), "У релиза нестандартное имя");
    let asset = release
        .assets
        .into_iter()
        .find(|f| f.name == ASSET && f.state == "uploaded")
        .context("В релизе нет готового установщика")?;
    let hash = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .context("Установщик без контрольной суммы SHA-256")?;
    ensure!(
        (1..=LIMIT).contains(&asset.size),
        "Неверный размер установщика"
    );
    Ok(Some(Update {
        version,
        size: asset.size,
        sha256: hash.to_ascii_lowercase(),
    }))
}

fn curl(url: &str, limit: u64, timeout: u32) -> Result<Command> {
    let root = std::env::var_os("SystemRoot").context("Нет системной папки Windows")?;
    let mut cmd = Command::new(PathBuf::from(root).join("System32/curl.exe"));
    cmd.creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "--disable",
            "--silent",
            "--fail",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--location",
            "--max-redirs",
            "4",
            "--connect-timeout",
            "8",
            "--max-time",
            &timeout.to_string(),
            "--max-filesize",
            &limit.to_string(),
            "--user-agent",
            &format!("xivReplay/{CURRENT}"),
            url,
        ]);
    Ok(cmd)
}

fn check(current: &str) -> Result<Option<Update>> {
    let repo = REPO.trim();
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let result = curl(&url, 2_000_000, 20)?
        .output()
        .context("Не удалось запустить системный curl")?;
    ensure!(
        result.status.success(),
        "Не удалось проверить GitHub. Повтори позже."
    );
    parse(&result.stdout, current)
}

fn verify(mut file: impl Read, update: &Update) -> Result<()> {
    let mut hash = Sha256::new();
    let count = io::copy(&mut file, &mut hash)?;
    ensure!(
        count == update.size && format!("{:x}", hash.finalize()) == update.sha256,
        "Проверка установщика не прошла. Попробуй скачать заново."
    );
    Ok(())
}

pub struct Ready {
    pub update: Update,
    path: PathBuf,
    // Prevent replacement between verification and CreateProcess.
    _lock: File,
}
fn download(update: Update, progress: &AtomicU8) -> Result<Ready> {
    // Never use an asset URL, command or path from a JSON response.
    let url = format!(
        "https://github.com/{}/releases/download/v{}/{ASSET}",
        REPO.trim(),
        update.version
    );
    let dir = config::data_dir().join("updates");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("xivReplay-{}.exe", update.version));
    // Keep at most one completed installer from previous downloads.
    for entry in fs::read_dir(&dir)?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(version) = name
            .strip_prefix("xivReplay-")
            .and_then(|v| v.strip_suffix(".exe"))
        {
            if Version::parse(version).is_ok_and(|v| v < update.version) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let part = dir.join(format!("{}.partial", config::unique()));
    if !path.is_file() || verify(File::open(&path)?, &update).is_err() {
        let save = || -> Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&part)?;
            let mut child = curl(&url, update.size, 300)?
                .stdout(Stdio::piped())
                .spawn()?;
            let result = (|| -> io::Result<u64> {
                use std::io::Write;
                let mut stream = child.stdout.take().unwrap().take(update.size + 1);
                let mut buf = vec![0; 65536];
                let mut total = 0u64;
                loop {
                    let count = stream.read(&mut buf)?;
                    if count == 0 {
                        return Ok(total);
                    }
                    file.write_all(&buf[..count])?;
                    total += count as u64;
                    progress.store(
                        (100 * total / update.size).min(100) as u8,
                        Ordering::Relaxed,
                    );
                }
            })();
            if !matches!(result,Ok(n) if n==update.size) {
                let _ = child.kill();
            }
            let status = child.wait()?;
            ensure!(
                status.success() && result? == update.size,
                "Загрузка прервалась. Попробуй ещё раз."
            );
            file.sync_all()?;
            drop(file);
            verify(File::open(&part)?, &update)?;
            fs::rename(&part, &path)?;
            Ok(())
        };
        if let Err(e) = save() {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
    }
    let mut lock = OpenOptions::new().read(true).share_mode(1).open(&path)?;
    verify(&mut lock, &update)?;
    Ok(Ready {
        update,
        path,
        _lock: lock,
    })
}

static PENDING: Mutex<Option<Ready>> = Mutex::new(None);

// No wizard, progress window, prompts or Windows reboot. Inno restarts
// the application once it has replaced the files and closed the uninstall log.
fn setup_command(setup: &Path, target: &Path) -> Command {
    let mut cmd = Command::new(setup);
    let mut dir = std::ffi::OsString::from("/DIR=");
    dir.push(target);
    cmd.args([
        "/SP-",
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/NOCLOSEAPPLICATIONS",
        "/XIVUPDATE=2",
    ])
    .arg(dir);
    if !target.join("unins000.dat").is_file() && !target.join("unins000.exe").is_file() {
        cmd.arg("/XIVPORTABLE=1");
    }
    cmd
}

fn receipt() -> PathBuf {
    config::data_dir().join("update-pending.txt")
}

pub fn launch_pending() {
    let Some(setup) = PENDING.lock().unwrap().take() else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else { return };
    let _ = fs::write(receipt(), setup.update.version.to_string());
    if setup_command(&setup.path, dir).spawn().is_err() {
        let _ = Command::new(exe).spawn();
    }
}

pub const CHANGES: &str = include_str!(concat!(env!("OUT_DIR"), "/changes.txt"));

pub fn update_result() -> Option<bool> {
    consume_receipt(&receipt(), CURRENT)
}

fn consume_receipt(path: &Path, current: &str) -> Option<bool> {
    let version = fs::read_to_string(path).ok()?;
    let target = Version::parse(version.trim()).ok()?;
    let installed = Version::parse(current).ok()?;
    // A hidden startup should not consume this before the UI is first shown.
    fs::remove_file(path).ok()?;
    Some(installed >= target)
}

pub enum State {
    Idle,
    Checking,
    Current,
    Available(Update),
    Loading,
    Ready(Ready),
    Error(String),
}
pub struct Updater {
    pub state: State,
    rx: Option<mpsc::Receiver<State>>,
    next: Instant,
    progress: Arc<AtomicU8>,
    requested: bool,
}
impl Default for Updater {
    fn default() -> Self {
        Self {
            state: State::Idle,
            progress: Default::default(),
            requested: false,
            rx: None,
            next: Instant::now() + Duration::from_secs(5),
        }
    }
}
impl Updater {
    pub fn tick(&mut self, ctx: &egui::Context, auto: bool, prefetch: bool) {
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(state) => {
                    self.state = state;
                    self.rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.rx = None;
                    self.state = State::Error("Повтори проверку".into());
                }
                Err(_) => {}
            }
        }
        if auto && prefetch {
            if let State::Available(update) = &self.state {
                self.start(ctx, Some(update.clone()));
            }
        }
        if auto && self.rx.is_none() && !matches!(self.state, State::Ready(_)) {
            if Instant::now() >= self.next {
                self.start(ctx, None);
            } else {
                ctx.request_repaint_after(self.next.saturating_duration_since(Instant::now()));
            }
        }
    }

    pub fn start(&mut self, ctx: &egui::Context, update: Option<Update>) {
        if self.rx.is_some() {
            return;
        }
        self.requested = false;
        self.progress.store(0, Ordering::Relaxed);
        let progress = self.progress.clone();
        self.state = if update.is_some() {
            State::Loading
        } else {
            State::Checking
        };
        self.next = Instant::now() + INTERVAL;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("github-release".into())
            .spawn(move || {
                let result = match update {
                    Some(u) => download(u, &progress).map(State::Ready),
                    None => check(CURRENT).map(|u| u.map_or(State::Current, State::Available)),
                };
                let _ = tx.send(result.unwrap_or_else(|e| State::Error(e.to_string())));
                ctx.request_repaint();
            });

        if worker.is_err() {
            self.rx = None;
            self.state = State::Error("Не удалось запустить обновление".into());
        }
    }

    pub fn progress(&self) -> u8 {
        self.progress.load(Ordering::Relaxed)
    }
    pub fn requested(&self) -> bool {
        self.requested
    }

    // Only the explicit button sets this intent. A prefetch alone can never
    // cause a restart, even if an old download failed or was interrupted.
    pub fn request(&mut self, ctx: &egui::Context) {
        if let State::Available(update) = &self.state {
            self.start(ctx, Some(update.clone()));
        }
        self.requested = matches!(self.state, State::Loading | State::Ready(_));
        ctx.request_repaint();
    }

    pub fn take_install(
        &mut self,
        idle: bool,
        prepare: impl FnOnce() -> bool,
    ) -> Result<Option<Ready>> {
        if !self.requested {
            return Ok(None);
        }
        if !matches!(self.state, State::Loading | State::Ready(_)) {
            self.requested = false;
            if let State::Error(message) = &self.state {
                anyhow::bail!("Обновление не установлено. {message}");
            }
            return Ok(None);
        }
        if !idle {
            self.requested = false;
            anyhow::bail!("Обновление отложено. После завершения захвата нажми «Обновить».");
        }
        if matches!(self.state, State::Loading) {
            return Ok(None);
        }
        self.requested = false;
        ensure!(
            prepare(),
            "Дождись сохранения клипа и нажми «Обновить» ещё раз."
        );
        let State::Ready(setup) = std::mem::replace(&mut self.state, State::Idle) else {
            unreachable!()
        };
        Ok(Some(setup))
    }

    pub fn queue_install(setup: Ready) {
        *PENDING.lock().unwrap() = Some(setup);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_notes_only_after_success_and_only_once() -> Result<()> {
        let path = std::env::temp_dir().join(format!("xivReplay-update-{}", config::unique()));
        assert_eq!(consume_receipt(&path, CURRENT), None);
        fs::write(&path, "0.10.3")?;
        assert_eq!(consume_receipt(&path, "0.10.2"), Some(false));
        fs::write(&path, CURRENT)?;
        assert_eq!(consume_receipt(&path, CURRENT), Some(true));
        assert_eq!(consume_receipt(&path, CURRENT), None);
        if Version::parse(CURRENT)?.pre.is_empty() {
            assert!(!CHANGES.is_empty());
            assert!(!CHANGES.contains("Как обновиться"));
        }
        Ok(())
    }
    fn release(tag: &str) -> serde_json::Value {
        serde_json::json!({"tag_name":tag,"draft":false,"prerelease":false,
          "assets":[{"name":ASSET,"size":3,"state":"uploaded","digest":format!("sha256:{:x}",Sha256::digest(b"abc"))}]})
    }
    fn parse_test(value: serde_json::Value) -> Result<Option<Update>> {
        parse(&serde_json::to_vec(&value)?, "0.9.0")
    }
    #[test]
    fn only_new_stable_versions_are_offered() -> Result<()> {
        for tag in ["v0.9.0", "v0.8.4", "v0.10.0-beta.1", "v1.0.0+build"] {
            assert!(parse_test(release(tag))?.is_none());
        }
        for field in ["draft", "prerelease"] {
            let mut r = release("v0.10.0");
            r[field] = true.into();
            assert!(parse_test(r)?.is_none());
        }
        assert!(parse_test(release("v0.10.0"))?.is_some());
        assert!(parse_test(release("v1.0.0/../evil")).is_err());
        Ok(())
    }
    #[test]
    fn unverified_assets_are_rejected() {
        for (field, val) in [
            ("name", "unsafe.exe".into()),
            ("state", "starter".into()),
            ("size", 0.into()),
            ("size", (LIMIT + 1).into()),
            ("digest", "sha256:abc".into()),
            ("digest", serde_json::Value::Null),
        ] {
            let mut r = release("v0.10.0");
            r["assets"][0][field] = val;
            assert!(parse_test(r).is_err());
        }
        let update = parse_test(release("v0.10.0")).unwrap().unwrap();
        assert!(verify(&b"abc"[..], &update).is_ok());
        assert!(verify(&b"abd"[..], &update).is_err());
        assert!(verify(&b"ab"[..], &update).is_err());
    }
    fn ready_stub() -> Ready {
        let path = std::env::current_exe().unwrap();
        Ready {
            update: parse_test(release("v0.10.0")).unwrap().unwrap(),
            _lock: File::open(&path).unwrap(),
            path,
        }
    }

    #[test]
    fn prefetch_and_failed_download_never_restart_without_consent() {
        let ctx = egui::Context::default();
        let mut u = Updater {
            state: State::Ready(ready_stub()),
            ..Default::default()
        };
        assert!(u.take_install(true, || panic!()).unwrap().is_none());
        u.request(&ctx);
        assert!(u.take_install(true, || true).unwrap().is_some());
        assert!(u.take_install(true, || panic!()).unwrap().is_none());
        u.state = State::Loading;
        u.request(&ctx);
        u.state = State::Error("network".into());
        assert!(u.take_install(true, || panic!()).is_err());
        u.state = State::Ready(ready_stub());
        assert!(u.take_install(true, || panic!()).unwrap().is_none());
    }

    #[test]
    fn a_single_click_applies_the_verified_download_unless_capture_started() {
        let ctx = egui::Context::default();
        for interrupted in [true, false] {
            let mut u = Updater {
                state: State::Loading,
                ..Default::default()
            };
            u.request(&ctx);
            assert!(u.take_install(true, || panic!()).unwrap().is_none());
            if interrupted {
                assert!(u.take_install(false, || panic!()).is_err());
            }
            u.state = State::Ready(ready_stub());
            assert_eq!(
                u.take_install(true, || true).unwrap().is_some(),
                !interrupted
            );
        }
        let mut u = Updater {
            state: State::Ready(ready_stub()),
            ..Default::default()
        };
        u.request(&ctx);
        assert!(u.take_install(true, || false).is_err());
        assert!(matches!(u.state, State::Ready(_)));
        assert!(u.take_install(true, || panic!()).unwrap().is_none());
    }

    #[test]
    fn silent_setup_preserves_unicode_target_and_disallows_windows_restart() {
        let folder = std::env::temp_dir().join(format!("проверка пробел {}", config::unique()));
        fs::create_dir_all(&folder).unwrap();
        for portable in [true, false] {
            let marker = folder.join("unins000.dat");
            if !portable {
                fs::write(&marker, b"test").unwrap();
            }
            let cmd = setup_command(Path::new("setup.exe"), &folder);
            let args = cmd
                .get_args()
                .map(|a| a.to_string_lossy().to_string())
                .collect::<Vec<_>>();
            for arg in [
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/SP-",
                "/XIVUPDATE=2",
            ] {
                assert!(args.iter().any(|a| a == arg));
            }
            assert!(args.contains(&format!("/DIR={}", folder.display())));
            assert_eq!(args.iter().any(|s| s == "/XIVPORTABLE=1"), portable);
            if !portable {
                fs::remove_file(marker).unwrap();
            }
        }
        fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn update_handshake_only_when_engine_is_idle() {
        let engine = crate::engine::Engine::start(Default::default());
        let (reply, rx) = mpsc::sync_channel(0);
        drop(rx);
        engine
            .commands
            .send(crate::engine::Command::PrepareUpdate(reply))
            .unwrap();
        assert!(engine.prepare_update());
        assert!(!engine.prepare_update());
    }
    #[test]
    #[ignore = "requires published release and an isolated LOCALAPPDATA"]
    fn public_channel_download() -> Result<()> {
        ensure!(
            config::data_dir()
                .components()
                .any(|c| c.as_os_str() == "qa092"),
            "use isolated profile"
        );
        assert!(check(CURRENT)?.is_none());
        let update = check("0.10.2")?.context("no new version for 0.10.2")?;
        assert_eq!(update.version.to_string(), CURRENT);
        let ready = download(update, &AtomicU8::default())?;
        ensure!(fs::metadata(&ready.path)?.len() == ready.update.size);
        println!(
            "verified {} {} bytes",
            ready.update.version, ready.update.size
        );
        Ok(())
    }
}
