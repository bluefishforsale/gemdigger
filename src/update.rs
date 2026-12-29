//! Asks GitHub whether a newer release exists and, if the player agrees,
//! swaps the installed game for it, so nobody has to come back to the
//! download page for every fix.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use sha2::{Digest, Sha256};

use crate::log;

const REPO: &str = "bluefishforsale/gemdigger";
/// Where to send a player whose update didn't work.
pub const DOWNLOAD_PAGE: &str = "github.com/bluefishforsale/gemdigger/releases";
// NOTE: the Developer ID team every macOS release is signed by. A download
// signed by anyone else is thrown away, so a changed signing team means
// updating this first and shipping that build the old way.
const TEAM_ID: &str = "6U2BDWRU5F";
const EXE: &str = "gemdigger.exe";
const DMG: &str = "gemdigger-macos.dmg";
const APP: &str = "GemDigger.app";
const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;
// NOTE: full paths, never bare names, so nothing earlier on PATH can stand in
// for the tools that vouch for a download.
const CODESIGN: &str = "/usr/bin/codesign";
const SPCTL: &str = "/usr/sbin/spctl";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const DITTO: &str = "/usr/bin/ditto";
const OPEN: &str = "/usr/bin/open";
/// How long an offer is on screen before an answer counts, so a key or click
/// meant for the game can't accept it.
const ANSWER_AFTER: Duration = Duration::from_millis(750);
/// Held for the two renames of a swap, between which the install path is empty.
static SWAPPING: Mutex<()> = Mutex::new(());

/// A release number, `x.y.z`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    /// Reads `0.4.1` or `v0.4.1`; anything else is not a version.
    pub fn parse(s: &str) -> Option<Version> {
        let mut parts = s.strip_prefix('v').unwrap_or(s).split('.');
        let mut next = || parts.next()?.parse().ok();
        let v = Version([next()?, next()?, next()?]);
        parts.next().is_none().then_some(v)
    }

    /// The version this build was compiled as.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version([0, 0, 0]))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [x, y, z] = self.0;
        write!(f, "{x}.{y}.{z}")
    }
}

/// A copy of the game this code knows how to replace.
#[derive(Clone, Debug)]
enum Install {
    /// The Windows exe, wherever it was put.
    Exe(PathBuf),
    /// The macOS app bundle the running binary sits inside.
    Bundle(PathBuf),
}

impl Install {
    /// `None` for a copy that isn't an installed release, such as a `cargo run` build.
    fn find() -> Option<Install> {
        let exe = std::env::current_exe().ok()?;
        if cfg!(windows) {
            return Install::exe(exe);
        }
        if cfg!(target_os = "macos") {
            return Install::bundle(&exe);
        }
        None
    }

    /// The Windows exe, unless cargo built it and runs it from its `target` folder.
    ///
    /// NOTE: cargo puts a build in `target/<profile>` or `target/<triple>/<profile>`.
    /// Missing one would let a dev build offer to replace itself with the release.
    fn exe(exe: PathBuf) -> Option<Install> {
        let built = exe
            .ancestors()
            .skip(2)
            .take(2)
            .any(|dir| dir.file_name() == Some(OsStr::new("target")));
        (!built).then_some(Install::Exe(exe))
    }

    /// The app bundle a macOS binary sits inside, as `X.app/Contents/MacOS/x`.
    fn bundle(exe: &Path) -> Option<Install> {
        let bundle = exe.ancestors().nth(3)?;
        (bundle.extension()? == "app").then(|| Install::Bundle(bundle.to_path_buf()))
    }

    fn path(&self) -> &Path {
        match self {
            Install::Exe(p) | Install::Bundle(p) => p,
        }
    }
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .user_agent(env!("CARGO_PKG_NAME"))
        .build()
        .into()
}

/// The newest published release.
fn latest() -> anyhow::Result<Version> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let body = agent(Duration::from_secs(15))
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| format!("unable to ask {url} for the latest release"))?
        .body_mut()
        .read_to_string()
        .with_context(|| format!("unable to read the answer from {url}"))?;
    let release: serde_json::Value =
        serde_json::from_str(&body).with_context(|| format!("{url} didn't answer in JSON"))?;
    let tag = release
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or_else(|| anyhow!("{url} named no release tag"))?;
    Version::parse(tag).ok_or_else(|| anyhow!("release tag \"{tag}\" is not a version"))
}

/// The checksum a release's `SHA256SUMS` lists for one of its files.
fn listed_sum<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (sum, name) = line.split_once("  ")?;
        (name == file && sum.len() == 64).then_some(sum)
    })
}

/// Writes everything `from` yields to a new file at `to` and returns its SHA-256.
/// Stops between chunks once `cancel` is set. A copy that doesn't finish
/// leaves no file behind.
fn save(from: &mut impl Read, to: &Path, cancel: &AtomicBool) -> anyhow::Result<String> {
    let saved = write_out(from, to, cancel);
    if saved.is_err() {
        let _ = remove(to);
    }
    saved
}

fn write_out(from: &mut impl Read, to: &Path, cancel: &AtomicBool) -> anyhow::Result<String> {
    let mut file =
        File::create(to).with_context(|| format!("unable to create \"{}\"", to.display()))?;
    let mut sum = Sha256::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let n = match from.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("the download stopped"),
        };
        let got = chunk.get(..n).unwrap_or_default();
        sum.update(got);
        file.write_all(got)
            .with_context(|| format!("unable to write \"{}\"", to.display()))?;
    }
    Ok(sum.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Downloads a release file to `to` and refuses it unless it matches the
/// release's checksum. A download that fails or is cancelled leaves no file.
fn fetch(version: Version, file: &str, to: &Path, cancel: &AtomicBool) -> anyhow::Result<()> {
    let base = format!("https://github.com/{REPO}/releases/download/v{version}");
    // NOTE: a stalled download is only stopped by this timeout or by `cancel`,
    // which is checked between chunks; the player's cancel never waits on it.
    let agent = agent(Duration::from_secs(600));
    let sums_url = format!("{base}/SHA256SUMS");
    let sums = agent
        .get(&sums_url)
        .call()
        .with_context(|| format!("unable to download {sums_url}"))?
        .body_mut()
        .read_to_string()
        .with_context(|| format!("unable to finish downloading {sums_url}"))?;
    let expected =
        listed_sum(&sums, file).ok_or_else(|| anyhow!("SHA256SUMS has no entry for {file}"))?;
    let url = format!("{base}/{file}");
    let mut response = agent
        .get(&url)
        .call()
        .with_context(|| format!("unable to download {url}"))?;
    let mut body = response
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD)
        .reader();
    let actual = save(&mut body, to, cancel)
        .with_context(|| format!("unable to finish downloading {url}"))?;
    if actual != expected {
        let _ = remove(to);
        bail!("checksum mismatch for {file}: expected {expected}, got {actual}");
    }
    Ok(())
}

/// Where a copy waits beside the real one: `.new-gemdigger.exe` for `gemdigger.exe`.
///
/// NOTE: the tag goes in front so the extension survives. Windows picks how to
/// read a file's signature from its extension and calls a `.new` file unsigned.
fn beside(path: &Path, tag: &str) -> PathBuf {
    let mut name = OsString::from(format!(".{tag}-"));
    name.push(path.file_name().unwrap_or_default());
    path.with_file_name(name)
}

fn remove(path: &Path) -> std::io::Result<()> {
    let gone = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match gone {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Puts `staged` where `current` is, leaving `current` beside it as the old copy.
///
/// NOTE: renames only, never a copy over the top. Windows lets a running exe
/// be renamed but not overwritten, and a rename can't leave half a game behind.
fn swap(current: &Path, staged: &Path) -> anyhow::Result<()> {
    let old = beside(current, "old");
    remove(&old).with_context(|| format!("unable to clear \"{}\"", old.display()))?;
    std::fs::rename(current, &old)
        .with_context(|| format!("unable to move \"{}\" aside", current.display()))?;
    if let Err(e) = std::fs::rename(staged, current) {
        let _ = std::fs::rename(&old, current);
        return Err(e).with_context(|| {
            format!(
                "unable to move \"{}\" into place; kept the old one",
                staged.display()
            )
        });
    }
    Ok(())
}

/// Keeps a helper program from flashing a console window over the game.
#[cfg(windows)]
fn windowless(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn windowless(_: &mut Command) {}

fn finish(mut command: Command) -> anyhow::Result<()> {
    windowless(&mut command);
    let program = command.get_program().to_string_lossy().into_owned();
    let out = command
        .output()
        .with_context(|| format!("unable to run {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn run(program: &str, args: &[&OsStr]) -> anyhow::Result<()> {
    let mut command = Command::new(program);
    command.args(args);
    finish(command)
}

/// Refuses a Windows exe unless it carries a valid Authenticode signature
/// from the same publisher as `running`.
///
/// NOTE: the checksum only proves the download matches the release page. This
/// is what stops a tampered release from running. Comparing against the
/// running copy keeps the publisher's name out of the source, and means an
/// unsigned build can't update itself at all.
fn check_authenticode(staged: &Path, running: &Path) -> anyhow::Result<()> {
    let root = std::env::var_os("SystemRoot").ok_or_else(|| anyhow!("SystemRoot is not set"))?;
    finish(authenticode(&root, staged, running))
}

/// The Windows PowerShell run that compares `staged`'s signer with `running`'s.
fn authenticode(system_root: &OsStr, staged: &Path, running: &Path) -> Command {
    // The paths travel as environment variables so nothing in them is ever
    // read as PowerShell.
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
        $new = Get-AuthenticodeSignature -LiteralPath $env:GEMDIGGER_STAGED; \
        $old = Get-AuthenticodeSignature -LiteralPath $env:GEMDIGGER_RUNNING; \
        if ($new.Status -ne 'Valid') { throw \"the download's signature is $($new.Status)\" }; \
        if ($old.Status -ne 'Valid') { throw \"this copy's signature is $($old.Status)\" }; \
        if ($new.SignerCertificate.Subject -ne $old.SignerCertificate.Subject) { \
            throw \"the download is signed by $($new.SignerCertificate.Subject)\" }";
    // NOTE: the full path, never a bare name. A bare name is looked up in the
    // game's own folder first, where a planted powershell.exe would vouch for anything.
    let powershell = Path::new(system_root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut command = Command::new(powershell);
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        // NOTE: started from PowerShell 7, the game inherits its module path,
        // and Windows PowerShell then can't load the module this command lives in.
        // Without the variable it falls back to its own.
        .env_remove("PSModulePath")
        .env("GEMDIGGER_STAGED", staged)
        .env("GEMDIGGER_RUNNING", running);
    command
}

/// Refuses an app that isn't ours and notarized, whatever its checksum says.
///
/// NOTE: the checksum only proves the download matches the release page. This
/// is what stops a tampered release from running: Apple's signature, from our team.
fn check_signature(app: &Path) -> anyhow::Result<()> {
    let ours = format!("-R=anchor apple generic and certificate leaf[subject.OU] = \"{TEAM_ID}\"");
    run(
        CODESIGN,
        &[
            "--verify".as_ref(),
            "--deep".as_ref(),
            "--strict".as_ref(),
            ours.as_ref(),
            app.as_ref(),
        ],
    )?;
    run(
        SPCTL,
        &[
            "--assess".as_ref(),
            "--type".as_ref(),
            "execute".as_ref(),
            app.as_ref(),
        ],
    )
}

/// Downloads the release disk image and copies the app out of it to `staged`.
fn fetch_app(version: Version, staged: &Path, cancel: &AtomicBool) -> anyhow::Result<()> {
    let tmp = std::env::temp_dir().join(format!("gemdigger-update-{}", std::process::id()));
    let mount = tmp.join("mount");
    std::fs::create_dir_all(&mount)
        .with_context(|| format!("unable to create \"{}\"", mount.display()))?;
    let image = tmp.join(DMG);
    let copied = fetch(version, DMG, &image, cancel)
        .and_then(|()| {
            run(
                HDIUTIL,
                &[
                    "attach".as_ref(),
                    "-nobrowse".as_ref(),
                    "-readonly".as_ref(),
                    "-noautoopen".as_ref(),
                    "-mountpoint".as_ref(),
                    mount.as_ref(),
                    image.as_ref(),
                ],
            )
        })
        .and_then(|()| {
            let copied = run(DITTO, &[mount.join(APP).as_ref(), staged.as_ref()]);
            let _ = run(HDIUTIL, &["detach".as_ref(), mount.as_ref()]);
            copied
        });
    let _ = std::fs::remove_dir_all(&tmp);
    copied
}

/// Downloads `version`, checks it, and puts it where the running copy is.
/// Gives up before the swap once `cancel` is set.
fn install(target: &Install, version: Version, cancel: &AtomicBool) -> anyhow::Result<()> {
    // NOTE: every install passes here, so an older or equal release can never
    // replace the running copy, whatever the caller compared.
    let current = Version::current();
    if version <= current {
        bail!("{version} is not newer than {current}");
    }
    let staged = beside(target.path(), "new");
    remove(&staged).with_context(|| format!("unable to clear \"{}\"", staged.display()))?;
    let ready = match target {
        Install::Exe(running) => {
            fetch(version, EXE, &staged, cancel).and_then(|()| check_authenticode(&staged, running))
        }
        Install::Bundle(_) => {
            fetch_app(version, &staged, cancel).and_then(|()| check_signature(&staged))
        }
    };
    let swapped = ready.and_then(|()| {
        let _swapping = SWAPPING.lock().unwrap_or_else(PoisonError::into_inner);
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        swap(target.path(), &staged)
    });
    if swapped.is_err() {
        let _ = remove(&staged);
        return swapped;
    }
    // Windows won't delete an exe that's still running; the next launch does.
    let _ = remove(&beside(target.path(), "old"));
    swapped
}

fn launch(target: &Install) -> anyhow::Result<()> {
    let mut command = match target {
        Install::Exe(exe) => Command::new(exe),
        Install::Bundle(app) => {
            let mut open = Command::new(OPEN);
            open.arg("-n").arg(app);
            open
        }
    };
    command
        .spawn()
        .with_context(|| format!("unable to start \"{}\"", target.path().display()))?;
    Ok(())
}

/// What happened to an update the player agreed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The new version is in place; save, call `restart`, and quit.
    Installed,
    Failed,
}

enum State {
    Idle,
    Checking(Receiver<Version>),
    /// Since when the offer has been on screen.
    Offered(Version, Instant),
    /// With the flag that tells the download to stop.
    Installing(Version, Receiver<bool>, Arc<AtomicBool>),
}

/// Clears what an earlier update left beside the install: the old copy, and a
/// download that a quit or crash cut short.
fn tidy(target: &Install) {
    let _ = remove(&beside(target.path(), "old"));
    let _ = remove(&beside(target.path(), "new"));
}

/// The update check and install, run off the main thread so a slow network
/// never stalls a frame.
pub struct Updater {
    target: Option<Install>,
    state: State,
}

impl Updater {
    /// Clears out what the last update left behind and asks GitHub for the
    /// latest release. Does nothing for a copy it couldn't replace anyway.
    pub fn start() -> Updater {
        let target = Install::find();
        let Some(found) = &target else {
            return Updater {
                target,
                state: State::Idle,
            };
        };
        // The previous version can still be exiting right after an update;
        // if so this fails and the next launch clears it.
        tidy(found);
        let (tx, rx) = channel();
        std::thread::spawn(move || match latest() {
            Ok(v) if v > Version::current() => {
                log::line(&format!("update available: {v}"));
                let _ = tx.send(v);
            }
            Ok(_) => {}
            Err(e) => log::line(&format!("update check: {e:#}")),
        });
        Updater {
            target,
            state: State::Checking(rx),
        }
    }

    /// Call every frame. Reports once when an install finishes either way.
    pub fn poll(&mut self) -> Option<Outcome> {
        match &self.state {
            State::Checking(rx) => {
                match rx.try_recv() {
                    Ok(v) => self.state = State::Offered(v, Instant::now()),
                    Err(TryRecvError::Disconnected) => self.state = State::Idle,
                    Err(TryRecvError::Empty) => {}
                }
                None
            }
            State::Installing(_, rx, _) => {
                let done = match rx.try_recv() {
                    Ok(true) => Outcome::Installed,
                    Ok(false) | Err(TryRecvError::Disconnected) => Outcome::Failed,
                    Err(TryRecvError::Empty) => return None,
                };
                self.state = State::Idle;
                Some(done)
            }
            State::Idle | State::Offered(..) => None,
        }
    }

    /// The newer version waiting on the player's answer.
    pub fn offered(&self) -> Option<Version> {
        match self.state {
            State::Offered(v, _) => Some(v),
            _ => None,
        }
    }

    /// The version being downloaded right now.
    pub fn installing(&self) -> Option<Version> {
        match self.state {
            State::Installing(v, ..) => Some(v),
            _ => None,
        }
    }

    /// Whether the offer has been on screen long enough for an answer to count.
    fn answerable(&self) -> bool {
        matches!(self.state, State::Offered(_, since) if since.elapsed() >= ANSWER_AFTER)
    }

    /// The player said yes: download and install in the background. Ignored
    /// until the offer has been on screen for a moment.
    pub fn accept(&mut self) {
        if !self.answerable() {
            return;
        }
        let (State::Offered(version, _), Some(target)) = (&self.state, self.target.clone()) else {
            return;
        };
        let version = *version;
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let done = install(&target, version, &stop);
            if let Err(e) = &done {
                log::line(&format!("update to {version}: {e:#}"));
            }
            let _ = tx.send(done.is_ok());
        });
        self.state = State::Installing(version, rx, cancel);
    }

    /// The player said not now; the next launch asks again. Ignored until the
    /// offer has been on screen for a moment.
    pub fn decline(&mut self) {
        if self.answerable() {
            self.state = State::Idle;
        }
    }

    /// The player gave up on the download. The game carries on at once; the
    /// download stops at its next chunk and removes what it wrote.
    pub fn cancel(&mut self) {
        if let State::Installing(version, _, cancel) = &self.state {
            cancel.store(true, Ordering::Relaxed);
            log::line(&format!("update to {version}: cancelled"));
            self.state = State::Idle;
        }
    }

    /// Starts the freshly installed version. The caller quits right after.
    pub fn restart(&self) {
        let Some(target) = &self.target else {
            return;
        };
        if let Err(e) = launch(target) {
            log::line(&format!("{e:#}"));
        }
    }
}

impl Drop for Updater {
    // NOTE: between the swap's two renames there is no game at the install
    // path, so quitting then would leave nothing to launch next time. The game
    // waits out a swap that's under way before it exits.
    fn drop(&mut self) {
        drop(SWAPPING.lock().unwrap_or_else(PoisonError::into_inner));
    }
}

/// `--update`: check and install from the command line, with no window.
pub fn run_cli() -> anyhow::Result<String> {
    let target = Install::find().ok_or_else(|| anyhow!("this copy isn't an installed release"))?;
    tidy(&target);
    let current = Version::current();
    let newest = latest()?;
    if newest <= current {
        return Ok(format!("{current} is up to date"));
    }
    install(&target, newest, &AtomicBool::new(false))?;
    Ok(format!("updated {current} to {newest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gemdigger-update-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 0.10.0 is newer than 0.9.0: versions compare as numbers, not as text.
    #[test]
    fn versions_compare_by_number_not_by_text() {
        let v = |s| Version::parse(s).unwrap();
        assert!(v("0.10.0") > v("0.9.0"));
        assert!(v("v1.0.0") > v("0.99.99"));
        assert_eq!(v("v0.4.1"), v("0.4.1"));
    }

    /// The tag goes into a download URL, so only a plain x.y.z may pass.
    #[test]
    fn a_tag_that_is_not_x_y_z_is_no_version() {
        for bad in [
            "",
            "v1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3/../x",
            "1.2.-3",
            "nightly",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?} parsed as a version");
        }
    }

    /// This build's own version has to parse, or it would update to anything.
    #[test]
    fn the_build_knows_its_own_version() {
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    /// The sum has to be the one for this file, not its neighbour in the list.
    #[test]
    fn the_checksum_is_read_for_the_named_file_only() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let sums = format!("{a}  gemdigger-macos.dmg\n{b}  gemdigger.exe\n");
        assert_eq!(listed_sum(&sums, "gemdigger.exe"), Some(b.as_str()));
        assert_eq!(listed_sum(&sums, "gemdigger-macos.dmg"), Some(a.as_str()));
        assert_eq!(listed_sum(&sums, "digger.exe"), None);
        assert_eq!(listed_sum("abc  gemdigger.exe\n", "gemdigger.exe"), None);
    }

    /// After a swap the new copy is in place and the old one is kept beside it.
    #[test]
    fn a_swap_keeps_the_old_copy_beside_the_new_one() {
        let dir = scratch("swap");
        let current = dir.join("gemdigger.exe");
        let staged = beside(&current, "new");
        std::fs::write(&current, "old").unwrap();
        std::fs::write(&staged, "new").unwrap();
        std::fs::write(beside(&current, "old"), "older").unwrap();
        swap(&current, &staged).unwrap();
        assert_eq!(std::fs::read_to_string(&current).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(beside(&current, "old")).unwrap(),
            "old"
        );
        assert!(!staged.exists(), "the staged copy was left behind");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A Mac app is a folder; the same swap has to move it whole.
    #[test]
    fn a_swap_moves_a_whole_app_folder() {
        let dir = scratch("bundle");
        let current = dir.join("GemDigger.app");
        let staged = beside(&current, "new");
        for (app, body) in [(&current, "old"), (&staged, "new")] {
            std::fs::create_dir_all(app.join("Contents")).unwrap();
            std::fs::write(app.join("Contents/Info.plist"), body).unwrap();
        }
        swap(&current, &staged).unwrap();
        let plist = |app: &Path| std::fs::read_to_string(app.join("Contents/Info.plist")).unwrap();
        assert_eq!(plist(&current), "new");
        assert_eq!(plist(&beside(&current, "old")), "old");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An exe nobody signed must never replace the game, even with a matching checksum.
    #[cfg(windows)]
    #[test]
    fn an_unsigned_exe_is_refused() {
        let dir = scratch("unsigned");
        let unsigned = dir.join("gemdigger.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &unsigned).unwrap();
        let refused = check_authenticode(&beside(&unsigned, "new"), &unsigned);
        assert!(refused.is_err(), "a missing download passed the check");
        std::fs::copy(&unsigned, beside(&unsigned, "new")).unwrap();
        let refused = check_authenticode(&beside(&unsigned, "new"), &unsigned).unwrap_err();
        assert!(
            format!("{refused:#}").contains("NotSigned"),
            "refused for the wrong reason: {refused:#}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The staged copy keeps its extension, which Windows reads the signature by.
    #[test]
    fn a_staged_copy_keeps_its_extension() {
        let staged = beside(Path::new("games/gemdigger.exe"), "new");
        assert_eq!(staged, Path::new("games/.new-gemdigger.exe"));
    }

    /// If the new copy can't be moved in, the game she had must still be there.
    #[test]
    fn a_failed_swap_puts_the_old_copy_back() {
        let dir = scratch("failed");
        let current = dir.join("gemdigger.exe");
        std::fs::write(&current, "old").unwrap();
        let missing = beside(&current, "new");
        assert!(swap(&current, &missing).is_err());
        assert_eq!(std::fs::read_to_string(&current).unwrap(), "old");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A Windows dev build runs from cargo's `target` folder and must never
    /// offer to replace itself; an exe anywhere else is an install.
    #[test]
    fn a_windows_exe_in_cargo_target_is_no_install() {
        for built in [
            "C:/src/gemdigger/target/debug/gemdigger.exe",
            "C:/src/gemdigger/target/release/gemdigger.exe",
            "C:/src/gemdigger/target/x86_64-pc-windows-msvc/release/gemdigger.exe",
        ] {
            assert!(
                Install::exe(PathBuf::from(built)).is_none(),
                "{built} was taken for an install"
            );
        }
        for installed in [
            "C:/Users/kid/Desktop/gemdigger.exe",
            "C:/Games/GemDigger/gemdigger.exe",
            "D:/target/gemdigger.exe",
            "gemdigger.exe",
        ] {
            assert!(
                Install::exe(PathBuf::from(installed)).is_some(),
                "{installed} was not taken for an install"
            );
        }
    }

    /// A Mac binary is only an install inside `X.app/Contents/MacOS`.
    #[test]
    fn a_mac_binary_outside_an_app_is_no_install() {
        let app = Install::bundle(Path::new(
            "/Applications/GemDigger.app/Contents/MacOS/gemdigger",
        ));
        assert_eq!(
            app.as_ref().map(Install::path),
            Some(Path::new("/Applications/GemDigger.app"))
        );
        assert!(Install::bundle(Path::new("/src/gemdigger/target/debug/gemdigger")).is_none());
    }

    /// A reader that yields the same chunk forever and sets `cancel` after the first.
    struct Endless<'a> {
        cancel: &'a AtomicBool,
    }

    impl Read for Endless<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.cancel.store(true, Ordering::Relaxed);
            buf.fill(b'x');
            Ok(buf.len())
        }
    }

    /// A cancelled download stops at the next chunk and leaves no partial file.
    #[test]
    fn a_cancelled_download_stops_and_leaves_nothing() {
        let dir = scratch("cancel");
        let to = dir.join("gemdigger.exe");
        let cancel = AtomicBool::new(false);
        let saved = save(&mut Endless { cancel: &cancel }, &to, &cancel);
        assert!(saved.is_err(), "a cancelled download finished");
        assert!(
            !to.exists(),
            "a cancelled download left \"{}\"",
            to.display()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct Broken;

    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("connection reset"))
        }
    }

    /// A download the network drops leaves no partial file either.
    #[test]
    fn a_dropped_download_leaves_nothing() {
        let dir = scratch("dropped");
        let to = dir.join("gemdigger.exe");
        assert!(save(&mut Broken, &to, &AtomicBool::new(false)).is_err());
        assert!(!to.exists(), "a dropped download left \"{}\"", to.display());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A finished download is on disk whole, with the SHA-256 of what was written.
    #[test]
    fn a_finished_download_is_saved_with_its_checksum() {
        let dir = scratch("saved");
        let to = dir.join("gemdigger.exe");
        let sum = save(&mut b"abc".as_slice(), &to, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            sum,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(std::fs::read(&to).unwrap(), b"abc");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An older release, or the same one, must never replace the running copy.
    #[test]
    fn an_install_that_is_not_newer_is_refused() {
        let dir = scratch("rollback");
        let target = Install::Exe(dir.join("gemdigger.exe"));
        let current = Version::current();
        let [x, y, z] = current.0;
        let older = if z > 0 {
            Version([x, y, z - 1])
        } else {
            Version([0, 0, 0])
        };
        for version in [current, older] {
            let refused = install(&target, version, &AtomicBool::new(false)).unwrap_err();
            assert!(
                format!("{refused:#}").contains("not newer"),
                "{version} refused for the wrong reason: {refused:#}"
            );
        }
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "a refused install wrote something"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn offered(target: Option<Install>, version: Version, ago: Duration) -> Updater {
        let since = Instant::now().checked_sub(ago).unwrap();
        Updater {
            target,
            state: State::Offered(version, since),
        }
    }

    /// A key or click meant for the game, on the frame the offer appears,
    /// must not answer it.
    #[test]
    fn an_offer_ignores_answers_until_it_has_been_seen() {
        let dir = scratch("answer");
        let target = Some(Install::Exe(dir.join("gemdigger.exe")));
        let mut fresh = offered(target.clone(), Version([0, 0, 0]), Duration::ZERO);
        fresh.accept();
        fresh.decline();
        assert_eq!(
            fresh.offered(),
            Some(Version([0, 0, 0])),
            "an answer counted at once"
        );

        let mut seen = offered(target, Version([0, 0, 0]), ANSWER_AFTER);
        seen.accept();
        assert_eq!(
            seen.installing(),
            Some(Version([0, 0, 0])),
            "accept didn't count"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            if let Some(o) = seen.poll() {
                break o;
            }
            assert!(Instant::now() < deadline, "the install never finished");
            std::thread::sleep(Duration::from_millis(10));
        };
        // 0.0.0 is older than this build, so the install itself refuses it.
        assert_eq!(outcome, Outcome::Failed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Cancel drops the panel at once, whatever the download is doing.
    #[test]
    fn a_cancel_returns_to_the_game_at_once() {
        let (_tx, rx) = channel();
        let mut updater = Updater {
            target: None,
            state: State::Installing(Version([9, 0, 0]), rx, Arc::new(AtomicBool::new(false))),
        };
        let State::Installing(_, _, cancel) = &updater.state else {
            unreachable!()
        };
        let cancel = Arc::clone(cancel);
        updater.cancel();
        assert_eq!(updater.installing(), None);
        assert!(
            cancel.load(Ordering::Relaxed),
            "the download was never told to stop"
        );
    }

    /// Between the swap's two renames there is no game at the install path,
    /// so quitting then would leave nothing to launch. Quitting waits.
    #[test]
    fn quitting_waits_for_a_swap_under_way() {
        let swapping = SWAPPING.lock().unwrap_or_else(PoisonError::into_inner);
        let updater = Updater {
            target: None,
            state: State::Idle,
        };
        let (tx, rx) = channel();
        let quit = std::thread::spawn(move || {
            drop(updater);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "the game quit in the middle of a swap"
        );
        drop(swapping);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the game never quit after the swap");
        quit.join().unwrap();
    }

    /// The paths reach PowerShell only as environment variables, so a quote or
    /// semicolon in a folder name is never read as script.
    #[test]
    fn the_signature_check_passes_paths_outside_the_script() {
        let staged = Path::new("C:/Users/o'brien; rm/.new-gemdigger.exe");
        let running = Path::new("C:/Users/o'brien; rm/gemdigger.exe");
        let command = authenticode(OsStr::new("C:/Windows"), staged, running);
        let program = command.get_program().to_string_lossy().into_owned();
        assert!(
            program.starts_with("C:/Windows")
                && program.ends_with(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
            "ran {program}"
        );
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        assert!(
            args.iter().all(|a| !a.contains("o'brien")),
            "a path went into the arguments: {args:?}"
        );
        assert!(
            args.contains(&"-NoProfile".into()),
            "profile loaded: {args:?}"
        );
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("GEMDIGGER_STAGED"), Some(staged.as_os_str()))));
        assert!(envs.contains(&(OsStr::new("GEMDIGGER_RUNNING"), Some(running.as_os_str()))));
        assert!(
            envs.contains(&(OsStr::new("PSModulePath"), None)),
            "PowerShell 7's module path is passed on: {envs:?}"
        );
    }

    /// Both copies have to be validly signed, by the same subject.
    #[test]
    fn the_signature_check_wants_both_valid_and_the_same_signer() {
        let command = authenticode(OsStr::new("C:/Windows"), Path::new("a"), Path::new("b"));
        let script = command
            .get_args()
            .last()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap();
        for needed in [
            "$new.Status -ne 'Valid'",
            "$old.Status -ne 'Valid'",
            "$new.SignerCertificate.Subject -ne $old.SignerCertificate.Subject",
            "$ErrorActionPreference = 'Stop'",
        ] {
            assert!(
                script.contains(needed),
                "the check lost {needed:?}: {script}"
            );
        }
    }
}
