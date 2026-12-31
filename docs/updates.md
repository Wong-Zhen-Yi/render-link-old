# Desktop updates

## Enable updates

Install both `render-link` and `rl` in the same writable directory owned by your account. On Windows both files have the `.exe` extension. Start the tray or monitor and the load guard from that directory. Use a regular installation directory outside the Cargo build tree. Each computer manages its own updates.

Install [GitHub CLI](https://cli.github.com/) and run `gh auth login` with an account that can read the private repository. The desktop needs to find `gh` on its PATH. On macOS it also checks the standard Homebrew locations. Render Link lets GitHub CLI handle credentials. Read access to repository contents is sufficient for [release assets](https://docs.github.com/en/rest/releases/assets#get-a-release-asset).

Open **Settings → Software updates**. Release builds check at desktop startup and every six hours, even with the window closed to the tray. Debug builds default to manual checks. The check looks for the highest stable `vMAJOR.MINOR.PATCH` tag among the 30 most recent GitHub releases. The app skips drafts, prereleases, the installed version and older versions.

Select **Check for updates** at any time. Select **Install when idle** for a single update or enable **Install automatically** for future releases. Automatic installation defaults to off. Preferences live in `~/.config/render-link/updates.json`. **Cancel** prevents the pending install. Closing the desktop completely ends the update session.

## Peer version sync

`rl update` and the desktop updater also check the Render Link version on configured peer computers (using each peer's load guard snapshot when available, falling back to `rl --version` over SSH). If a peer is running an older version than this computer, `rl update` (or the desktop's **Update peers** button / automatic updates) runs `rl update --json` on that peer over SSH so it installs the latest signed release when idle. Pass `--no-peers` to `rl update` to skip checking remote computers. `rl health` also reports each online guard's version and highlights mismatches.

## What changes

Render Link verifies the platform manifest with its embedded Ed25519 public key and checks the SHA-256 digest and reported version of each executable. It stages downloads beside the installation. The desktop waits for local pool jobs and finalization, retries every 15 seconds and takes the pool launch lock for the replacement. Other machines may continue rendering. A failed replacement attempts to restore both previous files.

The app restarts in the tray or with the window open. An updater-aware guard from the same installation notices the version marker, waits for local work to drain, and restarts on the same port. Older guards need one manual restart after initially installing a build with updater support. Existing MCP processes keep running until their clients restart them. Python worker upgrades remain a separate explicit action. Pool participation and configuration are preserved.

## Signing a release

Keep the Ed25519 private key on the signing machine outside the checkout. Back it up securely. The corresponding public key is pinned in `src/update/public-key.hex`. Replacing that public key in a future build requires a transition release signed by the previous key.

1. Set the package version and update the lockfile. Build both programs with `cargo build --release --locked` for each supported target. Confirm both report the new version with `--version`. Complete any platform code signing before packaging.
2. Transfer the trusted binary pairs to the signing machine in separate directories. Use Python 3.11 or later with the `cryptography` package. Run the packaging script from the checkout at that release version. Start with an empty output directory.

   ```sh
   python3 scripts/sign-release.py linux-x86_64 builds/linux-x86_64
   python3 scripts/sign-release.py windows-x86_64 builds/windows-x86_64
   python3 scripts/sign-release.py macos-aarch64 builds/macos-aarch64
   python3 scripts/sign-release.py macos-x86_64 builds/macos-x86_64
   ```

   The script also accepts Linux and Windows `aarch64`. The default key is `~/.config/render-link-signing/release.pem`. Use `--key` for a different location. The script refuses a key that does not match the embedded public key.

3. Create a draft GitHub release with the exact tag, for example `v0.1.1`. Attach the four files for each target from `target/release-assets/` without renaming them. Each set contains two raw executables, a JSON manifest and a detached signature. Publish once every target is ready. Missing or invalid assets leave the installed build in place.
