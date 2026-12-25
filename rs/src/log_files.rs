//! Per-session file logging.
//!
//! Durable PTY logs live under `<cwd>/.agent-yes/` so they stay with the
//! project that produced them. Machine-global runtime state such as the pid
//! index, FIFO endpoints, winsize signals, and locks lives under
//! `$AGENT_YES_HOME` or `~/.agent-yes`.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::warn;

use crate::pid_store::{acquire_lock, RegistryLock};

/// Raw PTY logs are an append-only capture that the reader renders by replaying
/// the bytes through an xterm. That renderer only ever consumes the trailing
/// ~64 MiB (`MAX_RENDER_BYTES` in the TS `readLogForRender`), because its
/// scrollback is bounded — so bytes older than that window are dead weight on
/// disk. A runaway CLI/TUI capture was seen reaching ~1 GB. Cap the file: once it
/// grows past `COMPACT_TRIGGER_BYTES`, compact it down to its last
/// `COMPACT_KEEP_BYTES`, which stays comfortably above the render window so no
/// visible output is lost. Compaction runs in-process under the writer's own
/// lock, so nothing else appends to the file while it happens.
pub const COMPACT_KEEP_BYTES: u64 = 80 * 1024 * 1024;
pub const COMPACT_TRIGGER_BYTES: u64 = 160 * 1024 * 1024;

/// Hidden first argument of the detached helper that compresses one finished
/// raw log (see `archive_raw_detached`). `main` answers it before anything else.
pub const ARCHIVE_RAW_ARG: &str = "__archive-raw-log";

/// Raw logs below this size are compressed before the wrapper exits: that takes
/// a few milliseconds, less than a user notices.
#[cfg(unix)]
const DETACH_ARCHIVE_BYTES: u64 = 1024 * 1024;

struct WriterState {
    file: Option<fs::File>,
    /// Bytes in the file, tracked so `write` avoids a `stat` on every chunk.
    /// Seeded from the existing file size so a restart doesn't lose the cap.
    written: u64,
}

/// Writes raw PTY output to a log file
pub struct LogWriter {
    state: Arc<Mutex<WriterState>>,
    pub raw_log_path: Option<PathBuf>,
}

impl LogWriter {
    pub fn new(pid: u32, cwd: &str) -> Self {
        let (file, path) = match project_log_dir(cwd) {
            Some(dir) => {
                let _ = fs::create_dir_all(&dir);
                let _ = ensure_project_gitignore(&dir);
                match create_session_log(&dir, pid) {
                    Ok((f, path)) => (Some(f), Some(path)),
                    Err(e) => {
                        warn!("Failed to create session log in {:?}: {}", dir, e);
                        (None, None)
                    }
                }
            }
            None => (None, None),
        };
        let written = path
            .as_ref()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        Self {
            state: Arc::new(Mutex::new(WriterState { file, written })),
            raw_log_path: path,
        }
    }

    /// Open an existing raw log file in append mode (used by hot-upgrade adopt
    /// mode so post-execve output continues appending to the same session log).
    pub fn open_append(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = match fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => Some(f),
            Err(e) => {
                warn!("Failed to open session log {:?} for append: {}", path, e);
                None
            }
        };
        let written = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self {
            state: Arc::new(Mutex::new(WriterState { file, written })),
            raw_log_path: Some(path),
        }
    }

    /// Flush buffered log bytes to disk (called before in-place `execve()`).
    pub fn flush(&self) {
        if let Ok(mut g) = self.state.lock() {
            if let Some(f) = g.file.as_mut() {
                let _ = f.flush();
            }
        }
    }

    pub fn write(&self, data: &str) -> Option<u64> {
        let Ok(mut g) = self.state.lock() else {
            return None;
        };
        if g.file.is_none() {
            return None;
        }
        {
            let f = g.file.as_mut().expect("checked is_some above");
            if f.write_all(data.as_bytes()).is_err() {
                return None;
            }
        }
        g.written = g.written.saturating_add(data.len() as u64);
        if g.written > COMPACT_TRIGGER_BYTES {
            if let Some(path) = self.raw_log_path.clone() {
                match compact_tail(&path, COMPACT_KEEP_BYTES) {
                    // In-place truncation keeps the same inode, so the append fd
                    // in `g.file` stays valid — its next O_APPEND write lands at
                    // the new EOF. No handle swap needed.
                    Ok(len) => g.written = len,
                    Err(e) => warn!("raw log compaction failed for {:?}: {}", path, e),
                }
            }
        }
        Some(g.written)
    }

    /// Close the writer before archiving (also works on Windows). Preserve a
    /// lossless gzip replay whenever a terminal render cannot hold the history.
    pub fn finalize(&self, rendered: &str, preserve_raw: bool) -> std::io::Result<PathBuf> {
        self.finalize_with(rendered, preserve_raw, archive_raw)
    }

    /// `finalize` with the step that compresses the replay chosen by the caller:
    /// `archive_raw_detached` does not make it wait.
    pub fn finalize_with(
        &self,
        rendered: &str,
        preserve_raw: bool,
        archive_raw: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<PathBuf> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| std::io::Error::other("log writer poisoned"))?;
        if let Some(file) = state.file.take() {
            file.sync_all()?;
        }
        let raw = self
            .raw_log_path
            .as_deref()
            .ok_or_else(|| std::io::Error::other("no log path"))?;
        let preserve_raw = preserve_raw || rendered.trim().is_empty();
        let target = write_rendered_log(raw, rendered, preserve_raw)?;
        if !preserve_raw {
            fs::remove_file(raw)?;
        } else if let Err(e) = archive_raw(raw) {
            // The rendered log is complete and the raw one still holds every
            // byte; the next launch in this workspace compresses it.
            warn!("Could not compress raw log {:?}: {}", raw, e);
        }
        Ok(target)
    }
}

/// Reserve the stem with create_new, so concurrent starts and already-archived
/// sessions cannot reuse a filename. The metadata always carries the real time.
fn create_session_log(dir: &Path, pid: u32) -> std::io::Result<(fs::File, PathBuf)> {
    let started_at = chrono::Utc::now().timestamp_millis();
    for offset in 0..10_000 {
        let stamp = chrono::DateTime::from_timestamp_millis(started_at + offset)
            .ok_or_else(|| std::io::Error::other("invalid log timestamp"))?
            .format("%Y%m%d.%H%M%S.%3fZ")
            .to_string();
        let metadata = dir.join(format!("{stamp}.session.json"));
        let mut record = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&metadata)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let path = dir.join(format!("{stamp}.raw.log"));
        if [".raw.log", ".raw.log.gz", ".log"]
            .iter()
            .any(|suffix| dir.join(format!("{stamp}{suffix}")).exists())
        {
            drop(record);
            fs::remove_file(&metadata)?;
            continue;
        }
        // Metadata is deliberately retained after raw-log compaction.
        serde_json::to_writer(
            &mut record,
            &serde_json::json!({"version":1,"pid":pid,"started_at":started_at}),
        )?;
        record.sync_all()?;
        match fs::OpenOptions::new()
            .write(true)
            .append(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(
        "could not reserve a unique session timestamp",
    ))
}

/// Whether a raw log is named after its pid, as older builds did.
fn is_pid_stem(raw: &Path) -> bool {
    raw.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".raw.log"))
        .is_some_and(|stem| stem.parse::<u32>().is_ok())
}

/// Legacy PID logs and timestamp logs both remain readable/recoverable.
pub fn log_owner(path: &Path) -> Option<u32> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".raw.log")?;
    if let Ok(pid) = stem.parse::<u32>() {
        return Some(pid);
    }
    let metadata = path.with_file_name(format!("{stem}.session.json"));
    let record: serde_json::Value = serde_json::from_slice(&fs::read(metadata).ok()?).ok()?;
    record.get("pid")?.as_u64()?.try_into().ok()
}

/// The rendered log that belongs to a raw log.
fn rendered_path(raw: &Path) -> std::io::Result<PathBuf> {
    raw.to_string_lossy()
        .strip_suffix(".raw.log")
        .map(|base| PathBuf::from(format!("{base}.log")))
        .ok_or_else(|| std::io::Error::other("not a raw log"))
}

/// Write the readable `<base>.log` completely before it gets its final name.
fn write_rendered_log(raw: &Path, rendered: &str, raw_preserved: bool) -> std::io::Result<PathBuf> {
    let target = rendered_path(raw)?;
    let mut text = String::new();
    if raw_preserved {
        text.push_str("[Final terminal view; complete terminal replay is preserved in the sibling .raw.log.gz file.]\n\n");
    }
    text.push_str(rendered);
    let tmp = target.with_extension(format!("log.{}.tmp", std::process::id()));
    let mut output = fs::File::create(&tmp)?;
    output.write_all(text.as_bytes())?;
    output.sync_all()?;
    drop(output);
    fs::rename(&tmp, &target)?;
    Ok(target)
}

/// Write the complete `<raw>.gz` next to `raw`. Gzip retains every byte for
/// alternate-screen and orphan sessions, whose full history cannot be
/// reconstructed from a single terminal viewport. The raw log is only read, so
/// a kill at any point loses nothing: it leaves a temp file that
/// `compact_orphan_logs` sweeps.
fn gzip_raw_log(raw: &Path, lock: &RegistryLock) -> std::io::Result<()> {
    let archive = PathBuf::from(format!("{}.gz", raw.to_string_lossy()));
    let tmp = archive.with_extension(format!("gz.{}.tmp", std::process::id()));
    let result = (|| {
        let mut input = fs::File::open(raw)?;
        let before = input.metadata()?;
        let output = fs::File::create(&tmp)?;
        // Fast: terminal output comes out about a tenth larger than at the
        // default level in about an eighth of the time, which is also the time
        // in which the process can be killed.
        let mut encoder = flate2::write::GzEncoder::new(output, flate2::Compression::fast());
        let mut buf = vec![0u8; 256 * 1024];
        let mut refreshed = Instant::now();
        loop {
            let n = match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            encoder.write_all(&buf[..n])?;
            if refreshed.elapsed() > Duration::from_secs(2) {
                lock.refresh();
                refreshed = Instant::now();
            }
        }
        encoder.finish()?.sync_all()?;
        // Pruned, truncated or appended to while we read it: not a replacement.
        let after = fs::metadata(raw)?;
        if (after.len(), after.modified()?) != (before.len(), before.modified()?) {
            return Err(std::io::Error::other("raw log changed while archiving"));
        }
        fs::rename(&tmp, &archive)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Replace a finished raw log with its gzip, in this process.
pub fn archive_raw(raw: &Path) -> std::io::Result<()> {
    let lock = acquire_lock(raw)
        .ok_or_else(|| std::io::Error::other("raw log is locked by another process"))?;
    gzip_raw_log(raw, &lock)?;
    fs::remove_file(raw)
}

/// Like `archive_raw`, but a large log is compressed by a detached copy of this
/// binary, so the user gets the shell prompt back (or the agent its restart) at
/// once. Only for the `agent-yes` binary, whose `main` answers
/// `ARCHIVE_RAW_ARG`.
pub fn archive_raw_detached(raw: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if fs::metadata(raw)?.len() >= DETACH_ARCHIVE_BYTES {
        match spawn_archive_helper(raw) {
            Ok(()) => return Ok(()),
            Err(e) => warn!("Could not start the log archive helper: {}", e),
        }
    }
    archive_raw(raw)
}

/// Start the helper in its own session with null stdio, so neither the terminal
/// closing nor a kill of the wrapper's process group reaches it, and it keeps
/// neither open. Forks twice: the wrapper may go on to run a restarted agent
/// and must not collect a zombie.
#[cfg(unix)]
fn spawn_archive_helper(raw: &Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    // On Linux this names the running binary even after an upgrade replaced it
    // on disk; another version might take the argument for a prompt.
    #[cfg(target_os = "linux")]
    let exe = PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg0("agent-yes")
        .arg(ARCHIVE_RAW_ARG)
        .arg(std::path::absolute(raw)?)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the hook runs in the forked child before exec and only makes
    // async-signal-safe calls (setsid, fork, _exit).
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    cmd.spawn()?.wait()?;
    Ok(())
}

/// A temp file of an archive whose writer was killed: `<log>.<pid>.tmp`. A live
/// writer keeps touching its file, so an old one is abandoned even when its pid
/// now names another process.
fn is_abandoned_tmp(path: &Path) -> bool {
    let Some((log, pid)) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".tmp"))
        .and_then(|name| name.rsplit_once('.'))
    else {
        return false;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    if !log.ends_with(".raw.log.gz") && !log.ends_with(".log") {
        return false;
    }
    let min_age = if crate::pid_store::is_process_alive(pid) {
        Duration::from_secs(60 * 60)
    } else {
        Duration::from_secs(60)
    };
    fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > min_age)
}

/// Recover logs whose wrapper could not finalize (kill, reboot, or old build)
/// or whose archive helper was killed, and sweep the temp files those left.
/// Only the current workspace is scanned; alive or recently-written logs stay.
/// May be killed at any point (the wrapper runs it on a background thread):
/// the raw log goes last.
pub fn compact_orphan_logs(cwd: &str) {
    let dir = Path::new(cwd).join(".agent-yes");
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_abandoned_tmp(&path) {
            let _ = fs::remove_file(&path);
            continue;
        }
        let Some(pid) = log_owner(&path) else {
            continue;
        };
        let Ok(rendered) = rendered_path(&path) else {
            continue;
        };
        // A timestamp log with a rendered sibling was closed by its wrapper, so
        // the pid says nothing: it may be a wrapper that restarted its agent,
        // or another process by now. A legacy PID stem can be shared by two
        // sessions, so there the pid still decides.
        let closed = rendered.exists() && !is_pid_stem(&path);
        if !closed && crate::pid_store::is_process_alive(pid) {
            continue;
        }
        let Some(lock) = acquire_lock(&path) else {
            continue;
        };
        let Ok(before) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !before.is_file()
            || before
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_none_or(|age| age < Duration::from_secs(300))
        {
            continue;
        }
        let result = (|| {
            // Keep the render of a session that did finalize. Otherwise there
            // are no reliable dimensions/exit record: say so instead of guessing
            // a terminal rendering. The gzip replay is lossless either way.
            if !rendered.exists() {
                write_rendered_log(&path, "Exit details unavailable (orphaned log).\n", true)?;
            }
            gzip_raw_log(&path, &lock)?;
            // Repoint before the raw log goes, so the index never names a
            // missing file.
            crate::pid_store::PidStore::new().repoint_log(&path, &rendered);
            fs::remove_file(&path)
        })();
        match result {
            Ok(()) => tracing::info!("Compacted orphan log {:?}", path),
            Err(e) => warn!("Could not compact orphan log {:?}: {}", path, e),
        }
    }
}

/// Shrink `path` to its trailing `keep` bytes **in place** and return the new
/// length. Deliberately NOT a temp-file+rename: rename swaps the inode, which
/// would freeze any live follower (`ay serve`'s `/api/tail`, incl. the
/// agent-yes.com viewer over WebRTC) whose fd is bound to the old inode — it
/// would keep reading the unlinked file and never see new appends. Rewriting the
/// same inode instead lets serve's `if (size < offset) offset = size`
/// "truncated/rotated" guard resume the stream from the live frontier. The trade
/// is crash-atomicity: a kill mid-rewrite can leave a duplicated-then-stale tail,
/// which is harmless for an ephemeral render log (deleted on clean exit; resume
/// falls back to `--continue`) and self-heals on the next compaction.
pub fn compact_tail(path: &Path, keep: u64) -> std::io::Result<u64> {
    let len = fs::metadata(path)?.len();
    if len <= keep {
        return Ok(len);
    }
    // Read the trailing `keep` bytes fully into memory before overwriting the
    // front, so the source bytes can't be clobbered mid-move.
    let mut buf = vec![0u8; keep as usize];
    {
        let mut rf = fs::File::open(path)?;
        rf.seek(SeekFrom::Start(len - keep))?;
        rf.read_exact(&mut buf)?;
    }
    // Overwrite from offset 0 with a non-append handle (O_APPEND ignores seeks),
    // then drop everything past the tail.
    let mut wf = fs::OpenOptions::new().write(true).open(path)?;
    wf.seek(SeekFrom::Start(0))?;
    wf.write_all(&buf)?;
    wf.set_len(keep)?;
    wf.sync_all()?;
    Ok(keep)
}

pub fn global_dir() -> Option<PathBuf> {
    std::env::var_os("AGENT_YES_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".agent-yes")))
}

pub fn project_log_dir(cwd: &str) -> Option<PathBuf> {
    Some(Path::new(cwd).join(".agent-yes"))
}

/// Serializes every test that reads OR writes the AGENT_YES_HOME env var.
/// `std::env::set_var` is process-global, so a test that points the home at a
/// tempdir raced any test asserting on the real default and made
/// `test_global_dir_returns_some` fail intermittently in CI. Lives here because
/// log_files is compiled into both the main crate and the standalone `ayrs`
/// binary, so every module that touches the var can share one lock.
#[cfg(test)]
pub static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn ensure_project_gitignore(dir: &Path) -> std::io::Result<()> {
    let path = dir.join(".gitignore");
    if path.exists() {
        return Ok(());
    }
    fs::write(path, "*\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_preserves_alternate_screen_bytes_and_removes_raw() {
        let dir = tempfile::tempdir().unwrap();
        let writer = LogWriter::new(1111, dir.path().to_str().unwrap());
        let bytes = "\x1b[?1049hfirst frame\x1b[2Jlast frame\x1b[?1049l";
        writer.write(bytes);
        let raw = writer.raw_log_path.as_ref().unwrap();
        assert_eq!(log_owner(raw), Some(1111));
        let rendered = writer.finalize("last frame", true).unwrap();
        assert!(!raw.exists());
        let mut decoder =
            flate2::read::GzDecoder::new(fs::File::open(format!("{}.gz", raw.display())).unwrap());
        let mut recovered = String::new();
        decoder.read_to_string(&mut recovered).unwrap();
        assert_eq!(recovered, bytes);
        assert!(fs::read_to_string(rendered).unwrap().contains("last frame"));
    }

    /// Runs `f` with AGENT_YES_HOME pointing at a scratch dir.
    fn with_temp_home(f: impl FnOnce(&Path)) {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("AGENT_YES_HOME");
        std::env::set_var("AGENT_YES_HOME", home.path());
        f(home.path());
        match prev {
            Some(v) => std::env::set_var("AGENT_YES_HOME", v),
            None => std::env::remove_var("AGENT_YES_HOME"),
        }
    }

    fn backdate(path: &Path, secs: u64) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    fn gunzip(raw: &Path) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(fs::File::open(format!("{}.gz", raw.display())).unwrap())
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    #[test]
    fn a_replay_left_raw_keeps_its_render_when_the_orphan_pass_archives_it() {
        with_temp_home(|_| {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().to_str().unwrap();
            // Our own, live pid: a wrapper that restarted its agent in place.
            let writer = LogWriter::new(std::process::id(), cwd);
            writer.write("complete replay");
            let raw = writer.raw_log_path.clone().unwrap();
            backdate(&raw, 600);
            compact_orphan_logs(cwd);
            assert!(
                raw.exists(),
                "a log without a render is still being written"
            );

            let helper_killed = |_: &Path| Err(std::io::Error::other("killed"));
            let rendered = writer
                .finalize_with("last frame", true, helper_killed)
                .unwrap();
            assert_eq!(fs::read(&raw).unwrap(), b"complete replay");
            backdate(&raw, 1);
            compact_orphan_logs(cwd);
            assert!(raw.exists(), "a recent log belongs to its helper");

            backdate(&raw, 600);
            compact_orphan_logs(cwd);
            assert!(!raw.exists());
            assert_eq!(gunzip(&raw), b"complete replay");
            assert!(fs::read_to_string(rendered).unwrap().contains("last frame"));
        });
    }

    #[test]
    fn orphan_pass_repoints_the_record_of_a_killed_wrapper() {
        with_temp_home(|_| {
            let dir = tempfile::tempdir().unwrap();
            let logs = dir.path().join(".agent-yes");
            fs::create_dir(&logs).unwrap();
            let raw = logs.join("999999.raw.log");
            fs::write(&raw, "killed").unwrap();
            backdate(&raw, 600);
            let store = crate::pid_store::PidStore::new();
            store.register(999999, "claude", None, "/repo/alpha", raw.to_str());
            compact_orphan_logs(dir.path().to_str().unwrap());
            assert_eq!(gunzip(&raw), b"killed");
            let rendered = logs.join("999999.log");
            assert!(fs::read_to_string(&rendered)
                .unwrap()
                .contains("Exit details unavailable"));
            assert_eq!(
                store.read_all().unwrap()[0].log_file.as_deref(),
                rendered.to_str()
            );
        });
    }

    #[test]
    fn orphan_pass_sweeps_only_abandoned_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join(".agent-yes");
        fs::create_dir(&logs).unwrap();
        let me = std::process::id();
        let file = |name: String, age: u64| {
            let path = logs.join(name);
            fs::write(&path, "partial").unwrap();
            backdate(&path, age);
            path
        };
        let gone = [
            file("1111.raw.log.gz.999999.tmp".into(), 120),
            file("1111.log.999999.tmp".into(), 120),
            file(format!("2222.raw.log.gz.{me}.tmp"), 7200), // reused pid
        ];
        let kept = [
            file("3333.raw.log.gz.999999.tmp".into(), 1),
            file(format!("4444.raw.log.gz.{me}.tmp"), 120),
            file("notes.999999.tmp".into(), 7200),
        ];
        compact_orphan_logs(dir.path().to_str().unwrap());
        assert!(gone.iter().all(|p| !p.exists()));
        assert!(kept.iter().all(|p| p.exists()));
    }

    #[test]
    fn repeated_pid_gets_separate_timestamp_logs() {
        let dir = tempfile::tempdir().unwrap();
        let first = LogWriter::new(1111, dir.path().to_str().unwrap());
        let second = LogWriter::new(1111, dir.path().to_str().unwrap());
        assert_ne!(first.raw_log_path, second.raw_log_path);
        let name = first
            .raw_log_path
            .as_ref()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        assert!(regex::Regex::new(r"^\d{8}\.\d{6}\.\d{3}Z\.raw\.log$")
            .unwrap()
            .is_match(name));
        first.write("first");
        second.write("second");
        assert_eq!(
            fs::read_to_string(first.raw_log_path.as_ref().unwrap()).unwrap(),
            "first"
        );
    }

    #[test]
    fn test_global_dir_returns_some() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("AGENT_YES_HOME");
        std::env::remove_var("AGENT_YES_HOME");
        let dir = global_dir();
        if let Some(v) = prev {
            std::env::set_var("AGENT_YES_HOME", v);
        }
        assert!(dir.is_some());
        assert!(dir.unwrap().ends_with(".agent-yes"));
    }

    #[test]
    fn test_project_log_dir_uses_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = project_log_dir(dir.path().to_str().unwrap()).unwrap();
        assert_eq!(log_dir, dir.path().join(".agent-yes"));
    }

    #[test]
    fn test_log_writer_new_and_write() {
        let dir = tempfile::tempdir().unwrap();
        let writer = LogWriter::new(std::process::id(), dir.path().to_str().unwrap());
        assert!(writer.raw_log_path.is_some());
        writer.write("test log line\n");
        // Verify file exists and has content
        let path = writer.raw_log_path.as_ref().unwrap();
        assert!(path.starts_with(dir.path().join(".agent-yes")));
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.contains("test log line"));
        assert!(dir.path().join(".agent-yes/.gitignore").exists());
    }

    #[test]
    fn test_compact_tail_keeps_trailing_bytes_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.raw.log");
        // 300 KiB of distinct lines; compact to the last 64 KiB.
        let body: Vec<u8> = (0..300u32 * 64)
            .flat_map(|i| format!("{:015}\n", i).into_bytes())
            .collect();
        fs::write(&path, &body).unwrap();
        // Unix-only: `MetadataExt::ino` does not exist on Windows, and importing it
        // unconditionally made the whole test binary fail to COMPILE there — so no
        // cargo test could run on Windows at all. Gate just the inode check; every
        // byte-level assertion below stays live on all platforms.
        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&path).unwrap().ino()
        };
        let keep = 64 * 1024;
        let len = compact_tail(&path, keep).unwrap();
        assert_eq!(len, keep);
        let on_disk = fs::read(&path).unwrap();
        assert_eq!(on_disk.len() as u64, keep);
        // The kept bytes are the file's true tail.
        assert_eq!(&on_disk[..], &body[body.len() - keep as usize..]);
        // Same inode — in-place, so live-tail followers keep their fd valid.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&path).unwrap().ino(), ino_before);
        }
    }

    #[test]
    fn test_log_writer_compacts_when_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let writer = LogWriter::new(std::process::id() + 200000, dir.path().to_str().unwrap());
        let path = writer.raw_log_path.clone().unwrap();
        // Write past COMPACT_TRIGGER_BYTES in 1 MiB chunks; the last chunk is a
        // recognizable marker so we can prove the tail survived.
        let chunk = "x".repeat(1024 * 1024);
        let chunks = (COMPACT_TRIGGER_BYTES / (1024 * 1024)) + 4;
        for _ in 0..chunks {
            writer.write(&chunk);
        }
        writer.write("TAIL_MARKER\n");
        let size = fs::metadata(&path).unwrap().len();
        // File was compacted, not left to grow past the trigger.
        assert!(size <= COMPACT_TRIGGER_BYTES, "size {} not capped", size);
        assert!(
            size >= COMPACT_KEEP_BYTES,
            "size {} unexpectedly tiny",
            size
        );
        // Most recent output is retained.
        let mut tail = vec![0u8; 32];
        let mut f = fs::File::open(&path).unwrap();
        f.seek(SeekFrom::End(-32)).unwrap();
        f.read_exact(&mut tail).unwrap();
        assert!(String::from_utf8_lossy(&tail).contains("TAIL_MARKER"));
    }

    #[test]
    fn test_compact_tail_noop_when_small() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.raw.log");
        fs::write(&path, b"just a little\n").unwrap();
        let len = compact_tail(&path, 1024).unwrap();
        assert_eq!(len, 14);
        assert_eq!(fs::read(&path).unwrap(), b"just a little\n");
    }

    #[test]
    fn test_log_writer_write_multiple() {
        let dir = tempfile::tempdir().unwrap();
        let writer = LogWriter::new(std::process::id() + 100000, dir.path().to_str().unwrap());
        writer.write("line1\n");
        writer.write("line2\n");
        let path = writer.raw_log_path.as_ref().unwrap();
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.contains("line1"));
        assert!(content.contains("line2"));
    }
}
