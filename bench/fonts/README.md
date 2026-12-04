# Bench fonts

The font book the benchmarks compile against — the one typst-platform
serves:

- `scan.bin` — the font-scanner scan the runtime hands to `state_new`
  (font *infos* only; the files themselves load lazily through the host
  channel on first use, exactly as in production);
- `files/` — the 18 files that scan refers to (typst's embedded set:
  DejaVu Sans Mono, Libertinus Serif, New Computer Modern / Math / Mono).

Byte-identical to the editor's `tw-fleet/scan.bin` and to the 18 files it
serves from `<backend>/data/fonts`, so a bench exercises the same bytes a
user's document does. Licenses: see `NOTICE`.

`FLEET_FONTS=<dir>` points the bench server at another book with the
same layout.
