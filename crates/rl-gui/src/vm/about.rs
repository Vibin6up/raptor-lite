//! About screen (P5-B3-2, PLAN §7.2 + §7.6): the version, the latest-release
//! tag from `Core::update_info`, the release-notes link, the licenses note and
//! the `AboutSlint` badge ("Made with Slint" also goes into the README).
//!
//! The release-notes link is GATED (decision 4, Fable 027/046): it renders
//! only when the URL's host is `github.com` AND the path is THIS repo's
//! releases — the same `RELEASE_PAGE_PREFIX` the service client enforces at
//! fetch time (P4F-9). A spoofed `update_info` body must never steer the link
//! to a non-releases URL: [`release_page_ok`] re-checks before the GUI
//! renders, so a foreign URL lands with an EMPTY link.
//!
//! Formatting and data live here (PLAN §7 rule 1: no business logic in
//! `ui/screens/about.slint`).

use rl_core::api::UpdateInfo;

use crate::vm::router::Screen;
use crate::vm::tx_detail::{BrowserCommand, Platform};

/// The one release-page prefix this build may link (decision 4; mirrors
/// `rl_services::is_release_page_url`, which the service client applies at
/// fetch time — the GUI re-checks before RENDERING).
pub const RELEASE_PAGE_PREFIX: &str = "https://github.com/Vibin6up/raptor-lite/releases/";

/// Whether `url` is a verified release page of THIS repo: the `github.com`
/// host AND the repo's releases path (decision 4, Fable 027/046). Anything
/// else (a foreign host, a tree/blob URL, the prefix alone) is `false`.
#[must_use]
pub fn release_page_ok(url: &str) -> bool {
    url.starts_with(RELEASE_PAGE_PREFIX) && url.len() > RELEASE_PAGE_PREFIX.len()
}

/// P6-X89: the makers' site (the About logo and the `6uplabs.com` line).
/// NEVER read from network, settings or env (the card's rule): a
/// compile-time constant.
pub const MAKER_SITE_URL: &str = "https://www.6uplabs.com";

/// P6-X89: the GitHub source-and-releases page (the About credits' source
/// line). The release-page gate (`RELEASE_PAGE_PREFIX`) is the releases path
/// OF this page — the two share one repo, so a unit test keeps them from
/// drifting apart.
pub const SOURCE_URL: &str = "https://github.com/Vibin6up/raptor-lite";

/// "Report a problem" (the owner's rc3f, note 11): the repo's issues page.
pub const PROBLEMS_URL: &str = "https://github.com/Vibin6up/raptor-lite/issues";

/// P6-X89: why an About link was refused before any process started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedSiteUrl(pub String);

impl std::fmt::Display for RefusedSiteUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused a non-https About link: {}", self.0)
    }
}

impl std::error::Error for RefusedSiteUrl {}

/// The browser command that opens `url` on `platform` (P6-X89): the SAME
/// launcher the Transaction detail's explorer links use (P6-X75) —
/// `<system_root>\explorer.exe` on Windows (the full path: no PATH search,
/// no command shell, so nothing a shell could read as syntax is ever
/// parsed), `open` on macOS, `xdg-open` elsewhere — the URL the only
/// argument. Only https URLs are accepted; the callers pass the three
/// compile-time constants above, never network or user data. (A value, like
/// `tx_detail::browser_command`, so every platform's command is
/// unit-testable on any host.)
pub fn site_browser_command(
    platform: Platform,
    url: &str,
    system_root: &str,
) -> Result<BrowserCommand, RefusedSiteUrl> {
    if !url.starts_with("https://") {
        return Err(RefusedSiteUrl(url.to_owned()));
    }
    let url = url.to_owned();
    Ok(match platform {
        Platform::Windows => BrowserCommand {
            program: format!("{}\\explorer.exe", system_root.trim_end_matches('\\')),
            args: vec![url],
        },
        Platform::MacOs => BrowserCommand {
            program: "open".to_owned(),
            args: vec![url],
        },
        Platform::Other => BrowserCommand {
            program: "xdg-open".to_owned(),
            args: vec![url],
        },
    })
}

/// The version line About shows (finding 037): `"1.0.0-rc.1 (afc2a807)"`
/// when the build knows its commit, else the plain version. The commit comes
/// from `RL_BUILD_COMMIT`, which `cargo xtask dist` sets for its builds
/// (build.rs may not read the environment, PLAN §9.6).
#[must_use]
pub fn display_version(version: &str, commit: Option<&str>) -> String {
    match commit {
        Some(c) if !c.is_empty() => format!("{version} ({c})"),
        _ => version.to_owned(),
    }
}

/// The About screen view model (P5-B3-2 decision 4).
#[derive(Default)]
pub struct AboutVm {
    /// The running build's version line ([`display_version`]).
    version: String,
    /// The latest release metadata from `Core::update_info` (None = the check
    /// is off or failed — the tag line and link stay hidden).
    update: Option<UpdateInfo>,
    /// An update check is in flight (the button stays disabled).
    checking: bool,
}

impl AboutVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::About;

    /// The title the screen header shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh VM: the version is the build's `CARGO_PKG_VERSION`, plus the
    /// commit when `cargo xtask dist` set `RL_BUILD_COMMIT` (finding 037).
    #[must_use]
    pub fn new() -> Self {
        Self {
            version: display_version(env!("CARGO_PKG_VERSION"), option_env!("RL_BUILD_COMMIT")),
            ..Self::default()
        }
    }

    /// The running build's version.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The publisher ("6up Labs") the About page shows — the ONE publisher
    /// constant (finding 051 split 3, P6-G19): the workspace `authors` list
    /// the build inherits (`CARGO_PKG_AUTHORS`), the same value `dist
    /// windows` passes to the installer and the exe's version information
    /// embeds, so it matches the code-signing certificate later.
    #[must_use]
    pub fn publisher() -> &'static str {
        env!("CARGO_PKG_AUTHORS")
    }

    /// The latest release tag (empty = no `update_info` result yet).
    #[must_use]
    pub fn update_tag(&self) -> &str {
        self.update.as_ref().map_or("", |u| u.tag.as_str())
    }

    /// The release-notes URL — ONLY when the URL is a verified release page
    /// of this repo (decision 4); otherwise empty (the line hides).
    #[must_use]
    pub fn release_notes_url(&self) -> &str {
        self.update
            .as_ref()
            .filter(|u| release_page_ok(&u.url))
            .map_or("", |u| u.url.as_str())
    }

    /// The latest release is newer than this build (the "update available"
    /// hint — it follows the link's gate: a spoofed URL shows neither).
    #[must_use]
    pub fn update_newer(&self) -> bool {
        self.update
            .as_ref()
            .is_some_and(|u| u.newer && release_page_ok(&u.url))
    }

    /// An update check is in flight (the button stays disabled).
    #[must_use]
    pub fn checking(&self) -> bool {
        self.checking
    }

    /// The "Check for updates" button fired. Returns whether
    /// `Core::update_info` should be fired (refused while one is in flight).
    #[must_use]
    pub fn begin_update_check(&mut self) -> bool {
        if self.checking {
            return false;
        }
        self.checking = true;
        true
    }

    /// The `Core::update_info` result landed (None = the check is off / the
    /// fetch failed — the tag line and link hide again).
    pub fn apply_update(&mut self, info: Option<UpdateInfo>) {
        self.checking = false;
        self.update = info;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(tag: &str, url: &str, newer: bool) -> UpdateInfo {
        UpdateInfo {
            tag: tag.to_owned(),
            url: url.to_owned(),
            newer,
        }
    }

    #[test]
    fn release_link_only_for_this_repos_release_pages() {
        let mut v = AboutVm::new();

        // No result yet: everything hidden.
        assert_eq!(v.update_tag(), "");
        assert_eq!(v.release_notes_url(), "");
        assert!(!v.update_newer());

        // A verified github.com releases URL: tag + link + hint.
        let good = "https://github.com/Vibin6up/raptor-lite/releases/tag/v0.5.1";
        v.apply_update(Some(info("v0.5.1", good, true)));
        assert_eq!(v.update_tag(), "v0.5.1");
        assert_eq!(v.release_notes_url(), good);
        assert!(v.update_newer());

        // A FOREIGN host: the link hides (decision 4).
        v.apply_update(Some(info(
            "v9.9.9",
            "https://evil.example/raptor-lite/releases/tag/v9.9.9",
            true,
        )));
        assert_eq!(v.update_tag(), "v9.9.9");
        assert_eq!(v.release_notes_url(), "", "a non-github URL never renders");
        assert!(!v.update_newer());

        // github.com but NOT the releases path (a tree URL): also hidden.
        v.apply_update(Some(info(
            "v9.9.9",
            "https://github.com/Vibin6up/raptor-lite/tree/main",
            true,
        )));
        assert_eq!(v.release_notes_url(), "");

        // The prefix ALONE (no tag): hidden.
        v.apply_update(Some(info(
            "v9.9.9",
            "https://github.com/Vibin6up/raptor-lite/releases/",
            false,
        )));
        assert_eq!(v.release_notes_url(), "");

        // P6-W15: the OLD owner (renamed 11-22; anyone may register the name
        // again): hidden.
        v.apply_update(Some(info(
            "v9.9.9",
            "https://github.com/inodezRW/raptor-lite/releases/tag/v9.9.9",
            true,
        )));
        assert_eq!(
            v.release_notes_url(),
            "",
            "the old owner's pages never render"
        );

        // The check is off / failed: None hides everything again.
        v.apply_update(None);
        assert_eq!(v.update_tag(), "");
        assert_eq!(v.release_notes_url(), "");
    }

    #[test]
    fn check_button_is_single_flight_and_version_is_the_build() {
        let mut v = AboutVm::new();
        assert!(!v.checking());
        assert!(v.begin_update_check());
        assert!(!v.begin_update_check(), "in flight: refused");
        assert!(v.checking());
        v.apply_update(Some(info("v1.0.0", RELEASE_PAGE_PREFIX, false)));
        assert!(!v.checking());

        // The version is the BUILD's CARGO_PKG_VERSION (plus the commit
        // when dist set RL_BUILD_COMMIT).
        assert_eq!(
            v.version(),
            display_version(env!("CARGO_PKG_VERSION"), option_env!("RL_BUILD_COMMIT"))
        );
    }

    #[test]
    fn display_version_adds_the_commit_when_known() {
        assert_eq!(
            display_version("1.0.0-rc.1", Some("afc2a807")),
            "1.0.0-rc.1 (afc2a807)"
        );
        assert_eq!(display_version("1.0.0-rc.1", None), "1.0.0-rc.1");
        assert_eq!(display_version("1.0.0-rc.1", Some("")), "1.0.0-rc.1");
    }

    #[test]
    fn the_build_is_not_version_0_0_0() {
        assert_ne!(env!("CARGO_PKG_VERSION"), "0.0.0", "finding 037");
    }

    #[test]
    fn the_publisher_is_the_one_constant() {
        // finding 051 split 3 (P6-G19): one publisher everywhere — the
        // installer, the exe's version information and this page.
        assert_eq!(AboutVm::publisher(), "6up Labs");
    }

    #[test]
    fn the_release_pages_are_the_source_pages_releases() {
        // P6-X89: the release-page gate is the releases path OF the source
        // page — the constants can't drift apart (a renamed repo would
        // break BOTH).
        assert_eq!(PROBLEMS_URL, format!("{SOURCE_URL}/issues"));
        let releases_of_source = format!("{SOURCE_URL}/releases/");
        assert!(RELEASE_PAGE_PREFIX.starts_with(releases_of_source.as_str()));
        assert_eq!(RELEASE_PAGE_PREFIX, releases_of_source);
    }

    #[test]
    fn the_about_links_build_the_explorer_launchers_on_every_platform() {
        // Windows (P6-X75): the full-path explorer.exe, the URL its only
        // argument — no shell anywhere.
        let w = site_browser_command(Platform::Windows, MAKER_SITE_URL, r"C:\Windows").unwrap();
        assert_eq!(w.program, r"C:\Windows\explorer.exe");
        assert_eq!(w.args, vec![MAKER_SITE_URL.to_owned()]);
        // A trailing slash on the root must not double up.
        let w2 = site_browser_command(Platform::Windows, SOURCE_URL, r"C:\Windows\").unwrap();
        assert_eq!(w2.program, r"C:\Windows\explorer.exe");
        assert_eq!(w2.args, vec![SOURCE_URL.to_owned()]);

        // macOS: open; Linux and the rest: xdg-open.
        let m = site_browser_command(Platform::MacOs, MAKER_SITE_URL, "unused").unwrap();
        assert_eq!(m.program, "open");
        assert_eq!(m.args, vec![MAKER_SITE_URL.to_owned()]);
        let o = site_browser_command(Platform::Other, SOURCE_URL, "unused").unwrap();
        assert_eq!(o.program, "xdg-open");
        assert_eq!(o.args, vec![SOURCE_URL.to_owned()]);

        // A non-https URL is refused before any process starts.
        assert!(matches!(
            site_browser_command(Platform::Other, "javascript:alert(1)", "x"),
            Err(RefusedSiteUrl(_))
        ));
    }
}
