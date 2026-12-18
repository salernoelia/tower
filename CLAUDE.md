# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
cargo build                  # debug build
cargo build --release        # release build
cargo run                    # run GUI app
cargo run -- <file_path>     # run GUI with file loaded
cargo run -- --csv <file>    # dump metadata as CSV to stdout
cargo run -- --json <file>   # dump metadata as JSON to stdout
cargo run -- --md <file>     # dump metadata as Markdown to stdout
cargo test                   # run test suite
```

## Architecture

Single-binary pure Rust desktop app (`egui` / `eframe`): a minimal image browser (grid + filmstrip, reorder, group rename, batch edits) with the full metadata inspector in the sidebar. Entry point: `src/main.rs` (CLI dumps + GUI).

| Module | Role |
|---|---|
| `app.rs` | `TowerApp`: top bar, grid, filmstrip viewer, sidebar, dialogs, undo stack, keyboard |
| `app/script.rs` | Debug-only UI script (`TOWER_SCRIPT=...`) used to verify the UI and capture window screenshots |
| `library.rs` | Open folder: items in custom order, selection-independent ratings, per-folder store in config dir |
| `loader.rs` | Worker pool: EXIF summaries, disk-cached thumbnails (`~/Library/Caches/tower/thumbs`), full previews |
| `exif_edit.rs` | TIFF/EXIF walker and fixed-size in-place patches (orientation, dates, GPS scrub) for JPEG/PNG/TIFF/RAF |
| `faces.rs` | Local face / smile / closed-eye detection via Core Image `CIDetector` (macOS), background indexer; results cached per folder |
| `raw.rs` | Embedded JPEG preview extraction for RAF and TIFF-based RAW |
| `ops.rs` | Group rename (two-phase, sidecars), time shift, lossless rotate, trash and restore |
| `exporter.rs` | Resized export with metadata modes, reveal/open helpers |
| `contact_sheet.rs` | PDF contact sheet via `lopdf` |
| `theme.rs` | System UI font and monochrome light/dark visuals |
| `metadata/*` | Generic per-format metadata extractors (images, PDF, office, audio, video, archives, binaries, text, fonts) |
| `config.rs` | App config; `TOWER_CONFIG_DIR` overrides the location |
| `updater.rs` | GitHub release self-updater |

UI check without touching your config:

```bash
TOWER_CONFIG_DIR=/tmp/tower-cfg TOWER_SCRIPT="wait:3000;select:0-3;shot:/tmp/grid.png;view:film;wait:1500;shot:/tmp/film.png;quit" cargo run -- <folder>
```

Real-file tests (ignored by default): `TOWER_SAMPLES=<dir with RAF/JPG/TIF> cargo test -- --ignored`.
