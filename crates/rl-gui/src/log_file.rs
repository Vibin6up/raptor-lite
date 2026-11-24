//! P6-M6 (FINDINGS M6): the GUI's diagnostics log; P6-V41b: Linux too.
//!
//! A release Windows build of `rl-gui` is a GUI-subsystem exe (the
//! `windows_subsystem` attribute in `main.rs`), so Windows opens no console
//! window beside the app. Such a process has no stderr either, so every
//! `eprintln!` diagnostic — rl-gui's own and rl-core's, such as the normal
//! "connect timed out" lines of offline peers — would be lost. A Linux
//! release build started from a desktop launcher loses them the same way.
//! This module sends them to `<data dir>/logs/rl-gui.log` instead, capped at
//! two files of 5 MiB (`rl-gui.log` and the previous part, `rl-gui.log.1`).
//! On Linux the data dir is `$RL_DATA_DIR`, else
//! `$XDG_DATA_HOME/raptorlite`, else `~/.local/share/raptorlite`.
//!
//! How, with no new FFI (rl-gui forbids it; FFI stays in rl-ghostrider,
//! PLAN §9.6): pointing the running process's own stderr at a file needs the
//! Win32 `SetStdHandle` call (`dup2` on Linux), so a release start
//! re-launches the same exe as a child instead — stderr opened on the log file through
//! `Command::stderr` (std's safe handle passing), `CREATE_NO_WINDOW`, the
//! arguments passed through, and the [`CHILD_MARKER`] variable set so the
//! child runs the app instead of re-launching again. The parent waits, keeps
//! the log under its cap while the child runs, and exits with the child's
//! code. Panic messages land in the log too (the panic hook writes stderr).
//!
//! Fail-open: when the data dir cannot be resolved, the log cannot be opened
//! or the child cannot be spawned, the app runs in the first process as
//! before — without a log, but it still starts. Debug builds (Windows keeps
//! its console, Linux its terminal) never re-launch: stderr as before.
//!
//! The logic here is platform-neutral (only the `CREATE_NO_WINDOW` flag is
//! Windows-only), so the unit tests run on the Linux gate.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

/// The log folder under the data dir (PLAN §4.6 data dir, shared with rl-cli).
pub const LOG_DIR: &str = "logs";
/// The current log file.
pub const LOG_FILE: &str = "rl-gui.log";
/// The previous part, replaced at each rotation (so at most two files).
pub const ROTATED_FILE: &str = "rl-gui.log.1";
/// Set on the child: "you are the re-launched app — run, do not re-launch".
pub const CHILD_MARKER: &str = "RL_GUI_LOG_CHILD";

/// `CREATE_NO_WINDOW` (winbase.h process creation flag): the child gets no
/// console even if it were a console exe.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The size cap and how often the waiting parent checks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// `rl-gui.log` is rotated once it reaches this many bytes.
    pub max_bytes: u64,
    /// How often the parent checks the size while the child runs (the file
    /// can pass the cap by what the child writes in one interval — a few
    /// hundred bytes at the usual pace of peer lines).
    pub every: Duration,
}

/// Two files of 5 MiB, checked every 10 s.
pub const POLICY: Policy = Policy {
    max_bytes: 5 * 1024 * 1024,
    every: Duration::from_secs(10),
};

/// `<data dir>/logs/rl-gui.log`.
pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOG_DIR).join(LOG_FILE)
}

/// `rl-gui.log.1` beside the log.
pub fn rotated_path(log: &Path) -> PathBuf {
    log.with_file_name(ROTATED_FILE)
}

/// Which builds send their diagnostics to the rotating log file: every
/// release build — the Windows GUI-subsystem exe (P6-M6) and, since P6-V41b,
/// Linux too (a desktop launcher drops stderr). Debug builds keep their
/// console / terminal stderr.
pub const fn logs_to_file(debug_build: bool) -> bool {
    !debug_build
}

/// Re-launch only in a build that logs to the file ([`logs_to_file`]) and
/// only in the first process — the child carries the marker.
pub fn wants_relaunch(logs_to_file: bool, marker: Option<&OsStr>) -> bool {
    logs_to_file && marker.is_none()
}

/// File options that create the file readable by the user only where the
/// platform allows it (Unix `0600`; on Windows `%APPDATA%` is per-user
/// already, the rl-core data-dir rule).
fn private_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Create the log folder (and a missing data dir), user-only on Unix (`0700`).
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Open the log for appending (created if missing, never truncated). Append
/// mode matters: every write lands at the current end of the file, so after
/// [`rotate_if_over`] empties it in place, the child's next line starts the
/// file again instead of leaving a hole.
pub fn open_log(log: &Path) -> io::Result<File> {
    if let Some(dir) = log.parent() {
        create_private_dir(dir)?;
    }
    private_options().append(true).create(true).open(log)
}

/// When the log has reached `max_bytes`, copy its content into
/// `rl-gui.log.1` (replacing the older part) and empty it in place. Copy and
/// truncate, not rename: an open handle follows a renamed file (on Windows
/// and Unix alike), so after a rename the child would keep writing into
/// `.1`. A line the child writes between the copy and the truncate is lost —
/// a window of microseconds once per 5 MiB, diagnostics only. A missing log
/// is not an error. Returns whether it rotated.
pub fn rotate_if_over(log: &Path, max_bytes: u64) -> io::Result<bool> {
    let len = match std::fs::metadata(log) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if len < max_bytes {
        return Ok(false);
    }
    let mut src = File::open(log)?;
    let mut dst = private_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(rotated_path(log))?;
    io::copy(&mut src, &mut dst)?;
    dst.flush()?;
    OpenOptions::new().write(true).open(log)?.set_len(0)?;
    Ok(true)
}

/// The child command: the same exe, the same arguments, the marker set,
/// stdin/stdout inherited (stdout carries `--smoke`'s markers), no console.
/// [`run_child`] sets stderr.
pub fn child_command(exe: &Path, args: impl IntoIterator<Item = OsString>) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env(CHILD_MARKER, "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// What a re-launch came to.
#[derive(Debug)]
pub enum Relaunch {
    /// The child ran and exited with this code: the parent exits with it.
    Exited(i32),
    /// No child started (the log could not be opened, or the spawn failed):
    /// the caller runs the app in this process, without a log. A spawn
    /// error is written to the log; nowhere else would show it.
    NotStarted,
}

/// Seconds since the Unix epoch, for the start line (0 if the clock is
/// before 1970).
fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Run `cmd` with its stderr on `log`: rotate first if the log is over the
/// cap (before the child opens it), write a start line, spawn, check the cap
/// every `policy.every` while waiting, and return the child's exit code.
/// Once the child is spawned this never reports `NotStarted` (that would
/// start a second app): a lost wait still returns `Exited(1)`.
pub fn run_child(mut cmd: Command, log: &Path, policy: Policy) -> Relaunch {
    // Best-effort: a failed rotation only means a longer file this run.
    let _ = rotate_if_over(log, policy.max_bytes);
    let mut file = match open_log(log) {
        Ok(f) => f,
        Err(_) => return Relaunch::NotStarted,
    };
    // Version and time only — nothing user-specific (rule 8).
    let _ = writeln!(
        file,
        "--- raptor-lite {} start (unix time {})",
        env!("CARGO_PKG_VERSION"),
        unix_secs()
    );
    let child_stderr = match file.try_clone() {
        Ok(f) => f,
        Err(_) => return Relaunch::NotStarted,
    };
    cmd.stderr(Stdio::from(child_stderr));
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(file, "--- could not start the app process: {e}");
            return Relaunch::NotStarted;
        }
    };
    // The parent's copy of the child's stderr handle is not needed.
    drop(cmd);

    // The cap while the child runs: a timed wait on a channel, so the thread
    // ends as soon as the child does (no sleep to sit out). A failed thread
    // spawn only loses the in-run cap.
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let path = log.to_path_buf();
    let rotator = std::thread::Builder::new()
        .name("rl-gui-log-cap".into())
        .spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stop_rx.recv_timeout(policy.every) {
                let _ = rotate_if_over(&path, policy.max_bytes);
            }
        })
        .ok();

    let status = child.wait();
    drop(stop_tx);
    if let Some(t) = rotator {
        let _ = t.join();
    }
    match status {
        Ok(s) => {
            // No code means a Unix signal ended it: report a failure.
            let code = s.code().unwrap_or(1);
            if code != 0 {
                let _ = writeln!(
                    file,
                    "--- raptor-lite exited with code {code} ({code:#010x})"
                );
            }
            Relaunch::Exited(code)
        }
        Err(e) => {
            let _ = writeln!(file, "--- lost track of the app process: {e}");
            Relaunch::Exited(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh temp dir per test (removed best-effort first).
    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rl-gui-log-test-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn log_lives_in_the_data_dir_logs_folder() {
        let log = log_path(Path::new("/data"));
        assert_eq!(log, Path::new("/data").join("logs").join("rl-gui.log"));
        assert_eq!(
            rotated_path(&log),
            Path::new("/data").join("logs").join("rl-gui.log.1")
        );
        // The data dir is the one shared resolver's (rl-core): on Windows
        // `%APPDATA%\RaptorLite`, so the log is `...\RaptorLite\logs\rl-gui.log`.
        let env = |k: &str| (k == "APPDATA").then(|| "C:\\ad".to_string());
        let data =
            rl_core::data_dir::resolve_data_dir_with(&env, rl_core::data_dir::Platform::Windows)
                .expect("windows data dir");
        let log = log_path(&data);
        let parts: Vec<String> = log
            .iter()
            .map(|c| c.to_string_lossy().into_owned())
            .collect();
        assert!(
            parts.ends_with(&["RaptorLite".into(), "logs".into(), "rl-gui.log".into()]),
            "{parts:?}"
        );
    }

    #[test]
    fn relaunch_only_in_the_first_gui_subsystem_process() {
        assert!(wants_relaunch(true, None));
        assert!(
            !wants_relaunch(true, Some(OsStr::new("1"))),
            "the child must not re-launch again"
        );
        assert!(
            !wants_relaunch(false, None),
            "debug builds keep stderr (P6-V41b: Linux releases log too)"
        );
    }

    #[test]
    fn under_the_cap_nothing_rotates() {
        let dir = temp_dir("under");
        let log = log_path(&dir);
        assert!(
            !rotate_if_over(&log, 100).expect("missing log"),
            "no log yet"
        );
        let mut f = open_log(&log).expect("open");
        f.write_all(&[b'a'; 99]).expect("write");
        assert!(!rotate_if_over(&log, 100).expect("rotate"));
        assert_eq!(std::fs::read(&log).expect("read").len(), 99);
        assert!(!rotated_path(&log).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn at_the_cap_the_log_moves_to_dot1_and_the_writer_starts_over() {
        let dir = temp_dir("over");
        let log = log_path(&dir);
        // The child's view: one append handle held across the rotation.
        let mut child = open_log(&log).expect("open");
        child.write_all(&[b'a'; 150]).expect("write");
        assert!(rotate_if_over(&log, 100).expect("rotate"));
        assert_eq!(
            std::fs::read(rotated_path(&log)).expect(".1"),
            vec![b'a'; 150]
        );
        assert_eq!(
            std::fs::read(&log).expect("log").len(),
            0,
            "emptied in place"
        );
        // Append mode: the next line lands at the start, not past a hole.
        child.write_all(b"next line\n").expect("write");
        assert_eq!(std::fs::read(&log).expect("log"), b"next line\n");
        // A second rotation replaces `.1`: never more than two files.
        child.write_all(&[b'b'; 120]).expect("write");
        assert!(rotate_if_over(&log, 100).expect("rotate"));
        let old = std::fs::read(rotated_path(&log)).expect(".1");
        assert!(old.starts_with(b"next line\n") && old.len() == 130);
        let names: Vec<_> = std::fs::read_dir(log.parent().expect("dir"))
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_log_appends_and_is_private() {
        let dir = temp_dir("open");
        let log = log_path(&dir.join("fresh-data-dir"));
        open_log(&log)
            .expect("open")
            .write_all(b"one\n")
            .expect("w");
        open_log(&log)
            .expect("reopen")
            .write_all(b"two\n")
            .expect("w");
        assert_eq!(
            std::fs::read(&log).expect("read"),
            b"one\ntwo\n",
            "never truncated"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode(&log), 0o600, "log is user-only");
            assert_eq!(
                mode(log.parent().expect("dir")),
                0o700,
                "logs/ is user-only"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The re-launch mechanics end to end, with `/bin/sh` standing in for the
    /// GUI exe: stderr reaches the log, the marker and the arguments reach the
    /// child, its exit code comes back, and an over-cap log is rotated before
    /// the child opens it.
    #[cfg(unix)]
    #[test]
    fn relaunch_sends_child_stderr_to_the_log_and_returns_its_code() {
        let dir = temp_dir("relaunch");
        let log = log_path(&dir);
        open_log(&log)
            .expect("open")
            .write_all(&[b'o'; 64])
            .expect("w");
        let script = "echo \"diag: $1\" >&2; echo \"marker=$RL_GUI_LOG_CHILD\" >&2; exit 7";
        let args = ["-c", script, "sh", "peer-down"].map(OsString::from);
        let cmd = child_command(Path::new("/bin/sh"), args);
        let policy = Policy {
            max_bytes: 64,
            every: Duration::from_secs(3600),
        };
        match run_child(cmd, &log, policy) {
            Relaunch::Exited(code) => assert_eq!(code, 7),
            Relaunch::NotStarted => panic!("not started"),
        }
        assert_eq!(
            std::fs::read(rotated_path(&log)).expect(".1"),
            vec![b'o'; 64],
            "rotated before the child opened the log"
        );
        let text = std::fs::read_to_string(&log).expect("log");
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("--- raptor-lite "), "{text}");
        assert!(lines.contains(&"diag: peer-down"), "{text}");
        assert!(lines.contains(&"marker=1"), "{text}");
        assert!(
            lines.contains(&"--- raptor-lite exited with code 7 (0x00000007)"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P6-V41b (finding 069): a Linux release build writes the same rotating
    /// log as Windows, under the XDG data dir the app already uses
    /// (`$XDG_DATA_HOME/raptorlite`, else `~/.local/share/raptorlite`): the
    /// file is created there user-only, and it rotates at the cap into
    /// `rl-gui.log.1` (two files at most).
    #[cfg(unix)]
    #[test]
    fn linux_release_logs_to_the_xdg_data_dir_and_rotates_at_the_cap() {
        assert!(logs_to_file(false), "a release build logs to the file");
        assert!(!logs_to_file(true), "a debug build keeps stderr");
        assert!(wants_relaunch(logs_to_file(false), None));

        let posix = rl_core::data_dir::Platform::Posix;
        let home = |k: &str| (k == "HOME").then(|| "/home/u".to_string());
        let data = rl_core::data_dir::resolve_data_dir_with(&home, posix).expect("home");
        assert_eq!(
            log_path(&data),
            Path::new("/home/u/.local/share/raptorlite/logs/rl-gui.log")
        );

        let dir = temp_dir("xdg");
        let xdg = dir.join("xdg-data");
        let xdg_s = xdg.to_string_lossy().into_owned();
        let env = |k: &str| (k == "XDG_DATA_HOME").then(|| xdg_s.clone());
        let data = rl_core::data_dir::resolve_data_dir_with(&env, posix).expect("xdg");
        let log = log_path(&data);
        assert_eq!(log, xdg.join("raptorlite").join("logs").join("rl-gui.log"));

        // The app's stderr lands in the (new) file: 40 lines, past a 256 B cap.
        let script = "i=0; while [ $i -lt 40 ]; do echo \"peer line $i\" >&2; i=$((i+1)); done";
        let cmd = child_command(Path::new("/bin/sh"), ["-c", script].map(OsString::from));
        let policy = Policy {
            max_bytes: 256,
            every: Duration::from_secs(3600),
        };
        assert!(matches!(run_child(cmd, &log, policy), Relaunch::Exited(0)));
        let text = std::fs::read_to_string(&log).expect("log created");
        assert!(text.contains("peer line 39"), "{text}");
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode(&log), 0o600, "log is user-only");
            assert_eq!(
                mode(log.parent().expect("dir")),
                0o700,
                "logs/ is user-only"
            );
        }
        // The waiting parent's cap check: over 256 B, it rotates.
        assert!(rotate_if_over(&log, policy.max_bytes).expect("rotate"));
        let old = std::fs::read_to_string(rotated_path(&log)).expect(".1");
        assert!(old.contains("peer line 39"), "the full part moved to .1");
        assert_eq!(std::fs::read(&log).expect("log").len(), 0, "emptied");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_child_that_cannot_start_falls_back_to_running_here() {
        let dir = temp_dir("nostart");
        let log = log_path(&dir);
        let cmd = child_command(&dir.join("no-such-exe"), Vec::new());
        assert!(matches!(run_child(cmd, &log, POLICY), Relaunch::NotStarted));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unopenable_log_falls_back_to_running_here() {
        let dir = temp_dir("noopen");
        // `logs` is a file, so `logs/rl-gui.log` cannot be created.
        std::fs::write(dir.join(LOG_DIR), b"not a dir").expect("w");
        let cmd = child_command(Path::new("/bin/sh"), Vec::new());
        assert!(matches!(
            run_child(cmd, &log_path(&dir), POLICY),
            Relaunch::NotStarted
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
