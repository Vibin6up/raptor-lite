//! The default data dir (PLAN §4.6) — the ONE resolver shared by `rl-cli`
//! and `rl-gui`, so the two binaries always agree on where the wallet lives
//! (Fable 021 item 3: a Windows build set neither `$XDG_DATA_HOME` nor
//! `$HOME`, so both resolvers ended with "cannot resolve the data dir").
//!
//! Precedence: a non-empty `$RL_DATA_DIR` always wins (used verbatim).
//! Then, per platform:
//!
//! * Windows: `%APPDATA%\RaptorLite`;
//! * elsewhere (Linux, macOS): `$XDG_DATA_HOME/raptorlite`, else
//!   `~/.local/share/raptorlite`.

use std::path::PathBuf;

/// The sub-directory name used under `%APPDATA%` on Windows.
pub const WINDOWS_DIR_NAME: &str = "RaptorLite";

/// The sub-directory name used under `$XDG_DATA_HOME` and
/// `$HOME/.local/share` on POSIX hosts.
pub const POSIX_DIR_NAME: &str = "raptorlite";

/// Which platform's base-dir rules apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// `%APPDATA%\RaptorLite` (Windows).
    Windows,
    /// `$XDG_DATA_HOME/raptorlite`, else `~/.local/share/raptorlite`.
    Posix,
}

/// The default data dir could not be resolved: `$RL_DATA_DIR` is unset or
/// empty and the platform base dir is missing too (`$APPDATA` on Windows;
/// `$XDG_DATA_HOME` and `$HOME` elsewhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirError {
    NoBaseDir,
}

impl std::fmt::Display for DataDirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(windows)]
        let hint = "$APPDATA is not set (or is empty)";
        #[cfg(not(windows))]
        let hint = "neither $XDG_DATA_HOME nor $HOME is set (or is empty)";
        write!(
            f,
            "cannot resolve the default data dir: $RL_DATA_DIR is unset or empty, and {hint}"
        )
    }
}

impl std::error::Error for DataDirError {}

/// The single default-data-dir resolver (PLAN §4.6), shared by `rl-cli` and
/// `rl-gui`: [`resolve_data_dir_with`] against the real environment and the
/// current platform.
pub fn resolve_data_dir() -> Result<PathBuf, DataDirError> {
    #[cfg(windows)]
    let platform = Platform::Windows;
    #[cfg(not(windows))]
    let platform = Platform::Posix;
    resolve_data_dir_with(&|var| std::env::var(var).ok(), platform)
}

/// The same resolution against an injected environment reader, so tests can
/// exercise every branch on any host (env mutation sits behind a safety
/// boundary in edition 2024, and rule 4 bars crossing it — so the tests
/// inject a fake environment instead of mutating the process env). An empty
/// value counts as unset: a stray empty `$RL_DATA_DIR` must not win over the
/// platform default.
pub fn resolve_data_dir_with(
    read: &dyn Fn(&str) -> Option<String>,
    platform: Platform,
) -> Result<PathBuf, DataDirError> {
    if let Some(p) = nonempty(read("RL_DATA_DIR")) {
        return Ok(PathBuf::from(p));
    }
    match platform {
        Platform::Windows => {
            if let Some(p) = nonempty(read("APPDATA")) {
                return Ok(PathBuf::from(p).join(WINDOWS_DIR_NAME));
            }
        }
        Platform::Posix => {
            if let Some(p) = nonempty(read("XDG_DATA_HOME")) {
                return Ok(PathBuf::from(p).join(POSIX_DIR_NAME));
            }
            if let Some(p) = nonempty(read("HOME")) {
                return Ok(PathBuf::from(p)
                    .join(".local")
                    .join("share")
                    .join(POSIX_DIR_NAME));
            }
        }
    }
    Err(DataDirError::NoBaseDir)
}

/// A non-empty env value, if any (empty counts as unset).
fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.is_empty())
}

/// The single-instance lock file under the per-chain dir (finding 012):
/// `<data>/<network>/.lock`.
pub const LOCK_FILE: &str = ".lock";

/// One process per data folder (finding 012, PLAN §4.6): an exclusive OS
/// file lock on `<data>/<network>/.lock`, held for as long as this value
/// lives. `Core::start` takes one and `Core::shutdown` drops it, so the GUI
/// and the CLI both honour it.
///
/// The file is empty — it holds no secret and is never read; only the OS
/// lock on it matters. The OS releases that lock when the holding process
/// dies, so a file left behind by a crash never blocks the next start.
#[derive(Debug)]
pub struct DataDirLock {
    /// The open lock file; dropping it releases the lock.
    _file: std::fs::File,
}

impl DataDirLock {
    /// `<data>/<network>/.lock` for `data_dir` and `chain`.
    pub fn path(data_dir: &std::path::Path, chain: rl_primitives::network::Chain) -> PathBuf {
        data_dir.join(chain.name()).join(LOCK_FILE)
    }

    /// Take the lock, without waiting. Creates the per-chain dir and the
    /// empty lock file when missing (nothing is ever written into it).
    ///
    /// Another process — or another open handle in this one — holding it is
    /// [`CoreError::AlreadyRunning`](crate::api::CoreError::AlreadyRunning);
    /// a file that cannot be opened or locked is `CoreError::Io`. A file
    /// system with no lock support at all is let through without a lock
    /// (one stderr line): the lock must never be what keeps a wallet shut.
    pub fn acquire(
        data_dir: &std::path::Path,
        chain: rl_primitives::network::Chain,
    ) -> Result<DataDirLock, crate::api::CoreError> {
        use crate::api::CoreError;
        let path = Self::path(data_dir, chain);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| CoreError::Io(format!("failed to create {}: {e}", dir.display())))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(&path)
            .map_err(|e| CoreError::Io(format!("failed to open {}: {e}", path.display())))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(CoreError::AlreadyRunning),
            Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
                eprintln!(
                    "raptor-lite: cannot lock {} on this file system; \
                     starting without the one-copy guard",
                    path.display()
                );
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(CoreError::Io(format!(
                    "failed to lock {}: {e}",
                    path.display()
                )));
            }
        }
        Ok(DataDirLock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed fake environment: a table the reader looks up.
    struct Env(&'static [(&'static str, &'static str)]);

    impl Env {
        fn read(&self, var: &str) -> Option<String> {
            self.0
                .iter()
                .find(|(k, _)| *k == var)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn rl_data_dir_wins_on_both_platforms() {
        let env = Env(&[
            ("RL_DATA_DIR", "/custom/dir"),
            ("APPDATA", "C:\\ad"),
            ("XDG_DATA_HOME", "/xdg"),
            ("HOME", "/home/u"),
        ]);
        for p in [Platform::Windows, Platform::Posix] {
            assert_eq!(
                resolve_data_dir_with(&|v| env.read(v), p),
                Ok(PathBuf::from("/custom/dir")),
                "platform {p:?}"
            );
        }
    }

    #[test]
    fn empty_rl_data_dir_falls_through_to_the_platform_default() {
        let env = Env(&[
            ("RL_DATA_DIR", ""),
            ("APPDATA", "C:\\ad"),
            ("XDG_DATA_HOME", "/xdg"),
        ]);
        assert_eq!(
            resolve_data_dir_with(&|v| env.read(v), Platform::Windows),
            Ok(PathBuf::from("C:\\ad").join(WINDOWS_DIR_NAME))
        );
        assert_eq!(
            resolve_data_dir_with(&|v| env.read(v), Platform::Posix),
            Ok(PathBuf::from("/xdg").join(POSIX_DIR_NAME))
        );
    }

    #[test]
    fn windows_uses_the_appdata_subdir() {
        let env = Env(&[("APPDATA", "C:\\Users\\u\\AppData\\Roaming")]);
        assert_eq!(
            resolve_data_dir_with(&|v| env.read(v), Platform::Windows),
            Ok(PathBuf::from("C:\\Users\\u\\AppData\\Roaming").join(WINDOWS_DIR_NAME))
        );
    }

    #[test]
    fn windows_without_appdata_is_an_error() {
        let env = Env(&[("XDG_DATA_HOME", "/xdg"), ("HOME", "/home/u")]);
        assert_eq!(
            resolve_data_dir_with(&|v| env.read(v), Platform::Windows),
            Err(DataDirError::NoBaseDir)
        );
    }

    #[test]
    fn posix_xdg_wins_over_home() {
        let env = Env(&[("XDG_DATA_HOME", "/xdg"), ("HOME", "/home/u")]);
        assert_eq!(
            resolve_data_dir_with(&|v| env.read(v), Platform::Posix),
            Ok(PathBuf::from("/xdg").join(POSIX_DIR_NAME))
        );
    }

    #[test]
    fn posix_home_fallback() {
        let env = Env(&[("HOME", "/home/u")]);
        assert_eq!(
            resolve_data_dir_with(&|v| env.read(v), Platform::Posix),
            Ok(PathBuf::from("/home/u")
                .join(".local")
                .join("share")
                .join(POSIX_DIR_NAME))
        );
    }

    #[test]
    fn posix_without_xdg_or_home_is_an_error() {
        // APPDATA alone is not a POSIX base dir.
        let env = Env(&[("APPDATA", "C:\\ad")]);
        assert_eq!(
            resolve_data_dir_with(&|v| env.read(v), Platform::Posix),
            Err(DataDirError::NoBaseDir)
        );
    }

    #[test]
    fn resolves_on_a_real_host() {
        // No env mutation (see the module doc): under whatever
        // `$RL_DATA_DIR`/`$XDG_DATA_HOME`/`$HOME`/`$APPDATA` this host
        // carries, the real resolver succeeds and is non-empty.
        let dir = resolve_data_dir().expect("resolves on a real host");
        assert!(!dir.as_os_str().is_empty());
    }
}
