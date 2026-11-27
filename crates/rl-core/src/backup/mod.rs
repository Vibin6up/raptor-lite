//! The encrypted wallet-file backup and its restore (P6-V23; finding 065
//! part A; Michael 11-22 and 11-24. Format version 2, authenticated with
//! the wallet password: P6-X02, closing-review finding 201, Michael 11-24).
//!
//! - [`CoreRuntime::backup_wallet`] refuses a target inside the data
//!   folder, or the wallets / chain folder, also when linked elsewhere
//!   ([`in_data_folder`], `BackupInDataFolder`; P6-X29, P6-X43, P6-X51),
//!   and one that exists, before any secret is judged; then it asks the
//!   password, and the code when 2FA is on, every time through
//!   [`CoreRuntime::authorize`] (also while unlocked), then writes the
//!   store's backup envelope
//!   ([`rl_store::backup::backup`]: a snapshot of the database inside the
//!   version 2 envelope, whose HMAC-SHA-256 is keyed from that password
//!   and covers the whole file) to a **new** file: a temporary file in the
//!   same folder, owner-only on Unix from creation, flushed, then moved
//!   into place without replacing anything. On any error nothing is left
//!   behind.
//! - [`CoreRuntime::restore_backup`] reads the file bounded (a regular
//!   file under the store's size cap), then authenticates the whole
//!   envelope with the password before any byte is written and before
//!   SQLite sees the image. Only then it checks the schema, proves the
//!   password opens the backup's vault, refuses a wallet that is already
//!   here, and places the wallet as `wallets/<name>.sqlite`, locked. A
//!   version 1 file (never written by a release; its check was an unkeyed
//!   SHA-256) is refused with `BackupOldFormat`.
//!
//! No path appears in an error, a log line or an event (finding 065).

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rl_store::{BackupError, StoreError, VaultError, WalletDb};

use crate::Chain;
use crate::api::{BackupInfo, CoreError, HeldSends, WalletInfo};
use crate::core::map_store;
use crate::spv::{OLD_SENDS_HOLD_KEY, OWN_DROP_SECS, SendsHold, read_sends_hold};
use crate::wallet_runtime::{CoreRuntime, discard_wallet_files, validate_wallet_name};

#[cfg(test)]
mod tests;

/// A busy WAL checkpoint (the sync's own connection holding a read
/// snapshot for a moment) is tried this many times, this far apart.
const BUSY_TRIES: u32 = 3;
const BUSY_WAIT: Duration = Duration::from_millis(50);

/// Name prefix of the scratch copy a restore opens before it places the
/// wallet. It never ends in `.sqlite`, so a scratch file a crash left is
/// never taken for a wallet at start; the next restore removes it.
const SCRATCH_PREFIX: &str = ".restore-";

/// Name prefix of the temporary file a backup writes beside its target.
const TEMP_PREFIX: &str = ".rl-backup-";

/// Same text as `create_wallet` / `restore_wallet` (one wallet per data
/// folder in v1, PLAN §6.1).
const ONE_WALLET: &str =
    "a wallet already exists in this data directory (v0: one wallet per data dir)";

impl CoreRuntime {
    /// [`crate::api::Core::backup_wallet`].
    pub(crate) fn backup_wallet(
        &mut self,
        dest: &Path,
        password: &[u8],
        code: Option<&str>,
    ) -> Result<BackupInfo, CoreError> {
        if self.db.is_none() {
            return Err(CoreError::NoWallet);
        }
        // Before the password: a file that cannot be written costs no KDF
        // run and uses no code up.
        if dest.file_name().is_none() {
            return Err(CoreError::Other(
                "Choose a file name for the backup.".into(),
            ));
        }
        // P6-X29 (delta a3 F1): never into the data folder. A `*.sqlite`
        // there is a second wallet file, and every later start refuses the
        // folder. Fail closed: a folder that can't be resolved refuses too.
        // P6-X43 (fix-check a3 F1): the wallets folder and the chain folder
        // are compared on their own as well. Either may be a link to a
        // place outside the data folder (a wallet folder moved to another
        // disk), and a target there is beside the live wallet all the same.
        // P6-X51: one helper, shared with the app's Save dialogs and the
        // CLI (`wallets_dir` is `<data_dir>/<network>/wallets`).
        if in_data_folder(dest, &self.cfg.data_dir, self.cfg.network) {
            return Err(CoreError::BackupInDataFolder);
        }
        if taken(dest) {
            return Err(CoreError::BackupFileExists);
        }
        // The one gate for calls that hand out secrets (PLAN §4.7): the
        // password, then the code, every time. The secrets go at once.
        drop(self.authorize(password, code)?);
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        // The password that just opened the vault keys the file's MAC.
        let bytes = write_new_backup(db, dest, password)?;
        Ok(BackupInfo {
            bytes,
            wallet_name: self.wallet_name().unwrap_or_default().to_owned(),
        })
    }

    /// [`crate::api::Core::restore_backup`].
    pub(crate) fn restore_backup(
        &mut self,
        src: &Path,
        name: &str,
        password: &[u8],
    ) -> Result<WalletInfo, CoreError> {
        // 1. The envelope, before any byte is written and before anything
        //    in the file is used: a bounded read (a regular file under the
        //    size cap), then magic, version, length, and the password's
        //    HMAC over the whole file. A wrong password ends here.
        let file = rl_store::backup::read_file(src).map_err(read_file_error)?;
        let payload = rl_store::backup::decode(&file, password).map_err(envelope_error)?;
        // 2. The new wallet's name.
        validate_wallet_name(name)?;
        // 3. A scratch copy beside the wallets (the same file system, so
        //    the final move is a rename), never named `*.sqlite`.
        let wallets_dir = self.wallets_dir().to_path_buf();
        sweep_scratch(&wallets_dir);
        let scratch = Scratch::write(&wallets_dir, payload)?;
        drop(file);
        // 4. A schema newer than this build is refused before the store's
        //    open could touch it.
        check_schema(scratch.path())?;
        // 5. The normal open, with its migrations (an older backup moves
        //    forward here).
        let db = WalletDb::open(scratch.path()).map_err(open_error)?;
        // 6. The password opens the backup's vault too (it authenticated
        //    the file in step 1; a file with no vault, or one under another
        //    password, is still refused). No code here: the wallet's own
        //    unlock asks it.
        prove_password(&db, password)?;
        // 7. This computer: the same wallet, the name, one wallet per data
        //    folder.
        let xpub = CoreRuntime::read_xpub_row(&db)?;
        if let Some(open) = self.db.as_ref()
            && xpub.is_some()
            && CoreRuntime::read_xpub_row(open)? == xpub
        {
            return Err(CoreError::WalletAlreadyHere);
        }
        let target = wallets_dir.join(format!("{name}.sqlite"));
        if taken(&target) || self.wallet_name() == Some(name) {
            return Err(CoreError::Other(
                "A wallet with this name already exists.".into(),
            ));
        }
        if self.db.is_some() {
            return Err(CoreError::Other(ONE_WALLET.into()));
        }
        // 7b. P6-X80: unconfirmed own sends older than 48 h are held back
        //     until the user answers (written into the image before it is
        //     placed, so no round can re-send them first).
        hold_old_sends(&db, unix_now())?;
        // 8. Place it: settle the scratch database into its main file,
        //    apply the store's WAL-sidecar rule to the target (a stale WAL
        //    would replay onto the restored image; `rl_store::backup::
        //    restore`), move the file in, open it as any wallet found on
        //    disk.
        db.checkpoint().map_err(map_store)?;
        drop(db);
        for p in [
            target.with_extension("sqlite-wal"),
            target.with_extension("sqlite-shm"),
        ] {
            let _ = std::fs::remove_file(p);
        }
        scratch.place(&target)?;
        let db = match WalletDb::open(&target) {
            Ok(db) => db,
            Err(e) => {
                discard_wallet_files(&target);
                return Err(map_store(e));
            }
        };
        if let Err(e) = self.activate_locked(db, name) {
            discard_wallet_files(&target);
            return Err(e);
        }
        self.wallet_info(name, None)
    }

    /// [`crate::api::Core::held_sends`].
    pub(crate) fn held_sends(&self) -> Result<Option<HeldSends>, CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let at = match read_sends_hold(Some(db)) {
            SendsHold::Before { at, asking: true } => at,
            SendsHold::None | SendsHold::Before { .. } | SendsHold::All => return Ok(None),
        };
        let (count, since) = old_sends(db, at)?;
        Ok((count > 0).then_some(HeldSends {
            count: u32::try_from(count).unwrap_or(u32::MAX),
            since,
        }))
    }

    /// [`crate::api::Core::answer_held_sends`].
    pub(crate) fn answer_held_sends(&mut self, send_again: bool) -> Result<(), CoreError> {
        let db = self.db.as_ref().ok_or(CoreError::NoWallet)?;
        let at = match read_sends_hold(Some(db)) {
            SendsHold::Before { at, asking: true } => at,
            // Nothing asked (or already answered): nothing to do.
            SendsHold::None | SendsHold::Before { .. } => return Ok(()),
            // An unreadable hold is never released by an answer.
            SendsHold::All => {
                return Err(CoreError::Io("the wallet's send hold can't be read".into()));
            }
        };
        if !send_again {
            return db
                .settings_set(OLD_SENDS_HOLD_KEY, &format!("keep {at}"))
                .map_err(map_store);
        }
        // "Send again" sends: only from an unlocked wallet.
        if !self.is_unlocked() {
            return Err(CoreError::WalletLocked);
        }
        db.settings_set(OLD_SENDS_HOLD_KEY, "").map_err(map_store)?;
        match self.spv.as_mut() {
            Some(spv) => {
                spv.release_held_sends(at);
            }
            // The runtime is out for a round: its put-back applies it.
            None => self.held_released = Some(at),
        }
        Ok(())
    }
}

/// Now, in unix seconds (0 for a clock before 1970).
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// P6-X80: how many own sends recorded at or before `at` are still
/// unconfirmed (with their transaction kept, so a re-send could go out),
/// and when the oldest of them was made.
fn old_sends(db: &WalletDb, at: u64) -> Result<(i64, i64), CoreError> {
    db.conn()
        .query_row(
            "SELECT COUNT(*), COALESCE(MIN(time), 0) FROM transactions \
             WHERE status = 'Pending' AND is_own = 1 AND raw NOT NULL AND time <= ?1",
            [i64::try_from(at).unwrap_or(i64::MAX)],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .map_err(|e| CoreError::Io(e.to_string()))
}

/// P6-X80 (the v1.1 design from the pass C review, Michael 11-26: "caution
/// now, fix in v1.1"; rc.2 since 11-27): an old backup can hold a send that
/// was dropped on the other copy, after which the user paid again. Re-sent
/// by the restored copy, it could confirm and pay twice. When the image
/// holds unconfirmed own sends made 48 h or more before `now`, write the
/// hold that keeps them from being re-sent until the user answers
/// ([`OLD_SENDS_HOLD_KEY`]). Younger sends are re-sent as before.
fn hold_old_sends(db: &WalletDb, now: u64) -> Result<(), CoreError> {
    let at = now.saturating_sub(OWN_DROP_SECS);
    let (count, _) = old_sends(db, at)?;
    if count > 0 {
        db.settings_set(OLD_SENDS_HOLD_KEY, &format!("ask {at}"))
            .map_err(map_store)?;
    }
    Ok(())
}

/// Write the store's backup of `db` to a new file at `dest` (see the
/// module doc). Returns the bytes in the file.
fn write_new_backup(db: &WalletDb, dest: &Path, password: &[u8]) -> Result<u64, CoreError> {
    let dir = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let (temp, handle) = Leftover::create(dir, TEMP_PREFIX).map_err(|e| write_error(&e))?;
    // The handle closes first: the store's backup writes by path into
    // this file, which keeps the owner-only mode it was created with.
    drop(handle);
    let payload = store_backup(db, temp.path(), password)?;
    #[cfg(test)]
    test_seam::fail_point()?;
    OpenOptions::new()
        .write(true)
        .open(temp.path())
        .and_then(|f| f.sync_all())
        .map_err(|e| write_error(&e))?;
    place_new(temp, dest)?;
    sync_dir(dir);
    Ok((payload + rl_store::backup::HEADER_LEN + rl_store::backup::MAC_LEN) as u64)
}

/// The store's backup into `out`, with a short retry while the WAL
/// checkpoint is busy.
fn store_backup(db: &WalletDb, out: &Path, password: &[u8]) -> Result<usize, CoreError> {
    let mut tries = 1;
    loop {
        match rl_store::backup::backup(db, out, password) {
            Ok(n) => return Ok(n),
            Err(StoreError::WalBusy) if tries < BUSY_TRIES => {
                tries += 1;
                std::thread::sleep(BUSY_WAIT);
            }
            Err(StoreError::WalBusy) => {
                return Err(CoreError::Other(
                    "The wallet is busy. Try the backup again in a moment.".into(),
                ));
            }
            Err(StoreError::Io(e)) => return Err(write_error(&e)),
            Err(StoreError::Backup(BackupError::TooLarge)) => {
                return Err(CoreError::Other(
                    "The wallet file is too large to back up.".into(),
                ));
            }
            Err(e) => return Err(map_store(e)),
        }
    }
}

/// Move the finished temporary file to `dest` without replacing anything:
/// a hard link fails when `dest` exists, atomically. A folder whose file
/// system has no hard links (FAT, exFAT, some network shares) gets a
/// check, then a rename.
fn place_new(mut temp: Leftover, dest: &Path) -> Result<(), CoreError> {
    match std::fs::hard_link(temp.path(), dest) {
        // The temporary name goes when `temp` drops.
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(CoreError::BackupFileExists),
        Err(_) => {
            if taken(dest) {
                return Err(CoreError::BackupFileExists);
            }
            std::fs::rename(temp.path(), dest).map_err(|e| write_error(&e))?;
            temp.disarm();
            Ok(())
        }
    }
}

/// Resolve `p` to a canonical absolute path when it may not exist yet: the
/// longest existing ancestor canonicalized (symlinks resolved), the rest
/// appended; a dangling symlink is followed by hand. A part under a file
/// is appended like a missing one (nothing can be made there: a stray
/// file named `main` must not hide the folders beside it, P6-X51b).
/// `None` when a part can't be read (permission, a loop): the caller then
/// refuses.
fn resolve(p: &Path, depth: u8) -> Option<PathBuf> {
    if depth > 40 {
        return None;
    }
    match std::fs::canonicalize(p) {
        Ok(c) => Some(c),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            let parent = match p.parent() {
                Some(q) if !q.as_os_str().is_empty() => q,
                _ => Path::new("."),
            };
            // A dangling symlink: where it points may be created inside.
            if let Ok(to) = std::fs::read_link(p) {
                return resolve(&parent.join(to), depth + 1);
            }
            let name = p.file_name()?;
            Some(resolve(parent, depth + 1)?.join(name))
        }
        Err(_) => None,
    }
}

/// `child` is `parent` or inside it, component by component. `windows`:
/// case-insensitive, `/` and `\` alike, tolerant of the `\\?\` and
/// `\\?\UNC\` prefixes `canonicalize` adds there.
fn within(child: &Path, parent: &Path, windows: bool) -> bool {
    if !windows {
        return child.starts_with(parent);
    }
    let (c, p) = (win_parts(child), win_parts(parent));
    !p.is_empty() && c.len() >= p.len() && c[..p.len()] == p[..]
}

/// A Windows path's components, lowercased, `/` and `\` alike, without
/// the `\\?\` / `\\?\UNC\` prefix (parsed by hand, so on any host).
fn win_parts(p: &Path) -> Vec<String> {
    let s = p.to_string_lossy().replace('/', "\\");
    let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        s
    };
    s.split('\\')
        .filter(|c| !c.is_empty() && *c != ".")
        .map(str::to_lowercase)
        .collect()
}

/// Whether a file written to `target` (it may not exist yet) would land
/// inside the data folder `data_dir`, or a chain's folder or wallets
/// folder there, also when linked elsewhere: the live `<wallet>.sqlite`
/// and its -wal/-shm, a second `*.sqlite` that stops every later start,
/// gui.toml, the logs. The wallets folder and its parent chain folder are
/// compared on their own (either may be a link to another disk, P6-X43),
/// and so is a wallet file that is itself a link: its real path and its
/// -wal/-shm/-journal (P6-X51). Every chain's folders count, not only
/// `_network`'s: the other chain's may be linked away too, and its wallet
/// file is as live when the app next starts on it (P6-X51b; the
/// parameter stays for the callers). Both the target's real path and its
/// landing path (its folder resolved, its own name kept) are compared: a
/// target that is itself a link, `<data>/gui.toml -> /out/gui.toml`, is
/// replaced where it is by the final rename (P6-X51b). All sides are
/// compared canonical (symlinks resolved, a dangling one followed; on
/// Windows case-insensitive and `\\?\`-tolerant). Fail closed: a side
/// that can't be resolved, a wallets folder that can't be listed, or an
/// entry there that can't be resolved and is named like a wallet file,
/// counts as inside (`on_linked_wallet_file`).
/// [`Core::backup_wallet`](crate::api::Core::backup_wallet) refuses such
/// a target (`BackupInDataFolder`); the app's Save dialogs (backup and
/// CSV export) and the CLI's `backup` check it too, before Core is asked
/// (P6-X13; one rule, kept here since P6-X29; one helper for all three
/// since P6-X51).
#[must_use]
pub fn in_data_folder(target: &Path, data_dir: &Path, _network: Chain) -> bool {
    let (Some(t), Some(landing)) = (resolve(target, 0), landing(target)) else {
        return true;
    };
    let windows = cfg!(windows);
    let sides = [t.as_path(), landing.as_path()];
    let wallets = |c: &Chain| data_dir.join(c.name()).join("wallets");
    let folders = Chain::ALL
        .iter()
        .flat_map(|c| [data_dir.join(c.name()), wallets(c)]);
    std::iter::once(data_dir.to_path_buf())
        .chain(folders)
        .any(|d| resolve(&d, 0).is_none_or(|d| sides.iter().any(|s| within(s, &d, windows))))
        || Chain::ALL
            .iter()
            .any(|c| on_linked_wallet_file(&sides, &wallets(c), windows))
}

/// Where a rename to `target` lands: its folder resolved, its own name
/// kept (a link there is replaced, not followed); `target` resolved when
/// it has no name of its own (`/`, `..`). `None` when the folder can't be
/// resolved.
fn landing(target: &Path) -> Option<PathBuf> {
    let Some(name) = target.file_name() else {
        return resolve(target, 0);
    };
    let parent = match target.parent() {
        Some(q) if !q.as_os_str().is_empty() => q,
        _ => Path::new("."),
    };
    Some(resolve(parent, 0)?.join(name))
}

/// The suffixes SQLite adds to a database file's name for its sidecars.
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// One of `sides` (canonical) is a linked entry of the wallets folder
/// `wallets` at its real place (or inside it, for a linked folder), or a
/// sidecar there ([`is_sidecar`]). A plain entry is inside the wallets
/// folder already. A folder that isn't there, or a `wallets` that is a
/// file, has no entries; one that can't be listed refuses (fail closed).
/// An entry that can't be read or resolved refuses only when it is named
/// like a wallet file or its sidecar (Core counts it, [`wallet_named`]);
/// any other is passed over, so one broken link can't block every backup
/// and export (P6-X51b).
fn on_linked_wallet_file(sides: &[&Path], wallets: &Path, windows: bool) -> bool {
    let entries = match std::fs::read_dir(wallets) {
        Ok(e) => e,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return false;
        }
        Err(_) => return true,
    };
    for entry in entries {
        let Ok(entry) = entry else { return true };
        let real = match entry.file_type() {
            Ok(k) if !k.is_symlink() => continue,
            Ok(_) => resolve(&entry.path(), 0),
            Err(_) => None,
        };
        let Some(real) = real else {
            if wallet_named(&entry.file_name()) {
                return true;
            }
            continue;
        };
        if sides
            .iter()
            .any(|t| within(t, &real, windows) || is_sidecar(t, &real, windows))
        {
            return true;
        }
    }
    false
}

/// A wallets-folder entry named like a wallet file (`*.sqlite`) or one of
/// its sidecars, without case (the stricter reading on every host).
fn wallet_named(name: &OsStr) -> bool {
    let n = name.to_string_lossy().to_lowercase();
    n.ends_with(".sqlite")
        || SIDECARS
            .iter()
            .any(|s| n.strip_suffix(s).is_some_and(|f| f.ends_with(".sqlite")))
}

/// `t` sits in `file`'s folder, named `file`'s name plus one of the three
/// [`SIDECARS`] suffixes (both canonical; on Windows without case or
/// `\\?\`). Any other name there (`alpha.sqlite.rlbackup`) is a new file.
fn is_sidecar(t: &Path, file: &Path, windows: bool) -> bool {
    if windows {
        let (tp, fp) = (win_parts(t), win_parts(file));
        return match (tp.split_last(), fp.split_last()) {
            (Some((tn, td)), Some((fname, fd))) => {
                !fd.is_empty()
                    && td == fd
                    && tn
                        .strip_prefix(fname.as_str())
                        .is_some_and(|rest| SIDECARS.contains(&rest))
            }
            _ => false,
        };
    }
    match (t.parent(), file.parent(), t.file_name(), file.file_name()) {
        (Some(td), Some(fd), Some(tn), Some(fname)) => {
            td == fd
                && tn
                    .as_encoded_bytes()
                    .strip_prefix(fname.as_encoded_bytes())
                    .is_some_and(|rest| SIDECARS.iter().any(|s| rest == s.as_bytes()))
        }
        _ => false,
    }
}

/// Whether anything (a file, a folder, even a dangling link) has this name.
fn taken(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Create a new, empty, owner-only file: `create_new` (never an existing
/// one), mode 0600 on Unix from creation. Windows has no owner-only step
/// here: the file takes the folder's permissions (Core has no ACL code).
fn create_owner_only(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Flush a folder's entries after a file moved in (Unix; best-effort).
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// A unique file name part for this process.
fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A file this module created and removes again (with any SQLite
/// sidecars) unless it was moved into place.
struct Leftover {
    path: PathBuf,
    armed: bool,
}

impl Leftover {
    /// Create a new owner-only file `<dir>/<prefix><unique>.tmp`. The guard
    /// exists only once the file does, so it never removes a file it did
    /// not make.
    fn create(dir: &Path, prefix: &str) -> io::Result<(Self, File)> {
        let path = dir.join(format!("{prefix}{}.tmp", unique()));
        let file = create_owner_only(&path)?;
        Ok((Self { path, armed: true }, file))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Leftover {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut p = self.path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(p));
        }
    }
}

/// The restore's scratch copy of the backup's database.
struct Scratch(Leftover);

impl Scratch {
    fn write(dir: &Path, payload: &[u8]) -> Result<Self, CoreError> {
        // The scratch copy is the first thing SQLite opens (`check_schema`),
        // so the tests count it: a refused file never gets this far.
        #[cfg(test)]
        test_seam::count_scratch();
        let (guard, mut file) =
            Leftover::create(dir, SCRATCH_PREFIX).map_err(|e| restore_io_error(&e))?;
        let scratch = Self(guard);
        file.write_all(payload)
            .and_then(|()| file.sync_all())
            .map_err(|e| restore_io_error(&e))?;
        Ok(scratch)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    /// Rename into `target` (checked free by the caller); the scratch's
    /// own sidecars, if SQLite left any, go.
    fn place(mut self, target: &Path) -> Result<(), CoreError> {
        std::fs::rename(self.0.path(), target).map_err(|e| restore_io_error(&e))?;
        self.0.disarm();
        for suffix in ["-wal", "-shm"] {
            let mut p = self.0.path().to_path_buf().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(p));
        }
        Ok(())
    }
}

/// Remove scratch files an interrupted restore left (one Core per data
/// folder, and restores run one at a time, so any found are stale).
fn sweep_scratch(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(SCRATCH_PREFIX)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Refuse a schema newer than this build (and a file with no wallet
/// schema at all) before the store's open migrates anything. The image
/// was authenticated in step 1; it is still opened as data from disk
/// (card C-J2-4): the store's hardening (`trusted_schema = OFF`,
/// defensive mode) is set before the first statement, as every
/// `WalletDb` open sets it.
fn check_schema(path: &Path) -> Result<(), CoreError> {
    let conn = rusqlite::Connection::open(path).map_err(|_| CoreError::BackupDamaged)?;
    rl_store::db::harden(&conn).map_err(|_| CoreError::BackupDamaged)?;
    let have =
        rl_store::migrations::current_version(&conn).map_err(|_| CoreError::BackupDamaged)?;
    let known = rl_store::migrations::MIGRATIONS
        .last()
        .map_or(0, |m| m.version);
    if have > known {
        return Err(CoreError::BackupTooNew);
    }
    if have == 0 {
        return Err(CoreError::BackupDamaged);
    }
    Ok(())
}

/// One KDF run: the password opens the backup's vault, or it is
/// `WrongPassword`. The secrets are dropped (wiped) at once.
fn prove_password(db: &WalletDb, password: &[u8]) -> Result<(), CoreError> {
    match db.load_vault(password) {
        Ok(secrets) => {
            drop(secrets);
            Ok(())
        }
        Err(StoreError::Vault(VaultError::Authentication)) => Err(CoreError::WrongPassword),
        // No vault row, or a blob that does not parse.
        Err(StoreError::Vault(_)) => Err(CoreError::BackupDamaged),
        Err(e) => Err(map_store(e)),
    }
}

/// The store's envelope refusals in Core's words. A wrong password and a
/// changed file are told apart (the store's password check tag): the
/// first is `WrongPassword`, as at unlock; the second is `BackupDamaged`.
fn envelope_error(e: BackupError) -> CoreError {
    match e {
        BackupError::Authentication => CoreError::WrongPassword,
        BackupError::LegacyVersion => CoreError::BackupOldFormat,
        BackupError::UnsupportedVersion(v) if v > rl_store::backup::FORMAT_VERSION => {
            CoreError::BackupTooNew
        }
        BackupError::UnsupportedVersion(_)
        | BackupError::BadMagic
        | BackupError::Truncated
        | BackupError::TooLarge
        | BackupError::KdfParams
        | BackupError::Tampered => CoreError::BackupDamaged,
    }
}

/// A refused bounded read: too large is a file that is no backup; the
/// rest is the OS reason (never the path).
fn read_file_error(e: StoreError) -> CoreError {
    match e {
        StoreError::Backup(e) => envelope_error(e),
        StoreError::Io(e) => read_error(&e),
        other => map_store(other),
    }
}

fn open_error(e: StoreError) -> CoreError {
    match e {
        StoreError::Io(e) => restore_io_error(&e),
        _ => CoreError::BackupDamaged,
    }
}

// `io::Error`s from these file calls carry the OS reason, never the path.

fn write_error(e: &io::Error) -> CoreError {
    CoreError::Io(format!("could not write the backup file: {e}"))
}

fn read_error(e: &io::Error) -> CoreError {
    CoreError::Io(format!("could not read the backup file: {e}"))
}

fn restore_io_error(e: &io::Error) -> CoreError {
    CoreError::Io(format!("could not restore the backup: {e}"))
}

/// Test seam: a failure injected, or a file made to appear, between the
/// write and the move.
#[cfg(test)]
pub(crate) mod test_seam {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use crate::api::CoreError;

    static FAIL: AtomicBool = AtomicBool::new(false);
    /// Restore scratch copies made (the step before SQLite sees the image).
    static SCRATCH: AtomicU64 = AtomicU64::new(0);
    /// Where [`appear_midway`]'s file goes.
    static APPEAR: Mutex<Option<PathBuf>> = Mutex::new(None);
    /// What [`appear_midway`]'s file holds.
    pub(crate) const LATE_FILE: &[u8] = b"made while the backup was written";

    pub(super) fn count_scratch() {
        SCRATCH.fetch_add(1, Ordering::SeqCst);
    }

    /// P6-X29 (delta a3 GPT F9): restore scratch copies made since the last
    /// [`reset_scratch_copies`]. The Core tests run one at a time
    /// (`core::test_guard`), so the count is the test's own.
    pub(crate) fn scratch_copies() -> u64 {
        SCRATCH.load(Ordering::SeqCst)
    }

    pub(crate) fn reset_scratch_copies() {
        SCRATCH.store(0, Ordering::SeqCst);
    }

    /// Make the next backups fail after the file is written, before it is
    /// moved into place (`false` turns it off again).
    pub(crate) fn fail_midway(on: bool) {
        FAIL.store(on, Ordering::SeqCst);
    }

    /// P6-X43 (fix-check a3 F3): the next backup finds a file at `at`
    /// that was not there when it started: it is created after the backup
    /// is written and before it is moved into place (once; `None` turns
    /// it off).
    pub(crate) fn appear_midway(at: Option<PathBuf>) {
        *APPEAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = at;
    }

    pub(super) fn fail_point() -> Result<(), CoreError> {
        let late = APPEAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(at) = late {
            std::fs::write(at, LATE_FILE).map_err(|e| CoreError::Io(e.to_string()))?;
        }
        if FAIL.load(Ordering::SeqCst) {
            return Err(CoreError::Io("injected failure (test)".into()));
        }
        Ok(())
    }
}
