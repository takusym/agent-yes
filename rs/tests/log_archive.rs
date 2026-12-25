//! Large logs are compressed beside the user, not in front of them: a start does
//! not wait for orphaned logs, an exit does not wait for its own, and no kill in
//! between loses a byte or the rendered log.
#![cfg(unix)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};

const BIN: &str = env!("CARGO_BIN_EXE_agent-yes");

/// Above the size that is still compressed before the wrapper exits.
const REPLAY_BYTES: usize = 3 * 1024 * 1024;

fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// Bytes that do not compress to nothing, so an archive takes measurable time.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491u32;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            b' ' + (x % 95) as u8
        })
        .collect()
}

fn gunzip(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(fs::File::open(path).unwrap())
        .read_to_end(&mut out)
        .unwrap();
    out
}

fn files_ending(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(suffix))
        .collect()
}

fn backdate(path: &Path) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(2 * 60 * 60))
        .unwrap();
}

/// A raw log a dead wrapper left in `<cwd>/.agent-yes`.
fn orphan(cwd: &Path, bytes: &[u8]) -> PathBuf {
    let dir = cwd.join(".agent-yes");
    fs::create_dir_all(&dir).unwrap();
    let base = "20260101.000000.000Z";
    fs::write(
        dir.join(format!("{base}.session.json")),
        r#"{"version":1,"pid":99999999,"started_at":1}"#,
    )
    .unwrap();
    let raw = dir.join(format!("{base}.raw.log"));
    fs::write(&raw, bytes).unwrap();
    backdate(&raw);
    raw
}

/// Runs `script` as the wrapped agent and waits for the wrapper to exit.
fn run_agent(cwd: &Path, home: &Path, script: &str) -> ExitStatus {
    let path = cwd.join("agent.sh");
    fs::write(&path, script).unwrap();
    fs::write(
        cwd.join(".agent-yes.config.json"),
        serde_json::json!({"clis": {"agy": {"binary": "/bin/sh", "defaultArgs": [path]}}})
            .to_string(),
    )
    .unwrap();
    let mut child = Command::new(BIN)
        .args(["--cli=agy", "--robust=false", "--no-tty"])
        .current_dir(cwd)
        .env("AGENT_YES_HOME", home)
        .env_remove("AGENT_YES_PID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until(Duration::from_secs(60), || child.try_wait().unwrap()).unwrap_or_else(|| {
        let _ = child.kill();
        panic!("the wrapper did not exit")
    })
}

#[test]
fn an_agent_starts_while_an_orphaned_log_is_still_compressed() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let bytes = noise(24 * 1024 * 1024);
    let raw = orphan(work.path(), &bytes);
    let status = run_agent(
        work.path(),
        home.path(),
        "test -f .agent-yes/20260101.000000.000Z.raw.log && echo waiting > seen; true\n",
    );
    assert!(status.success());
    assert!(
        work.path().join("seen").exists(),
        "the agent started only after the orphaned log was compressed"
    );
    // The short session may have cut the compression off: whichever file is
    // left holds everything.
    let archive = PathBuf::from(format!("{}.gz", raw.display()));
    if raw.exists() {
        assert!(fs::read(&raw).unwrap() == bytes, "raw log changed");
    } else {
        assert!(gunzip(&archive) == bytes, "archive is not the raw log");
    }
}

#[test]
fn a_wrapper_exits_before_its_replay_is_compressed_and_the_helper_finishes_it() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    fs::write(work.path().join("replay"), noise(REPLAY_BYTES)).unwrap();
    // Holding the log's lock keeps the helper from starting: a wrapper that
    // exits all the same did not wait for it.
    let status = run_agent(
        work.path(),
        home.path(),
        "printf '\\033[?1049h'; cat replay; printf '\\033[2J\\033[HLAST_FRAME'\n\
         for f in .agent-yes/*.raw.log; do mkdir \"$f.lock\"; done\n\
         sleep 0.3; printf '\\033[?1049l'\n",
    );
    assert!(status.success());
    let logs = work.path().join(".agent-yes");
    let raw = files_ending(&logs, ".raw.log")
        .pop()
        .expect("the wrapper waited for the archive");
    let bytes = fs::read(&raw).unwrap();
    assert!(bytes.len() > REPLAY_BYTES);

    // The record is final already and points at the rendered log.
    let rendered = PathBuf::from(raw.to_string_lossy().replace(".raw.log", ".log"));
    assert!(fs::read_to_string(&rendered)
        .unwrap()
        .contains("LAST_FRAME"));
    let records = fs::read_to_string(home.path().join("pids.jsonl")).unwrap();
    let record: serde_json::Value = serde_json::from_str(records.lines().last().unwrap()).unwrap();
    assert_eq!(record["status"], "exited");
    assert_eq!(record["log_file"], rendered.to_str().unwrap());

    fs::remove_dir(format!("{}.lock", raw.display())).unwrap();
    wait_until(Duration::from_secs(60), || (!raw.exists()).then_some(()))
        .expect("the helper archives the raw log once the lock is free");
    assert!(gunzip(Path::new(&format!("{}.gz", raw.display()))) == bytes);
    assert!(files_ending(&logs, ".tmp").is_empty());
    assert!(files_ending(&logs, ".lock").is_empty());
}

#[test]
fn a_helper_killed_midway_loses_nothing_and_the_next_start_finishes_its_work() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let bytes = noise(24 * 1024 * 1024);
    let raw = orphan(work.path(), &bytes);
    let logs = work.path().join(".agent-yes");
    let rendered = logs.join("20260101.000000.000Z.log");
    fs::write(&rendered, "the final frame\n").unwrap();

    let mut helper = Command::new(BIN)
        .arg("__archive-raw-log")
        .arg(&raw)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let tmp = wait_until(Duration::from_secs(20), || {
        files_ending(&logs, ".tmp")
            .pop()
            .filter(|t| fs::metadata(t).is_ok_and(|m| m.len() > 0))
    });
    helper.kill().unwrap();
    helper.wait().unwrap();
    let tmp = tmp.expect("the helper writes a temp file");
    assert!(tmp.exists(), "killed too late to test anything");
    assert!(fs::read(&raw).unwrap() == bytes, "raw log changed");
    assert!(!Path::new(&format!("{}.gz", raw.display())).exists());

    // Later (past every grace period), another session in the same workspace.
    backdate(&tmp);
    fs::remove_dir(format!("{}.lock", raw.display())).unwrap();
    let status = run_agent(
        work.path(),
        home.path(),
        "i=0; while [ -e .agent-yes/20260101.000000.000Z.raw.log ] && [ $i -lt 500 ]; do\n\
         sleep 0.1; i=$((i+1)); done\n",
    );
    assert!(status.success());
    assert!(!tmp.exists(), "abandoned temp file is left behind");
    assert!(!raw.exists());
    assert!(gunzip(Path::new(&format!("{}.gz", raw.display()))) == bytes);
    assert_eq!(
        fs::read_to_string(&rendered).unwrap(),
        "the final frame\n",
        "the good render was replaced"
    );
}
