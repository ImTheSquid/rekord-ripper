# The macOS App

A native SwiftUI + Metal app laid out like Music: your library and rekordbox
playlists in the sidebar, a fast virtualized track table, a collapsible Beat
Grid & Cue Deck at the top, and an inspector for the selected track(s).

![Rekord Ripper for macOS](macos-app.png)

## Layout & features

- **Beat Grid & Cue Deck (`⌘E`).** 120 Hz Metal 3-band waveform (zoomed detail
  + overview) with Pioneer CDJ `CUE` behavior (`C`), physical scrub audio on
  both detail and overview waveforms, metronome with volume control, constant
  time-density zoom, `Whole Track` / `From Here` grid editing (`Bar 1`, ms/beat
  nudge, BPM, `÷2`/`×2`, dynamic anchors), in-deck PhaseIt v1.0 analysis with
  `Original / PhaseIt` A/B comparison, Quantize (`Q`), Hot Cues `A–H` (`1–8`) in
  Rekordbox colors, Memory Cues (`M`, `◀`/`▶`), and automatic saving with a
  persistent per-track Undo/Redo stack (`⌘Z` / `⇧⌘Z`).
- **Sidebar.** Your whole library, smart collections (`Needs Upgrade`,
  `Unanalysed`, `Missing`, `Suggested Transfers`), Discovery, and your rekordbox
  playlists and folders — with drag-to-reorder and move-to-folder support.
- **Table.** Same query language as the TUI (see [CLI & Search Syntax](cli-and-search.md)),
  narrowing whichever collection or playlist is selected. Right-click for
  **Analyze Beat Grid**, **Analysis Lock → Lock / Unlock**, **Fetch Cover
  Art…**, **Copy / Paste Cover Art**, **Find Better Copies**, and playlist
  actions.
- **Inspector.** Cover art (fetch, replace, copy/paste, or transfer across
  selected or matching tracks), interactive cue strip and cue list, PhaseIt
  beat-grid analysis, better copies with Download or Buy, and twins for copying
  analysis. Multi-selection enables batch PhaseIt analysis, cover art transfer,
  bulk lock/unlock, and analysis copy.
- **Drag and drop.** Drop a track on another to copy its analysis there. Drop an
  audio file on a track to queue it as a better copy of that track. Drop tracks
  on a sidebar playlist to add them, or drag playlists in the sidebar to reorder
  them.
- **Playlists.** Add to Playlist and Remove from Playlist in a track's context
  menu, Delete in a playlist, and Move Up/Down/to Top/to Bottom (`⌥⌘↑`, `⌥⌘↓`,
  with `⇧` for the ends). New Playlist… (`⌘N`, or **+** on the Playlists header)
  makes one at the top level. Right-click a folder to make one inside it, or a
  playlist to reorder, move to a folder, or delete it. See
  [Editing playlists](cli-and-search.md#editing-playlists).
- **Activity (`⌘0`).** Live searches, downloads, cover fetches, the queue, and
  recent history.

Downloads move along on their own: the app imports each one and checks its
fingerprint without a click. **Settings** (`⌘,`) turns that off, and edits
`config.toml`: downloads, search, sources, analysis threads/mode, and the
fingerprint gate. Each change is saved as you make it, keeping the file's
comments. Nothing is imported until **Import downloads into rekordbox** is on.
The Sources tab also saves keys, passwords and cookies to `credentials.toml`,
readable only by you; a saved one is never shown again. Compat levels are edited
in the file.

The app and the TUI both pick up edits to `config.toml` and `credentials.toml`
within a second. A file that no longer loads leaves the previous settings in
place and says which line is wrong.

## Discovery

Open **Discovery** in the sidebar. The badge always shows the full **Wanted**
count, even while searching or viewing Downloaded, Filed or Excluded. In
Preview, open **Settings → Discovery** to set folders and an optional rekordbox
playlist or numbered series prefix. Enter a SoundCloud likes profile, a playlist
URL (`https://soundcloud.com/artist/sets/playlist`, including private playlists
when SoundCloud cookies are configured in **Settings → Sources**), or both.
Settings save on Return, when leaving a field, or when choosing a folder. Use
**Return to Preview** in the same pane to unlock editing while Live is running.
Discovery checks these sources when they change, at launch and on **Sync
Sources**. Each playlist track is saved separately. Removing tracks from the
playlist leaves earlier discoveries intact.

Use **Discovery Actions → Add Music Links** to paste one URL per line. Return
starts another line and Command-Return submits the list. Blank lines and repeats
are skipped. Saved links from the Shortcuts inbox still work.

For file-based intake, choose a dedicated **Music URL inbox** in **Settings →
Discovery** while in Preview. In Live, Discovery checks the folder every five
seconds for UTF-8 `.txt` files, including files already there. After two stable
scans it saves each file's URLs together, then moves the text file to Trash.
That happens when the links are saved, before any music is acquired. Empty or
invalid files stay in place. Clear the folder setting to stop watching.

Source sync and inbox cleanup issues appear in **Activity → Discovery → Sync
history**. They do not display a persistent banner, toast, or red Activity
badge. If inbox cleanup fails, its links are already saved; the text file stays
in place and cleanup retries after five minutes without re-importing the file
during that session. Restarting the app remains safe because links are
deduplicated in the database. Cleanup uses the native macOS Trash API inside
the app process.

**Filed** shows discoveries matched to tracks in your rekordbox collection with
Library's artwork and track columns. With a playlist or numbered prefix set, the
track also needs to belong to that playlist or series.

**Changed** means a previously matched local file needs verification. Select
**Confirm Match** to associate it again; it moves to **Filed** or **Downloaded**.
On macOS volumes with a UUID, disk renumbering after a reboot does not invalidate
matches. Older saved matches recover automatically when the path, file
identifier, size, modification time, and (when filed) Rekordbox track still agree.

In **Wanted**, select one or more tracks and open **Review Acquisition** or
**Review Selected Batch**. In the review sheet, use a row's source menu or
**Apply to Batch**. Expand **Offers and Albums** to choose a specific release or
set a Bandcamp amount. The counts show how many items have an offer from each
source. Switching sources saves the top matching offer. Items already using that
source keep their exact selection, and items without a match stay unchanged.
Check the offers and updated totals before approving in Live.

Review a single or album offer before approving it. With slskd configured, you
can inspect a Soulseek album folder and retry from the tracks already verified.
For Bandcamp, open the cart in your usual browser profile. In **Settings →
Sources**, enter the values of the `identity` and `cart_client_id` cookies from
that same profile. Press Return after pasting each value. Bandcamp keeps a
separate cart for each browser, so refresh the cart cookie here if you clear
site data or switch profiles. In Live, **Approve & Add to Cart** adds eligible
priced digital releases directly to the signed-in cart. Already owned releases
and existing cart entries are skipped. Free or unpriced items need manual
review. Use **Add Approved Releases to Cart…** to retry outstanding approvals.
If the website changes or a price check fails, verify the cart manually before
retrying. **Activity** opens automatically when a cart update finishes. You can
also open it during an update to check progress or stop adding releases. Choose
**View Cart** to finish checkout and download on Bandcamp in the same browser
profile.

Preview leaves your music files and rekordbox library alone. Live resumes when
you reopen Rekord Ripper, waits for rekordbox to close before filing, and moves
verified album ZIPs and expired backups to Trash after filing. Discovery needs
`yt-dlp` for public SoundCloud likes and metadata and FFmpeg for audio checks.
The app bundle includes the Rekord Ripper CLI used by its discovery workers.

## Safety & backups

Batch writes (transfers, batch PhaseIt analysis, imports) go through a review
sheet showing each track before and after. Confirmations the pipeline opens wait
in Activity rather than interrupting you, and post a notification when the app
is in the background. The app refuses to write while rekordbox is running.
**Library** has an override for that, which asks first and resets when the app
quits.

At most one backup of `master.db` is created per session, lazily right before
the first write; sessions with no edits leave no backup behind.

`REKORDBOX_DIR` points the app at a copy of your library, for trying it out:

```bash
REKORDBOX_DIR=/path/to/copy "target/macos/Rekord Ripper.app/Contents/MacOS/RekordRipper"
```

## Building, signing & architecture

Building from source requires Xcode or Command Line Tools (with only Command
Line Tools, the app uses the flat icon rather than the Icon Composer original,
since compiling that takes Xcode's `actool`):

```bash
scripts/build-macos-app.sh
open "target/macos/Rekord Ripper.app"
```

The build signs the app with Alluja LLC's Developer ID when that certificate is
in your keychain (`CODESIGN_IDENTITY` names another), and ad hoc otherwise. A
signed build still needs notarizing before another Mac opens it without asking:
`scripts/release-macos.sh` builds, notarizes, staples, zips, and updates + signs
`updates/appcast.xml`. It reads notarization credentials stored once in the
keychain:

```bash
xcrun notarytool store-credentials alluja-notary \
  --apple-id <apple-id> --team-id Z74U5327X4 --password <app-specific-password>
```

The password is an app-specific one from appleid.apple.com. A profile already
stored for another app on the same team works too: pass `KEYCHAIN_PROFILE`.

The app is a thin layer over `rekord_ripper::session`, which holds everything the
TUI and the app share. `macos/bridge` exposes it to Swift through `swift-bridge`.
The Swift side keeps the session on a serial actor of its own, so writes never
block the window.
