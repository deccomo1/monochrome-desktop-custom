# Local Files Sync (Desktop → iPhone)

The desktop app shares a music folder over the local network so the Monochrome iOS app can show albums and songs and stream them.

> **Upkeep, rebuilding, and recovering after official Monochrome updates:** see the standalone toolkit at `C:\Users\woori\OneDrive\Documents\monochrome-custom\README.md` (backed up at https://github.com/deccomo1/monochrome-custom). It contains `scripts\status.ps1`, `scripts\build-desktop.ps1`, `scripts\build-ios.ps1`, reference patches, and `AI-HANDOFF.md` — a copy-paste prompt for any free AI (e.g. Claude free) that works without an OpenCode subscription. This desktop source is backed up at https://github.com/deccomo1/monochrome-desktop-custom (`main`).

## Desktop side

- `src-tauri/src/local_sync.rs` adds a small HTTP server on port `48321` (falls back to the next free port up to `48360`) and a native folder picker (`rfd`). It scans the chosen folder with `lofty` for tags, durations and embedded cover art, groups tracks into albums (`desktop-*` / `desktop-album-*` ids), and persists `{folder, token}` to `local_sync.json` in the app config directory.
- Endpoints (all require the pairing token via `?token=` or `X-Monochrome-Token`):
  - `GET /api/library` → JSON with `name`, `tracks`, `albums`; each track carries `localPath` (folder-relative path), which links the shared track to the `local-<path>` IDs used by desktop playlists
  - `GET /api/stream/<trackId>` → audio bytes with `Range` support
  - `GET /api/cover/<trackId>` → embedded cover image (on demand, cached in memory)
  - `GET /api/ping`
- The scan runs on app start when a folder is saved, and the server keeps running while desktop is open (including minimized to tray). Rescan from the UI after changing files.
- The v2 frontend panel is in `web/src/features/library/DesktopSyncPanel.tsx` and calls `local_sync_status`, `local_sync_choose_folder`, `local_sync_set_folder`, `local_sync_rescan`, `local_sync_clear`.

## iPhone side

Source: `C:\Users\woori\OneDrive\Documents\monochromeMOBILE` (`deccomo1/mobile` fork, branch `desktop-local-sync`).

- `ios/Monochrome/Data/DesktopLibraryStore.swift` stores the desktop address + pairing code, fetches/caches `/api/library`, maps tracks/albums to the app's `Track`/`Album` models, and registers stream URLs in `DesktopStreams`.
- `ios/Monochrome/UI/Screens/DesktopLibraryScreen.swift` adds a **Local Files** tab in Library: connect form, albums grid, album sheet, songs list, play/shuffle. Playback routes through `CoreData.resolveStream` / `PlayerEngine.resolve` (with `DownloadStore.canPlay` allowing LAN streams even in offline mode).
- **Offline downloads:** every track row has a download button, and each album sheet has a Download button. Files are saved to `Application Support/DesktopDownloads/<trackId>.<format>` (excluded from iCloud backup); `DesktopStreams` automatically prefers the local file over the LAN URL, so downloaded tracks play without desktop connection or Wi-Fi. Below Shuffle/Play, Local Files has a full-width download control for the whole shared library: **Download All**, or **Download Rest** once anything is already downloaded (it only fetches tracks that aren't downloaded or currently downloading). While a batch runs it shows **Downloading X of Y**, downloads up to three tracks at once, and keeps the screen awake; album sheets use the same control with Download / Download Rest. Tapping a downloaded track's checkmark removes that track, and the trash button in the Local Files header (hidden while a library batch runs) removes all downloads. Disconnecting desktop sync also removes its downloads.
- **Offline artwork:** each successful desktop refresh (`connect`/`refresh`) prefetches every distinct album/track cover from `/api/cover/...` into `Application Support/DesktopCovers/` (excluded from iCloud backup) and registers artwork URL → local file mappings in `DesktopCoverCache`. `ImagePipeline.offlineCopy` (wired in `CoreData.init`) checks those files, so Local Files album/song covers, playlist local-file artwork and Now Playing art still render when the desktop or Wi-Fi is unavailable. Missing covers retry on the next successful refresh; `disconnect()` clears the cache.
- **Local files in playlists:** desktop-synced (cloud and shared) playlists store local tracks with IDs like `local-<folder-relative path>`. On the phone, `DesktopLibraryStore` maps each `local-<path>` entry to the shared `desktop-*` track (by `localPath`, with an FNV-1a hash fallback matching `local_sync.rs`), hydrates playlist rows/covers with the phone's metadata and artwork, and registers the ID as an alias in `DesktopStreams`. Playback and downloads therefore use the phone's downloaded copy when present, or stream from Monochrome Desktop otherwise; playlist edits keep the `local-<path>` IDs so they still resolve on desktop.
- **Adding local files to playlists:** Local Files track rows have an add-to-playlist button, album sheets have **Add album to playlist**, and a playlist's `…` menu has **Add local files…** with a searchable multi-select picker. Tracks are stored in the portable `local-<path>` form (without desktop URL/token metadata) and sync back to desktop; the track menu for local entries offers Download to iPhone / Remove download instead of cloud actions.
- **Streaming downloads:** the Rust core (`core/src/streams.rs`, `core/src/downloads.rs`) resolves relative `/a/...` stream URLs against the API root and, when an automatic download source fails (e.g. slow/dead Bromine hosts), reports that grant id and retries with `failed=<rid>` so the API can hand out another source; if no alternate exists it retries the original source with a fresh grant (up to 5 attempts). Partial files are dropped before switching sources. The Downloads tab shows the failure reason under failed tracks and its Retry button re-queues them. Tracks the streaming API answers with `NOT_AVAILABLE` (no source at all) cannot be downloaded until the service has them.
- `ios/project.yml` allows local-network HTTP (`NSAppTransportSecurity.NSAllowsArbitraryLoads` + `NSAllowsLocalNetworking`) and updates the local-network usage text.
- `.github/workflows/build-ios-ipa.yml` builds an unsigned IPA on GitHub Actions (`macos-26-intel`, because arm64 runners were capacity-limited; installs XcodeGen from the release zip and the Metal toolchain with `xcodebuild -downloadComponent MetalToolchain`, builds only the device `aarch64-apple-ios` core slice, caches `core/target`, then archives and uploads the `ios-ipa` artifact). The CI release build skips full LTO (`--config profile.release.lto=false`, `codegen-units=16`, `opt-level=2`) so Rust core changes rebuild quickly on the Intel runner, and the cache key hashes `core/Cargo.lock`, `core/Cargo.toml` and `core/src/**/*.rs`.

## Usage

1. Keep Monochrome Desktop open and on the same Wi-Fi as the iPhone.
2. Desktop → **Library → Local Files → Sync with Monochrome for iPhone → Choose Music Folder**. Allow the Windows Firewall prompt the first time.
3. Copy the **Address** (`http://<lan-ip>:48321`) and **Pairing code**.
4. iPhone → **Library → Local Files** → enter both → **Connect**. Albums/songs load; tap an album or Play/Shuffle to stream.

## Updating the iPhone app without losing data

- Install the new IPA **over** the existing Monochrome app with the same sideload tool (SideStore/AltStore/Sideloadly) and the **same Apple ID**. Do **not** delete the old app first. The bundle ID stays `st.monochrome.ios` and each build ships a higher version/build (`MARKETING_VERSION` `1.0.1`, `CFBundleVersion` = CI run number), so iOS treats it as an update and keeps the app's data container.
- Preserved on update: account/session Keychain items, `Application Support/core` (library history, playlists, catalog downloads), `DesktopDownloads` and `DesktopCovers` / `DesktopLibraryStore`'s pairing code and cached library (`desktop-library.json`), and `UserDefaults`.
- Uninstalling the app, or signing the new IPA with a different Apple ID/team or bundle ID, makes iOS delete the old container — data can't be read from another signing identity. For that case, use **Settings → Data → Library Backup / Settings Backup** (JSON export/import) before switching, sign in to restore cloud playlists, and re-enter the desktop pairing code in Local Files to re-download local files.
- Settings → Updates → **Current version** shows `short-version (build)` so you can confirm the update installed.

## Rebuilding

Desktop (Windows, Rust + Tauri):

```powershell
cd C:\Users\woori\OneDrive\Documents\monochromeDESKTOP
$env:LIBCLANG_PATH = 'C:\Users\woori\AppData\Roaming\Python\Python310\site-packages\clang\native'
npx tauri build --no-bundle
# copy src-tauri\target\release\monochromedesktop.exe over
# C:\Users\woori\AppData\Local\Monochrome Desktop\monochromedesktop.exe
```

`web/` is the v2 frontend checkout (`deccomo1/monochrome` branch `v2`); `src-tauri/tauri.conf.json` runs `npm run build:tauri` there instead of bun.

iOS IPA: push to `deccomo1/mobile` branch `desktop-local-sync` to keep the source. GitHub disabled Actions on that fork ("Workflows are not currently being run on this fork due to the scale of GitHub Actions usage"; only the fork's maintainer can re-enable them from its Actions page), so the IPA is built from the public snapshot mirror `https://github.com/deccomo1/mobile-build` branch `desktop-local-sync`: push the current mobile tree there as a fresh snapshot commit, wait for the **Build unsigned iOS IPA** workflow, download the `ios-ipa` artifact, unzip to get `Monochrome-DesktopLocalSync-unsigned.ipa`, then sideload it (SideStore/Sideloadly/AltStore) over the installed Monochrome app.
