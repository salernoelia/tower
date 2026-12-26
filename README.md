# Tower

<div align="center">
  <img src="icon.png" width="140" alt="Tower" style="border-radius: 22%" />
  <p><em>A small, fast image browser for sorting, renaming and inspecting shoots</em></p>
</div>

Grid or filmstrip, drag to reorder, group rename, shift capture time, rotate, rate, export, contact sheet and full metadata in the sidebar. Edits are lossless and undoable. Reads JPEG, PNG, TIFF, WebP and RAW (RAF, DNG, CR2, NEF, ARW and more) through the embedded preview.

```bash
tower ~/Pictures/shoot      # open a folder
tower --json photo.jpg      # metadata to stdout (also --csv, --md)
```

Builds are on the [releases page](https://github.com/salernoelia/tower/releases), or `cargo build --release`.

## License

MIT
