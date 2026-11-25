# Release builds (`cargo xtask dist`)

Short notes for whoever cuts a release. The code is the truth: `xtask/src/dist.rs`.

- `cargo xtask dist linux` builds the AppImage and the `.deb`; `cargo xtask dist windows` builds
  the zip and the NSIS installer. Each run also writes the platform's checksum file
  (`SHA256SUMS-linux` or `SHA256SUMS-windows`), all under the build dir's `dist/`.
- **The release tree.** dist reads every tag on HEAD (`git tag --points-at HEAD`) and wants
  `v<workspace version>` among them. Other tags, such as the phase gate's `phase-N`, are
  ignored, so they no longer block dist. A version-shaped tag that is not `v<version>` fails the
  run. A release builds only from a clean tree (no uncommitted or untracked changes) whose HEAD
  carries `v<version>`, whatever the signing setup, because the minisign key stays off the build
  box. Anything else stops before the build with "dist: not a release tree (…)".
- **Signing.** minisign is required for a release, and its secret key stays off the build box.
  With `RL_MINISIGN_KEY` set, dist signs every artifact and then the checksum file, and
  `tools/verify-release.sh` must pass on the result. Without it dist prints "minisign: skipped"
  and the exact commands to run on the key's box. Authenticode is optional
  (`RL_AUTHENTICODE_PFX` + `RL_AUTHENTICODE_PASS_FILE`, and `RL_AUTHENTICODE_TIMESTAMP`). No
  password is passed on a command line or printed.
- **`--allow-dirty`** (never the default) makes a test build instead. About shows the commit with
  `-dirty` when the tree has changes. dist prints no signing commands, fails at once if
  `RL_MINISIGN_KEY` or the Authenticode pair is set, and its last line is
  `dist: NOT a release build: do not sign or publish these files`. Never sign or publish a test
  build.
- **An unchanged tree.** dist checks the tree again right after the build. If HEAD or the tree
  changed while it built, the run fails ("the tree changed during the build"): run it again on an
  unchanged tree.
- **One run at a time.** A run holds `dist/.dist.lock` in its build dir. A second run there fails
  at once with "another dist run is using … — wait for it to finish".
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
  N)`) or a log part can't be read. With no `DISPLAY` the GUI check is skipped; run dist under
  `xvfb-run` so no window opens on a desktop.
- **Licences.** dist regenerates `THIRD_PARTY_LICENSES.html` with `cargo about` and fails if it
  changed without being committed; every artifact carries a `LICENSES/` folder (the `.deb` under
  `/usr/share/doc/raptor-lite/`).
- Check the result with `tools/verify-release.sh <dir>` (User Guide, *Verify your download*).
