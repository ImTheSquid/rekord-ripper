# Library Maintenance

## Creating rekordbox rows directly

`rekord-ripper import` writes the `djmdContent` row itself, so a downloaded file
appears in your collection without dragging it into rekordbox. With
`--src-track-id` it also runs the fingerprint-gated transfer in the same
command:

```bash
rekord-ripper pending --apply --import                     # the whole download queue
rekord-ripper import "new.flac"                            # dry-run: shows every value
rekord-ripper import "new.flac" --src-track-id 12345678 --apply
rekord-ripper import --undo 3052064790 --apply             # changed your mind
```

It reads the file's embedded tags and reuses existing artist/album/genre rows
rather than duplicating them. Three gates stand in front of it: the config key
`insert_content_rows` (off by default), `--apply`, and a confirmation showing
the full row. The same running-rekordbox refusal and automatic backup as `cp`
also apply.

Undo is a tombstone (`rb_local_deleted = 1` with a USN bump), not a delete,
because on a cloud-synced library a hard delete would leave your other devices
holding a row for a file they do not have. Every insert also writes an
`<backup>.inserted.json` note next to the backup so it can be undone later.

`cp` already inserts rows into five tables and clears `rb_local_synced`, so it
has always written rows your cloud agent pushes. What is new here is that a
track row points at a file, so under Cloud Library Sync rekordbox may upload
that audio and rewrite `FolderPath`.

`REKORDBOX_DIR` overrides the rekordbox directory, which is how the write paths
are tested against a copy of `master.db` rather than the real thing.

## Cover art

Rekordbox keeps art as a file under `share/PIONEER/Artwork/` and stores the path
on the track row (`djmdContent.ImagePath`), keyed on the row's own UUID. There
is no artwork table — `imageFile` is cloud-sync bookkeeping and stays empty.
Three copies are written per track: the source capped to 800px, plus a 240px and
an 80px thumbnail, which is what rekordbox's own cache holds.

A download gets its cover automatically. `import` then takes it out of the file,
so nothing extra is needed. `rekord-ripper artwork` backfills rows that predate
this:

```bash
rekord-ripper artwork                          # dry-run: what the files can supply
rekord-ripper artwork --apply
rekord-ripper artwork --from-sources --limit 5 # also search the backends, on 5 tracks
rekord-ripper artwork --from-sources --apply --match 'p:"jn next"'
```

Without `--from-sources` it only uses what is already on disk: a cover embedded
in the file, or a sidecar a download left beside it. That is free and certain.

`--from-sources` handles the rest by searching the enabled backends — one search
per track — and taking the art off the best match. Bandcamp and SoundCloud both
return an artwork URL in their search results, so no extra request is needed;
Soulseek cannot help here, because its art is a queued transfer per track (use
`fetch_folder_image` at download time instead).

Matches are scored 0–100 on title, artist and duration, and split in two:

- **80 or above** applies in bulk. That needs an exact title *and* the artist or
  the duration to agree. Pass `--auto-score 90` to insist the artist agrees too.
- **Below that** is shown to you one at a time, with the cover drawn in the
  terminal where it supports inline images (Kitty protocol for Ghostty, kitty,
  WezTerm and Konsole; `OSC 1337` for iTerm2; otherwise the URL is printed).
  Answer `y`, `n`, `a` for all remaining, or `q` to stop. `--min-score` sets the
  floor worth showing at all.
- `-y` skips the review entirely rather than accepting it blind.

Everything is a dry-run until `--apply`, and the review runs before any write,
so quitting half way leaves the database untouched.

The cover is embedded in the file as well as given to rekordbox, which changes
the file's size — so `FileSize` on the row is corrected in the same transaction,
and tracks with a queued analysis transfer are skipped, since rewriting the file
would expire the pairing. A FLAC keeps every other metadata block, its seek
table included.

**A rewritten file has to come off the USB stick first.** Rekordbox exports a
changed file as a second copy (`name-1.m4a`) and keeps the first, so the player
lists the track twice and the old copy still loads. Delete every copy of those
tracks from the stick in rekordbox (or reformat the stick), then export again.

## Compatibility levels

Rekordbox plays files the players you export to cannot: no FLAC or ALAC on a
CDJ-2000NXS, nothing above 48 kHz on most of them, no 32-bit or float PCM on
any. `compat` converts what a level cannot play and points the existing track
row at the new file. The track ID stays the same, so cues, beat grid,
playlists and play history carry over, and the next USB export copies the
playable file.

```bash
rekord-ripper compat --levels                         # what each level allows
rekord-ripper compat --level legacy                   # dry-run over every local track
rekord-ripper compat --level legacy --match 'p:"jn next"' --apply
rekord-ripper compat --level legacy --allow-lossy --apply
rekord-ripper compat --undo 12345678 --apply          # back to the original file
```

| level | plays | players |
| --- | --- | --- |
| `legacy` | MP3, AAC, WAV, AIFF · 44.1/48 kHz · 16/24-bit | CDJ-2000, CDJ-2000NXS, CDJ-900, CDJ-900NXS, CDJ-850, CDJ-350, XDJ-1000, XDJ-700, XDJ-RX, XDJ-RX2 |
| `flac48` | adds FLAC · 44.1/48 kHz · 16/24-bit | XDJ-1000MK2, XDJ-RX3, XDJ-XZ |
| `nxs2` | adds FLAC, ALAC · 44.1–96 kHz · 16/24-bit | CDJ-2000NXS2, CDJ-3000, OPUS-QUAD |

Each row comes from the playable-formats table in the players' operating
instructions, e.g. the
[CDJ-2000NXS](https://downloads.support.alphatheta.com/manuals/dj-players/CDJ-2000NXS/CDJ-2000NXS_DRI1052_manual.pdf),
[XDJ-1000MK2](https://downloads.support.alphatheta.com/manuals/XDJ_1000MK2_DRI1396B_manual.pdf),
[XDJ-XZ](https://downloads.support.alphatheta.com/manuals/XDJ_XZ_DRI1625B_manual.pdf)
and [CDJ-3000](https://downloads.support.alphatheta.com/manuals/dj-players/CDJ-3000/CDJ-3000_DRI1586A_manual.pdf)
manuals.

Your own levels go in `config.toml`. A level with a built-in's name replaces it:

```toml
[compat]
default_level = "legacy"

[compat.levels.my-booth]
codecs = ["mp3", "aac", "aiff", "wav"]
sample_rates = [44100, 48000]
bit_depths = [16, 24]
```

What a track becomes:

- **Lossless** (FLAC, ALAC, WAV, AIFF) becomes **AIFF**, which carries tags and
  cover art where WAV cannot. Rate and depth are kept where the level allows
  them. Otherwise they come down within the same family (88.2 → 44.1, 96 → 48
  kHz; 32-bit or float → 24), with dither only when reducing to 16-bit.
- **Lossy** (MP3, AAC) that the level cannot play is skipped unless you pass
  `--allow-lossy`. With it, the track is re-encoded as 320k CBR MP3.
- Streams, missing files, and files with a queued analysis transfer are left
  alone. Cloud Library Sync rows are too, unless you pass `--include-cloud`.

The converted file is written beside the original as `<name>.aiff`. If that name
is taken, it becomes `<name> [<level>].aiff`. Before the row moves, every
conversion is decoded and cross-correlated against its source. It must come out
in the planned format, the same length to within 50 ms, and shifted by no more
than 1 ms. Each row is committed as its file lands, so an interrupted run
leaves every finished track consistent. The run stops if rekordbox is opened
while it is going.

Originals are never touched, so undo is cheap. Each conversion writes a note
beside the backup, and `--undo` points the row back at the original.

Two limits:

- The row's ANLZ files still name the original path inside them, as after a
  `cp`. The grid and waveform remain correct because the audio timeline is
  unchanged.
- An MP3 made from a lossless track has cues that carry no MPEG frame offsets,
  and the alignment check sees the file the way ffmpeg decodes it. Load one
  `--allow-lossy` result in rekordbox and on a player before converting a crate
  that way.

Restart rekordbox after a run. On any USB stick that already holds converted
tracks, delete every copy of those tracks in rekordbox (or reformat the stick),
then export again.

### Cloud Library Sync rows

A cloud row's `FolderPath` (`/contents_…/artist/album/file`) is relative to the
sync folder. Rekordbox records only the Dropbox folder, as `DropboxSharingPath`
in `rekordbox3.settings`, and the files sit in its `rekordbox` subfolder.
`--include-cloud` resolves rows through it:

```bash
rekord-ripper compat --level nxs2 --include-cloud                 # dry-run
rekord-ripper compat --level nxs2 --include-cloud --match '…' --limit 1 --apply
```

The converted file is written beside the original inside the sync folder, so
Dropbox uploads it. The row is repointed the same way as a local one, and the
edit syncs to every device on the library. Each row's `rb_file_id` is cleared
because it names the old file; undo puts it back.

Convert one track first and check it on this machine, on a second synced device,
and on a player before running a whole crate. Files Dropbox holds only as online
placeholders are skipped. `repair` resolves cloud rows the same way.

## Checking files before a gig

`check` reads every file in full and reports what will go wrong on a player:

```bash
rekord-ripper check --level nxs2 --include-cloud        # the library
rekord-ripper check --level nxs2 --path /Volumes/STICK/Contents
rekord-ripper check --include-cloud --apply             # add missing seek tables
```

- **Damaged audio.** FLAC frames are checked against their CRCs, which names the
  second the damage starts. Every other format is decoded by ffmpeg.
- **Unplayable at the level**, the same test `compat` applies.
- **FLACs with no seek table.** Without one the player scans the file to reach a
  cue. `--apply` adds a point every ten seconds inside the file's padding, so
  its size, timestamp and audio offsets stay unchanged.

An exported stick holds byte-identical copies, so `--path <stick>/Contents
--apply` fixes them there too and no export is needed. Files starting with `.`,
such as macOS's `._` resource forks, are skipped.
