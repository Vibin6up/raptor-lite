//! Asset name check (P6-AS11, fixed by P6-AS11-f1; ASSET-CREATE-SPEC §0 Q4,
//! "Update 11-28"): before a create, tell the user a name is taken the way
//! Core-Qt turns the field red — but cheaply: no background traffic, nothing
//! for wallets that never create.
//!
//! Two rungs:
//! 1. **The local list** — `asset_names(name, asset_id, first_seen)` beside
//!    the `asset_meta` cache table (created with `CREATE TABLE IF NOT EXISTS`,
//!    like it). [`Core::asset_names_refresh`] — the GUI calls it when the
//!    Create screen opens — builds the list on first use (page through the
//!    explorer's `/api/assets`, newest first; today ~35 pages / 3,455
//!    assets; at most 200 pages per call) and afterwards only when the last
//!    refresh is > 10 minutes old (then it fetches the newest pages until a
//!    page holds a name already stored — usually one request). The first
//!    build RESUMES where it stopped (`next_page`, saved after each stored
//!    page) and is only "complete" once the last page arrives
//!    (`build_complete`); a page whose names are all known stops the call,
//!    and the next one goes on from there. A name stored by
//!    [`Core::asset_name_status`] never counts as a finished build. The
//!    throttle is on the recorded refresh time ALONE (`0 <= now - last <=
//!    10 min`; a future timestamp does not throttle) — an empty list is
//!    throttled too. Only rows that are roots AND pass
//!    [`rl_primitives::asset_tx::is_valid_root_name`] are stored; rows whose
//!    `_id` is not hex or is longer than 64 chars are skipped; junk rows and
//!    oversize replies are ignored; the list is capped at 200,000 rows.
//! 2. **The Raptoreum explorer** — [`Core::asset_name_status`] checks the
//!    local list first (a hit is [`NameStatus::Taken`], NO request) and, when
//!    the GUI passes `ask_explorer` (the user pressed Review), asks the
//!    explorer ONCE for that exact name: an exact match (`name == NAME &&
//!    isRoot`) is `Taken` (and stored); a COMPLETE reply with no match is
//!    `Free` — a CUT-OFF reply (the page holds 100 rows or
//!    `hasNextPage` is true) can only be `Unknown`, the match may sit on a
//!    later page; a name that fails
//!    [`rl_primitives::asset_tx::is_valid_root_name`] is `Unknown` at once
//!    (no request); and any error, the toggle off, or a timeout is
//!    `Unknown`.
//!
//! All traffic goes over the wallet's one outbound
//! [`rl_services::ServiceClient`] (SOCKS5 proxy, 10 s timeout, one retry,
//! 256 KiB body cap already in it) — never a second client, at most ONE
//! refresh at a time (single-flight guard) and one request per check, never
//! a panic on a hostile reply. P6-X101 (P6-AS9b-R F3): every name request
//! goes over the client's NO-REDIRECT rung (`fetch_text_no_redirect`) — a
//! hijacked explorer answer may refuse, it must not point the wallet at a
//! host the Settings row does not name. A wrong reply can only mislabel a
//! name, never money: the check is a hint (one-peer-first stays — the
//! explorer can lag a block and never sees the mempool), not a money gate.
//! Log nothing but counts.
//!
//! The toggle is `settings/services/asset_name_check` (default ON), read and
//! written by [`Core::asset_name_check_enabled`] /
//! [`Core::set_asset_name_check`]. It is its OWN key: NOT a `ServicesSettings`
//! field (that struct is an rl-gui literal; adding a field would break it).

use std::time::{SystemTime, UNIX_EPOCH};

use rl_primitives::asset_tx::is_valid_root_name;
use rl_services::{ServiceClient, ServiceError, ServicesSettings};
use rusqlite::{Connection, OptionalExtension, params};

use crate::api::{Core, CoreError};
use crate::queries::SERVICE_ASSET_NAME_CHECK_KEY;

/// The Raptoreum explorer base (live-verified 11-28):
/// `GET {base}/api/assets?limit=100&page=N&sortBy=first_seen&sortOrder=desc`
/// lists the asset names (`{"success":true,"data":[{"_id":…,"name":…,"isRoot":…,"first_seen":…}…],
/// "pagination":{"totalPages":…,"hasNextPage":…}}`; limit max 100), and
/// `GET {base}/api/assets?search=NAME&limit=100` does a substring search.
pub const EXPLORER_BASE: &str = "https://explorer.raptoreum.com";

/// One explorer list page (the API's maximum limit).
const PAGE_LIMIT: u32 = 100;
/// The refresh throttle: at most one refresh per 10 minutes (unix seconds).
const REFRESH_TTL_SECS: i64 = 10 * 60;
/// The local list's row cap (rows beyond it are trimmed, oldest first).
pub(crate) const NAME_CAP: i64 = 200_000;
/// Defensive cap on one build (a hostile `hasNextPage: true` forever must
/// not loop forever): 200 pages = 20,000 names per call; a longer build
/// resumes on the next refresh (an all-known page stops it long before).
const MAX_PAGES: u32 = 200;

/// The answer to "is this name taken?"
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameStatus {
    /// Taken — in the local list, or the explorer answered with an exact
    /// match.
    Taken,
    /// The local list has no such name and the explorer answered with no
    /// exact match (in a COMPLETE reply — a cut-off one is `Unknown`).
    Free,
    /// Could not be checked (check off, no wallet, the explorer down/slow,
    /// or a hostile reply). A hint only — the network checks the name when
    /// the create is sent.
    Unknown,
}

/// What [`Core::asset_names_refresh`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// The check is off — nothing was fetched.
    Disabled,
    /// The last successful refresh is within 10 minutes — nothing fetched.
    Throttled,
    /// Fetched `pages` pages and stored `stored` new names (0 when every
    /// fetched name was already stored).
    Refreshed { pages: u32, stored: u32 },
}

// ---------------------------------------------------------------------------
// explorer replies (pure — the tests drive them without a server)
// ---------------------------------------------------------------------------

/// One valid row of a list page (already filtered: root + valid root name).
#[derive(Debug)]
pub(crate) struct Row {
    pub(crate) name: String,
    pub(crate) asset_id: String,
    pub(crate) first_seen: i64,
}

/// One parsed list page.
#[derive(Debug)]
pub(crate) struct Page {
    pub(crate) rows: Vec<Row>,
    pub(crate) has_next: bool,
}

/// A parsed `?search=` reply: the server answered.
#[derive(Debug, PartialEq)]
pub(crate) enum SearchReply {
    /// No exact match for the queried name.
    NoMatch,
    /// A row named exactly the queried name and marked root; its asset id
    /// (empty when the row carried none) and first-seen (0 when absent).
    ExactMatch { asset_id: String, first_seen: i64 },
}

/// `true` when the reply's `success` field says success. The live explorer
/// answers bool `true` for `/api/assets`; the `/api/asset` rung answers the
/// string `"true"` — accept both, nothing else.
fn success_true(v: &serde_json::Value) -> bool {
    match v.get("success") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// The row's `_id` as a string (the id may arrive as a string or a number);
/// `None` when absent or empty (junk → the row is skipped).
fn asset_id_of(v: Option<&serde_json::Value>) -> Option<String> {
    match v {
        Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(serde_json::Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// A usable explorer `_id`: hex (the live id is a Mongo ObjectID string —
/// string or number stringified) and at most 64 chars; anything else marks
/// a hostile row (L3).
fn valid_asset_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse one `/api/assets` list page (P6-AS11's live-verified shape).
/// `None` for a hostile reply (not JSON, or not a success reply) — never a
/// panic. Row level: a row that is not an object, has no string `name`, has
/// no usable `_id` (absent, not hex, or longer than 64 chars), is not
/// `isRoot`, or fails
/// [`rl_primitives::asset_tx::is_valid_root_name`] is skipped (junk rows
/// are ignored, never stored).
pub(crate) fn parse_page(body: &str) -> Option<Page> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if !success_true(&v) {
        return None;
    }
    let data = v.get("data")?.as_array()?;
    let mut rows = Vec::new();
    for item in data {
        let Some(o) = item.as_object() else {
            continue; // junk row
        };
        let Some(name) = o.get("name").and_then(serde_json::Value::as_str) else {
            continue; // junk row
        };
        let Some(asset_id) = asset_id_of(o.get("_id")) else {
            continue; // junk row
        };
        if !valid_asset_id(&asset_id) {
            continue; // L3: non-hex or >64-char _id — a hostile row
        }
        let is_root = o
            .get("isRoot")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if !is_root || !is_valid_root_name(name) {
            continue; // only root, exact names
        }
        let first_seen = o
            .get("first_seen")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        rows.push(Row {
            name: name.to_string(),
            asset_id,
            first_seen,
        });
    }
    let has_next = v
        .get("pagination")
        .and_then(|p| p.get("hasNextPage"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Some(Page { rows, has_next })
}

/// Parse one `?search=NAME` reply. `None` for a hostile reply, or for a
/// CUT-OFF reply without an exact match (the page holds 100 rows or
/// `hasNextPage` is true — C1: such a reply can only be `Unknown`, the
/// exact row may sit on a later page; it must never be `NoMatch`). An exact
/// match is `name == NAME` AND `isRoot` (ASSET-CREATE-SPEC §0 Q4) —
/// substring-only hits are not a match, and the comparison is
/// case-sensitive (root names are upper case). A match whose `_id` is not
/// hex / >64 chars is STILL a match — the junk id is just dropped (stored
/// empty); the name signal must not be lost.
pub(crate) fn parse_search(body: &str, name: &str) -> Option<SearchReply> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if !success_true(&v) {
        return None;
    }
    let data = v.get("data")?.as_array()?;
    for item in data {
        let Some(o) = item.as_object() else {
            continue; // junk row
        };
        let Some(n) = o.get("name").and_then(serde_json::Value::as_str) else {
            continue; // junk row
        };
        if n == name
            && o.get("isRoot")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        {
            let asset_id = asset_id_of(o.get("_id"))
                .filter(|id| valid_asset_id(id))
                .unwrap_or_default();
            let first_seen = o
                .get("first_seen")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            return Some(SearchReply::ExactMatch {
                asset_id,
                first_seen,
            });
        }
    }
    let has_next = v
        .get("pagination")
        .and_then(|p| p.get("hasNextPage"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // C1: a cut-off reply (a full 100-row page, or hasNextPage) cannot say
    // "no match" — no exact match + cut off → None (the caller says
    // Unknown, never Free).
    if has_next || data.len() >= PAGE_LIMIT as usize {
        return None;
    }
    Some(SearchReply::NoMatch)
}

/// Percent-encode a term for a query string. Valid root names are
/// `[A-Z0-9._]` — all safe; anything the GUI lets through still goes out
/// one-shot, never interpreted as URL syntax.
fn encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// the local list (the wallet DB, beside the asset_meta cache table)
// ---------------------------------------------------------------------------

/// Create the list tables when absent (idempotent, like the `asset_meta`
/// migration): the name list, and a one-row meta holding the last successful
/// refresh time (unix seconds), the build-complete flag (C2), and the
/// resume page for a half-finished build.
pub(crate) fn ensure_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS asset_names (\
           name       TEXT PRIMARY KEY,\
           asset_id   TEXT NOT NULL,\
           first_seen INTEGER NOT NULL\
         );\
         CREATE TABLE IF NOT EXISTS asset_names_meta (\
           key   TEXT PRIMARY KEY,\
           value INTEGER NOT NULL\
         );",
    )
}

fn count_names(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM asset_names", [], |r| r.get(0))
}

/// The last successful refresh (unix seconds), if any.
fn last_refresh(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT value FROM asset_names_meta WHERE key = 'last_refresh'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .optional()
}

fn store_last_refresh(conn: &Connection, ts: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO asset_names_meta (key, value) VALUES ('last_refresh', ?1)\
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![ts],
    )?;
    Ok(())
}

/// Whether the first full build reached its end (1 = complete; absent reads
/// as 0 = "not yet"). Only the last page sets this — a name stored by
/// [`Core::asset_name_status`] NEVER does, so an exact-match-only list still
/// gets a full build (C2).
fn build_complete(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT value FROM asset_names_meta WHERE key = 'build_complete'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .map(|v| v.unwrap_or(0))
}

fn set_build_complete(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO asset_names_meta (key, value) VALUES ('build_complete', 1)\
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [],
    )?;
    Ok(())
}

/// The page a half-finished build resumes at (absent → 1). Saved AFTER each
/// stored page, so a refresh that dies mid-build never refetches a stored
/// page (C2).
fn next_page(conn: &Connection) -> rusqlite::Result<u32> {
    conn.query_row(
        "SELECT value FROM asset_names_meta WHERE key = 'next_page'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .map(|v| v.unwrap_or(1).max(1) as u32)
}

fn store_next_page(conn: &Connection, page_no: u32) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO asset_names_meta (key, value) VALUES ('next_page', ?1)\
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![page_no as i64],
    )?;
    Ok(())
}

fn name_stored(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM asset_names WHERE name = ?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Store one exact-match name (the explorer said the name is taken).
fn store_name(conn: &Connection, row: &Row) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO asset_names (name, asset_id, first_seen)\
         VALUES (?1, ?2, ?3)",
        params![row.name, row.asset_id, row.first_seen],
    )?;
    Ok(())
}

/// Store a page's rows (existing names are kept, never clobbered). Returns
/// how many rows were NEW. (One statement per row: each INSERT OR IGNORE is
/// atomic on its own; a 100-row page needs no wrapping transaction.)
fn store_rows(conn: &Connection, rows: &[Row]) -> rusqlite::Result<u32> {
    let mut stored = 0u32;
    for r in rows {
        stored += conn.execute(
            "INSERT OR IGNORE INTO asset_names (name, asset_id, first_seen)\
             VALUES (?1, ?2, ?3)",
            params![r.name, r.asset_id, r.first_seen],
        )? as u32;
    }
    Ok(stored)
}

/// Whether any of the page's rows is already stored (the incremental
/// frontier: the pages are newest-first, so a known name means everything
/// older is already in the list). Call BEFORE [`store_rows`].
fn page_had_known(conn: &Connection, rows: &[Row]) -> rusqlite::Result<bool> {
    for r in rows {
        if name_stored(conn, &r.name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Trim the list to [`NAME_CAP`] rows (the oldest `first_seen` first, the
/// name as the tiebreak).
fn trim_to_cap(conn: &Connection) -> rusqlite::Result<()> {
    let overflow = count_names(conn)?.saturating_sub(NAME_CAP);
    if overflow > 0 {
        conn.execute(
            "DELETE FROM asset_names WHERE rowid IN (\
               SELECT rowid FROM asset_names ORDER BY first_seen ASC, name ASC LIMIT ?1)",
            params![overflow],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// the fetches (over the wallet's one ServiceClient)
// ---------------------------------------------------------------------------

/// Fetch + parse one list page over the wallet's service client.
async fn fetch_page(
    client: &ServiceClient,
    base: &str,
    page_no: u32,
) -> Result<Page, ServiceError> {
    let url = format!(
        "{}/api/assets?limit={PAGE_LIMIT}&page={page_no}&sortBy=first_seen&sortOrder=desc",
        base.trim_end_matches('/')
    );
    let body = client.fetch_text_no_redirect(&url).await?;
    parse_page(&body).ok_or_else(|| ServiceError::BadJson("hostile /api/assets list reply".into()))
}

/// Fetch + parse one `?search=` reply over the wallet's service client.
async fn fetch_search(
    client: &ServiceClient,
    base: &str,
    name: &str,
) -> Result<SearchReply, ServiceError> {
    let url = format!(
        "{}/api/assets?search={}&limit={PAGE_LIMIT}",
        base.trim_end_matches('/'),
        encode_query(name)
    );
    let body = client.fetch_text_no_redirect(&url).await?;
    parse_search(&body, name)
        .ok_or_else(|| ServiceError::BadJson("hostile /api/assets search reply".into()))
}

/// The base this build talks to: [`EXPLORER_BASE`] in production; a local
/// mock in the Core-level tests (they set it while holding
/// [`crate::core::test_guard`] — see [`test_seam`]).
fn explorer_base() -> String {
    #[cfg(test)]
    if let Some(base) = test_seam::base() {
        return base;
    }
    EXPLORER_BASE.to_string()
}

#[cfg(test)]
pub(crate) mod test_seam {
    //! Test seam: redirect the explorer base to a local mock. Only the
    //! Core-level tests in this module set it, and only while holding
    //! [`crate::core::test_guard`] (every Core test in the crate takes it),
    //! so it is never read racing another writer. Production never calls the
    //! setter, so the reader always sees `None` there.
    use std::sync::Mutex;

    static BASE: Mutex<Option<String>> = Mutex::new(None);

    pub(crate) fn set(base: Option<String>) {
        *BASE.lock().unwrap_or_else(|p| p.into_inner()) = base;
    }

    pub(crate) fn base() -> Option<String> {
        BASE.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

// ---------------------------------------------------------------------------
// the Core surface (the GUI calls these)
// ---------------------------------------------------------------------------

/// One refresh at a time (L2, single-flight guard): a concurrent
/// `asset_names_refresh` waits here, then re-reads the (now fresh) refresh
/// time and throttles.
static REFRESH_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

impl Core {
    /// Whether the asset name check is on (`settings/services/asset_name_check`,
    /// default ON). A missing key reads ON; a corrupt value fails closed
    /// (OFF — no traffic); no wallet reads OFF.
    pub async fn asset_name_check_enabled(&self) -> bool {
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            let enabled = match db
                .settings_get(SERVICE_ASSET_NAME_CHECK_KEY)
                .map_err(crate::core::map_store)?
            {
                None => true,
                Some(v) => v == "1",
            };
            Ok(enabled)
        })
        .unwrap_or(false)
    }

    /// Turn the asset name check on or off (its own settings key — NOT a
    /// `ServicesSettings` field).
    pub async fn set_asset_name_check(&self, on: bool) -> Result<(), CoreError> {
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            db.settings_set(SERVICE_ASSET_NAME_CHECK_KEY, if on { "1" } else { "0" })
                .map_err(crate::core::map_store)?;
            Ok(())
        })
    }

    /// Refresh the local asset-name list — the GUI calls it when the Create
    /// screen opens. Off → nothing. While the first build is not complete:
    /// RESUME it at the saved page (a first run starts at 1) and page
    /// newest-first until the last page arrives or every name on a page is
    /// already known (at most 200 pages per call — an unfinished build
    /// continues on the next call; a name stored by
    /// [`Core::asset_name_status`] never counts as a finished build). Once
    /// complete: incremental — fetch the newest pages
    /// until a page holds a name already stored (usually one request). The
    /// throttle is on the recorded refresh time ALONE — `0 <= now - last <=
    /// 10 min` (a future timestamp does not throttle) — so an empty list is
    /// throttled too. One refresh at a time (single-flight guard). Never
    /// panics on a hostile reply — the error comes back as
    /// [`CoreError::Service`] (the refresh time is left untouched, so the
    /// next call resumes from the saved page).
    pub async fn asset_names_refresh(&self) -> Result<RefreshOutcome, CoreError> {
        // L2: one refresh at a time — a concurrent caller waits here, then
        // re-reads the (now fresh) refresh time below and throttles.
        let _flight = REFRESH_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        // (1) The toggle, then the decision inputs — one sync DB step.
        let Some((socks5, last, complete, resume_at)) = crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            let enabled = match db
                .settings_get(SERVICE_ASSET_NAME_CHECK_KEY)
                .map_err(crate::core::map_store)?
            {
                None => true,
                Some(v) => v == "1",
            };
            if !enabled {
                return Ok(None);
            };
            ensure_tables(db.conn()).map_err(|e| CoreError::Io(e.to_string()))?;
            let last = last_refresh(db.conn()).map_err(|e| CoreError::Io(e.to_string()))?;
            let complete = build_complete(db.conn()).map_err(|e| CoreError::Io(e.to_string()))?;
            let resume_at = next_page(db.conn()).map_err(|e| CoreError::Io(e.to_string()))?;
            Ok(Some((rt.cfg.socks5.clone(), last, complete, resume_at)))
        })?
        else {
            return Ok(RefreshOutcome::Disabled);
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // L1 + L2: the throttle binds on the recorded time ALONE (an empty
        // or all-junk list is throttled too) and only on
        // `0 <= now - last <= TTL` — a future last_refresh (clock skew)
        // does not throttle forever, and no recorded refresh never does.
        if last.is_some_and(|t| t <= now && now - t <= REFRESH_TTL_SECS) {
            return Ok(RefreshOutcome::Throttled);
        }

        // (2) The wallet's one outbound client (built only when ON and due —
        // it carries the SOCKS5 proxy, the 10 s timeout and the one retry;
        // a corrupt proxy URL is a typed error, not a panic).
        let client = ServiceClient::new(socks5, ServicesSettings::default())
            .map_err(|e| CoreError::Service(e.to_string()))?;
        let base = explorer_base();

        // (3) The page walk: one request in flight at a time, newest first.
        // A build (the first full build, or a resume of a half-finished
        // one) starts at the SAVED page and stops when every name on a page
        // is known or the last page arrives; the incremental walk starts at
        // 1 and stops at the frontier (a page holding a known name).
        let incremental = complete == 1;
        let mut page_no = if incremental { 1 } else { resume_at };
        let mut stored_total = 0u32;
        let mut pages_fetched = 0u32;
        let mut build_done = false;
        loop {
            let page = fetch_page(&client, &base, page_no)
                .await
                .map_err(|e| CoreError::Service(e.to_string()))?;
            pages_fetched += 1;
            let (frontier, stored) = crate::core::with_runtime(|rt| {
                let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
                let frontier = incremental
                    && page_had_known(db.conn(), &page.rows)
                        .map_err(|e| CoreError::Io(e.to_string()))?;
                let stored =
                    store_rows(db.conn(), &page.rows).map_err(|e| CoreError::Io(e.to_string()))?;
                // C2: save the resume point AFTER this stored page — the
                // next call picks up here, never refetching a stored page.
                store_next_page(db.conn(), page_no + 1)
                    .map_err(|e| CoreError::Io(e.to_string()))?;
                Ok((frontier, stored))
            })?;
            stored_total += stored;
            let stop = if incremental {
                frontier || !page.has_next
            } else {
                // L4: in a build, a page whose names are ALL known (a
                // repeated page) stops this call before a hostile
                // hasNextPage loop can run. A page with no root names at all
                // (100 sub-assets in a row) does not: older roots follow it.
                (stored == 0 && !page.rows.is_empty()) || !page.has_next
            };
            if stop {
                // Complete only at the real end: pages shift when assets are
                // created between two calls, so an all-known page mid-list
                // must resume at the next one, not end the build.
                build_done = !incremental && !page.has_next;
                break;
            }
            // L4: defensive cap on THIS call — a build longer than 200 pages
            // stays incomplete and resumes on the next refresh.
            if pages_fetched >= MAX_PAGES {
                break;
            }
            page_no += 1;
        }

        // (4) Finalize: the cap, then the refresh time (only on success); a
        // build that reached the last page is now COMPLETE — the next
        // refresh is incremental.
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            trim_to_cap(db.conn()).map_err(|e| CoreError::Io(e.to_string()))?;
            if build_done {
                set_build_complete(db.conn()).map_err(|e| CoreError::Io(e.to_string()))?;
            }
            store_last_refresh(db.conn(), now).map_err(|e| CoreError::Io(e.to_string()))?;
            Ok(())
        })?;

        tracing::debug!(
            pages = pages_fetched,
            stored = stored_total,
            incremental,
            "asset name list refresh"
        );
        Ok(RefreshOutcome::Refreshed {
            pages: pages_fetched,
            stored: stored_total,
        })
    }

    /// Check one name (ASSET-CREATE-SPEC §0 Q4). A name that fails
    /// [`rl_primitives::asset_tx::is_valid_root_name`] is `Unknown` at once
    /// with NO request (L3: Core would reject it, so it can never be taken).
    /// The local list first: a hit is [`NameStatus::Taken`] with NO request.
    /// With `ask_explorer` (the GUI passes it when the user presses Review)
    /// and the check on: ONE `?search=` query — an exact match is `Taken`
    /// (and stored), a COMPLETE reply with no match is `Free`; a CUT-OFF
    /// reply (100 rows or hasNextPage) is `Unknown` (C1: the match may sit
    /// on a later page); the check off, the explorer down/slow, a hostile
    /// reply, or any other error is `Unknown`. Never more than one request
    /// in flight per check. A hint only — never a money gate.
    pub async fn asset_name_status(&self, name: &str, ask_explorer: bool) -> NameStatus {
        // (0) L3: a name Core would reject can never be taken — Unknown at
        // once, with no request and no DB work.
        if !is_valid_root_name(name) {
            return NameStatus::Unknown;
        }
        // (1) The local list first (no request).
        let local_hit = match crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            ensure_tables(db.conn()).map_err(|e| CoreError::Io(e.to_string()))?;
            name_stored(db.conn(), name).map_err(|e| CoreError::Io(e.to_string()))
        }) {
            Ok(h) => h,
            Err(_) => return NameStatus::Unknown,
        };
        if local_hit {
            return NameStatus::Taken;
        }
        if !ask_explorer {
            return NameStatus::Unknown;
        }
        // (2) The toggle + the client inputs — one sync DB step.
        let (socks5, enabled) = match crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
            let enabled = match db
                .settings_get(SERVICE_ASSET_NAME_CHECK_KEY)
                .map_err(crate::core::map_store)?
            {
                None => true,
                Some(v) => v == "1",
            };
            Ok((rt.cfg.socks5.clone(), enabled))
        }) {
            Ok(x) => x,
            Err(_) => return NameStatus::Unknown,
        };
        if !enabled {
            return NameStatus::Unknown;
        }
        // (3) ONE request (the client carries the 10 s timeout and the one
        // retry).
        let Ok(client) = ServiceClient::new(socks5, ServicesSettings::default()) else {
            return NameStatus::Unknown;
        };
        let reply = match fetch_search(&client, &explorer_base(), name).await {
            Ok(r) => r,
            Err(_) => return NameStatus::Unknown,
        };
        match reply {
            SearchReply::NoMatch => NameStatus::Free,
            SearchReply::ExactMatch {
                asset_id,
                first_seen,
            } => {
                // Store it (best effort: the status still says Taken).
                let _ = crate::core::with_runtime(|rt| {
                    let db = rt.db.as_ref().ok_or(CoreError::NoWallet)?;
                    store_name(
                        db.conn(),
                        &Row {
                            name: name.to_string(),
                            asset_id,
                            first_seen,
                        },
                    )
                    .map_err(|e| CoreError::Io(e.to_string()))?;
                    Ok(())
                });
                NameStatus::Taken
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! The tests hold the crate-wide test guard across awaits on purpose
    //! (one runtime per process, so they run one at a time).
    #![allow(clippy::await_holding_lock)]
    use super::*;
    use crate::api::{CoreConfig, CreateWallet, SecretString};
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::Arc;

    /// The card's live-verified page shape, built from valid root names.
    fn page_body(names: &[&str], first_seen: i64, has_next: bool) -> String {
        let data: Vec<serde_json::Value> = names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                serde_json::json!({
                    // A hex `_id` (L3: the parser skips non-hex / >64-char
                    // ids; the old "id{i}_f{first_seen}" ids were not hex).
                    "_id": format!("{:016x}", ((first_seen as u64) << 16) | i as u64),
                    "name": n,
                    "isRoot": true,
                    "first_seen": first_seen + i as i64,
                })
            })
            .collect();
        serde_json::json!({
            "success": true,
            "data": data,
            "pagination": { "totalPages": 9, "hasNextPage": has_next }
        })
        .to_string()
    }

    // A canned-response mock server (no network deps): one std thread
    // accepts connections, routes by FULL path+query prefix (the page and
    // search URLs differ by query), records per-path hit counts. A route
    // may declare a Content-Length larger than the body it sends (the
    // oversize early-refuse path).
    type Route = (String, u16, Vec<u8>, Option<usize>);

    struct Mock {
        base: String,
        hits: Arc<std::sync::Mutex<HashMap<String, u32>>>,
    }

    impl Mock {
        fn hits(&self, path: &str) -> u32 {
            self.hits
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(path)
                .copied()
                .unwrap_or(0)
        }

        fn total(&self) -> u32 {
            self.hits
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .values()
                .sum()
        }
    }

    fn mock_server(routes: Vec<Route>) -> Mock {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let routes = Arc::new(routes);
        let hits_arc = hits.clone();
        std::thread::spawn(move || {
            loop {
                let Ok((stream, _addr)) = listener.accept() else {
                    break;
                };
                let (routes, hits) = (Arc::clone(&routes), Arc::clone(&hits_arc));
                std::thread::spawn(move || serve_one(stream, &routes, &hits));
            }
        });
        Mock {
            base: format!("http://{addr}"),
            hits,
        }
    }

    fn serve_one(
        stream: std::net::TcpStream,
        routes: &[Route],
        hits: &Arc<std::sync::Mutex<HashMap<String, u32>>>,
    ) {
        let mut sock = stream;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match sock.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => return,
            }
        }
        let request = String::from_utf8_lossy(&buf).into_owned();
        // The full path WITH its query (page/search URLs differ by query).
        let path = request.split_whitespace().nth(1).unwrap_or("/");
        *hits
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(path.to_string())
            .or_insert(0) += 1;
        let (status, body, declared) = routes
            .iter()
            .find(|(prefix, _, _, _)| path.starts_with(prefix.as_str()))
            .map(|(_, s, b, d)| (*s, b.clone(), *d))
            .unwrap_or((404, b"not found".to_vec(), None));
        let mut out = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            declared.unwrap_or(body.len())
        )
        .into_bytes();
        out.extend_from_slice(&body);
        let _ = sock.write_all(&out);
    }

    fn fresh_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("rl-as11-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// Point the explorer base at `base` for the duration (RAII clear).
    struct BaseGuard;

    impl BaseGuard {
        fn new(base: &str) -> Self {
            test_seam::set(Some(base.to_string()));
            Self
        }
    }

    impl Drop for BaseGuard {
        fn drop(&mut self) {
            test_seam::set(None);
        }
    }

    /// Start the core against the default endpoints (never fetched by these
    /// tests — the explorer base is the mock via [`BaseGuard`]), create the
    /// wallet, return the core and its data dir.
    async fn test_core(tag: &str) -> (Core, PathBuf) {
        let dir = fresh_dir(tag);
        let core = Core::start_with_endpoints(
            CoreConfig {
                data_dir: dir.clone(),
                network: crate::Chain::Regtest,
                peer_limit: 8,
                socks5: None,
                electrum_enabled: false,
                electrum_servers: vec![],
                paranoid: false,
            },
            rl_services::Endpoints::default(),
        )
        .unwrap_or_else(|e| panic!("Core::start: {e}"));
        core.create_wallet(CreateWallet {
            name: "w".into(),
            password: SecretString::new("Kp4!zW9#mQ2x".to_string()),
            passphrase: None,
        })
        .await
        .unwrap_or_else(|e| panic!("create_wallet: {e}"));
        (core, dir)
    }

    /// Seed the local list with one row + a recorded refresh time, and mark
    /// the build COMPLETE (C2: an unfinished build would make the next
    /// refresh resume it, not go incremental). Raw SQL: compiles with or
    /// without the `build_complete` helper (red-first run).
    fn seed_list(name: &str, asset_id: &str, last_refresh_secs: i64) {
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            ensure_tables(db.conn()).unwrap();
            store_rows(
                db.conn(),
                &[Row {
                    name: name.into(),
                    asset_id: asset_id.into(),
                    first_seen: 1,
                }],
            )
            .unwrap();
            store_last_refresh(db.conn(), last_refresh_secs).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO asset_names_meta (key, value) VALUES ('build_complete', 1)\
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [],
                )
                .unwrap();
            Ok(())
        })
        .unwrap();
    }

    /// Read the list size + the three meta values (the resume state) via
    /// raw SQL (absent keys read as their "not built yet" defaults).
    fn read_meta() -> (i64, Option<i64>, u32, i64) {
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            let conn = db.conn();
            let meta = |key: &str| -> Option<i64> {
                conn.query_row(
                    "SELECT value FROM asset_names_meta WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()
                .unwrap()
            };
            Ok((
                count_names(conn).unwrap(),
                meta("last_refresh"),
                meta("next_page").unwrap_or(1) as u32,
                meta("build_complete").unwrap_or(0),
            ))
        })
        .unwrap()
    }

    // -- pure parses -------------------------------------------------------

    #[test]
    fn parse_page_canned_shape_and_junk_rows() {
        // The card's live-verified shape (bool success, string id).
        let body = r#"{"success":true,"data":[{"_id":"abc","name":"FOO","isRoot":true,"first_seen":1700000001,"Circulating_supply":10}],"pagination":{"totalPages":2,"hasNextPage":true}}"#;
        let p = parse_page(body).expect("parses");
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.rows[0].name, "FOO");
        assert_eq!(p.rows[0].asset_id, "abc");
        assert_eq!(p.rows[0].first_seen, 1700000001);
        assert!(p.has_next);

        // The string "true" (the /api/asset rung's shape) is accepted too;
        // a numeric id is stringified; an absent first_seen lands 0.
        let p = parse_page(
            r#"{"success":"true","data":[{"_id":7,"name":"BAR.1","isRoot":true}],"pagination":{"hasNextPage":false}}"#,
        )
        .expect("parses");
        assert_eq!(p.rows[0].name, "BAR.1");
        assert_eq!(p.rows[0].asset_id, "7", "a numeric id is stringified");
        assert_eq!(p.rows[0].first_seen, 0, "absent first_seen → 0");
        assert!(!p.has_next);

        // Junk rows are ignored; non-root and invalid-root names never land.
        // L3: the ids are hex (each junk row below is skipped for its
        // ORIGINAL reason), and a `_id` longer than 64 chars or not hex
        // skips the row (the last two rows — both names otherwise valid).
        let long_id = "f".repeat(65);
        let body = format!(
            r#"{{"success":true,"data":[null,42,{{"name":"NOID","isRoot":true}},{{"_id":"1a"}},{{"_id":"1b","name":"ok name","isRoot":true}},{{"_id":"1c","name":"BAD-NAME","isRoot":true}},{{"_id":"1d","name":"SUB.ROOT","isRoot":false}},{{"_id":"1e","name":"RTM","isRoot":true}},{{"_id":"1f","name":"GOOD_1","isRoot":true}},{{"_id":"{long_id}","name":"LONGID","isRoot":true}},{{"_id":"gh","name":"HEXBAD","isRoot":true}}],"pagination":{{"hasNextPage":true}}}}"#
        );
        let p = parse_page(&body).expect("parses");
        assert_eq!(
            p.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["GOOD_1"],
            "only root + valid-root rows survive"
        );

        // Hostile replies: not JSON / not a success / no data array.
        assert!(parse_page("not json").is_none());
        assert!(parse_page(r#"{"success":false,"data":[]}"#).is_none());
        assert!(parse_page(r#"{"data":[]}"#).is_none());
        assert!(parse_page(r#"{"success":true}"#).is_none());
    }

    #[test]
    fn parse_search_exact_match_only() {
        // An exact match is name == NAME && isRoot; substring-only is not.
        let body = r#"{"success":true,"data":[{"_id":"1","name":"FOO","isRoot":true,"first_seen":5},{"_id":"2","name":"FOOBAR","isRoot":true,"first_seen":6}]}"#;
        assert_eq!(
            parse_search(body, "FOOBAR"),
            Some(SearchReply::ExactMatch {
                asset_id: "2".into(),
                first_seen: 6
            })
        );
        // Substring-only is not a match: the reply holds only a longer name
        // containing the query.
        let sub =
            r#"{"success":true,"data":[{"_id":"2","name":"FOOBAR","isRoot":true,"first_seen":6}]}"#;
        assert_eq!(
            parse_search(sub, "FOO"),
            Some(SearchReply::NoMatch),
            "substring-only is not exact"
        );
        assert_eq!(
            parse_search(body, "foo"),
            Some(SearchReply::NoMatch),
            "the comparison is case-sensitive"
        );
        // An exact name marked non-root is not a match.
        let body2 = r#"{"success":true,"data":[{"_id":"3","name":"FOO","isRoot":false}]}"#;
        assert_eq!(parse_search(body2, "FOO"), Some(SearchReply::NoMatch));
        // An exact match without an id is still a match (id stored empty).
        let body3 = r#"{"success":true,"data":[{"name":"FOO","isRoot":true}]}"#;
        assert_eq!(
            parse_search(body3, "FOO"),
            Some(SearchReply::ExactMatch {
                asset_id: String::new(),
                first_seen: 0
            })
        );
        // Hostile replies.
        assert!(parse_search("junk", "FOO").is_none());
        assert!(parse_search(r#"{"success":false}"#, "FOO").is_none());
        assert!(parse_search(r#"{"success":true}"#, "FOO").is_none());
    }

    #[test]
    fn encode_query_leaves_root_chars_and_escapes_the_rest() {
        assert_eq!(encode_query("FOO.1_X~"), "FOO.1_X~");
        assert_eq!(encode_query("a b&c#d"), "a%20b%26c%23d");
        assert_eq!(encode_query(""), "");
    }

    // -- the local list (in-memory DB) --------------------------------------

    #[test]
    fn refresh_time_roundtrips_and_frontier_detects_known_names() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        assert_eq!(last_refresh(&conn).unwrap(), None);
        store_last_refresh(&conn, 123).unwrap();
        assert_eq!(last_refresh(&conn).unwrap(), Some(123));
        store_last_refresh(&conn, 456).unwrap();
        assert_eq!(
            last_refresh(&conn).unwrap(),
            Some(456),
            "the one row updates"
        );

        let rows = vec![
            Row {
                name: "AAA".into(),
                asset_id: "1".into(),
                first_seen: 1,
            },
            Row {
                name: "BBB".into(),
                asset_id: "2".into(),
                first_seen: 2,
            },
        ];
        assert!(!page_had_known(&conn, &rows).unwrap());
        assert_eq!(store_rows(&conn, &rows).unwrap(), 2);
        assert_eq!(
            store_rows(&conn, &rows).unwrap(),
            0,
            "existing rows are kept, not clobbered"
        );
        assert!(page_had_known(&conn, &rows).unwrap());

        let row = Row {
            name: "CCC".into(),
            asset_id: "9".into(),
            first_seen: 9,
        };
        store_name(&conn, &row).unwrap();
        assert!(name_stored(&conn, "CCC").unwrap());
        assert!(!name_stored(&conn, "DDD").unwrap());
    }

    #[test]
    fn trim_caps_the_list_at_two_hundred_thousand() {
        let mut conn = Connection::open_in_memory().unwrap();
        ensure_tables(&conn).unwrap();
        let tx = conn.transaction().unwrap();
        for i in 0..(NAME_CAP + 7) {
            tx.execute(
                "INSERT INTO asset_names (name, asset_id, first_seen) VALUES (?1, ?2, ?3)",
                params![format!("N{i:07}"), format!("id{i}"), i],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        assert_eq!(count_names(&conn).unwrap(), NAME_CAP + 7);
        trim_to_cap(&conn).unwrap();
        assert_eq!(count_names(&conn).unwrap(), NAME_CAP);
        assert!(
            !name_stored(&conn, "N0000000").unwrap(),
            "the oldest rows went"
        );
        assert!(
            name_stored(&conn, &format!("N{:07}", NAME_CAP - 1)).unwrap(),
            "the newest rows stay"
        );
        // Under the cap: untouched.
        conn.execute("DELETE FROM asset_names WHERE first_seen < 10", [])
            .unwrap();
        let before = count_names(&conn).unwrap();
        trim_to_cap(&conn).unwrap();
        assert_eq!(
            count_names(&conn).unwrap(),
            before,
            "below the cap, nothing is trimmed"
        );
    }

    // -- the Core surface (local mock; the explorer is never live) ----------

    #[tokio::test]
    async fn refresh_full_build_pages_until_the_end() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let p2 = "/api/assets?limit=100&page=2&sortBy=first_seen&sortOrder=desc";
        let p3 = "/api/assets?limit=100&page=3&sortBy=first_seen&sortOrder=desc";
        let mock = mock_server(vec![
            (
                p1.into(),
                200,
                page_body(&["AAA", "BBB"], 100, true).into_bytes(),
                None,
            ),
            (
                p2.into(),
                200,
                page_body(&["CCC", "DDD"], 90, true).into_bytes(),
                None,
            ),
            (
                p3.into(),
                200,
                page_body(&["EEE"], 80, false).into_bytes(),
                None,
            ),
        ]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("fullbuild").await;

        let out = core.asset_names_refresh().await.expect("refresh");
        assert_eq!(
            out,
            RefreshOutcome::Refreshed {
                pages: 3,
                stored: 5
            }
        );
        assert_eq!(mock.hits(p1), 1);
        assert_eq!(mock.hits(p2), 1);
        assert_eq!(mock.hits(p3), 1);
        assert_eq!(mock.total(), 3, "page 4 is never fetched");

        let (n, last) = crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            Ok((
                count_names(db.conn()).unwrap(),
                last_refresh(db.conn()).unwrap(),
            ))
        })
        .unwrap();
        assert_eq!(n, 5, "the names landed in the local list");
        assert!(last.unwrap() > 0, "the refresh time is recorded");
        let (_, _, _, comp) = read_meta();
        assert_eq!(comp, 1, "the build is complete after the last page");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn refresh_incremental_stops_at_the_first_known_name() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let p2 = "/api/assets?limit=100&page=2&sortBy=first_seen&sortOrder=desc";
        let mock = mock_server(vec![
            (
                p1.into(),
                200,
                page_body(&["NEW1", "BBB", "OLD1"], 10, true).into_bytes(),
                None,
            ),
            (
                p2.into(),
                200,
                page_body(&["NEVER"], 5, false).into_bytes(),
                None,
            ),
        ]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("incremental").await;
        // BBB is already stored (mid page 1); the last refresh is an hour
        // old, so a refresh is due.
        seed_list("BBB", "seed", now() - 3600);

        let out = core.asset_names_refresh().await.expect("refresh");
        assert_eq!(
            out,
            RefreshOutcome::Refreshed {
                pages: 1,
                stored: 2
            },
            "one page: the new names only"
        );
        assert_eq!(mock.hits(p1), 1);
        assert_eq!(mock.hits(p2), 0, "the frontier was reached on page 1");
        let n: i64 = crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            Ok(count_names(db.conn()).unwrap())
        })
        .unwrap();
        assert_eq!(n, 3, "BBB kept, NEW1 + OLD1 added");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn refresh_throttles_within_ten_minutes() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let mock = mock_server(vec![(
            p1.into(),
            200,
            page_body(&["NEW1", "BBB"], 10, true).into_bytes(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("throttle").await;
        // Freshly refreshed (seconds ago) → throttled, no request.
        seed_list("BBB", "seed", now());
        assert_eq!(
            core.asset_names_refresh().await.unwrap(),
            RefreshOutcome::Throttled
        );
        assert_eq!(mock.total(), 0, "nothing within the 10-minute window");
        // A >10-minute-old refresh goes (and stops at the frontier).
        seed_list("BBB", "seed", now() - (REFRESH_TTL_SECS + 1));
        assert_eq!(
            core.asset_names_refresh().await.unwrap(),
            RefreshOutcome::Refreshed {
                pages: 1,
                stored: 1
            }
        );
        assert_eq!(mock.total(), 1);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn off_makes_no_requests_and_default_is_on() {
        let _g = crate::core::test_guard();
        let mock = mock_server(Vec::new());
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("off").await;

        assert!(
            core.asset_name_check_enabled().await,
            "default ON with no key"
        );
        core.set_asset_name_check(false).await.unwrap();
        assert!(!core.asset_name_check_enabled().await);
        assert_eq!(
            core.asset_names_refresh().await.unwrap(),
            RefreshOutcome::Disabled
        );
        assert_eq!(
            core.asset_name_status("FOO", true).await,
            NameStatus::Unknown
        );
        assert_eq!(mock.total(), 0, "no request while off");

        core.set_asset_name_check(true).await.unwrap();
        assert!(core.asset_name_check_enabled().await);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn corrupt_setting_fails_closed() {
        let _g = crate::core::test_guard();
        let mock = mock_server(Vec::new());
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("corrupt").await;
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            db.settings_set(SERVICE_ASSET_NAME_CHECK_KEY, "banana")
                .unwrap();
            Ok(())
        })
        .unwrap();
        assert!(
            !core.asset_name_check_enabled().await,
            "corrupt → off (fail closed)"
        );
        assert_eq!(
            core.asset_names_refresh().await.unwrap(),
            RefreshOutcome::Disabled
        );
        assert_eq!(
            core.asset_name_status("FOO", true).await,
            NameStatus::Unknown
        );
        assert_eq!(mock.total(), 0);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn local_hit_is_taken_without_a_request() {
        let _g = crate::core::test_guard();
        let mock = mock_server(vec![(
            "/api/assets?search=FOO&limit=100".into(),
            200,
            page_body(&["FOO"], 1, false).into_bytes(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("localhit").await;
        seed_list("FOO", "42", now());

        assert_eq!(core.asset_name_status("FOO", true).await, NameStatus::Taken);
        assert_eq!(
            core.asset_name_status("FOO", false).await,
            NameStatus::Taken
        );
        assert_eq!(mock.total(), 0, "a local hit needs no request");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn explorer_no_match_is_free() {
        let _g = crate::core::test_guard();
        let mock = mock_server(vec![(
            "/api/assets?search=FOO&limit=100".into(),
            200,
            r#"{"success":true,"data":[{"_id":"9","name":"FOOBAR","isRoot":true}]}"#
                .as_bytes()
                .to_vec(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("free").await;

        assert_eq!(core.asset_name_status("FOO", true).await, NameStatus::Free);
        assert_eq!(
            mock.hits("/api/assets?search=FOO&limit=100"),
            1,
            "exactly one request"
        );
        core.shutdown().await;
    }

    #[tokio::test]
    async fn explorer_exact_match_is_taken_and_stored() {
        let _g = crate::core::test_guard();
        let mock = mock_server(vec![(
            "/api/assets?search=FOO&limit=100".into(),
            200,
            r#"{"success":true,"data":[{"_id":"77","name":"FOO","isRoot":true,"first_seen":42}]}"#
                .as_bytes()
                .to_vec(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("taken").await;

        assert_eq!(core.asset_name_status("FOO", true).await, NameStatus::Taken);
        // Now it is local: a second check (without asking) is Taken with no
        // second request.
        assert_eq!(
            core.asset_name_status("FOO", false).await,
            NameStatus::Taken
        );
        assert_eq!(mock.total(), 1, "the stored name needs no second request");
        let (stored, id) = crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            let id: String = db
                .conn()
                .query_row(
                    "SELECT asset_id FROM asset_names WHERE name = 'FOO'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            Ok((name_stored(db.conn(), "FOO").unwrap(), id))
        })
        .unwrap();
        assert!(stored);
        assert_eq!(id, "77", "the exact match's id is stored");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn explorer_error_is_unknown() {
        let _g = crate::core::test_guard();
        let mock = mock_server(vec![(
            "/api/assets?search=FOO&limit=100".into(),
            500,
            b"boom".to_vec(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("err500").await;

        assert_eq!(
            core.asset_name_status("FOO", true).await,
            NameStatus::Unknown
        );
        assert_eq!(
            mock.hits("/api/assets?search=FOO&limit=100"),
            2,
            "the client's one retry"
        );

        // A dead port (connection refused) is Unknown too.
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        drop(_guard);
        let _guard2 = BaseGuard::new(&format!("http://{dead}"));
        assert_eq!(
            core.asset_name_status("FOO", true).await,
            NameStatus::Unknown
        );
        core.shutdown().await;
    }

    #[tokio::test]
    async fn refresh_fails_on_a_hostile_page_and_keeps_the_last_refresh() {
        let _g = crate::core::test_guard();
        let mock = mock_server(vec![(
            "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc".into(),
            200,
            b"not json".to_vec(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("hostile").await;
        // An empty list is a build: page 1 is hostile → a typed error, the
        // refresh time stays untouched (the next call retries).
        let err = core.asset_names_refresh().await.expect_err("hostile page");
        assert!(matches!(err, CoreError::Service(_)), "{err:?}");
        let (n, last) = crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            Ok((
                count_names(db.conn()).unwrap(),
                last_refresh(db.conn()).unwrap(),
            ))
        })
        .unwrap();
        assert_eq!(n, 0);
        assert_eq!(last, None, "no failed refresh is recorded");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn oversize_reply_is_refused() {
        // The 256 KiB cap (rl-services P4F-9): a declared Content-Length
        // above it is refused before a single body byte.
        let mock = mock_server(vec![(
            "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc".into(),
            200,
            b"{}".to_vec(),
            Some(300 * 1024),
        )]);
        let client = ServiceClient::new(None, ServicesSettings::default()).unwrap();
        let err = fetch_page(&client, &mock.base, 1)
            .await
            .expect_err("declared 300 KiB > the 256 KiB cap");
        assert!(matches!(err, ServiceError::BodyTooLarge { .. }), "{err:?}");
    }

    // -- P6-AS11-f1 (review C1, C2, L1-L4) -----------------------------------

    #[test]
    fn parse_search_cut_off_is_never_no_match() {
        fn mk(n: usize, has_next: bool, extra: Option<serde_json::Value>) -> String {
            let mut data: Vec<serde_json::Value> = (0..n)
                .map(|i| {
                    serde_json::json!({
                        "_id": format!("{:04x}", i),
                        "name": format!("FOO{i}"),
                        "isRoot": true,
                    })
                })
                .collect();
            if let Some(x) = extra {
                data.push(x);
            }
            serde_json::json!({
                "success": true,
                "data": data,
                "pagination": { "totalPages": 9, "hasNextPage": has_next }
            })
            .to_string()
        }
        // C1: 100 non-matching rows + hasNextPage (the card's scenario) —
        // the reply is cut off; it cannot say "no match" (None → Unknown).
        assert_eq!(parse_search(&mk(100, true, None), "FOO"), None);
        // A full page of 100 even with hasNextPage false: the exact row may
        // sit on a page the server did not announce → cut off too.
        assert_eq!(parse_search(&mk(100, false, None), "FOO"), None);
        // 99 rows, no next page — a complete reply → NoMatch (Free).
        assert_eq!(
            parse_search(&mk(99, false, None), "FOO"),
            Some(SearchReply::NoMatch)
        );
        // An exact match on a cut-off page still wins.
        let exact = serde_json::json!({"_id":"77","name":"FOO","isRoot":true,"first_seen":3});
        assert_eq!(
            parse_search(&mk(100, true, Some(exact)), "FOO"),
            Some(SearchReply::ExactMatch {
                asset_id: "77".into(),
                first_seen: 3
            })
        );
        // L3: an exact match whose _id is not hex is STILL a match (the name
        // signal must not be lost) — the junk id is dropped (stored empty).
        let bad_id = serde_json::json!({"_id":"xy!","name":"FOO","isRoot":true});
        assert_eq!(
            parse_search(&mk(10, false, Some(bad_id)), "FOO"),
            Some(SearchReply::ExactMatch {
                asset_id: String::new(),
                first_seen: 0
            })
        );
    }

    #[tokio::test]
    async fn cut_off_search_is_unknown_never_free() {
        let _g = crate::core::test_guard();
        // 100 non-matching rows + hasNextPage: a cut-off reply.
        let names: Vec<String> = (0..100).map(|i| format!("FOO{i}")).collect();
        let body: serde_json::Value = serde_json::json!({
            "success": true,
            "data": names
                .iter()
                .enumerate()
                .map(|(i, n)| serde_json::json!({
                    "_id": format!("{:04x}", i),
                    "name": n,
                    "isRoot": true,
                    "first_seen": 1,
                }))
                .collect::<Vec<_>>(),
            "pagination": { "totalPages": 9, "hasNextPage": true }
        });
        let route = "/api/assets?search=FOO&limit=100";
        let mock = mock_server(vec![(
            route.into(),
            200,
            body.to_string().into_bytes(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("cutoff").await;

        assert_eq!(
            core.asset_name_status("FOO", true).await,
            NameStatus::Unknown,
            "a cut-off search must not say the name is free"
        );
        assert_eq!(mock.hits(route), 1, "one request");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn half_built_build_resumes_at_the_saved_page() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let p2 = "/api/assets?limit=100&page=2&sortBy=first_seen&sortOrder=desc";
        let p3 = "/api/assets?limit=100&page=3&sortBy=first_seen&sortOrder=desc";
        let mock = mock_server(vec![
            (
                p1.into(),
                200,
                page_body(&["AAA", "BBB"], 100, true).into_bytes(),
                None,
            ),
            (p2.into(), 500, b"boom".to_vec(), None),
        ]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("resume").await;

        // C2: the first run stores page 1, then page 2 is 500 → a typed
        // error; the refresh time stays untouched and the build is HALF
        // BUILT (next_page=2, build_complete=0).
        let err = core.asset_names_refresh().await.expect_err("500 on page 2");
        assert!(matches!(err, CoreError::Service(_)), "{err:?}");
        let (n, last, nxt, comp) = read_meta();
        assert_eq!(n, 2, "page 1's rows are stored");
        assert_eq!(last, None, "a failed refresh is not recorded");
        assert_eq!(nxt, 2, "the resume point is saved after each stored page");
        assert_eq!(comp, 0, "a half-built build is never treated as done");

        // Page 2 recovers: the NEXT call resumes at page 2 (not page 1) and
        // finishes the build.
        drop(_guard);
        let mock2 = mock_server(vec![
            (
                p1.into(),
                200,
                page_body(&["AAA", "BBB"], 100, true).into_bytes(),
                None,
            ),
            (
                p2.into(),
                200,
                page_body(&["CCC"], 90, true).into_bytes(),
                None,
            ),
            (
                p3.into(),
                200,
                page_body(&["DDD"], 80, false).into_bytes(),
                None,
            ),
        ]);
        let _guard2 = BaseGuard::new(&mock2.base);
        let out = core.asset_names_refresh().await.expect("the resumed build");
        assert_eq!(
            out,
            RefreshOutcome::Refreshed {
                pages: 2,
                stored: 2
            },
            "resumes at page 2 and stops at the last page"
        );
        assert_eq!(
            mock2.hits(p1),
            0,
            "page 1 was already stored — never refetched"
        );
        assert_eq!(mock2.hits(p2), 1);
        assert_eq!(mock2.hits(p3), 1);
        let (n, last, _, comp) = read_meta();
        assert_eq!(n, 4, "all four names landed");
        assert!(last.unwrap() > 0, "the completed build records its refresh");
        assert_eq!(
            comp, 1,
            "the build is complete now — the next refresh is incremental"
        );
        core.shutdown().await;
    }

    #[tokio::test]
    async fn stored_exact_match_does_not_make_the_next_refresh_incremental() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let p2 = "/api/assets?limit=100&page=2&sortBy=first_seen&sortOrder=desc";
        let search = "/api/assets?search=FOO&limit=100";
        let mock = mock_server(vec![
            (
                search.into(),
                200,
                r#"{"success":true,"data":[{"_id":"77","name":"FOO","isRoot":true,"first_seen":42}]}"#
                    .as_bytes()
                    .to_vec(),
                None,
            ),
            (p1.into(), 200, page_body(&["FOO", "NEW1"], 10, true).into_bytes(), None),
            (p2.into(), 200, page_body(&["NEW2"], 5, false).into_bytes(), None),
        ]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("exactfirst").await;

        // C2: an exact match stored into an EMPTY list (no build ever ran).
        assert_eq!(core.asset_name_status("FOO", true).await, NameStatus::Taken);
        // The next refresh must still be a FULL build: it walks PAST the
        // known FOO (the incremental frontier would stop at it) and only
        // finishes when the last page arrives.
        let out = core.asset_names_refresh().await.expect("a full build");
        assert_eq!(
            out,
            RefreshOutcome::Refreshed {
                pages: 2,
                stored: 2
            },
            "the build continues past the stored exact match"
        );
        assert_eq!(mock.hits(p1), 1);
        assert_eq!(
            mock.hits(p2),
            1,
            "page 2 was fetched — no premature frontier"
        );
        let (n, _, _, comp) = read_meta();
        assert_eq!(n, 3, "FOO kept, NEW1 + NEW2 added");
        assert_eq!(comp, 1);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn empty_list_is_throttled_on_the_last_refresh_alone() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let mock = mock_server(vec![(
            p1.into(),
            200,
            page_body(&["NEW1"], 10, false).into_bytes(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("emptythrottle").await;

        // L2: the throttle is on last_refresh ALONE — an empty (or all-junk)
        // list is throttled too. A recorded refresh seconds ago → nothing.
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            ensure_tables(db.conn()).unwrap();
            store_last_refresh(db.conn(), now()).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            core.asset_names_refresh().await.unwrap(),
            RefreshOutcome::Throttled
        );
        assert_eq!(mock.total(), 0, "nothing within the 10-minute window");

        // An old refresh goes — even with an empty list.
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            store_last_refresh(db.conn(), now() - (REFRESH_TTL_SECS + 1)).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            core.asset_names_refresh().await.unwrap(),
            RefreshOutcome::Refreshed {
                pages: 1,
                stored: 1
            }
        );
        assert_eq!(mock.total(), 1);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn a_future_last_refresh_does_not_throttle() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let mock = mock_server(vec![(
            p1.into(),
            200,
            page_body(&["NEW1"], 10, false).into_bytes(),
            None,
        )]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("future").await;

        // L1: the throttle binds only on 0 <= now - last <= TTL. A future
        // last_refresh (clock skew) is outside the window — it must NOT
        // throttle forever (now - last is negative, not saturated to 0).
        // A row is seeded so the old (rows-gated) throttle would have bound.
        seed_list("OLDX", "seed", now() + 600);
        assert_eq!(
            core.asset_names_refresh().await.unwrap(),
            RefreshOutcome::Refreshed {
                pages: 1,
                stored: 1
            },
            "a future timestamp does not throttle"
        );
        assert_eq!(mock.total(), 1);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn invalid_name_is_unknown_with_zero_requests() {
        let _g = crate::core::test_guard();
        let mock = mock_server(Vec::new()); // any request would 404 but still count
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("invalidname").await;

        // L3: a name Core would reject can never be taken — Unknown at once,
        // with NO request (lowercase, a space, a reserved name, empty).
        for bad in ["foo", "bad name", "RTM", ""] {
            assert_eq!(
                core.asset_name_status(bad, true).await,
                NameStatus::Unknown,
                "{bad}"
            );
        }
        assert_eq!(mock.total(), 0, "no request for a name Core would reject");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn a_repeated_full_page_stops_the_build() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let p2 = "/api/assets?limit=100&page=2&sortBy=first_seen&sortOrder=desc";
        let p3 = "/api/assets?limit=100&page=3&sortBy=first_seen&sortOrder=desc";
        // L4: a hostile server repeats the same full page forever
        // (hasNextPage: true + duplicate content): the build must stop when
        // a page stores 0 new names — long before MAX_PAGES.
        let names: Vec<String> = (0..PAGE_LIMIT as usize)
            .map(|i| format!("REP{i:03}"))
            .collect();
        let body = page_body(
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
            10,
            true,
        );
        let bytes = body.into_bytes();
        let mock = mock_server(vec![
            (p1.into(), 200, bytes.clone(), None),
            (p2.into(), 200, bytes.clone(), None),
            (p3.into(), 200, bytes, None),
        ]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("repeat").await;

        let out = core.asset_names_refresh().await.expect("the build");
        assert_eq!(
            out,
            RefreshOutcome::Refreshed {
                pages: 2,
                stored: 100
            },
            "every name on page 2 is known → this call stops there"
        );
        assert_eq!(mock.hits(p3), 0, "page 3 is not fetched by this call");
        let (_, _, nxt, comp) = read_meta();
        assert_eq!(comp, 0, "hasNextPage was true — the build is not complete");
        assert_eq!(nxt, 3, "the next call goes on from page 3");

        // The next due call fetches page 3 only (one request per call).
        crate::core::with_runtime(|rt| {
            let db = rt.db.as_ref().unwrap();
            store_last_refresh(db.conn(), now() - (REFRESH_TTL_SECS + 1)).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            core.asset_names_refresh().await.expect("the next call"),
            RefreshOutcome::Refreshed {
                pages: 1,
                stored: 0
            }
        );
        assert_eq!((mock.hits(p1), mock.hits(p2), mock.hits(p3)), (1, 1, 1));
        core.shutdown().await;
    }

    #[tokio::test]
    async fn a_page_of_only_sub_assets_does_not_end_the_build() {
        let _g = crate::core::test_guard();
        let p1 = "/api/assets?limit=100&page=1&sortBy=first_seen&sortOrder=desc";
        let p2 = "/api/assets?limit=100&page=2&sortBy=first_seen&sortOrder=desc";
        let p3 = "/api/assets?limit=100&page=3&sortBy=first_seen&sortOrder=desc";
        // A collection minted in one go: page 2 holds 100 sub-assets and not
        // one root name. The roots on page 3 must still be fetched.
        let subs: Vec<serde_json::Value> = (0..PAGE_LIMIT as usize)
            .map(|i| {
                serde_json::json!({
                    "_id": format!("{i:016x}"),
                    "name": format!("AAA|S{i:03}"),
                    "isRoot": false,
                    "first_seen": 95,
                })
            })
            .collect();
        let subs_page = serde_json::json!({
            "success": true,
            "data": subs,
            "pagination": { "hasNextPage": true },
        })
        .to_string();
        let mock = mock_server(vec![
            (
                p1.into(),
                200,
                page_body(&["AAA"], 100, true).into_bytes(),
                None,
            ),
            (p2.into(), 200, subs_page.into_bytes(), None),
            (
                p3.into(),
                200,
                page_body(&["OLD"], 10, false).into_bytes(),
                None,
            ),
        ]);
        let _guard = BaseGuard::new(&mock.base);
        let (core, _dir) = test_core("subsonly").await;

        assert_eq!(
            core.asset_names_refresh().await.expect("the build"),
            RefreshOutcome::Refreshed {
                pages: 3,
                stored: 2
            },
            "the build goes past the sub-asset page to the last page"
        );
        let (n, _, _, comp) = read_meta();
        assert_eq!(n, 2, "both roots are stored");
        assert_eq!(comp, 1, "the last page completes the build");
        core.shutdown().await;
    }
}
