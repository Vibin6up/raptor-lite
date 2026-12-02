//! The router (P5-A1-2 decision 1): the `Screen` enum plus a back stack.
//!
//! Every screen in P5 gets one variant, one `.slint` file (ui/screens/, names
//! as in the shot registry, src/shots/mod.rs) and one stub VM module
//! (`src/vm/<name>.rs`), all wired into `ui/app.slint` now — so each screen
//! card later edits only its own two files and parallel lanes never conflict
//! in `app.slint` or `vm/mod.rs`.
//!
//! Forward navigation is a push (a screen's own action); Escape is a pop
//! (`RouterVm::go_back`). No screen without a way back: the stack root is
//! reached from every screen, and the lock screen is an overlay with no back
//! (its only exit is a correct unlock — see [`crate::vm::lock`]).
//!
//! `Screen` discriminants ARE the `Router.route` values in `ui/app.slint`
//! (the `visible: Router.route == N` bindings) — keep the two in sync.

/// Every screen in P5, in shot-registry order (src/shots/mod.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Screen {
    /// The lock screen (P5-A1-2 decision 3).
    Lock = 0,
    /// Onboarding — create a wallet (PLAN §7.2).
    OnboardingCreate = 1,
    /// Onboarding — restore a wallet (PLAN §7.2).
    OnboardingRestore = 2,
    /// Onboarding — import a wallet (PLAN §7.2).
    OnboardingImport = 3,
    /// Onboarding — outbound services (PLAN §6.10/§7.2).
    OnboardingServices = 4,
    /// Home: balance, sync pill, actions (PLAN §7.2).
    Home = 5,
    /// Activity: the filterable tx list (PLAN §7.2).
    Activity = 6,
    /// Transaction detail (PLAN §7.2).
    TxDetail = 7,
    /// Futures: locked/unlocking txs (PLAN §7.2).
    Futures = 8,
    /// Send: address, amount, fee, future expander (PLAN §7.2).
    Send = 9,
    /// Send review sheet, as a route for the keyboard flow (PLAN §7.2).
    SendReview = 10,
    /// Future send review (PLAN §7.2).
    SendReviewFuture = 11,
    /// Assets: balances, NFTs (PLAN §7.2).
    Assets = 12,
    /// Asset detail (PLAN §7.2).
    AssetDetail = 13,
    /// Receive: QR, address, amount request (PLAN §7.2).
    Receive = 14,
    /// Address book (shot registry; send card's territory).
    AddressBook = 15,
    /// Settings root (PLAN §7.2).
    Settings = 16,
    /// Settings — network and peers (PLAN §7.2).
    SettingsNetwork = 17,
    /// Settings — security (PLAN §7.2).
    SettingsSecurity = 18,
    /// About (PLAN §7.2).
    About = 19,
    /// Onboarding — welcome: the Create / Restore / Import choice
    /// (P5-FX-002a, Fable 002 D9 item 1). A wallet-less start lands here.
    OnboardingWelcome = 20,
    /// Tools (P6-V26, finding 039): the rail's seventh row, above Settings —
    /// the Input consolidation card.
    Tools = 21,
    /// Onboarding — restore from an encrypted backup file (P6-V26b,
    /// finding 065 part A), opened from the welcome screen.
    OnboardingRestoreBackup = 22,
    /// Two-step unlock setup (P6-V21, finding 066): the QR, the setup key,
    /// the reset code of an imported-keys wallet, the code and the password.
    SecondFactorSetup = 23,
    /// "Lost your authenticator?" (P6-V21): the reset form over the lock
    /// screen (recovery words or the reset code, then the password).
    LockReset = 24,
    /// The create-asset form (P6-AS9a, asset-create spec §4): the fields,
    /// the live max-supply line, the owner and Mint-to pickers. Opened from
    /// the Assets screen's `Create asset` button.
    AssetCreate = 25,
    /// Onboarding — the import chooser (P6-X165): the page between the
    /// welcome's "Import a Key or Wallet" and the import form — one row per
    /// source type (each its own page) plus the backup file (the
    /// OnboardingRestoreBackup screen).
    OnboardingImportChoose = 26,
}

impl Screen {
    /// All screens in registry order (the order of the `visible:` bindings).
    pub const ALL: [Screen; 27] = [
        Screen::Lock,
        Screen::OnboardingCreate,
        Screen::OnboardingRestore,
        Screen::OnboardingImport,
        Screen::OnboardingServices,
        Screen::Home,
        Screen::Activity,
        Screen::TxDetail,
        Screen::Futures,
        Screen::Send,
        Screen::SendReview,
        Screen::SendReviewFuture,
        Screen::Assets,
        Screen::AssetDetail,
        Screen::Receive,
        Screen::AddressBook,
        Screen::Settings,
        Screen::SettingsNetwork,
        Screen::SettingsSecurity,
        Screen::About,
        Screen::OnboardingWelcome,
        Screen::Tools,
        Screen::OnboardingRestoreBackup,
        Screen::SecondFactorSetup,
        Screen::LockReset,
        Screen::AssetCreate,
        Screen::OnboardingImportChoose,
    ];

    /// The `Router.route` value (ui/app.slint binding index).
    #[must_use]
    pub const fn discriminant(self) -> i32 {
        self as i32
    }

    /// The human title: the stub screens show it and the shot registry uses it.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Screen::Lock => "Locked",
            Screen::OnboardingCreate => "Create a wallet",
            Screen::OnboardingRestore => "Seed Word Restore",
            Screen::OnboardingImport => "Import a wallet",
            Screen::OnboardingServices => "Outbound services",
            Screen::Home => "Home",
            Screen::Activity => "Activity",
            Screen::TxDetail => "Transaction detail",
            Screen::Futures => "Futures",
            Screen::Send => "Send",
            Screen::SendReview => "Review send",
            Screen::SendReviewFuture => "Review future send",
            Screen::Assets => "Assets",
            Screen::AssetDetail => "Asset detail",
            Screen::Receive => "Receive",
            Screen::AddressBook => "Address book",
            Screen::Settings => "Settings",
            Screen::SettingsNetwork => "Network and peers",
            Screen::SettingsSecurity => "Security",
            Screen::About => "About",
            Screen::OnboardingWelcome => "Welcome",
            Screen::Tools => "Tools",
            Screen::OnboardingRestoreBackup => "Restore from a backup file",
            Screen::SecondFactorSetup => "Two-Factor Authentication (2FA) setup",
            Screen::LockReset => "Lost your authenticator",
            Screen::AssetCreate => "Create asset",
            Screen::OnboardingImportChoose => "Import a Key or Wallet",
        }
    }

    /// A `Router.route` value back to its screen (`None` when unknown — the
    /// rail's pick callback carries the discriminant, P5-FX-002a).
    #[must_use]
    pub fn from_discriminant(d: i32) -> Option<Screen> {
        Self::ALL.iter().copied().find(|s| s.discriminant() == d)
    }
}

/// The back stack: the current screen is the last entry.
///
/// Forward = push, back = pop. At the root (depth 1) back is a no-op — the
/// caller decides what else to do (e.g. dismiss the on-screen toast).
#[derive(Debug, Clone)]
pub struct RouterVm {
    stack: Vec<Screen>,
}

impl RouterVm {
    /// A fresh router rooted at `initial` (a one-entry back stack).
    #[must_use]
    pub fn start(initial: Screen) -> Self {
        Self {
            stack: vec![initial],
        }
    }

    /// The screen currently shown.
    #[must_use]
    pub fn current(&self) -> Screen {
        self.stack.last().copied().unwrap_or(Screen::Home)
    }

    /// Whether Escape (or a back button) can pop.
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        self.stack.len() > 1
    }

    /// Stack depth (the root is 1).
    #[must_use]
    pub fn depth(&self) -> usize {
        self.stack.len()
    }

    /// Forward navigation (a screen's action): pushes `s`.
    pub fn navigate(&mut self, s: Screen) {
        self.stack.push(s);
    }

    /// Escape / back: pops unless at the root. Returns the NEW current screen,
    /// or `None` when already at the root (nothing popped).
    #[must_use]
    pub fn go_back(&mut self) -> Option<Screen> {
        if self.stack.len() > 1 {
            self.stack.pop();
            Some(self.current())
        } else {
            None
        }
    }

    /// Replace the whole stack with a single entry (P5-FX-001, Fable 001):
    /// unlocking from a ROOT lock screen — where nothing sits under it,
    /// because the app opened on it — makes `s` the new root, so Escape on
    /// `s` stays on `s` instead of popping back to the lock screen.
    pub fn reset_root(&mut self, s: Screen) {
        self.stack = vec![s];
    }

    /// A rail (or menu panel) item was picked (P5-FX-002a, Fable 002 D9
    /// item 3): the stack becomes `[Home]` when Home itself was picked, or
    /// `[Home, s]` otherwise — the pick always lands ONE step from Home, so
    /// Escape returns Home instead of unwinding the deeper stack the user
    /// had climbed (e.g. `[Home, Activity, TxDetail]` + pick Assets →
    /// `[Home, Assets]`).
    pub fn reset_to_home_then(&mut self, s: Screen) {
        self.stack = vec![Screen::Home];
        if s != Screen::Home {
            self.stack.push(s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discriminants_match_registry_order() {
        for (i, &s) in Screen::ALL.iter().enumerate() {
            assert_eq!(
                s.discriminant(),
                i as i32,
                "registry order drifted for {s:?}"
            );
        }
    }

    #[test]
    fn every_screen_has_a_title_and_is_unique() {
        let titles: Vec<&str> = Screen::ALL.iter().map(|s| s.title()).collect();
        assert!(titles.iter().all(|t| !t.is_empty()));
        for t in &titles {
            assert_eq!(
                titles.iter().filter(|x| *x == t).count(),
                1,
                "two screens share the title {t:?}"
            );
        }
    }

    #[test]
    fn forward_pushes_and_escape_pops() {
        let mut r = RouterVm::start(Screen::OnboardingCreate);
        assert_eq!(r.current(), Screen::OnboardingCreate);
        assert!(!r.can_go_back());

        r.navigate(Screen::Home);
        assert_eq!(r.current(), Screen::Home);
        assert!(r.can_go_back());
        assert_eq!(r.depth(), 2);

        r.navigate(Screen::Activity);
        r.navigate(Screen::TxDetail);
        assert_eq!(r.depth(), 4);

        assert_eq!(r.go_back(), Some(Screen::Activity));
        assert_eq!(r.go_back(), Some(Screen::Home));
        assert_eq!(r.go_back(), Some(Screen::OnboardingCreate));
        assert_eq!(r.go_back(), None, "at the root back is a no-op");
        assert!(!r.can_go_back());
    }

    #[test]
    fn every_screen_reachable_and_escapable() {
        // Decision 1: no screen without a way back. From the root, each screen
        // is one push away and one Escape home.
        for s in Screen::ALL {
            let mut r = RouterVm::start(Screen::OnboardingCreate);
            r.navigate(s);
            assert_eq!(r.current(), s, "{s:?}");
            assert!(r.can_go_back(), "{s:?}");
            assert_eq!(r.go_back(), Some(Screen::OnboardingCreate), "{s:?}");
        }
    }

    #[test]
    fn lock_is_an_overlay_not_a_stack_entry() {
        // The lock screen replaces whatever was shown and returns you there:
        // show-lock = push Lock, unlock = pop back.
        let mut r = RouterVm::start(Screen::OnboardingCreate);
        r.navigate(Screen::Home);
        r.navigate(Screen::Lock);
        assert_eq!(r.current(), Screen::Lock);
        assert_eq!(
            r.go_back(),
            Some(Screen::Home),
            "unlock returns to where you were"
        );
    }

    #[test]
    fn reset_root_replaces_the_whole_stack() {
        // P5-FX-001 (Fable 001): the app opens on a ROOT Lock; a successful
        // unlock has nothing to pop back to, so Home becomes the new root —
        // Escape on Home stays on Home (no pop back to the lock screen).
        let mut r = RouterVm::start(Screen::Lock);
        assert!(!r.can_go_back(), "the app opened on the lock screen");
        r.reset_root(Screen::Home);
        assert_eq!(r.current(), Screen::Home);
        assert_eq!(r.depth(), 1, "Home is the only entry");
        assert_eq!(
            r.go_back(),
            None,
            "Escape on the new root stays (no lock under it)"
        );
        assert_eq!(r.current(), Screen::Home);
    }

    #[test]
    fn rail_pick_lands_one_step_from_home() {
        // P5-FX-002a (item 3): a rail click resets the stack to [Home] or
        // [Home, X] — whatever the user had climbed under Home is discarded,
        // and Escape returns Home.
        let mut r = RouterVm::start(Screen::Home);
        r.navigate(Screen::Activity);
        r.navigate(Screen::TxDetail);
        assert_eq!(r.depth(), 3, "the user climbed a deep stack");

        r.reset_to_home_then(Screen::Assets);
        assert_eq!(r.current(), Screen::Assets);
        assert_eq!(r.depth(), 2, "[Home, Assets]");
        assert_eq!(r.go_back(), Some(Screen::Home), "Escape goes Home");

        // Home itself: [Home], and Escape on the root stays.
        r.reset_to_home_then(Screen::Home);
        assert_eq!(r.current(), Screen::Home);
        assert_eq!(r.depth(), 1);
        assert_eq!(r.go_back(), None, "at the root back is a no-op");
    }

    #[test]
    fn discriminant_round_trip_covers_every_screen() {
        // P5-FX-002a: the rail's pick callback carries the discriminant.
        for s in Screen::ALL {
            assert_eq!(Screen::from_discriminant(s.discriminant()), Some(s));
        }
        assert_eq!(Screen::from_discriminant(-1), None);
        assert_eq!(Screen::from_discriminant(99), None);
    }
}
