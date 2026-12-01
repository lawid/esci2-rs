# Epson image-processing plugins (bring your own)

epsonscan2 ships closed-source helpers for blank-page detection, colour
detection, auto-crop, punch-hole removal, Text Enhance, PDF output and OCR
rotation. They are licensed under the *EPSON END USER SOFTWARE LICENSE
AGREEMENT*: use only with Epson hardware, no redistribution. That's why
nothing from them lives in this repository or in the container image. You
download the bundle yourself and extract the files locally.

## Extract

Download `epsonscan2-bundle-<ver>.<arch>.{deb,rpm}.tar.gz` from
<https://support.epson.net/linux/en/epsonscan2.php>. It must be the same
architecture as the machine that runs the tools. Then:

```sh
esci2-plugins/extract.sh epsonscan2-bundle-6.7.94.0.x86_64.deb.tar.gz
# asks you to accept Epson's licence (or pass --accept-eula)
# → ~/.local/share/esci2/epson-plugins   (--dest DIR to change, --force to replace)

# or, for the container: into the Podman volume esci2_plugins (--volume=NAME to change)
esci2-plugins/extract.sh --volume epsonscan2-bundle-6.7.94.0.x86_64.deb.tar.gz
```

With `--volume` the files are staged and self-tested on the host, then
imported with `podman volume import`. The quadlet mounts that volume read-only
at `/plugins`. `--force` removes and recreates the volume, so stop the
container first.

Inputs can be mixed:
- a bundle tarball
- the individual `epsonscan2-non-free-plugin*.deb/.rpm` and core
  `epsonscan2*.deb/.rpm` packages
- an unpacked tree
- an installed system, e.g. `extract.sh /`

Files are found by name, not by package layout, so a repackaged or
reorganised future release should still work. The core package provides the
per-model `.dti` files that `dtrplugin` needs. Unpacking needs `bsdtar`
(libarchive), or `ar`/`rpm2cpio`.

After copying, the script runs `dtrplugin` once on a synthetic white page and
records the result in `MANIFEST` (`selftest=ok …`). It exits non-zero if the
plugin doesn't answer as expected: wrong architecture, missing libraries, or
a changed interface.

**No extraction needed if epsonscan2 is installed.** `esci2-scan` also looks
for the plugins in `/usr/lib/x86_64-linux-gnu/epsonscan2`,
`/usr/lib/epsonscan2`, `/usr/lib64/epsonscan2` (`non-free-exec/` plus
`Resources/Models/`). There, product names like `DS-80W` are resolved from
Epson's own model JSON files.

Layout: `bin/` (plugins + libraries), `models/<MODEL>/<MODEL>.dti`,
`ocr/` (engine, libraries, dictionaries), `obr/` (barcodes), `COPYING.EPSON`,
and `MANIFEST` (versions + sha256).

Runtime needs: glibc ≥ 2.15 and libstdc++. That's fine on Arch, Debian and
Fedora, but **not on Alpine/musl**. The OCR engine hard-codes
`/usr/share/epsonscan2-ocr/ocr` for its dictionaries. Bind-mount
`DEST/ocr` there if you want auto-rotation.

## Verified call formats

Taken from epsonscan2's GPL wrappers (`Controller/Src/Filter/DTR.cpp`).
Input is raw interleaved pixels, 8 bits per sample, no header. The result is
the exit code.

```text
dtrplugin MODEL_ID DTI ACTION BG_R BG_G BG_B BG_RANGE CARRIER IN W H SPP BPS DPI OUT LEVEL LIBESDTR
  MODEL_ID  hex model id as decimal (DS-80W: ES0180 → 0x0180 = 384)
  ACTION    0 document location (auto-crop) · 1 blank page · 2 colour type · 3 punch holes
  OUT       output file, or "none" for judgements
  LEVEL     blank-page sensitivity in percent (epsonscan2 default ≈ 10)
exit codes: 10 blank · 11 not blank · 20 colour · 21 black & white · 22 grey · 1 error
```

Checked against the 6.7.94 / plugin 1.0.0.7 x86_64 build with DS-80W scans:
text pages → 11, an empty sheet → 10, a colour page → 20, a black-and-white
page → 21.

## How often do they change?

Comparison of plugin 1.0.0.6 (bundle 6.7.80.0, Oct 2024) with 1.0.0.7
(bundle 6.7.94.0, Nov 2026), x86_64:

| file | change |
|---|---|
| `libesdtr.so`, `libdde6.so`, `libimf6.so`, `EsDDE.prm`, `EsImfl.prm` | **byte-identical**: the image algorithms didn't change in two years |
| `libesimp2.so` | identical code; only an embedded data/version block differs |
| `dtrplugin`, `ddeplugin` | rebuilt with the same compiler (GCC 4.8.4); identical strings and imports, about 200 bytes more code |
| `models/*/*.dti` | all 344 shared models identical (incl. `ES0180`); new release only adds models |
| `pdfplugin`, `libpdflib.so`, `libbarcoderecognizer.so` | new in 1.0.0.7's x86_64 build |

Running both `dtrplugin` builds on the same DS-80W scan gave identical
verdicts (blank / not blank / colour), and the crop and punch-hole outputs
were byte-identical. Either version works with the tools here, and the call
format is stable. It's dictated by epsonscan2's GPL wrapper (`DTR.cpp`).

## Using them

`esci2-scan` drives these plugins:
`--skip-blank`, `--auto-color`, `--crop` and `--punch-holes`, either while
scanning or with `esci2-scan process FILE…` on existing scans. While scanning, the
crop and punch-hole background is the level the scanner itself measures
(`INFO #ADF BGLF/BGLB`), converted like epsonscan2 does. `esci2-daemon`
takes the same options to process every button-press batch, and
`esci2-container/Containerfile` builds a glibc container image for it, with this
volume mounted read-only at `/plugins`. See the main README. The extract script also writes `models/index.tsv`
(model → product names) so `--model DS-80W` works.
