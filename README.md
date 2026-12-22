<p align="center">
  <img src="app-icon.svg" width="96" alt="Vista logo" />
</p>

<h1 align="center">Vista</h1>

<p align="center">
  A light, ad-free YouTube app for Android.<br />
  No account, no tracking: your subscriptions and history stay on your phone.
</p>

<p align="center">
  <a href="https://github.com/OctaBn/Vista-app/releases/latest"><b>Download for Android</b></a>
  ·
  <a href="#features">Features</a>
  ·
  <a href="#how-it-works">How it works</a>
</p>

---

## Features

**Watching**
- Videos play in Android's own player, with fullscreen, picture-in-picture and background play (sound only, with the screen off).
- SponsorBlock skips sponsors, intros and the like, as you choose. Turn off all categories to skip the lookup entirely.
- Dislike counts from Return YouTube Dislike.
- Chapters, comments, a queue with autoplay, speed and quality, and a sleep timer.
- Drag the video down to shrink it into the mini player and keep browsing, as in YouTube.
- Videos start in a few seconds, and sooner when Vista got them ready ahead.

**Finding videos**
- Home recommends videos from what you watch, search and subscribe to, made on your phone. Topic chips (Gaming, News, Music…) narrow it down.
- "Not interested" keeps a video or a whole channel out of your recommendations.
- Search with YouTube's suggestions and your recent searches; paste or share a YouTube link to open it.

**Your stuff**
- Subscriptions without an account, or imported from Google Takeout, with notifications for new videos.
- Watch later, your own playlists and saved YouTube ones, history with where you stopped, and downloads for watching offline that keep going in the background and carry on after a lost connection.
- A backup every week in Downloads → Vista backups, and restore any time.
- Updates itself from this repository's releases.

## Install

Download the APK from the [latest release](https://github.com/OctaBn/Vista-app/releases/latest) and open it on your phone (Android 7 or newer; Android asks to allow installing from your browser or file manager the first time). After that, Vista finds new versions by itself: Settings → App → Check for updates.

## How it works

Vista is built with [Tauri 2](https://tauri.app): a Rust core and a plain TypeScript page, plus a small Kotlin plugin for Android. Streams always come from [yt-dlp](https://github.com/yt-dlp/yt-dlp), which runs inside the app through [youtubedl-android](https://github.com/yausername/youtubedl-android) (with its own Python and QuickJS). For playback, Vista asks yt-dlp for the available streams, headers, duration, chapters and live status. Search, video and channel pages come from YouTube's web API, and the subscriptions feed from YouTube's public RSS feeds. The details are in the source: `src-tauri/src` (Rust), `src` (the page) and `src-tauri/android-plugin` (Kotlin).

Android bundles the [OctaBn yt-dlp fork](https://github.com/OctaBn/yt-dlp) based on 2026.12.12. The Python worker loads YouTube in the background at launch and exits after ten idle minutes. With **Prepare videos ahead** enabled, Vista prepares the next queued video or autoplay pick. On unmetered connections it also prepares the first search result. Preparing stops at the first failure, so it never adds lookups while YouTube is refusing them. Concurrent lookups share the work of preparing a new player script. For YouTube players with the 001 suffix, Vista requests the smaller embed ES6 script through yt-dlp and retries with the default script if stream extraction fails. Playback and downloads share pending lookups. Before using what a lookup found, Vista asks YouTube for the first bytes: if the links are refused, it looks the video up again with yt-dlp's default clients, then with the official copy, and it stops as soon as YouTube asks for verification. The app keeps up to 64 resolved streams in memory and refreshes them after three hours or a minute before a known URL expiry, whichever comes first. Live results expire after 90 seconds.

For each video the fork asks YouTube's quick `visionos` player first, and `tv_samsung` only when that has nothing to play (or for livestreams). That is the fork's `stop_when_playable` option. Livestreams play from their HLS playlist, and so do streams that just ended, until YouTube has processed them into normal videos. Downloads hold still while a video loads.

The fork always goes first. Beside it the app keeps the official yt-dlp as a backup: about half a minute after launch, and then once a day while the app runs on an unmetered connection, it looks for a newer stable release on GitHub. Temporary failures are retried after one to six hours. It downloads only from yt-dlp's own releases, checks the file against the release's SHA-256 list (and GitHub's own checksum), makes sure it runs on the phone, and only then puts it in use, keeping the copy before it until the next update. When the fork can't read a video because YouTube changed something (not for network trouble, sign-in or bot checks, or a video that's gone), that one lookup runs once more with the official copy, in a Python of its own and with its own cache. The next lookup starts with the fork again. The About line in Settings shows the backup's version and which copy answered the last video (`ytdlp/official.rs`).

The fork updates with the app. To refresh it, build the fork's CPython 3.12 Android archive with `devscripts/make_android.py`, replace `src-tauri/android-plugin/android/src/main/res/raw/ytdlp` and update the SHA-256 in `VistaPlugin.kt`. The plugin checks the installed copy at startup so an older download cannot override the bundled version.

### Building

Requirements: Rust, Node.js 18+, the [Tauri prerequisites](https://tauri.app/start/prerequisites/) and the Android SDK and NDK.

```bash
npm install
node scripts/android.mjs build --apk --debug --target aarch64
```

The desktop build (`npx tauri dev`) is only for testing.

### Publishing updates

Build the signed APK with `node scripts/release.mjs <version>`. Once the matching code is on `main`, run `node scripts/publish.mjs <version> <notes.md>` from that commit. The script creates a GitHub release for the commit and attaches the APK. Phones use the release notes when offering the update.

## License

GPL-3.0 (youtubedl-android is GPL-3.0). See [LICENSE](LICENSE). The Inter font is under the SIL Open Font License (`src/fonts/OFL.txt`).

Streaming YouTube without its official player goes against YouTube's Terms of Service. This project is for personal and educational use.
