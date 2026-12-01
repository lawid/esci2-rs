# esci2-rs

A Rust implementation of Epson's network scan protocol: the IS transport on
TCP 1865, carrying ESC/I-2. The protocol itself is described in
[`PROTOCOL.md`](PROTOCOL.md).

> **Unofficial.** esci2-rs is an independent project. It is not made,
> endorsed, supported or affiliated with Seiko Epson Corporation or any of its
> subsidiaries. For official software and support, use Epson's own
> [Epson Scan 2](https://support.epson.net/linux/en/epsonscan2.php). See
> [Acknowledgements and trademarks](#acknowledgements-and-trademarks).

## Layout

A Cargo workspace with four packages, plus files for running them:

| path | package | binaries | purpose |
|---|---|---|---|
| `esci2/` | `esci2` | | the protocol library: IS transport, ESC/I-2, scan loop, config file, page files, PDF writer, fake scanner for tests |
| `esci2-scan/` | `esci2-scan` | `esci2-scan` | one-shot CLI: info, status, event listener, scan, post-processing, PDF |
| `esci2-daemon/` | `esci2-daemon` | `esci2-daemon` | daemon: waits for the scanner, holds a session and scans whenever the panel **Scan** button is pressed |
| `esci2-tui/` | `esci2-tui` | `esci2-tui` | interactive terminal front-end, also edits the daemon's config |
| `esci2-plugins/` | | | the Epson plugin extractor (`extract.sh`) and plugin notes |
| `esci2-systemd/` | | | systemd user unit (recommended) |
| `esci2-container/` | | | `Containerfile` and Podman quadlets for `esci2-daemon` |

## Quick start

The recommended setup runs the binaries directly, with `esci2-daemon` as a
sandboxed systemd user service. A [container](#container-rootless-podman) is
the alternative for NAS boxes and hosts where Epson's glibc plugins won't run.

```sh
# 1. build and install (or unpack a release binary into ~/.cargo/bin)
cargo install --path esci2-daemon
cargo install --path esci2-tui
cargo install --path esci2-scan          # optional one-shot CLI

# 2. optional: Epson's plugins for blank-page skip, auto colour, crop, punch holes.
#    Download your own epsonscan2-bundle-<ver>.x86_64.deb.tar.gz from
#    https://support.epson.net/linux/en/epsonscan2.php, then:
esci2-plugins/extract.sh epsonscan2-bundle-<ver>.x86_64.deb.tar.gz
#    → ~/.local/share/esci2/epson-plugins

# 3. configure: scanner address, scan settings, post-processing
esci2-tui --daemon

# 4. run it as a service
mkdir -p ~/Scans ~/.config/systemd/user
cp esci2-systemd/esci2-daemon.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now esci2-daemon
journalctl --user -u esci2-daemon -f
```

Press **Scan** on the scanner; each batch lands in its own folder under `~/Scans`.

## Building

Needs a stable Rust toolchain (`rustup` or your distro's `rust` package).
`esci2`, `esci2-scan` and `esci2-daemon` need nothing outside the standard
library by default; `esci2-tui` uses `ratatui`.

```sh
cargo build --release                  # everything, binaries in target/release/
cargo build --release -p esci2-daemon  # or just one package
cargo install --path esci2-scan        # install esci2-scan to ~/.cargo/bin
cargo install --path esci2-daemon      # install esci2-daemon
cargo install --path esci2-tui         # install esci2-tui
```

**Post-processing** (blank-page skipping, auto colour, crop and punch-hole
removal with Epson's plugins, see [below](#post-processing-epson-plugins)) is
always built in. The plugins themselves aren't part of the build: they're
looked up at runtime when a post-processing option is used. If they're
missing, `esci2-scan` fails with a message saying where it looked, and
`esci2-daemon` logs it and keeps the pages as scanned.

**Prebuilt binaries:** tagging `v*` makes CI attach static (musl) binaries
for x86_64 and aarch64 to a GitHub release.

### Tests

```sh
cargo test --workspace
```

No scanner is needed. `esci2::mock` (feature `mock`) is a fake scanner that
speaks IS and ESC/I-2 on localhost and serves synthetic pages. The tests run
the library, the `esci2-scan` and `esci2-daemon` binaries and the TUI's scan
worker against it:
duplex batches split over many `IMG` blocks, panel button events, `PARA`
splitting at the device buffer size, short JPEG pages, an empty feeder, a
scanner reserved by another host, PDF output and the hook. The plugin
tests that need Epson's binaries are `#[ignore]`d; run them with
`ESCI2_PLUGINS=… cargo test … -- --ignored`.

---

## esci2-daemon

```
esci2-daemon [host] [options]
```

`host` is the scanner's IP address or hostname, for example `192.168.178.35`. It can come from the config file instead.

### Config file

`esci2-daemon` reads its settings from a config file. The easiest way to write it is the Daemon tab of [`esci2-tui`](#daemon-tab).

- **Location:** `~/.config/esci2-daemon/esci2-daemon.conf` by default. Use `--config FILE` or `$ESCI2_DAEMON_CONFIG` to point elsewhere.
- **Format:** `key = value` lines; `#` starts a comment.
- **Keys:** `host`, `port`, `dpi`, `color`, `format`, `quality`, `duplex`, `size` (`WxH` in mm), `double_feed`, `pdf`, `out`, `exec_after`, `job_timeout`, `keepalive`, `retry_max`, `ready`, `trace`, and for [post-processing](#post-processing-epson-plugins) `skip_blank`, `blank_level`, `auto_color`, `crop`, `punch_holes`, `background`, `plugins`, `model`.
- **Precedence:** command-line options override the file. The container uses this to pin `--out /scans`.

**Live reload:**
- The daemon checks the file about once a second and applies changes between scans; no restart is needed.
- Changing `host`, `port` or `job_timeout` makes it reconnect. Any other change takes effect on the next button press.
- If a saved file has an error, the daemon logs it with the line number and keeps the previous settings.
- If the file is missing or has no `host`, the daemon waits for one.

| option | meaning |
|---|---|
| `--config FILE` | config file to read and watch |

### Scan settings

| option | default | meaning |
|---|---|---|
| `--out DIR` | `~/Scans` | Base output directory. Each button press gets its own subdirectory named `YYYY-MM-DD_HHMMSS` (UTC); `_2`, `_3` … is appended on collision. Empty batches (for example, paper not loaded) are removed again. |
| `--dpi N` | `300` | Resolution, the same for both axes. The DS-80W supports up to 600. |
| `--color MODE` | `C024` | `C024` is 24-bit colour, `M008` is 8-bit grayscale, `M001` is 1-bit black & white. |
| `--format FMT` | `jpg` | `jpg`/`jpeg` makes the scanner encode JPEG. `raw`/`pnm` produces uncompressed data, written as `.pnm` (P6, P5 or P4). |
| `--quality N` | `85` | JPEG quality, 1–100. Only used with `--format jpg`. |
| `--duplex` | off | Scans both sides. |
| `--size WxH` | `210x297` | Acquisition area in millimetres. The default is A4; for example, `216x279` is US Letter and `216x356` is Legal. The scanner stops at the end of the paper, so shorter documents come out shorter. |
| `--double-feed LEVEL` | `off` | Double-feed detection: `off`, `low`, `high` or `very-low`. Sent only if the scanner lists it in `CAPA`. A detected double feed is logged with the page. |
| `--pdf MODE` | `off` | `also` writes `<batch>.pdf` next to the batch folder; `only` keeps just the PDF. JPEG pages are embedded as they are, not re-encoded. |

**Output file names:**

- `page0001a.jpg` … for front sides.
- `page0001b.jpg` … for back sides with `--duplex`.
- After blank pages are removed, the rest are renumbered without gaps.

**What is sent to the scanner.** Besides the settings above, the daemon reads
the scanner's capabilities (`CAPA`) when it connects. It then adds what
epsonscan2 always sends, but only where the scanner advertises it:
- gamma `#GMM UG18` (`UG10` for black & white);
- identity gamma tables `#GMT`;
- colour matrix `#CMX UNIT` for colour;
- `#ADF DFLn` for double-feed detection.

A parameter block larger than the scanner's buffer (`INFO #DSZ`) is split
over several `PARA` requests, between keys, like epsonscan2 does.

### Hooks

| option | meaning |
|---|---|
| `--exec-after CMD` | Runs `sh -c CMD` after each successful batch, after post-processing and the PDF. `$SCAN_DIR` holds the batch directory (gone with `--pdf only`), `$SCAN_PDF` the PDF if one was written. The daemon waits for the command to finish before it re-arms the button, so put long jobs in the background with `&`. |

For example, this mails each batch's PDF:

```sh
--pdf only --exec-after 'mail -a "$SCAN_PDF" -s scan me@example.org </dev/null &'
```

### Post-processing

When it finds Epson's plugins (on the host, or in the
[container](#container-rootless-podman)), the daemon can run each
finished batch through Epson's own plugins before `--exec-after`. The options
are the same as for `esci2-scan` (see [Post-processing](#post-processing-epson-plugins)):
`--skip-blank`, `--blank-level`, `--auto-color`, `--crop`, `--punch-holes`,
`--bg`, `--plugins`, `--model`. In the config file they're `skip_blank`,
`blank_level`, `auto_color`, `crop`, `punch_holes`, `background`, `plugins`
and `model`.

- Pages are processed in place; blank pages are deleted and the rest renumbered. If every page was blank, the batch folder is removed and the hook doesn't run.
- `background = auto` (the default) uses the ADF background level the scanner measures (`INFO #ADF BGLF`/`BGLB`, front and back), converted to the images' gamma like epsonscan2 does.
- The model comes from the scanner, so `model` is normally left empty.
- If the plugins can't be found, the daemon logs why and keeps the pages as scanned. A page the plugins fail on is also kept as scanned.

### Connection and session tuning

| option | default | meaning |
|---|---|---|
| `--port N` | `1865` | IS port. |
| `--retry-max S` | `30` | Upper bound on the back-off between connect attempts while the scanner is off or unreachable. The back-off starts at 2 s and doubles each time (2, 4, 8, 16, 30, 30 …). The minimum is 2. |
| `--job-timeout S` | `300` | Job timeout sent to the scanner in StartJob. If the daemon dies without saying goodbye (kill -9, power loss, Wi-Fi drop), the scanner stays reserved for this host for up to this many seconds. Keep it comfortably larger than `--keepalive`. |
| `--keepalive S` | `60` | Interval for IS keep-alive frames while idle. These keep the job timeout from expiring. |
| `--no-ready` | off | Don't send `SRDY #ON`. The panel then won't show the "ready for push scan" state. Use this only if the panel misbehaves. |

When the scanner reports that it is reserved by another host, the daemon retries every 15 s, independent of `--retry-max`.

### Logging

The daemon logs to stderr with UTC timestamps.

| flag | env equivalent | adds |
|---|---|---|
| (none) | | connects, model/serial/firmware, button presses, saved pages, errors, a single "not reachable" line while offline |
| `-v` | `ESCI2_TRACE=1` | every ESC/I-2 command and reply header, mode switches, INFO/STAT dumps, every connect attempt, a heartbeat every 30 s |
| `-vv` | `ESCI2_TRACE=2` | every IS frame in both directions, with a hex dump of up to 256 bytes |
| `-vvv` | `ESCI2_TRACE=3` | complete hex dumps, including whole image blocks (huge) |

### Signals

On SIGINT (Ctrl-C) or SIGTERM, the daemon sends EndJob and exits, so the scanner is released immediately. Don't stop it with `kill -9`: see `--job-timeout`.

### Lifecycle

```
connect ─► StartJob ─► INFO ─► CAPA ─► FS X ─► STAT ─► SRDY #ON ─► wait for event 0x90/01
   ▲                                                         │ button
   │                              PARA … ─► TRDT ─► IMG … ◄───────────┘
   │                                         │
   │                          FS X ─► SRDY #ON ─► wait again
   └── back-off ◄── Disconnect / Timeout / ServerError / I/O error
```

Some errors leave the session open, and the daemon simply waits for the next press: empty paper, a jam, a cover left open, or rejected parameters.

### Examples

```sh
# foreground, verbose
esci2-daemon 192.168.178.35 --out ~/Scans --duplex -v

# grayscale 200 dpi, just a PDF per batch, double-feed detection on
esci2-daemon 192.168.178.35 --color M008 --dpi 200 --pdf only --double-feed high
```

### Running as a service

`esci2-systemd/esci2-daemon.service` is a systemd user unit and the recommended way to run the daemon; the install steps are in its header comment and in [Quick start](#quick-start). On a NAS without a user session, either enable lingering (`loginctl enable-linger $USER`) or turn it into a system unit with `User=` set.

The unit is sandboxed: the daemon, its hooks and Epson's closed-source plugins
see the file system read-only except `~/Scans`, get a private `/tmp`, can't
gain privileges and may only open IP and local sockets. Config and plugins in
`~/.config` and `~/.local/share` stay readable. If you change `out`, or an
`--exec-after` hook writes somewhere else, allow that path with a drop-in
(`systemctl --user edit esci2-daemon`):

```ini
[Service]
ReadWritePaths=%h/Documents/Paperless
```

`~/Scans` must exist before the service starts.

---

## esci2-scan (one-shot CLI)

```
esci2-scan <host> <command> [options]
```

| command | meaning |
|---|---|
| `info` | Dumps INFO, CAPA, CAPB (back side) and STAT. |
| `status` | Dumps STAT only. |
| `listen [--exec CMD]` | Prints panel events. With `--exec`, it releases the scanner and runs `sh -c CMD` on each Scan press, then reconnects. This is useful for triggering another scan backend, such as sane-airscan. |
| `scan [options]` | Scans the loaded pages to files. |
| `process [options] FILE…` | Post-processes existing JPEG/PNM scans (no host needed: `esci2-scan process …`). See [Post-processing](#post-processing-epson-plugins). |
| `pdf OUT.pdf FILE… [--dpi N]` | Puts JPEG/PNM pages into one PDF (no host needed). JPEGs are embedded without re-encoding; `--dpi` (300) is for files without a resolution. |

**`scan` options:**

| option | default | meaning |
|---|---|---|
| `--dpi N` | `300` | |
| `--color C024\|M008\|M001` | `C024` | |
| `--format jpg\|raw` | `jpg` | |
| `--quality N` | `85` | |
| `--duplex` | off | |
| `--flatbed` | off | Use the flatbed instead of the ADF (not on the DS-80W). |
| `--pages N` | `0` | `0` scans until the feeder is empty. |
| `--size WxH` | `210x297` | Size in mm. |
| `--out DIR` | `.` | |
| `--button` | off | Waits for the panel Scan button before scanning. |
| `--double-feed LEVEL` | `off` | `off`, `low`, `high`, `very-low`; only if the scanner supports it. |
| `--pdf FILE` | | Also writes the pages (after post-processing) as one PDF. |

Like the daemon, `scan` reads `CAPA` and adds gamma, gamma tables, colour
matrix and double-feed settings the scanner supports.

`scan` also accepts every post-processing option below. They run after the
whole batch is transferred and the scanner is released. The scanner model and
its background level are read from the scanner itself. Remaining pages are
renumbered after blank ones are removed, unless that would overwrite other
files in `--out`.

**Global options:** `--port N` and `--job-timeout S` (default `60`). Logging is controlled with `ESCI2_TRACE=1|2|3`.

---

## Container (rootless Podman)

An alternative to the [systemd service](#running-as-a-service), mainly for a
NAS or appliance where containers are the supported way to install things,
for hosts without glibc (Epson's plugins need it; the default image brings
its own), or to run a prebuilt image without a Rust toolchain. Hooks only see
what's in the image (`EXTRA_PKGS`) and the mounted volumes.

`esci2-container/Containerfile` copies the whole workspace, so the build context is always the repository root.
The image (`localhost/esci2-daemon-plugins`, Debian bookworm-slim, ~80 MB) is
x86_64 only, because Epson's plugins are.

CI (`.github/workflows/ci.yml`) builds it on every push and pull request, and
on `main` and `v*` tags pushes it to `ghcr.io/<owner>/esci2-daemon-plugins`.
The package is private like the repository: `podman login ghcr.io` first.

Epson's plugins aren't in the image: their licence forbids
redistribution. Extract them on the host into the Podman volume `esci2_plugins`
(see [Post-processing](#post-processing-epson-plugins)) and mount it read-only at `/plugins`:

```sh
esci2-plugins/extract.sh --volume epsonscan2-bundle-6.7.94.0.x86_64.deb.tar.gz   # → volume esci2_plugins
podman build -f esci2-container/Containerfile -t localhost/esci2-daemon-plugins .   # from the repo root
# or, from esci2-container/:  podman build -f Containerfile -t localhost/esci2-daemon-plugins ..
podman run --rm -it --userns=keep-id -v ~/Scans:/scans:Z \
  -v esci2_plugins:/plugins:ro \
  localhost/esci2-daemon-plugins 192.168.178.35 --out /scans --skip-blank --auto-color
```

Build args: `--build-arg WITH_TUI=1` also ships `esci2-tui`, and
`--build-arg EXTRA_PKGS="img2pdf"` adds Debian packages for `--exec-after` hooks.
`esci2-scan process` works in it too:
`podman run … --entrypoint esci2-scan localhost/esci2-daemon-plugins process --model DS-80W …`.

Quadlet units are in `esci2-container/`:
- `esci2-daemon-plugins.build` builds the image.
- `esci2-daemon.container` runs it with the `esci2_plugins` volume at `/plugins`. Without plugins in the volume the daemon logs that and keeps pages as scanned.

The install steps are in the header of `esci2-daemon.container`.

The container runs `--config /config/esci2-daemon.conf --out /scans`. It mounts these directories:

- The Podman volume `esci2_config` → `/config`, read-only. `esci2-tui --daemon` on the host reads the installed quadlet, finds the volume, and edits `esci2-daemon.conf` inside it (creating the volume if needed; `--daemon-volume NAME` picks one explicitly). Mount a directory, not the file: saving replaces the file by renaming a new one over it, and a single-file mount would keep showing the old version. A host directory (`Volume=%h/.config/esci2-daemon:/config:ro,Z`) works too.
- `~/Scans` → `/scans`.
- Plugins image only: the `esci2_plugins` volume → `/plugins`, read-only. Refill it with `extract.sh --volume --force` after stopping the service.

Configure it with `esci2-tui --daemon`, including post-processing and PDF output. Saving there takes effect in the running container within a second.

**Editing from inside the container (optional):**
- Build with `WITH_TUI=1`, or uncomment `BuildArg=WITH_TUI=1` in the `.build` unit you use.
- Remove `:ro` from the `/config` volume in `esci2-daemon.container`.
- Then run `podman exec -it esci2-daemon esci2-tui --daemon`.

The TUI notices it is inside the container and finds `/config/esci2-daemon.conf` through `$ESCI2_DAEMON_CONFIG`. Saves still apply live. It can't restart or stop the service from inside, so use the host for that.

---

## esci2-tui (interactive)

The TUI is a terminal front-end for one-off scans: choose the options, load the paper, press `s`. Use it when `esci2-daemon` is **not** running, because the scanner only accepts one session at a time. If the daemon is running, the TUI says so.

```sh
cargo build --release -p esci2-tui      # or: cargo install --path esci2-tui
./target/release/esci2-tui 192.168.178.35
```

The host argument is optional after the first run; `host:port` works too. All settings are saved in `~/.config/esci2-tui/tui.conf`.

| setting | values |
|---|---|
| Scanner | IP address or hostname (press Enter to edit). The TUI queries the scanner when it starts and whenever you change the address. |
| Sides | front only, or both sides (duplex) |
| Resolution | 100, 150, 200, 240, 300, 400, 600 dpi |
| Colour | colour, grayscale, black & white |
| Format | JPEG or PNM. Black & white is always PNM. |
| Quality | JPEG quality 10–100, in steps of 5 |
| Paper | A4, A5, A6, Letter, Legal, business card, 80 mm receipt |
| Pages | all pages in the feeder, or a fixed count |
| Double feed | off, low, high, very low; only sent if the scanner supports it |
| Save to | base directory (default `~/Scans`). Each scan goes into its own `YYYY-MM-DD_HHMMSS` folder (UTC). |
| PDF | no, pages + `<folder>.pdf`, or the PDF only |
| Mode | regular (one pass), or ADF document: build one document page by page (see below) |
| Start | immediately, or when the scanner's Scan button is pressed (regular mode only) |
| Skip blank, Blank level | drop blank pages (sensitivity 1–30, default 10); the rest are renumbered |
| Auto colour | save grey and black-and-white pages as greyscale |
| Crop | auto-crop and deskew |
| Punch holes | off, all edges, top + bottom, left + right |
| Background | `auto` (measured by the scanner) or `R,G,B,RANGE` |
| Model, Plugins | normally empty: the scanner reports its model, and the plugins are searched as for `esci2-scan` |

The post-processing settings use Epson's plugins (see
[Post-processing](#post-processing-epson-plugins)). They run after the scanner is released; the page
list then shows the final pages. A missing plugin stops the scan before it
starts. The form scrolls on short terminals.

**ADF document mode** is for scanners like the DS-80W that take one sheet at a
time. `s` opens a session and a popup. Insert a page and press `Enter` (or the
scanner's Scan button) to scan it; repeat for every page. `f` finalizes: all
pages land in one folder, numbered across passes, then post-processing and the
PDF run over the whole document. `Esc` cancels and discards the pages (it asks
first once a page has been scanned). If the scanner advertises automatic feeding
mode (`INFO #JOB … AFM`), the session is framed with `JOB #AFM` … `JOB #END`, as
epsonscan2 does; otherwise each page is a plain scan pass in the same session.
An empty feeder isn't an error here: the popup just asks for the next page.

| key | action |
|---|---|
| `↑` `↓` / `j` `k` | select a setting |
| `←` `→` / `h` `l` | change the value |
| `Enter` | edit a text field, or press the Scan/Cancel button |
| `s` | scan |
| `c` / `Esc` | cancel the scan (sends `CAN` and releases the scanner) |
| `i` | query the scanner again (model, firmware, battery, errors) |
| `o` | open the last scan folder with `xdg-open` |
| `t` | cycle the protocol trace shown in the log pane: off, then ESC/I-2 commands, then every frame |
| `PgUp` `PgDn` `End` | scroll the log |
| `q` / `Ctrl-C` | quit. If a scan is running, it is cancelled cleanly first. |

### Daemon tab

Press `Tab`, or start with `esci2-tui --daemon`. This tab edits the `esci2-daemon` config file, by default `$ESCI2_DAEMON_CONFIG`, else the Podman volume the installed quadlet mounts at `/config` (`esci2_config`), else `~/.config/esci2-daemon/esci2-daemon.conf`. `--daemon-config FILE` or `--daemon-volume NAME` chooses explicitly.

**What it shows:**
- **Settings:**
  - The same scan and post-processing settings as the Scan tab, plus *Run after* (`exec_after`).
  - Session: *Panel ready*, *Retry max*, *Keep-alive*, *Job timeout* and *Trace*.
  - For *Paper*, `←` `→` cycles the presets, and Enter accepts a custom `WxH` in mm.
  - The form scrolls on short terminals.
- **Unsaved changes:** changed values are marked with `•` and shown in yellow in the file preview. The header shows `*` while the file has unsaved changes.
- **Container panel:**
  - Reads the installed quadlet and checks that it passes `--config` and mounts the config directory.
  - Shows where scans end up on the host.
  - Shows the service state from `systemctl --user`.
- **Daemon status:** the header shows *esci2-daemon running* while the daemon holds the scanner.

**Warnings:**
- The address is empty.
- The job timeout is not longer than the keep-alive interval.
- Quitting with unsaved changes asks for confirmation.

| key | action |
|---|---|
| `w` / `Ctrl-S` / *Save config* | write the file. A running daemon picks it up within about a second. |
| `u` | revert to what's on disk |
| `y` | copy the Scan tab's settings (address, sides, dpi, colour, format, quality, paper, double feed, folder, PDF, post-processing) |
| `R` | `systemctl --user restart esci2-daemon` |
| `X` | start the service if it's stopped, stop it if it's running (to scan from the Scan tab) |
| `Tab` / `1` / `2` | switch tabs |

Library pieces the tools share:

- `esci2::DaemonConfig`: parses, writes and validates the shared config file.
- `Scanner::scan_with_progress`: a scan with a per-block progress callback that can cancel.
- `ScanParams::adapt_to`: capability-gated gamma, colour matrix and double-feed settings; `Scanner::set_params_split` for small device buffers.
- `BackgroundLevel`: the ADF background from `INFO`, converted for the plugins.
- `pages`: page file names and renumbering; `pdf`: the PDF writer.
- `trace::set_sink`: routes trace output somewhere other than stderr.
- `error::describe_factor`: human-readable scanner error text.

## Post-processing (Epson plugins)

Blank-page removal, automatic colour/grey/black-and-white, auto-crop with
deskew, and punch-hole removal. These use epsonscan2's own proprietary
plugins, which you extract from an epsonscan2 bundle **you** downloaded.
Nothing Epson-licensed ships with this project.

```sh
# 1. once: extract the plugins (asks you to accept Epson's licence).
#    Skip this if epsonscan2 and its non-free plugin are installed; they're found there.
esci2-plugins/extract.sh epsonscan2-bundle-6.7.94.0.x86_64.deb.tar.gz
# 2. build the CLI, the daemon and/or the TUI as usual (see Building)
# 3a. while scanning
esci2-scan 192.168.178.35 scan --out ~/Scans/now --skip-blank --auto-color
# 3b. or on files you already have
esci2-scan process --model DS-80W --skip-blank --crop --out cleaned ~/Scans/*/page*.jpg
```

| option | meaning |
|---|---|
| `--skip-blank` | Drops blank pages. With `scan` the file is removed and the rest renumbered; with `process` it isn't written. |
| `--blank-level 1-30` | Sensitivity on epsonscan2's slider scale (default `10`). |
| `--auto-color` | Saves grey and black-and-white pages as greyscale. PBM input stays 1-bit. |
| `--crop` | Auto-crop and deskew. |
| `--punch-holes all\|top-bottom\|left-right` | Fills punch holes along those edges. |
| `--bg auto\|R,G,B,RANGE` | Background level for crop and punch holes. `auto` (default) uses the level the scanner measured while scanning, or `0,0,0,0` for `process`. |
| `--model ESxxxx\|NAME` | Needed for `process`; `scan` asks the scanner. Example: `DS-80W` / `ES0180`. |
| `--plugins DIR` | Default `$ESCI2_PLUGINS`, then `~/.local/share/esci2/epson-plugins`, then an installed epsonscan2 under `/usr/lib*` (no extraction needed then). |
| `process`: `--out DIR` | Default `processed`. It never overwrites the input. |
| `process`: `--dry-run` | Only prints the verdict per page. |
| `process`: `--dpi N`, `--quality N` | For files without a resolution (300), and the JPEG quality on re-encode (85). |

Pages that weren't changed keep their original bytes. Only cropped,
hole-filled or colour-converted pages are re-encoded.

`esci2-daemon` takes the same options (or config keys) and processes each
batch before its hook; see [its post-processing section](#post-processing).
The TUI has them on its Scan tab and its Daemon tab.
The plugins need glibc and libstdc++ (the container image brings both). See [esci2-plugins/README.md](esci2-plugins/README.md)
for the extracted layout and the plugin call format.

## Licence

Copyright (C) 2026 The esci2-rs contributors.

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. It is distributed WITHOUT ANY WARRANTY; see [LICENSE](LICENSE) for
the full terms.

Parts of the ESC/I-2 command layer and the post-processing glue follow
Epson's open-source [epsonscan2](https://support.epson.net/linux/en/epsonscan2.php)
(Copyright SEIKO EPSON Corporation), which is licensed under the GNU LGPL
version 2.1. Section 3 of the LGPL allows that code to be used under the GPL,
version 2 or later; this project uses GPL version 3 or later.

Epson's image-processing plugins, which you supply yourself, are under
Epson's own licence and are never part of this repository, its images or its
releases. They run as separate programs, not linked into this code.

## Acknowledgements and trademarks

This project would not exist without Epson's open-source
[epsonscan2](https://support.epson.net/linux/en/epsonscan2.php) (Epson Scan 2
for Linux), Copyright SEIKO EPSON Corporation, released under the GNU LGPL
version 2.1. Its ESC/I-2 command layer and its image-plugin wrappers were the
reference for the matching parts of this code. Thank you to Epson for
publishing it.

EPSON is a registered trademark of Seiko Epson Corporation. Epson Scan 2,
ESC/I and other Epson product and protocol names may be trademarks of Seiko
Epson Corporation. All other trademarks belong to their
respective owners. They are used here only to say which hardware and
protocols this software works with; no endorsement is implied.

This software is provided "as is", without warranty of any kind (see
[LICENSE](LICENSE)). Do not contact Epson support about problems with it;
report them to this project instead.
