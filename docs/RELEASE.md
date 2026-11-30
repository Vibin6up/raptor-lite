# Release builds (`cargo xtask dist`)

Short notes for whoever cuts a release. The code is the truth: `xtask/src/dist.rs`.

- `cargo xtask dist linux` builds the AppImage and the `.deb`; `cargo xtask dist windows` builds
  the zip and the NSIS installer. Each run also writes the platform's checksum file
  (`SHA256SUMS-linux` or `SHA256SUMS-windows`), all under the build dir's `dist/`. A test build
  (`--allow-dirty`, below) writes the same file names under `dist/test/` instead.
- **The release tree.** dist reads every tag on HEAD (`git tag --points-at HEAD`) and wants
  `v<workspace version>` among them. Other tags, such as the phase gate's `phase-N`, are
  ignored, so they no longer block dist. A version-shaped tag that is not `v<version>` fails the
  run, also when `v<version>` sits beside it. A release builds only from a clean tree (no uncommitted or untracked changes) whose HEAD
  carries `v<version>`, whatever the signing setup, because the minisign key stays off the build
  box. Anything else stops before the build with "dist: not a release tree (…)".
- **Signing.** minisign is required for a release, and its secret key stays off the build box.
  With `RL_MINISIGN_KEY` set, dist signs every artifact and then the checksum file, and
  `tools/verify-release.sh` must pass on the result. Without it dist prints "minisign: skipped"
  and the exact commands to run on the key's box. Authenticode is optional
  (`RL_AUTHENTICODE_PFX` + `RL_AUTHENTICODE_PASS_FILE`, and `RL_AUTHENTICODE_TIMESTAMP`). No
  password is passed on a command line or printed.
- **`--allow-dirty`** (never the default) makes a test build instead. About shows the commit with
  `-dirty` when the tree has changes. A test build writes its files to the build dir's
  `dist/test/`, so it never replaces a release run's files in `dist/`; its summary lists the
  paths it wrote. On a clean tree whose HEAD carries `v<version>`, `--allow-dirty` changes
  nothing: that is a release build, written to `dist/`. A test build prints no signing commands,
  fails at once if `RL_MINISIGN_KEY` is set (`dist windows` also if the Authenticode pair is set;
  `dist linux` never uses that pair), and its last line is
  `dist: NOT a release build: do not sign or publish these files`. Never sign or publish a test
  build.
- **An unchanged tree.** dist checks the tree again right after the build, and once more after
  packaging, before it writes the checksum file (packaging reads `AppRun`, the desktop entry, the
  deb control file, the installer script and the licences from the tree). If HEAD or the tree
  changed, the run fails ("the tree changed during the run"); a release run also fails when HEAD
  no longer carries `v<version>` ("HEAD no longer carries …"). Run it again on an unchanged tree.
  dist builds in place, so an edit made and undone between two checks is not seen.
- **One run at a time.** A run, test or release, holds `dist.lock` in its build dir, beside
  `dist/` and never inside an output folder (a test build takes it too: it rebuilds the binaries a
  release run packages). A second run there fails at once with "another dist run is using … —
  wait for it to finish". dist removes the `dist/.dist.lock` an older dist left there.
- **Builder paths.** dist's own build maps the workspace root, the build dir, `$CARGO_HOME` and
  the rustup sysroot to fixed names, and the run fails when a built binary still holds one of
  those paths or `$HOME`.
- **Windows version info.** dist reads `rl-gui.exe`'s version resource the way Windows does
  (the string table that `VarFileInfo` → `Translation` names, `StringFileInfo\040904E4`) and
  fails unless `CompanyName` is the publisher and `ProductVersion` is the workspace version.
- **Smoke checks.** The AppImage's `rl-cli --version` must run. With a display, the GUI must
  start on a throw-away data dir, stay up 10 s and write its chain folder, with no error on stderr
  or in its log. A release build re-launches itself with stderr on `<data>/logs/rl-gui.log`, and
  the smoke fails when that log has no start line (`--- raptor-lite <version> start (unix time
  N)`) or a log part can't be read. The GUI check is mandatory for a release build (Michael
  11-25): with no `DISPLAY`, a release run fails before the build. Run `dist linux` under
  `xvfb-run`, which also keeps the window off a desktop:
  `xvfb-run -a -s "-screen 0 1280x800x24" cargo xtask dist linux`. The smoke runs the GUI on X
  (it drops `WAYLAND_DISPLAY`), so a Wayland-only session counts as no display. Only an
  `--allow-dirty` test build with no `DISPLAY` skips the GUI check, with
  `dist: smoke skip — no DISPLAY …`. `dist windows` runs the zip's `rl-cli.exe --version`
  through WSL interop from the Windows user temp; a release run with no Windows user temp (not in
  WSL, or C: not mounted) fails before the build, and only an `--allow-dirty` test build skips it.
  dist never starts the Windows GUI or runs the installer: check both by hand on Windows before
  you publish.
- **Licences.** dist regenerates `THIRD_PARTY_LICENSES.html` with `cargo about` and fails if it
  changed without being committed; every artifact carries a `LICENSES/` folder (the `.deb` under
  `/usr/share/doc/raptor-lite/`).
- Check the result with `tools/verify-release.sh <dir>` (User Guide, *Verify your download*).
  `<dir>` is the folder of signed files: the folder the off-box steps copied the artifacts and
  the checksum file into and signed them in, or a download folder. Never the build dir's `dist/`
  (or `dist/test/`) itself: it also holds cargo's build output (`rl-gui`, `rl-cli`, `*.d`) and
  dist's own files (`installer-files.nsh`), which fail as unlisted.
  The script pins the whole release public key (`RELEASE_KEY`, the key line of
  `packaging/minisign.pub`; a test checks they match), not only its id, and verifies release
  signatures against that pinned line. It refuses a key file inside `<dir>`. A new release key
  means changing, in one commit, both of those (and the script's `RELEASE_KEY_ID`), the key line
  and id in `README.md` and `docs/USER-GUIDE.md`, and the id in `xtask/src/dist.rs`'s off-box
  steps (`committed_release_key_is_real_and_its_id_is_the_documented_one` checks they match);
  `--allow-other-key` is for test builds signed with a test key only.

## Checklist for a tag

Michael 11-25: the P6-G gate tags the release candidate `v1.0.0-rc.1`; after the final gate,
card P6-R1 bumps the version to `1.0.0` (text only) and the release-day tag is `v1.0.0`.

- [ ] **The futures list (P6-X123).** `cargo xtask hidden-list <blocks dir> <list end>` reads a
  mainnet Core's `blk*.dat` files (read-only; Core may run) and writes
  `crates/rl-core/src/hidden_heights_mainnet.bin`: the blocks up to the list's end that hold a
  future or an asset transaction. Take the node's tip minus 1,000, rounded down to a thousand, as
  the end, and put the five numbers it prints into `crates/rl-core/src/hidden_heights.rs`
  (`LIST_END` and the test). An old list is never wrong: a Private import reads every block above
  its end in full, so it only costs those reads (about 1.6 KB a block, 720 blocks a day).
- [ ] `CHANGELOG.md` lists the user-visible changes on the commit to tag. Before the P6-G step
  below they sit under `[Unreleased]`, which must not be empty: until then it holds everything in
  v1, and no release heading exists yet.
- [ ] **The release candidate (P6-G).** The workspace version is `1.0.0-rc.1`. `[Unreleased]`
  becomes `## [1.0.0-rc.1] - <date>`, with a new empty `## [Unreleased]` above it. Tag
  `v1.0.0-rc.1` (dist wants `v<workspace version>`, so `v1.0.0-rc1` does not build).
- [ ] **Release day (P6-R1, after the final gate).** The version becomes `1.0.0`, text only: the
  Cargo files and `Cargo.lock`, `THIRD_PARTY_LICENSES.html` (dist fails if its regenerated copy is
  not committed), README's Status line and SECURITY.md's supported-versions row
  (`docs_labels::readme_and_security_name_the_build_version` checks the last two against the
  build), and `docs/PLAN.md`. Anything listed under `[Unreleased]` since the RC moves into the release section, and
  the `[1.0.0-rc.1]` heading becomes `## [1.0.0] - <date>`. Tag `v1.0.0`.
- [ ] The tree is clean and HEAD carries the tag; then
  `xvfb-run -a -s "-screen 0 1280x800x24" cargo xtask dist linux` (the GUI smoke needs the
  display) and `cargo xtask dist windows`, signing on the key's box, and
  `tools/verify-release.sh <dir>` passes on the folder of signed files (not on `dist/`).
- [ ] The release notes and the announcement both carry the key id and the whole public key line
  (User Guide, *Verify your download*).
