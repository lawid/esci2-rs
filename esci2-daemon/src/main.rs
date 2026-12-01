//! `esci2-daemon` – wait for an Epson network scanner, hold a session open, and
//! scan whenever the panel *Scan* button is pressed.
//!
//! ```text
//! esci2-daemon [host] [options]
//!     --config FILE        config file, re-read on change
//!                          ($ESCI2_DAEMON_CONFIG, default ~/.config/esci2-daemon/esci2-daemon.conf;
//!                          write it with esci2-tui). Options below override it.
//!     --out DIR            base output dir; one timestamped subdir per batch (~/Scans)
//!     --dpi N              (300)
//!     --color C024|M008|M001   (C024)
//!     --format jpg|raw     (jpg; raw is written as PNM)
//!     --quality N          (85)
//!     --duplex
//!     --size WxH           acquisition area in mm (210x297)
//!     --double-feed off|low|high|very-low   (off; only if the scanner supports it)
//!     --pdf off|also|only  write <batch>.pdf next to the batch folder; `only` keeps just the PDF
//!     --exec-after CMD     run `sh -c CMD` after each batch; $SCAN_DIR = batch dir,
//!                          $SCAN_PDF = the PDF (if any)
//!     --port N             (1865)
//!     --job-timeout S      StartJob timeout sent to the scanner (300)
//!     --keepalive S        idle keep-alive interval (60)
//!     --no-ready           don't send SRDY (panel "push scan ready")
//!     --retry-max S        max back-off between connect attempts while offline (30)
//!   post-processing with Epson's plugins (build with):
//!     --skip-blank         delete blank pages      --blank-level 1-30 (10)
//!     --auto-color         grey / b&w pages saved as greyscale
//!     --crop               auto-crop and deskew
//!     --punch-holes all|top-bottom|left-right
//!     --bg auto|R,G,B,RANGE  background for crop / punch holes (auto: measured by the scanner)
//!     --plugins DIR        ($ESCI2_PLUGINS, ~/.local/share/esci2/epson-plugins, installed epsonscan2)
//!     --model NAME         (asked from the scanner)
//!     -v / -vv / -vvv      trace ESC/I-2 commands / every IS frame / full hex dumps
//!                          (or set ESCI2_TRACE=1|2|3)
//! ```
//!
//! Session lifecycle (mirrors epsonscan2's CESCI2Accessor::Open):
//! connect → StartJob → INFO → FS X → STAT → SRDY #ON → wait for 0x90 01 →
//! PARA/TRDT/IMG… → SRDY #ON → wait … ; reconnects with back-off on any failure.

use esci2::codec;
use esci2::esci2::{DoubleFeed, Mode, ScanParams};
use esci2::{BackgroundLevel, ConnectOptions, ConnectStatus, DaemonConfig, Entry, Error, Event, Scanner};
use std::path::{Path, PathBuf};
use std::process::{exit, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---- tiny logging -----------------------------------------------------------

/// UTC `YYYY-MM-DD HH:MM:SS` (Howard Hinnant's civil-from-days).
fn utc_now() -> (i64, u32, u32, u32, u32, u32) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, (rem / 3600) as u32, (rem % 3600 / 60) as u32, (rem % 60) as u32)
}

macro_rules! log {
    ($($t:tt)*) => {{
        let (y, mo, d, h, mi, s) = crate::utc_now();
        eprintln!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}Z {}", format!($($t)*));
    }};
}

// ---- SIGINT/SIGTERM → clean EndJob -----------------------------------------

static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
fn install_signal_handlers() {
    extern "C" fn on_signal(_: i32) {
        STOP.store(true, Ordering::SeqCst);
    }
    extern "C" {
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    }
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    unsafe {
        signal(SIGINT, on_signal);
        signal(SIGTERM, on_signal);
    }
}
#[cfg(not(unix))]
fn install_signal_handlers() {}

fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Sleep in small steps so a signal interrupts the wait.
fn nap(d: Duration) {
    let end = std::time::Instant::now() + d;
    while !stopping() && std::time::Instant::now() < end {
        sleep(Duration::from_millis(200));
    }
}

// ---- config -----------------------------------------------------------------

struct Config {
    host: String,
    opts: ConnectOptions,
    keepalive: Duration,
    params: ScanParams,
    out: PathBuf,
    exec_after: Option<String>,
    double_feed: DoubleFeed,
    /// `off`, `also` or `only`.
    pdf: String,
    /// Post-processing settings, when any step is on.
    post: Option<DaemonConfig>,
    ready: bool,
    retry_max: Duration,
    trace: u8,
    /// Config file (re-read when it changes) and the CLI args layered on top of it.
    file: PathBuf,
    file_stamp: Option<(SystemTime, u64)>,
    cli: Vec<String>,
}

fn usage() -> ! {
    let doc: Vec<&str> = include_str!("main.rs")
        .lines()
        .take_while(|l| l.starts_with("//!"))
        .map(|l| l.trim_start_matches("//!").strip_prefix(' ').unwrap_or(""))
        .collect();
    eprintln!("{}", doc.join("\n"));
    exit(2)
}

fn expand_home(p: &str) -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

fn file_stamp(p: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Apply command-line options on top of `c`. Returns Err on bad usage.
fn apply_cli(c: &mut DaemonConfig, cli: &[String]) -> Result<(), String> {
    let mut i = 0;
    let val = |i: &mut usize| -> Result<String, String> {
        *i += 1;
        cli.get(*i).cloned().ok_or_else(|| format!("{} needs a value", cli[*i - 1]))
    };
    fn num<T: std::str::FromStr>(flag: &str, s: String) -> Result<T, String> {
        s.parse().map_err(|_| format!("{flag}: not a number: {s}"))
    }
    while i < cli.len() {
        let a = cli[i].as_str();
        match a {
            "--config" => {
                val(&mut i)?;
            }
            "--out" => c.out = val(&mut i)?,
            "--dpi" => c.dpi = num(a, val(&mut i)?)?,
            "--color" => {
                let v = val(&mut i)?;
                if !matches!(v.as_str(), "C024" | "M008" | "M001") {
                    return Err(format!("--color must be C024, M008 or M001, not {v}"));
                }
                c.color = v
            }
            "--format" => {
                c.jpeg = match val(&mut i)?.as_str() {
                    "jpg" | "jpeg" => true,
                    "raw" | "pnm" => false,
                    v => return Err(format!("--format must be jpg or raw, not {v}")),
                }
            }
            "--quality" => c.quality = num(a, val(&mut i)?)?,
            "--duplex" => c.duplex = true,
            "--size" => {
                let v = val(&mut i)?;
                c.size_mm = esci2::config::parse_size(&v).ok_or_else(|| format!("--size must be WxH in mm, not {v}"))?
            }
            "--exec-after" => c.exec_after = val(&mut i)?,
            "--port" => c.port = num(a, val(&mut i)?)?,
            "--job-timeout" => c.job_timeout = num(a, val(&mut i)?)?,
            "--keepalive" => c.keepalive = num(a, val(&mut i)?)?,
            "--retry-max" => c.retry_max = num::<u64>(a, val(&mut i)?)?.max(2),
            "--no-ready" => c.ready = false,
            "--double-feed" => c.double_feed = val(&mut i)?.parse()?,
            "--pdf" => {
                let v = val(&mut i)?;
                if !esci2::config::valid_pdf(&v) {
                    return Err(format!("--pdf must be off, also or only, not {v}"));
                }
                c.pdf = v
            }
            "--skip-blank" => c.skip_blank = true,
            "--blank-level" => c.blank_level = num::<u8>(a, val(&mut i)?)?.clamp(1, 30),
            "--auto-color" => c.auto_color = true,
            "--crop" => c.crop = true,
            "--punch-holes" => {
                let v = val(&mut i)?;
                if !esci2::config::valid_punch_holes(&v) {
                    return Err(format!("--punch-holes must be off, all, top-bottom or left-right, not {v}"));
                }
                c.punch_holes = v
            }
            "--bg" => {
                let v = val(&mut i)?;
                if !esci2::config::valid_background(&v) {
                    return Err(format!("--bg must be auto or R,G,B,RANGE, not {v}"));
                }
                c.background = v
            }
            "--plugins" => c.plugins = val(&mut i)?,
            "--model" => c.model = val(&mut i)?,
            v if v.starts_with("-v") && v[1..].chars().all(|ch| ch == 'v') => c.trace = (v.len() - 1) as u8,
            "-h" | "--help" => usage(),
            v if i == 0 && !v.starts_with('-') => c.host = v.to_string(),
            v => return Err(format!("unknown option {v}")),
        }
        i += 1;
    }
    Ok(())
}

/// File (if present) + CLI → Config.
fn build(file: &Path, cli: &[String]) -> Result<Config, String> {
    let mut dc = if file.exists() { DaemonConfig::load(file)? } else { DaemonConfig::default() };
    apply_cli(&mut dc, cli)?;
    Ok(Config {
        host: dc.host.clone(),
        opts: ConnectOptions { port: dc.port, job_timeout_s: dc.job_timeout, ..Default::default() },
        keepalive: Duration::from_secs(dc.keepalive),
        params: dc.scan_params(),
        out: expand_home(&dc.out),
        exec_after: (!dc.exec_after.is_empty()).then(|| dc.exec_after.clone()),
        double_feed: dc.double_feed,
        pdf: dc.pdf.clone(),
        post: dc.postprocess_enabled().then(|| dc.clone()),
        ready: dc.ready,
        retry_max: Duration::from_secs(dc.retry_max),
        trace: dc.trace,
        file: file.to_path_buf(),
        file_stamp: file_stamp(file),
        cli: cli.to_vec(),
    })
}

fn parse_args() -> Config {
    let cli: Vec<String> = std::env::args().skip(1).collect();
    let file = cli
        .iter()
        .position(|a| a == "--config")
        .map(|i| PathBuf::from(cli.get(i + 1).cloned().unwrap_or_else(|| usage())))
        .or_else(|| std::env::var_os("ESCI2_DAEMON_CONFIG").map(PathBuf::from))
        .unwrap_or_else(DaemonConfig::default_path);
    // Bad command-line usage is fatal; a bad config file is not (it can be fixed live).
    if let Err(e) = apply_cli(&mut DaemonConfig::default(), &cli) {
        eprintln!("esci2-daemon: {e}");
        exit(2)
    }
    match build(&file, &cli) {
        Ok(c) => c,
        Err(e) => {
            log!("config error: {e}; using defaults until the file is fixed");
            let mut c = build(Path::new(""), &cli).unwrap_or_else(|_| usage());
            c.file = file.clone();
            c.file_stamp = file_stamp(&file);
            c
        }
    }
}

fn log_config(cfg: &Config) {
    log!("scanner {}:{} → {}", if cfg.host.is_empty() { "<not configured>" } else { &cfg.host }, cfg.opts.port, cfg.out.display());
    log!(
        "trace level {}, job timeout {}s, keep-alive {}s, SRDY {}, retry max {}s",
        esci2::trace::level(),
        cfg.opts.job_timeout_s,
        cfg.keepalive.as_secs(),
        cfg.ready,
        cfg.retry_max.as_secs()
    );
    if let Some(p) = &cfg.post {
        log!(
            "post-processing: skip_blank={} (level {}) auto_color={} crop={} punch_holes={} bg={} model={} plugins={}",
            p.skip_blank,
            p.blank_level,
            p.auto_color,
            p.crop,
            p.punch_holes,
            p.background,
            if p.model.is_empty() { "<from scanner>" } else { &p.model },
            if p.plugins.is_empty() { "<default search>" } else { &p.plugins }
        );
    }
    if let Some(cmd) = &cfg.exec_after {
        log!("exec after each batch: {cmd}");
    }
    log!("scan params on the wire: {}", esci2::trace::ascii(&cfg.params.encode(), 400));
}

enum Reload {
    Unchanged,
    Applied { reconnect: bool },
}

/// Re-read the config file if it changed. Bad files are logged and ignored.
fn reload(cfg: &mut Config) -> Reload {
    let st = file_stamp(&cfg.file);
    if st.is_none() || st == cfg.file_stamp {
        return Reload::Unchanged;
    }
    cfg.file_stamp = st;
    match build(&cfg.file, &cfg.cli) {
        Ok(new) => {
            let reconnect = new.host != cfg.host || new.opts.port != cfg.opts.port || new.opts.job_timeout_s != cfg.opts.job_timeout_s;
            *cfg = new;
            esci2::trace::set_level(cfg.trace);
            log!("config reloaded from {}", cfg.file.display());
            log_config(cfg);
            if let Err(e) = std::fs::create_dir_all(&cfg.out) {
                log!("cannot create {}: {e}", cfg.out.display());
            }
            Reload::Applied { reconnect }
        }
        Err(e) => {
            log!("ignoring config change: {e}");
            Reload::Unchanged
        }
    }
}

/// Like [`nap`], but returns early when the config file changes.
fn nap_or_reload(cfg: &Config, d: Duration) {
    let end = std::time::Instant::now() + d;
    while !stopping() && std::time::Instant::now() < end {
        if file_stamp(&cfg.file).is_some_and(|s| Some(s) != cfg.file_stamp) {
            return;
        }
        sleep(Duration::from_millis(500));
    }
}

// ---- daemon -----------------------------------------------------------------

/// Why a session ended.
enum End {
    Stop,
    Reconnect,
}

/// Connect, retrying with back-off until the scanner is up and free.
fn wait_for_scanner(cfg: &mut Config) -> Option<Scanner> {
    let mut delay = Duration::from_secs(2);
    let mut last_msg = String::new();
    while !stopping() {
        if let Reload::Applied { .. } = reload(cfg) {
            delay = Duration::from_secs(2);
        }
        if cfg.host.is_empty() {
            let msg = format!("no scanner configured; set `host` in {} (e.g. with esci2-tui)", cfg.file.display());
            if msg != last_msg {
                log!("{msg}");
                last_msg = msg;
            }
            nap_or_reload(cfg, Duration::from_secs(5));
            continue;
        }
        if esci2::trace::enabled(1) {
            log!("connecting to {}:{} …", cfg.host, cfg.opts.port);
        }
        match Scanner::connect(&cfg.host, &cfg.opts) {
            Ok(s) => {
                log!("session established with {}", cfg.host);
                return Some(s);
            }
            Err(e) => {
                let (msg, wait) = match &e {
                    Error::Refused(ConnectStatus::Reserved { .. }) => (format!("scanner busy: {e}"), Duration::from_secs(15)),
                    Error::Refused(_) => (format!("scanner refused: {e}"), Duration::from_secs(15)),
                    _ => (format!("scanner not reachable: {e}"), delay),
                };
                if msg != last_msg || esci2::trace::enabled(1) {
                    log!("{msg}; retrying in {}s", wait.as_secs());
                    last_msg = msg;
                }
                nap_or_reload(cfg, wait);
                delay = (delay * 2).min(cfg.retry_max);
            }
        }
    }
    None
}

/// INFO, then control mode + STAT (exclusivity check) + SRDY, like epsonscan2.
/// What the daemon learns about the scanner when a session starts.
struct Device {
    /// Push-scan-ready (`#SRD`) supported.
    srdy: bool,
    /// `#PRD`, e.g. `DS-80W`.
    product: String,
    /// `CAPA`, to send only parameters the scanner supports.
    capa: Vec<Entry>,
    /// ADF background levels (front, back) from `INFO`.
    backgrounds: [Option<BackgroundLevel>; 2],
}

fn prepare(s: &mut Scanner, cfg: &Config) -> esci2::Result<Device> {
    let info = s.info()?;
    let get = |k: &str| codec::find(&info, k).and_then(|e| e.first_text()).unwrap_or_default();
    let srdy = codec::find(&info, "#SRD").is_some();
    log!("connected to {} (S/N {}, fw {})", get("#PRD"), get("#S/N"), get("#VER").trim());
    log!("push-scan-ready (#SRD) supported: {srdy}");
    for e in &info {
        log!("  INFO {e}");
    }
    let capa = match s.capabilities() {
        Ok(c) => c,
        Err(e @ Error::Io(_)) => return Err(e),
        Err(e) => {
            log!("CAPA failed ({e}); sending basic scan parameters only");
            Vec::new()
        }
    };
    for e in &capa {
        if esci2::trace::enabled(1) {
            log!("  CAPA {e}");
        }
    }
    s.set_mode(Mode::Control)?;
    let st = s.status()?;
    for e in &st {
        log!("  STAT {e}");
    }
    arm(s, cfg, srdy);
    let dev = Device {
        srdy,
        product: get("#PRD").trim().to_string(),
        capa,
        backgrounds: [BackgroundLevel::from_info(&info, false), BackgroundLevel::from_info(&info, true)],
    };
    if let Some(bg) = dev.backgrounds[0] {
        log!("ADF background level (front): {bg:?}");
    }
    pp::check(cfg, &dev.product);
    Ok(dev)
}

fn arm(s: &mut Scanner, cfg: &Config, srdy: bool) {
    if cfg.ready && srdy {
        match s.push_scan_ready(true) {
            Ok(()) => log!("panel set to push-scan ready (SRDY #ON)"),
            Err(e) => log!("SRDY failed (continuing): {e}"),
        }
    } else {
        log!("not sending SRDY (ready={}, supported={srdy})", cfg.ready);
    }
}

fn batch_dir(base: &Path) -> std::io::Result<PathBuf> {
    let (y, mo, d, h, mi, s) = utc_now();
    let mut dir = base.join(format!("{y:04}-{mo:02}-{d:02}_{h:02}{mi:02}{s:02}"));
    let mut n = 1;
    while dir.exists() {
        n += 1;
        dir = base.join(format!("{y:04}-{mo:02}-{d:02}_{h:02}{mi:02}{s:02}_{n}"));
    }
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn do_scan(s: &mut Scanner, cfg: &Config, dev: &Device) -> esci2::Result<()> {
    let dir = batch_dir(&cfg.out)?;
    log!("scan requested from panel → {}", dir.display());
    let mut params = cfg.params.clone();
    for n in params.adapt_to(&dev.capa, cfg.double_feed) {
        if esci2::trace::enabled(1) {
            log!("parameters: {n}");
        }
    }
    let mut front = 0usize;
    let res = s.scan(&params, |p| {
        if p.surface.as_str() != "IMGB" {
            front += 1;
        }
        let path = p.save(&dir, front.max(1), &params)?;
        let (w, h) = p.size();
        log!("  {} {}x{}{}", path.display(), w, h, if p.double_feed { " (DOUBLE FEED)" } else { "" });
        Ok(())
    });
    match res {
        Ok(n) => log!("batch done: {n} side(s)"),
        Err(e) => {
            log!("scan failed: {e}");
            if std::fs::read_dir(&dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
                let _ = std::fs::remove_dir(&dir);
            }
            return Err(e);
        }
    }
    finish_batch(cfg, dev, &dir);
    Ok(())
}

/// Post-processing, renumbering, PDF and the hook for a scanned batch.
fn finish_batch(cfg: &Config, dev: &Device, dir: &Path) {
    if cfg.post.is_some() && pp::run(cfg, dev, dir) == Some(0) {
        log!("every page was blank; removing {}", dir.display());
        let _ = std::fs::remove_dir(dir);
        return;
    }
    let mut pdf_file = None;
    if cfg.pdf != "off" {
        let pdf = dir.with_extension("pdf");
        let pages = esci2::pages::list(dir).unwrap_or_default();
        match esci2::pdf::write_files(&pdf, &pages, cfg.params.resolution.0 as f64) {
            Ok(()) => {
                log!("wrote {} ({} page(s))", pdf.display(), pages.len());
                if cfg.pdf == "only" {
                    for p in &pages {
                        let _ = std::fs::remove_file(p);
                    }
                    let _ = std::fs::remove_dir(dir);
                }
                pdf_file = Some(pdf);
            }
            Err(e) => log!("PDF failed, pages kept: {e}"),
        }
    }
    if let Some(cmd) = &cfg.exec_after {
        log!("running: {cmd}");
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd).env("SCAN_DIR", dir);
        if let Some(pdf) = &pdf_file {
            c.env("SCAN_PDF", pdf);
        }
        match c.status() {
            Ok(st) if st.success() => {}
            Ok(st) => log!("exec-after exited with {st}"),
            Err(e) => log!("exec-after failed: {e}"),
        }
    }
}

// ---- post-processing (Epson plugins) ------------------------------------------

mod pp {
    use super::{Config, Device};
    use esci2::postprocess::Plugins;
    use std::path::Path;

    fn plugins(cfg: &Config, product: &str) -> Option<Plugins> {
        let post = cfg.post.as_ref()?;
        let model = if post.model.is_empty() { product } else { &post.model };
        let dir = (!post.plugins.is_empty()).then(|| super::expand_home(&post.plugins));
        match Plugins::find(dir.as_deref(), model) {
            Ok(p) => Some(p),
            Err(e) => {
                log!("post-processing disabled: {e}");
                None
            }
        }
    }

    /// Log once per session / reload whether the plugins can be used.
    pub fn check(cfg: &Config, product: &str) {
        if let Some(p) = plugins(cfg, product) {
            log!("post-processing with Epson plugins for {} ({})", p.model, p.dir.display());
        }
    }

    /// Process every page of a finished batch in place; blank pages are deleted.
    /// Returns how many were deleted.
    /// A page that fails is left as scanned.
    pub fn run(cfg: &Config, dev: &Device, dir: &Path) -> Option<usize> {
        let (Some(post), Some(plugins)) = (cfg.post.as_ref(), plugins(cfg, &dev.product)) else { return None };
        let dpi = cfg.params.resolution.0.clamp(1, u16::MAX as i32) as u16;
        let quality = post.quality.clamp(1, 100) as u8;
        let t0 = std::time::Instant::now();
        match plugins.process_batch(dir, &post.postprocess_options(), dev.backgrounds, dpi, quality, |m| log!("  {m}")) {
            Ok(r) => {
                log!("post-processing: {} page(s), {} blank, {:.1}s", r.pages, r.blank, t0.elapsed().as_secs_f64());
                if r.blank > 0 && !r.files.is_empty() {
                    log!("renumbered the remaining {} page(s)", r.files.len());
                }
                Some(r.files.len())
            }
            Err(e) => {
                log!("post-processing: {}: {e}", dir.display());
                None
            }
        }
    }
}

fn session(mut s: Scanner, cfg: &mut Config) -> End {
    s.connection().set_keepalive_interval(cfg.keepalive);
    let dev = match prepare(&mut s, cfg) {
        Ok(d) => d,
        Err(e) => {
            log!("session setup failed: {e}");
            let _ = s.close();
            return End::Reconnect;
        }
    };
    log!("waiting for the Scan button (keep-alive every {}s)", cfg.keepalive.as_secs());
    let since = std::time::Instant::now();
    let mut last_beat = std::time::Instant::now();
    let end = loop {
        if esci2::trace::enabled(1) && last_beat.elapsed() >= Duration::from_secs(30) {
            log!("… still waiting for button press (session up {}s)", since.elapsed().as_secs());
            last_beat = std::time::Instant::now();
        }
        if stopping() {
            break End::Stop;
        }
        match reload(cfg) {
            Reload::Applied { reconnect: true } => {
                log!("connection settings changed; reconnecting");
                break End::Reconnect;
            }
            Reload::Applied { reconnect: false } => {
                s.connection().set_keepalive_interval(cfg.keepalive);
                pp::check(cfg, &dev.product);
                if cfg.ready {
                    arm(&mut s, cfg, dev.srdy);
                } else if dev.srdy {
                    let _ = s.push_scan_ready(false);
                    log!("panel push-scan ready switched off (SRDY #OFF)");
                }
            }
            Reload::Unchanged => {}
        }
        match s.connection().poll_event(Duration::from_secs(1)) {
            Ok(None) => {}
            Ok(Some(Event::StartScanning)) => {
                log!("BUTTON PRESSED (event 0x01 StartScanning)");
                let t0 = std::time::Instant::now();
                match do_scan(&mut s, cfg, &dev) {
                    Ok(()) => {}
                    // Paper empty / jam etc.: stay connected and wait for the next press.
                    Err(Error::Scanner { .. }) | Err(Error::ParameterRejected(_)) => {}
                    Err(_) => break End::Reconnect,
                }
                // Back to control mode for the next press.
                if s.mode() != Mode::Control && s.set_mode(Mode::Control).is_err() {
                    break End::Reconnect;
                }
                log!("scan handling took {:.1}s", t0.elapsed().as_secs_f64());
                arm(&mut s, cfg, dev.srdy);
                log!("waiting for the Scan button");
            }
            Ok(Some(ev @ (Event::Disconnect | Event::Timeout | Event::ServerError))) => {
                log!("scanner ended session: {ev:?}");
                break End::Reconnect;
            }
            Ok(Some(ev)) => log!("event: {ev:?}"),
            Err(e) => {
                log!("connection lost: {e}");
                break End::Reconnect;
            }
        }
    };
    if let Err(e) = s.close() {
        log!("closing session: {e}");
    }
    end
}

fn main() {
    let mut cfg = parse_args();
    esci2::trace::set_level(cfg.trace);
    install_signal_handlers();
    if let Err(e) = std::fs::create_dir_all(&cfg.out) {
        log!("cannot create {}: {e}", cfg.out.display());
        exit(1);
    }
    log!(
        "esci2-daemon: config {} ({})",
        cfg.file.display(),
        if cfg.file_stamp.is_some() { "watching for changes" } else { "not present; watching for it" }
    );
    log_config(&cfg);
    while let Some(s) = wait_for_scanner(&mut cfg) {
        match session(s, &mut cfg) {
            End::Stop => break,
            End::Reconnect => nap(Duration::from_secs(3)),
        }
    }
    log!("stopped");
}

#[cfg(test)]
mod tests {
    /// Needs the Epson plugins and real scans: ESCI2_PLUGINS=DIR
    /// ESCI2_TEST_PAGES="a.jpg b.jpg" cargo test -p esci2-daemon -- --ignored
    #[test]
    #[ignore]
    fn batch_post_processing() {
        let pages = std::env::var("ESCI2_TEST_PAGES").expect("set ESCI2_TEST_PAGES");
        let dir = std::env::temp_dir().join(format!("esci2-daemon-pp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (i, p) in pages.split_whitespace().enumerate() {
            std::fs::copy(p, dir.join(format!("page{:04}a.jpg", i + 1))).unwrap();
        }
        let cli: Vec<String> = ["--skip-blank", "--auto-color", "--crop", "--model", "DS-80W"].map(String::from).to_vec();
        let cfg = super::build(std::path::Path::new(""), &cli).unwrap();
        let dev = super::Device { srdy: false, product: String::new(), capa: Vec::new(), backgrounds: [None, None] };
        super::pp::run(&cfg, &dev, &dir);
        let left = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(left > 0);
    }
}
