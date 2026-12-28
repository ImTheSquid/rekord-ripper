# Terminal UI, CLI & Search Syntax

`rekord-ripper tui` opens the terminal UI. `rekord-ripper cp` copies analysis
manually, `rekord-ripper auto` copies automatically, and `rekord-ripper dump`
prints the database. Run any subcommand with `--help` for full options.

https://github.com/user-attachments/assets/0c9d8a70-0058-4870-9988-0bb712931234

## Searching your library

Every `/` box in the TUI, the search bar in the macOS app, and `rekord-ripper
dump` accept the same query syntax, which follows the usual web-search
conventions.

```
burial untrue           both words, anywhere, in any order
"burial untrue"         the words adjacent, in that order
burial -remix           has burial, does not have remix
burial OR zomby         either one (| works too)
p:jn4                   tracks in the JN4 playlist
p:"jack night"          quote a name with spaces (playlist: is the long form)
is:stream               keywords, listed below
bpm:120-130             numbers, listed below
p:jn4 burial -is:flac   mix freely — terms are ANDed, OR binds tighter
```

Two differences from a web search engine:

- Every term matches as a **substring**, not a whole word. These boxes filter as
  you type, so `buri` narrows before `burial` is finished.
- There is no ranking. A filter either keeps a row or drops it.

### Keywords

`is:`, `has:` and `type:` are interchangeable spellings of one vocabulary.

| keyword | matches |
| --- | --- |
| `is:local` | rekordbox has a file path for it |
| `is:cloud` | Cloud Library Sync owns it — a real file, not necessarily downloaded here |
| `is:stream` | a SoundCloud / Spotify / Apple Music / Beatport link, with no file behind it |
| `is:present` / `is:missing` | whether that file is actually on this machine |
| `is:lossless` / `is:lossy` | what you have, when you have a file |
| `type:flac` etc. | `mp3` `m4a` `flac` `aiff` `wav` |
| `has:cues` | the track already has cue points |
| `is:locked` | the lock bit is set |

The three origins are mutually exclusive, so `-is:stream` selects tracks with a
file of any kind, here or in the cloud. Streaming rows carry no format keyword:
`is:lossy` means a lossy file is present locally.

`present` / `missing` is a separate axis, and only local rows carry it. A cloud
path is relative to a sync root this tool cannot locate, and a stream has no
file, so neither is tagged. A path belonging to another machine — `C:/…` from a
synced Windows library, or another user's `/Users/…` — counts as missing,
because this machine cannot open it. The check runs once per load and takes
under a millisecond for a few thousand tracks. A file deleted behind
rekordbox's back appears as missing after `R`.

Further examples:

```
p:"jn next" is:stream        everything in the next gig that is still a stream
p:"jn next" is:lossy         …and everything that is only a 128k rip
is:local is:missing          entries whose file moved or was deleted
```

`shop --match` takes the same query and shops for everything it selects:

```bash
rekord-ripper shop --match 'p:"jn next" is:stream'
```

It prints the selection before searching anything, and refuses to run past
`--match-max` (25 by default). Each track is a fan-out across every backend, so
25 tracks take about a minute and 2500 hit a rate limit.

### Numbers

`bpm:` and `len:` (or `length:`) take a value, a comparison, or a span.

```
bpm:128                 128-something — 128.02 counts, 129.00 does not
bpm:128.5               more digits, a narrower band
bpm:>=128  bpm:<130     comparisons
bpm:120-130             a span, inclusive at both ends (120..130 too)
len:210  len:3:30  len:3m30s     the same duration, three ways
len:3m                  three-something minutes
len:>6m  len:3m-6m      comparisons and spans of duration
```

A bare number matches to the precision written. An analysed BPM is rarely
exactly 128.00, so `bpm:128` covers 128.00 to 128.99. A comparison or span
means exactly the number written: `len:>6m` is "longer than six minutes", not
"longer than six-something minutes".

A track with no BPM matches no `bpm:` term, so `-bpm:>100` keeps the unanalysed
ones. Excluding a property does not drop the rows that lack it.

### Playlists

Playlist names match against the case-insensitive folder-qualified path, so
`p:"jack night"` also matches every playlist inside a folder of that name.
Smart playlists store their membership as a query rekordbox evaluates rather
than as rows, so they never match.

From the shell, an excluded term's leading `-` is claimed by the flag parser.
Put the query after a `--`:

```bash
rekord-ripper dump --limit 5 -- p:"jack night" is:stream -remix
```

An all-digit query is an exact track ID, not a search.

## Editing playlists

`playlist` adds tracks to a rekordbox playlist, removes them, moves them, and
creates or deletes playlists:

```bash
rekord-ripper playlist list
rekord-ripper playlist show "jn next"
rekord-ripper playlist create "friday" --apply
rekord-ripper playlist create "warm up" --in "sets" --apply
rekord-ripper playlist add "jn next" --apply -- p:"inbox" is:lossless
rekord-ripper playlist move "jn next" burial --to 3 --apply
rekord-ripper playlist remove "jn next" --apply -- -is:lossless
rekord-ripper playlist delete "jn next" --apply                # its tracks stay in the library
rekord-ripper playlist undo --apply                           # newest first, one per run
```

A track already in the playlist is skipped rather than added twice. Removing a
track removes every copy of it. Folders and smart playlists cannot be edited or
deleted here: a folder holds playlists, and rekordbox fills a smart playlist
from its rules. Undoing a delete makes the playlist again in the same place with
the same tracks, under a new ID.

Each edit writes what rekordbox 7 was measured writing for the same edit. A
removed entry is marked deleted rather than erased, and the rest are renumbered.
A new playlist goes at the top of its folder. Every changed row is flagged for
sync, and the playlist's entry in `masterPlaylists6.xml` is created or updated.
On a cloud-synced library, the edit reaches your other devices like one made in
rekordbox. Backups include `masterPlaylists6.xml`.

In the app, an edit applies at once with no review sheet, since it changes no
track data. Its notice has an Undo button. The app still refuses while rekordbox
is running, and backs up `master.db` before its first edit of the session. Moves
need the playlist in its own order, so they are off while the table is sorted or
searched. Opening a playlist puts it back in its own order.

## Playlists that still hold the stream

Downloading a track and transferring its analysis leaves the streaming row in
every playlist it was in. A USB stick cannot play a stream, so the export
carries a copy that fails on the player. `relink` swaps those playlist entries
to the downloaded copy:

```bash
rekord-ripper relink                  # dry-run: every pair, and where it swaps
rekord-ripper relink --apply
rekord-ripper relink --undo --apply   # reverses the most recent relink
```

A stream and a file count as the same track only when the title and artist are
identical (brackets included, so a remix never matches its original) and their
lengths are within two seconds. The file must be on this machine or synced
through the cloud. A stream with two such files is skipped and reported. Each
entry is edited in place, so its position in the playlist is kept. A playlist
that already holds the file keeps its stream entry for you to remove, because
swapping it would list the track twice.
