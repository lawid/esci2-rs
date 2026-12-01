//! `esci2-scan` – small CLI on top of the `esci2` crate.
//!
//! ```text
//! esci2-scan <host> info             INFO, CAPA, CAPB, STAT
//! esci2-scan <host> status
//! esci2-scan <host> listen [--exec CMD]   print panel events; run CMD on Scan button
//! esci2-scan <host> scan [options]   scan to files
//!     --dpi N            (300)
//!     --color C024|M008|M001   (C024)
//!     --format jpg|raw   (jpg; raw is written as PNM)
//!     --quality N        (85)
//!     --duplex
//!     --flatbed
//!     --pages N          (0 = until empty)
//!     --size WxH         acquisition area in mm (210x297)
//!     --out DIR          (.)
//!     --button           wait for the panel Scan button first
//!     --double-feed off|low|high|very-low   (off; if the scanner supports it)
//!     --pdf FILE         also write the pages as one PDF
//!     + any post-processing option below (runs after the scanner is released;
//!       blank pages are removed and the rest renumbered)
//! esci2-scan process [options] FILE...   post-process existing JPEG/PNM scans
//!     --out DIR          (processed)        --dry-run   only print verdicts
//!     --dpi N            for files without a resolution (300)
//! esci2-scan pdf OUT.pdf FILE... [--dpi N]   JPEG/PNM pages → one PDF (JPEGs are not re-encoded)
//! post-processing (build with; Epson plugins from
//! esci2-plugins/extract.sh):
//!     --skip-blank       drop blank pages   --blank-level 1-30 (10)
//!     --auto-color       grey/black-and-white pages saved as greyscale
//!     --crop             auto-crop + deskew
//!     --punch-holes all|top-bottom|left-right
//!     --bg auto|R,G,B,RANGE   background for crop/punch holes (auto: measured by
//!                        the scanner while scanning, else 0,0,0,0)
//!     --model ESxxxx|NAME   (scan: from the scanner; e.g. ES0180 or DS-80W)
//!     --plugins DIR      (default: $ESCI2_PLUGINS, ~/.local/share/esci2/epson-plugins,
//!                         then an installed epsonscan2 under /usr/lib*)
//! global: --port N  --job-timeout S
//! ```

use esci2::esci2::{DoubleFeed, Page, ScanParams, Source};
use esci2::{BackgroundLevel, Code, ConnectOptions, Entry, Error, Event, IsConnection, Scanner};
use std::path::{Path, PathBuf};
use std::process::{exit, Command};
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "{}",
        include_str!("main.rs")
            .lines()
            .skip(3)
            .take_while(|l| *l != "//! ```")
            .map(|l| l.trim_start_matches("//! ").trim_start_matches("//!"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    exit(2)
}

struct Args {
    host: String,
    cmd: String,
    opts: ConnectOptions,
    flags: Vec<(String, Option<String>)>,
    files: Vec<String>,
}

/// Flags that take no value.
const SWITCHES: &[&str] = &["duplex", "flatbed", "button", "skip-blank", "auto-color", "crop", "dry-run"];
/// Flags that select post-processing.
const PP_FLAGS: &[&str] = &["skip-blank", "blank-level", "auto-color", "crop", "punch-holes", "bg", "model", "plugins"];

impl Args {
    fn parse() -> Args {
        let mut it = std::env::args().skip(1);
        let first = it.next().unwrap_or_else(|| usage());
        // `process` and `pdf` work on files and need no scanner.
        let (host, cmd) = if matches!(first.as_str(), "process" | "pdf") {
            (String::new(), first)
        } else {
            (first, it.next().unwrap_or_else(|| usage()))
        };
        let mut opts = ConnectOptions::default();
        let mut flags = Vec::new();
        let mut files = Vec::new();
        let rest: Vec<String> = it.collect();
        let mut i = 0;
        while i < rest.len() {
            let Some(f) = rest[i].strip_prefix("--").map(str::to_string) else {
                files.push(rest[i].clone());
                i += 1;
                continue;
            };
            let takes = !SWITCHES.contains(&f.as_str());
            let v = if takes {
                i += 1;
                Some(rest.get(i).cloned().unwrap_or_else(|| usage()))
            } else {
                None
            };
            match f.as_str() {
                "port" => opts.port = v.unwrap().parse().unwrap_or_else(|_| usage()),
                "job-timeout" => opts.job_timeout_s = v.unwrap().parse().unwrap_or_else(|_| usage()),
                _ => flags.push((f, v)),
            }
            i += 1;
        }
        Args { host, cmd, opts, flags, files }
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.flags.iter().find(|(f, _)| f == k).and_then(|(_, v)| v.as_deref())
    }
    fn has(&self, k: &str) -> bool {
        self.flags.iter().any(|(f, _)| f == k)
    }
}

fn print_entries(title: &str, e: &[Entry]) {
    println!("== {title}");
    for x in e {
        println!("  {x}");
    }
}

fn connect(a: &Args) -> esci2::Result<Scanner> {
    Scanner::connect(&a.host, &a.opts)
}

fn cmd_info(a: &Args) -> esci2::Result<()> {
    let mut s = connect(a)?;
    let r = (|| {
        print_entries("INFO", &s.info()?);
        print_entries("CAPA", &s.capabilities()?);
        match s.capabilities_back() {
            Ok(e) => print_entries("CAPB", &e),
            Err(e) => println!("== CAPB: {e}"),
        }
        print_entries("STAT", &s.status()?);
        Ok(())
    })();
    s.close()?;
    r
}

fn cmd_status(a: &Args) -> esci2::Result<()> {
    let mut s = connect(a)?;
    let r = s.status().map(|e| print_entries("STAT", &e));
    s.close()?;
    r
}

fn cmd_listen(a: &Args) -> esci2::Result<()> {
    loop {
        let mut c = match IsConnection::connect(&a.host, &a.opts) {
            Ok(c) => c,
            Err(Error::Refused(st)) => {
                eprintln!("scanner {st}; retrying in 10 s");
                std::thread::sleep(Duration::from_secs(10));
                continue;
            }
            Err(e) => return Err(e),
        };
        eprintln!("listening for panel events on {}", a.host);
        loop {
            let ev = c.wait_event()?;
            println!("event: {ev:?}");
            if ev == Event::StartScanning {
                if let Some(cmd) = a.get("exec") {
                    // Release the scanner so the command (e.g. sane-airscan) can use it.
                    c.end_job()?;
                    drop(c);
                    eprintln!("running: {cmd}");
                    let st = Command::new("sh").arg("-c").arg(cmd).status()?;
                    eprintln!("command exited: {st}");
                    break;
                }
            }
            if ev == Event::Disconnect {
                break;
            }
        }
    }
}

fn write_page(dir: &Path, n: usize, p: &Page, params: &ScanParams) -> esci2::Result<PathBuf> {
    let path = p.save(dir, n, params)?;
    let (w, h) = p.size();
    println!("wrote {} ({}x{}, {} bytes{})", path.display(), w, h, p.data.len(), if p.double_feed { ", DOUBLE FEED" } else { "" });
    Ok(path)
}

fn cmd_scan(a: &Args) -> esci2::Result<()> {
    let dpi: i32 = a.get("dpi").map_or(300, |v| v.parse().unwrap_or_else(|_| usage()));
    let format = match a.get("format").unwrap_or("jpg") {
        "jpg" | "jpeg" => Code::new("JPG"),
        "raw" | "pnm" => Code::new("RAW"),
        _ => usage(),
    };
    let (wmm, hmm) = a
        .get("size")
        .and_then(|s| s.split_once('x'))
        .map(|(w, h)| (w.parse().unwrap_or_else(|_| usage()), h.parse().unwrap_or_else(|_| usage())))
        .unwrap_or((210.0, 297.0));
    let params = ScanParams {
        source: if a.has("flatbed") { Source::Flatbed } else { Source::Adf { duplex: a.has("duplex") } },
        resolution: (dpi, dpi),
        color: Code::new(a.get("color").unwrap_or("C024")),
        format,
        jpeg_quality: Some(a.get("quality").map_or(85, |v| v.parse().unwrap_or_else(|_| usage()))),
        pages: Some(a.get("pages").map_or(0, |v| v.parse().unwrap_or_else(|_| usage()))),
        ..Default::default()
    }
    .with_area_mm(wmm, hmm);
    let mut params = params;
    let double_feed: DoubleFeed = a.get("double-feed").map_or(Ok(DoubleFeed::Off), str::parse).unwrap_or_else(|e| {
        eprintln!("{e}");
        usage()
    });
    let dir = PathBuf::from(a.get("out").unwrap_or("."));
    std::fs::create_dir_all(&dir)?;

    let mut s = connect(a)?;
    let info = s.info().unwrap_or_default();
    // Gamma, colour matrix and double-feed detection as epsonscan2 sends them,
    // as far as the scanner advertises them.
    match s.capabilities() {
        Ok(capa) => {
            for n in params.adapt_to(&capa, double_feed) {
                eprintln!("{n}");
            }
        }
        Err(e) => eprintln!("CAPA failed ({e}); using basic parameters"),
    }
    let backgrounds = [BackgroundLevel::from_info(&info, false), BackgroundLevel::from_info(&info, true)];
    // Set up post-processing before scanning so a missing plugin or model fails early.
    let pp = if wants_pp(a) {
        let product = esci2::codec::find(&info, "#PRD").and_then(|e| e.first_text());
        match pp::setup(a, product.as_deref()) {
            Ok(p) => Some(p),
            Err(e) => {
                s.close()?;
                return Err(e);
            }
        }
    } else {
        None
    };
    if a.has("button") {
        let _ = s.push_scan_ready(true);
        eprintln!("press the Scan button on the scanner…");
        loop {
            if s.wait_event()? == Event::StartScanning {
                break;
            }
        }
    }
    let mut n = 0usize;
    let mut written = Vec::new();
    let r = s.scan(&params, |p| {
        if p.surface.as_str() != "IMGB" {
            n += 1;
        }
        written.push(write_page(&dir, n.max(1), &p, &params)?);
        Ok(())
    });
    s.close()?;
    let sides = r?;
    eprintln!("done: {sides} page side(s)");
    if let Some(pp) = pp {
        let q = params.jpeg_quality.unwrap_or(85) as u8;
        let mut kept = Vec::new();
        for path in &written {
            let back =
                esci2::pages::PageName::parse(&path.file_name().unwrap_or_default().to_string_lossy()).is_some_and(|n| n.side == 'b');
            if pp::run_file(&pp, path, path, dpi as u16, q, false, backgrounds[back as usize])? {
                kept.push(path.clone());
            }
        }
        if kept.len() < written.len() {
            match esci2::pages::renumber_files(&kept) {
                Ok(renamed) => {
                    if renamed != kept {
                        eprintln!("renumbered {} page(s) after removing blank ones", renamed.len());
                    }
                    kept = renamed;
                }
                Err(e) => eprintln!("not renumbering: {e}"),
            }
        }
        written = kept;
    }
    if let Some(pdf) = a.get("pdf") {
        if written.is_empty() {
            eprintln!("no pages left; not writing {pdf}");
        } else {
            esci2::pdf::write_files(Path::new(pdf), &written, dpi as f64)?;
            eprintln!("wrote {pdf} ({} page(s))", written.len());
        }
    }
    Ok(())
}

fn cmd_pdf(a: &Args) -> esci2::Result<()> {
    let Some((out, pages)) = a.files.split_first() else { usage() };
    if pages.is_empty() {
        usage();
    }
    let dpi: f64 = a.get("dpi").map_or(300.0, |v| v.parse().unwrap_or_else(|_| usage()));
    let files: Vec<PathBuf> = pages.iter().map(PathBuf::from).collect();
    esci2::pdf::write_files(Path::new(out), &files, dpi)?;
    eprintln!("wrote {out} ({} page(s))", files.len());
    Ok(())
}

fn wants_pp(a: &Args) -> bool {
    PP_FLAGS.iter().any(|f| a.has(f))
}

fn cmd_process(a: &Args) -> esci2::Result<()> {
    if a.files.is_empty() {
        usage();
    }
    if !wants_pp(a) {
        eprintln!("nothing to do: give --skip-blank, --auto-color, --crop and/or --punch-holes");
        exit(2);
    }
    let pp = pp::setup(a, None)?;
    let out = PathBuf::from(a.get("out").unwrap_or("processed"));
    let dry = a.has("dry-run");
    if !dry {
        std::fs::create_dir_all(&out)?;
    }
    let dpi: u16 = a.get("dpi").map_or(300, |v| v.parse().unwrap_or_else(|_| usage()));
    let q: u8 = a.get("quality").map_or(85, |v| v.parse().unwrap_or_else(|_| usage()));
    let (mut kept, mut blank, mut failed) = (0, 0, 0);
    for f in &a.files {
        let src = PathBuf::from(f);
        let dst = out.join(src.file_name().unwrap_or_default());
        if !dry && dst.canonicalize().ok() == src.canonicalize().ok() {
            eprintln!("{f}: refusing to overwrite the input (choose another --out)");
            failed += 1;
            continue;
        }
        match pp::run_file(&pp, &src, &dst, dpi, q, dry, None) {
            Ok(true) => kept += 1,
            Ok(false) => blank += 1,
            Err(e) => {
                eprintln!("{f}: {e}");
                failed += 1;
            }
        }
    }
    eprintln!("{kept} kept, {blank} blank{}", if failed > 0 { format!(", {failed} failed") } else { String::new() });
    if failed > 0 {
        exit(1);
    }
    Ok(())
}

mod pp {
    use super::{usage, Args};
    use esci2::postprocess::{Options, Plugins};
    use std::path::{Path, PathBuf};

    pub struct Pp {
        plugins: Plugins,
        opts: Options,
    }

    pub fn setup(a: &Args, product: Option<&str>) -> esci2::Result<Pp> {
        let dir = a.get("plugins").map(PathBuf::from);
        let model = a
            .get("model")
            .or(product)
            .ok_or_else(|| esci2::Error::PostProcess("which scanner model? give --model, e.g. --model DS-80W or --model ES0180".into()))?;
        let plugins = Plugins::find(dir.as_deref(), model)?;
        let bad = |e: String| -> ! {
            eprintln!("{e}");
            usage()
        };
        let opts = Options {
            skip_blank: a.has("skip-blank").then(|| {
                a.get("blank-level").map_or(10, |v| {
                    v.parse::<u8>().ok().filter(|l| (1..=30).contains(l)).unwrap_or_else(|| bad("--blank-level must be 1-30".into()))
                })
            }),
            auto_color: a.has("auto-color"),
            crop: a.has("crop"),
            punch_holes: a.get("punch-holes").map(|v| v.parse().unwrap_or_else(|e| bad(e))),
            background: a.get("bg").filter(|v| *v != "auto").map(|v| v.parse().unwrap_or_else(|e| bad(e))),
            scanner_background: None,
        };
        eprintln!("post-processing with Epson plugins for {} ({})", plugins.model, plugins.dir.display());
        Ok(Pp { plugins, opts })
    }

    /// Process `src` into `dst` (may be the same file). Returns false for a
    /// blank page (nothing written; `dst` removed if it is `src`).
    pub fn run_file(
        pp: &Pp,
        src: &Path,
        dst: &Path,
        dpi: u16,
        quality: u8,
        dry_run: bool,
        scanner_bg: Option<esci2::BackgroundLevel>,
    ) -> esci2::Result<bool> {
        let bytes = std::fs::read(src)?;
        let opts = Options { scanner_background: scanner_bg, ..pp.opts.clone() };
        let (out, _, p) = pp.plugins.process_bytes(&bytes, dpi, quality, &opts)?;
        let what = if p.notes.is_empty() { "unchanged".to_string() } else { p.notes.join(", ") };
        match out {
            None => {
                println!("{}: {what} → skipped", src.display());
                if !dry_run && src == dst {
                    std::fs::remove_file(src)?;
                }
                Ok(false)
            }
            Some(data) => {
                if dry_run {
                    println!("{}: {what}", src.display());
                } else {
                    if src != dst || p.changed {
                        std::fs::write(dst, &data)?;
                    }
                    println!("{}: {what} → {}", src.display(), dst.display());
                }
                Ok(true)
            }
        }
    }
}

fn main() {
    let a = Args::parse();
    let r = match a.cmd.as_str() {
        "info" => cmd_info(&a),
        "status" => cmd_status(&a),
        "listen" => cmd_listen(&a),
        "scan" => cmd_scan(&a),
        "process" => cmd_process(&a),
        "pdf" => cmd_pdf(&a),
        _ => usage(),
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        exit(1);
    }
}
