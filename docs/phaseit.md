# Beat-Grid Analysis (PhaseIt)

`analyze` runs [PhaseIt v1.0](https://huggingface.co/Alluja-LLC/PhaseIt)
([source](https://github.com/Alluja-LLC/PhaseIt)) — a whole-song continuous
metrical phase-field beat-grid model — in pure Rust (`symphonia` + `rubato` +
`rustfft` + ONNX Runtime) and writes Rekordbox `PQTZ` beat grids into
`ANLZ0000.DAT` and `master.db`.

On first run, `analyze` downloads `phaseit-v1.0.0.onnx` (~82 MB) from
HuggingFace into Rekord Ripper's data directory and verifies its SHA-256 digest.
Pass `--model <PATH>` to use a local ONNX file instead.

```bash
# Analyze a standalone audio file (no Rekordbox database required)
rekord-ripper analyze --file track.flac
rekord-ripper analyze --file track.mp3 --mode constant --json

# Dry-run on Rekordbox tracks matching a query or track ID
rekord-ripper analyze 'p:"new tunes" is:local'
rekord-ripper analyze 12345678 --mode auto

# Write beat grids to ANLZ0000.DAT and master.db, locking each written grid
rekord-ripper analyze 'p:"new tunes" is:local' --apply --lock
```

## Safety & decoding modes

Safety defaults match the rest of the CLI:

- **Dry-run by default.** Pass `--apply` to write; Rekordbox must be closed and
  `master.db` is backed up before the batch transaction commits.
- **Locked tracks are skipped by default.** Tracks with `Analysed & 0x80 != 0`
  are left untouched unless `--include-locked` is passed.
- **Lossless ANLZ patching.** Existing `ANLZ0000.DAT` sections (`PPTH`, `PVBR`,
  `PWAV`, `PWV2`, `PCOB`, etc.) are preserved byte-for-byte while `PQTZ` is
  replaced atomically (and stale `PQT2` is stripped from sibling `ANLZ0000.EXT`);
  unanalyzed tracks receive a minimal valid `PMAI` container (`PPTH` + `PQTZ`).
- **Decoding modes (`--mode`).** `auto` (default) picks constant,
  piecewise-constant at detected tempo/splice anchors, or elasticity-gated RTS
  Kalman PLL per segment; `constant` forces a single constant BPM; `elastic`
  forces RTS Kalman tracking.

## Exporting grids for training/evaluation

`export-grids` exports Rekordbox `PQTZ` beat grids and `djmdCue` markers as
JSONL (read-only) for dataset preparation:

```bash
rekord-ripper export-grids --out grids.jsonl
rekord-ripper export-grids --include-unlocked --query 'p:"setlist"' --out setlist.jsonl
```
