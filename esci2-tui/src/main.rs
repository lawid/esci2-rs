//! `esci2-tui` – interactive terminal front-end for one-off scans.
//!
//! ```text
//! esci2-tui [host]
//! ```
//!
//! Meant for when `esci2-daemon` is *not* running (the scanner accepts only one
//! session at a time). Settings are remembered in
//! `~/.config/esci2-tui/tui.conf`.
//!
//! Build with `cargo build --release -p esci2-tui`.

use esci2::codec;
use esci2::error::describe_factor;
use esci2::esci2::{Progress, ScanParams, Source};
use esci2::{Code, ConnectOptions, ConnectStatus, DaemonConfig, Entry, Error, Event as ScanEvent, Scanner};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Clear, Gauge, Paragraph, Wrap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ---- option tables ------------------------------------------------------------

const DPIS: [i32; 7] = [100, 150, 200, 240, 300, 400, 600];
const COLORS: [(&str, &str); 3] = [("C024", "Colour"), ("M008", "Grayscale"), ("M001", "Black & white")];
const PAPERS: [(&str, f64, f64); 7] = [
    ("A4", 210.0, 297.0),
    ("A5", 148.0, 210.0),
    ("A6", 105.0, 148.0),
    ("Letter", 215.9, 279.4),
    ("Legal", 215.9, 355.6),
    ("Business card", 55.0, 91.0),
    ("Receipt (80 mm)", 80.0, 297.0),
];
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// ---- settings -------------------------------------------------------------------

#[derive(Clone)]
struct Settings {
    host: String,
    duplex: bool,
    dpi: usize,
    color: usize,
    jpeg: bool,
    quality: u8,
    paper: usize,
    pages: u32,
    out: String,
    button: bool,
    /// ADF document mode: one document from several passes, page by page.
    adf: bool,
    double_feed: esci2::DoubleFeed,
    /// `off`, `also` or `only`, like the daemon's `pdf`.
    pdf: String,
    skip_blank: bool,
    blank_level: u8,
    auto_color: bool,
    crop: bool,
    /// `off`, `all`, `top-bottom`, `left-right`.
    punch_holes: String,
    /// `auto` or `R,G,B,RANGE`.
    background: String,
    model: String,
    plugins: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            host: String::new(),
            duplex: false,
            dpi: 4,
            color: 0,
            jpeg: true,
            quality: 85,
            paper: 0,
            pages: 0,
            out: "~/Scans".into(),
            button: false,
            adf: false,
            double_feed: esci2::DoubleFeed::Off,
            pdf: "off".into(),
            skip_blank: false,
            blank_level: 10,
            auto_color: false,
            crop: false,
            punch_holes: "off".into(),
            background: "auto".into(),
            model: String::new(),
            plugins: String::new(),
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

fn config_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("esci2-tui/tui.conf")
}

impl Settings {
    fn load() -> Settings {
        let mut s = Settings::default();
        let Ok(text) = std::fs::read_to_string(config_path()) else { return s };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "host" => s.host = v.into(),
                "duplex" => s.duplex = v == "true",
                "dpi" => s.dpi = DPIS.iter().position(|d| d.to_string() == v).unwrap_or(s.dpi),
                "color" => s.color = COLORS.iter().position(|c| c.0 == v).unwrap_or(s.color),
                "format" => s.jpeg = v != "pnm",
                "quality" => s.quality = v.parse().unwrap_or(s.quality).clamp(10, 100),
                "paper" => s.paper = PAPERS.iter().position(|p| p.0 == v).unwrap_or(s.paper),
                "pages" => s.pages = v.parse().unwrap_or(0),
                "out" => s.out = v.into(),
                "trigger" => s.button = v == "button",
                "mode" => s.adf = v == "adf",
                "double_feed" => s.double_feed = v.parse().unwrap_or(s.double_feed),
                "pdf" if esci2::config::valid_pdf(v) => s.pdf = v.into(),
                "skip_blank" => s.skip_blank = v == "true",
                "blank_level" => s.blank_level = v.parse().unwrap_or(s.blank_level).clamp(1, 30),
                "auto_color" => s.auto_color = v == "true",
                "crop" => s.crop = v == "true",
                "punch_holes" if esci2::config::valid_punch_holes(v) => s.punch_holes = v.into(),
                "background" if esci2::config::valid_background(v) => s.background = v.into(),
                "model" => s.model = v.into(),
                "plugins" => s.plugins = v.into(),
                _ => {}
            }
        }
        s
    }

    fn save(&self) {
        let p = config_path();
        let _ = std::fs::create_dir_all(p.parent().unwrap_or(Path::new(".")));
        let text = format!(
            "host={}\nduplex={}\ndpi={}\ncolor={}\nformat={}\nquality={}\npaper={}\npages={}\nout={}\nmode={}\ntrigger={}\n\
             double_feed={}\npdf={}\nskip_blank={}\nblank_level={}\nauto_color={}\ncrop={}\npunch_holes={}\n\
             background={}\nmodel={}\nplugins={}\n",
            self.host,
            self.duplex,
            DPIS[self.dpi],
            COLORS[self.color].0,
            if self.jpeg { "jpg" } else { "pnm" },
            self.quality,
            PAPERS[self.paper].0,
            self.pages,
            self.out,
            if self.adf { "adf" } else { "regular" },
            if self.button { "button" } else { "now" },
            self.double_feed,
            self.pdf,
            self.skip_blank,
            self.blank_level,
            self.auto_color,
            self.crop,
            self.punch_holes,
            self.background,
            self.model,
            self.plugins,
        );
        let _ = std::fs::write(p, text);
    }

    /// 1-bit black & white can't be JPEG-compressed.
    fn effective_jpeg(&self) -> bool {
        self.jpeg && COLORS[self.color].0 != "M001"
    }

    /// Any post-processing step switched on?
    fn postprocess_enabled(&self) -> bool {
        self.skip_blank || self.auto_color || self.crop || self.punch_holes != "off"
    }

    fn params(&self) -> ScanParams {
        let dpi = DPIS[self.dpi];
        let (_, w, h) = PAPERS[self.paper];
        let jpeg = self.effective_jpeg();
        ScanParams {
            source: Source::Adf { duplex: self.duplex },
            resolution: (dpi, dpi),
            color: Code::new(COLORS[self.color].0),
            format: Code::new(if jpeg { "JPG" } else { "RAW" }),
            jpeg_quality: jpeg.then_some(self.quality as u16),
            pages: Some(self.pages as i32),
            ..Default::default()
        }
        .with_area_mm(w, h)
    }
}

// ---- form fields ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Host,
    Sides,
    Dpi,
    Color,
    Format,
    Quality,
    Paper,
    Pages,
    DoubleFeed,
    Out,
    Pdf,
    Mode,
    Trigger,
    SkipBlank,
    BlankLevel,
    AutoColor,
    Crop,
    PunchHoles,
    Background,
    Model,
    Plugins,
    ScanButton,
}

const FIELDS: [Field; 22] = [
    Field::Host,
    Field::Sides,
    Field::Dpi,
    Field::Color,
    Field::Format,
    Field::Quality,
    Field::Paper,
    Field::Pages,
    Field::DoubleFeed,
    Field::Out,
    Field::Pdf,
    Field::Mode,
    Field::Trigger,
    Field::SkipBlank,
    Field::BlankLevel,
    Field::AutoColor,
    Field::Crop,
    Field::PunchHoles,
    Field::Background,
    Field::Model,
    Field::Plugins,
    Field::ScanButton,
];

impl Field {
    fn label(self) -> &'static str {
        match self {
            Field::Host => "Scanner",
            Field::Sides => "Sides",
            Field::Dpi => "Resolution",
            Field::Color => "Colour",
            Field::Format => "Format",
            Field::Quality => "Quality",
            Field::Paper => "Paper",
            Field::Pages => "Pages",
            Field::DoubleFeed => "Double feed",
            Field::Out => "Save to",
            Field::Pdf => "PDF",
            Field::Mode => "Mode",
            Field::Trigger => "Start",
            Field::SkipBlank => "Skip blank",
            Field::BlankLevel => "Blank level",
            Field::AutoColor => "Auto colour",
            Field::Crop => "Crop",
            Field::PunchHoles => "Punch holes",
            Field::Background => "Background",
            Field::Model => "Model",
            Field::Plugins => "Plugins",
            Field::ScanButton => "",
        }
    }
    fn is_text(self) -> bool {
        matches!(self, Field::Host | Field::Out | Field::Background | Field::Model | Field::Plugins)
    }
    /// First field of the post-processing group (drawn with a heading).
    fn starts_postprocess(self) -> bool {
        self == Field::SkipBlank
    }
}

fn cycle(i: usize, n: usize, d: i32) -> usize {
    ((i as i32 + d).rem_euclid(n as i32)) as usize
}

impl Settings {
    fn value(&self, f: Field) -> String {
        match f {
            Field::Host => {
                if self.host.is_empty() {
                    "‹enter address›".into()
                } else {
                    self.host.clone()
                }
            }
            Field::Sides => if self.duplex { "Both sides (duplex)" } else { "Front only" }.into(),
            Field::Dpi => format!("{} dpi", DPIS[self.dpi]),
            Field::Color => COLORS[self.color].1.into(),
            Field::Format => match (self.jpeg, self.effective_jpeg()) {
                (_, true) => "JPEG".into(),
                (true, false) => "PNM (B&W is never JPEG)".into(),
                (false, _) => "PNM (uncompressed)".into(),
            },
            Field::Quality => {
                if self.effective_jpeg() {
                    format!("{}", self.quality)
                } else {
                    "–".into()
                }
            }
            Field::Paper => {
                let (n, w, h) = PAPERS[self.paper];
                format!("{n}  {w}×{h} mm")
            }
            Field::Pages => {
                if self.pages == 0 {
                    "All in feeder".into()
                } else {
                    format!("{}", self.pages)
                }
            }
            Field::Out => self.out.clone(),
            Field::Mode => if self.adf { "ADF document (page by page)" } else { "Regular" }.into(),
            Field::Trigger => if self.button { "When Scan button is pressed" } else { "Immediately" }.into(),
            Field::DoubleFeed => match self.double_feed {
                esci2::DoubleFeed::Off => "Off".into(),
                d => format!("{} (if supported)", d.to_string().replace('-', " ")),
            },
            Field::Pdf => PDF_MODES.iter().find(|m| m.0 == self.pdf).map_or(self.pdf.clone(), |m| m.1.into()),
            Field::SkipBlank => if self.skip_blank { "Yes" } else { "No" }.into(),
            Field::BlankLevel => format!("{} / 30", self.blank_level),
            Field::AutoColor => if self.auto_color { "Yes (grey/B&W as greyscale)" } else { "No" }.into(),
            Field::Crop => if self.crop { "Yes (crop + deskew)" } else { "No" }.into(),
            Field::PunchHoles => PUNCH_AREAS.iter().find(|m| m.0 == self.punch_holes).map_or(self.punch_holes.clone(), |m| m.1.into()),
            Field::Background => if self.background == "auto" { "auto (from scanner)" } else { &self.background }.into(),
            Field::Model => if self.model.is_empty() { "– (from scanner)" } else { &self.model }.into(),
            Field::Plugins => if self.plugins.is_empty() { "– (default search)" } else { &self.plugins }.into(),
            Field::ScanButton => String::new(),
        }
    }

    fn adjust(&mut self, f: Field, d: i32) {
        match f {
            Field::Sides => self.duplex = !self.duplex,
            Field::Dpi => self.dpi = (self.dpi as i32 + d).clamp(0, DPIS.len() as i32 - 1) as usize,
            Field::Color => self.color = cycle(self.color, COLORS.len(), d),
            Field::Format => self.jpeg = !self.jpeg,
            Field::Quality => self.quality = (self.quality as i32 + 5 * d).clamp(10, 100) as u8,
            Field::Paper => self.paper = cycle(self.paper, PAPERS.len(), d),
            Field::Pages => self.pages = (self.pages as i32 + d).clamp(0, 999) as u32,
            Field::Mode => self.adf = !self.adf,
            Field::Trigger => self.button = !self.button,
            Field::DoubleFeed => {
                let i = DOUBLE_FEEDS.iter().position(|x| *x == self.double_feed).unwrap_or(0);
                self.double_feed = DOUBLE_FEEDS[cycle(i, DOUBLE_FEEDS.len(), d)];
            }
            Field::Pdf => {
                let i = PDF_MODES.iter().position(|m| m.0 == self.pdf).unwrap_or(0);
                self.pdf = PDF_MODES[cycle(i, PDF_MODES.len(), d)].0.into();
            }
            Field::SkipBlank => self.skip_blank = !self.skip_blank,
            Field::BlankLevel => self.blank_level = (self.blank_level as i32 + d).clamp(1, 30) as u8,
            Field::AutoColor => self.auto_color = !self.auto_color,
            Field::Crop => self.crop = !self.crop,
            Field::PunchHoles => {
                let i = PUNCH_AREAS.iter().position(|m| m.0 == self.punch_holes).unwrap_or(0);
                self.punch_holes = PUNCH_AREAS[cycle(i, PUNCH_AREAS.len(), d)].0.into();
            }
            _ => {}
        }
    }
}

// ---- daemon config tab ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Scan,
    Daemon,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DField {
    Host,
    Sides,
    Dpi,
    Color,
    Format,
    Quality,
    Paper,
    DoubleFeed,
    Out,
    Pdf,
    ExecAfter,
    SkipBlank,
    BlankLevel,
    AutoColor,
    Crop,
    PunchHoles,
    Background,
    Model,
    Plugins,
    Ready,
    RetryMax,
    Keepalive,
    JobTimeout,
    Trace,
    Save,
}

const DFIELDS: [DField; 25] = [
    DField::Host,
    DField::Sides,
    DField::Dpi,
    DField::Color,
    DField::Format,
    DField::Quality,
    DField::Paper,
    DField::DoubleFeed,
    DField::Out,
    DField::Pdf,
    DField::ExecAfter,
    DField::SkipBlank,
    DField::BlankLevel,
    DField::AutoColor,
    DField::Crop,
    DField::PunchHoles,
    DField::Background,
    DField::Model,
    DField::Plugins,
    DField::Ready,
    DField::RetryMax,
    DField::Keepalive,
    DField::JobTimeout,
    DField::Trace,
    DField::Save,
];
const RETRY_STEPS: [i64; 7] = [5, 10, 15, 30, 60, 120, 300];
const KEEPALIVE_STEPS: [i64; 5] = [30, 60, 120, 180, 300];
const JOB_TIMEOUT_STEPS: [i64; 7] = [60, 120, 300, 600, 900, 1800, 3600];
const DOUBLE_FEEDS: [esci2::DoubleFeed; 4] =
    [esci2::DoubleFeed::Off, esci2::DoubleFeed::Low, esci2::DoubleFeed::High, esci2::DoubleFeed::VeryLow];
const PDF_MODES: [(&str, &str); 3] = [("off", "No"), ("also", "Pages + PDF"), ("only", "PDF only")];
const PUNCH_AREAS: [(&str, &str); 4] =
    [("off", "Off"), ("all", "All edges"), ("top-bottom", "Top + bottom"), ("left-right", "Left + right")];

impl DField {
    fn label(self) -> &'static str {
        match self {
            DField::Host => "Scanner",
            DField::Sides => "Sides",
            DField::Dpi => "Resolution",
            DField::Color => "Colour",
            DField::Format => "Format",
            DField::Quality => "Quality",
            DField::Paper => "Paper",
            DField::DoubleFeed => "Double feed",
            DField::Out => "Save to",
            DField::Pdf => "PDF",
            DField::ExecAfter => "Run after",
            DField::SkipBlank => "Skip blank",
            DField::BlankLevel => "Blank level",
            DField::AutoColor => "Auto colour",
            DField::Crop => "Crop",
            DField::PunchHoles => "Punch holes",
            DField::Background => "Background",
            DField::Model => "Model",
            DField::Plugins => "Plugins",
            DField::Ready => "Panel ready",
            DField::RetryMax => "Retry max",
            DField::Keepalive => "Keep-alive",
            DField::JobTimeout => "Job timeout",
            DField::Trace => "Trace",
            DField::Save => "",
        }
    }
    /// Fields edited as text with Enter (Paper also cycles presets with ←→).
    fn is_text(self) -> bool {
        matches!(
            self,
            DField::Host | DField::Out | DField::ExecAfter | DField::Paper | DField::Background | DField::Model | DField::Plugins
        )
    }
    /// Text fields without ←→ presets.
    fn text_only(self) -> bool {
        self.is_text() && self != DField::Paper
    }
    fn section_break(self) -> bool {
        matches!(self, DField::Sides | DField::Out | DField::SkipBlank | DField::Ready)
    }
}

fn paper_index(size: (f64, f64)) -> Option<usize> {
    PAPERS.iter().position(|(_, w, h)| (w - size.0).abs() < 0.5 && (h - size.1).abs() < 0.5)
}

/// Step to the neighbour of the list entry nearest to `cur`.
fn step_list(list: &[i64], cur: i64, d: i32) -> i64 {
    let i = (0..list.len()).min_by_key(|&i| (list[i] - cur).abs()).unwrap_or(0);
    list[(i as i32 + d).clamp(0, list.len() as i32 - 1) as usize]
}

fn fmt_size(s: (f64, f64)) -> String {
    let f = |v: f64| if v.fract() == 0.0 { format!("{v:.0}") } else { format!("{v}") };
    format!("{}x{}", f(s.0), f(s.1))
}

fn dvalue(dc: &DaemonConfig, f: DField) -> String {
    match f {
        DField::Host => {
            if dc.host.is_empty() {
                "‹enter address›".into()
            } else {
                dc.host.clone()
            }
        }
        DField::Sides => if dc.duplex { "Both sides (duplex)" } else { "Front only" }.into(),
        DField::Dpi => format!("{} dpi", dc.dpi),
        DField::Color => COLORS.iter().find(|c| c.0 == dc.color).map_or(dc.color.clone(), |c| c.1.to_string()),
        DField::Format => match (dc.jpeg, dc.effective_jpeg()) {
            (_, true) => "JPEG".into(),
            (true, false) => "PNM (B&W is never JPEG)".into(),
            (false, _) => "PNM (uncompressed)".into(),
        },
        DField::Quality => {
            if dc.effective_jpeg() {
                dc.quality.to_string()
            } else {
                "–".into()
            }
        }
        DField::Paper => match paper_index(dc.size_mm) {
            Some(i) => format!("{}  {}×{} mm", PAPERS[i].0, PAPERS[i].1, PAPERS[i].2),
            None => format!("Custom  {} mm", fmt_size(dc.size_mm)),
        },
        DField::DoubleFeed => match dc.double_feed {
            esci2::DoubleFeed::Off => "Off".into(),
            d => format!("{} (if supported)", d.to_string().replace('-', " ")),
        },
        DField::Out => dc.out.clone(),
        DField::Pdf => PDF_MODES.iter().find(|m| m.0 == dc.pdf).map_or(dc.pdf.clone(), |m| m.1.into()),
        DField::SkipBlank => if dc.skip_blank { "Yes" } else { "No" }.into(),
        DField::BlankLevel => format!("{} / 30", dc.blank_level),
        DField::AutoColor => if dc.auto_color { "Yes (grey / B&W pages as greyscale)" } else { "No" }.into(),
        DField::Crop => if dc.crop { "Yes (auto-crop + deskew)" } else { "No" }.into(),
        DField::PunchHoles => PUNCH_AREAS.iter().find(|m| m.0 == dc.punch_holes).map_or(dc.punch_holes.clone(), |m| m.1.into()),
        DField::Background => {
            if dc.background == "auto" {
                "auto (measured by the scanner)".into()
            } else {
                dc.background.clone()
            }
        }
        DField::Model => if dc.model.is_empty() { "– (asked from the scanner)" } else { &dc.model }.into(),
        DField::Plugins => if dc.plugins.is_empty() { "– (default search)" } else { &dc.plugins }.into(),
        DField::ExecAfter => {
            if dc.exec_after.is_empty() {
                "–".into()
            } else {
                dc.exec_after.clone()
            }
        }
        DField::Ready => if dc.ready { "Yes (SRDY)" } else { "No" }.into(),
        DField::RetryMax => format!("{} s", dc.retry_max),
        DField::Keepalive => format!("{} s", dc.keepalive),
        DField::JobTimeout => format!("{} s", dc.job_timeout),
        DField::Trace => ["off", "1 · commands", "2 · frames", "3 · full dumps"][dc.trace.min(3) as usize].into(),
        DField::Save => String::new(),
    }
}

fn dadjust(dc: &mut DaemonConfig, f: DField, d: i32) {
    match f {
        DField::Sides => dc.duplex = !dc.duplex,
        DField::Dpi => dc.dpi = step_list(&DPIS.map(i64::from), dc.dpi as i64, d) as i32,
        DField::Color => {
            let i = COLORS.iter().position(|c| c.0 == dc.color).unwrap_or(0);
            dc.color = COLORS[cycle(i, COLORS.len(), d)].0.into();
        }
        DField::Format => dc.jpeg = !dc.jpeg,
        DField::Quality => dc.quality = (dc.quality as i32 + 5 * d).clamp(10, 100) as u16,
        DField::Paper => {
            let i = paper_index(dc.size_mm).map_or(0, |i| cycle(i, PAPERS.len(), d));
            dc.size_mm = (PAPERS[i].1, PAPERS[i].2);
        }
        DField::DoubleFeed => {
            let i = DOUBLE_FEEDS.iter().position(|x| *x == dc.double_feed).unwrap_or(0);
            dc.double_feed = DOUBLE_FEEDS[cycle(i, DOUBLE_FEEDS.len(), d)];
        }
        DField::Pdf => {
            let i = PDF_MODES.iter().position(|m| m.0 == dc.pdf).unwrap_or(0);
            dc.pdf = PDF_MODES[cycle(i, PDF_MODES.len(), d)].0.into();
        }
        DField::SkipBlank => dc.skip_blank = !dc.skip_blank,
        DField::BlankLevel => dc.blank_level = (dc.blank_level as i32 + d).clamp(1, 30) as u8,
        DField::AutoColor => dc.auto_color = !dc.auto_color,
        DField::Crop => dc.crop = !dc.crop,
        DField::PunchHoles => {
            let i = PUNCH_AREAS.iter().position(|m| m.0 == dc.punch_holes).unwrap_or(0);
            dc.punch_holes = PUNCH_AREAS[cycle(i, PUNCH_AREAS.len(), d)].0.into();
        }
        DField::Ready => dc.ready = !dc.ready,
        DField::RetryMax => dc.retry_max = step_list(&RETRY_STEPS, dc.retry_max as i64, d) as u64,
        DField::Keepalive => dc.keepalive = step_list(&KEEPALIVE_STEPS, dc.keepalive as i64, d) as u64,
        DField::JobTimeout => dc.job_timeout = step_list(&JOB_TIMEOUT_STEPS, dc.job_timeout as i64, d) as u32,
        DField::Trace => dc.trace = (dc.trace as i32 + d).clamp(0, 3) as u8,
        _ => {}
    }
}

/// What the installed quadlet says about mounts and overrides.
#[derive(Clone, Default)]
struct Quadlet {
    path: PathBuf,
    /// `--out` passed on the container's command line (overrides `out`).
    out_override: Option<String>,
    /// `--config` path inside the container.
    config_arg: Option<String>,
    /// `Volume=` entries (host path or named volume, container), `%h` expanded.
    volumes: Vec<(String, String)>,
}

/// A `Volume=` source that names a Podman volume rather than a host path.
fn is_named_volume(src: &str) -> bool {
    !src.is_empty() && !src.starts_with(['/', '.', '~', '%'])
}

/// Host directory behind a Podman named volume (rootless: a plain directory
/// owned by the user). With `create`, a missing volume is created first.
/// Successful lookups are cached; the Status panel asks every few seconds.
fn podman_volume_dir(name: &str, create: bool) -> Option<PathBuf> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(p) = cache.lock().ok()?.get(name) {
        return Some(p.clone());
    }
    let podman = |args: &[&str]| {
        std::process::Command::new("podman").args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()
    };
    if create {
        podman(&["volume", "create", "--ignore", name]);
    }
    let out = podman(&["volume", "inspect", "--format", "{{.Mountpoint}}", name])?;
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || dir.is_empty() {
        return None;
    }
    let dir = PathBuf::from(dir);
    cache.lock().ok()?.insert(name.to_string(), dir.clone());
    Some(dir)
}

impl Quadlet {
    fn path() -> PathBuf {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"))
            .join("containers/systemd/esci2-daemon.container")
    }

    fn read() -> Option<Quadlet> {
        let path = Quadlet::path();
        let text = std::fs::read_to_string(&path).ok()?;
        let h = home().to_string_lossy().into_owned();
        let mut q = Quadlet { path, ..Default::default() };
        for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
            if let Some(v) = line.strip_prefix("Exec=") {
                let words: Vec<&str> = v.split_whitespace().collect();
                let after = |flag: &str| words.iter().position(|w| *w == flag).and_then(|i| words.get(i + 1)).map(|s| s.to_string());
                q.out_override = after("--out");
                q.config_arg = after("--config");
            } else if let Some(v) = line.strip_prefix("Volume=") {
                let mut parts = v.splitn(3, ':');
                if let (Some(src), Some(dst)) = (parts.next(), parts.next()) {
                    q.volumes.push((src.replace("%h", &h), dst.to_string()));
                }
            }
        }
        Some(q)
    }

    /// `Volume=` source mounted at `container_path`: a host path or a volume name.
    fn source_for(&self, container_path: &str) -> Option<&str> {
        self.volumes.iter().find(|(_, dst)| dst == container_path).map(|(src, _)| src.as_str())
    }

    /// Host directory mounted at `container_path`, resolving named volumes.
    fn host_dir_for(&self, container_path: &str) -> Option<String> {
        let src = self.source_for(container_path)?;
        if is_named_volume(src) {
            podman_volume_dir(src, false).map(|d| d.to_string_lossy().into_owned())
        } else {
            Some(src.to_string())
        }
    }

    /// The config file as the host sees it, when the quadlet mounts the
    /// directory of `--config` from a named volume (created if missing).
    fn config_in_volume(&self) -> Option<(String, PathBuf)> {
        let arg = Path::new(self.config_arg.as_deref()?);
        let src = self.source_for(&arg.parent()?.to_string_lossy())?;
        if !is_named_volume(src) {
            return None;
        }
        Some((src.to_string(), podman_volume_dir(src, true)?.join(arg.file_name()?)))
    }
}

#[derive(Clone, Default)]
struct ServiceInfo {
    /// `None`: systemctl unavailable.
    load: Option<String>,
    active: String,
    sub: String,
}

impl ServiceInfo {
    fn query() -> ServiceInfo {
        let out = std::process::Command::new("systemctl")
            .args(["--user", "show", "-p", "LoadState,ActiveState,SubState", "esci2-daemon"])
            .stderr(std::process::Stdio::null())
            .output();
        let Ok(out) = out else { return ServiceInfo::default() };
        let text = String::from_utf8_lossy(&out.stdout);
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").to_string();
        ServiceInfo { load: Some(get("LoadState=")), active: get("ActiveState="), sub: get("SubState=") }
    }
    fn installed(&self) -> bool {
        self.load.as_deref().is_some_and(|l| l != "not-found" && !l.is_empty())
    }
    fn running(&self) -> bool {
        self.installed() && self.active == "active"
    }
}

/// Running inside a Podman/Docker container (e.g. `podman exec … esci2-tui`)?
fn in_container() -> bool {
    Path::new("/run/.containerenv").exists() || Path::new("/.dockerenv").exists()
}

fn tildify(p: &str) -> String {
    let h = home().to_string_lossy().into_owned();
    match p.strip_prefix(&h) {
        Some(rest) if !h.is_empty() => format!("~{rest}"),
        _ => p.to_string(),
    }
}

// ---- worker <-> UI messages ---------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Info,
    Good,
    Warn,
    Error,
    Trace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Connecting,
    Querying,
    WaitingButton,
    /// ADF document: between pages.
    AdfWaiting,
    Scanning,
    Processing,
    Cancelling,
}

#[derive(Clone, Default)]
struct ScannerInfo {
    /// ADF background level (front, back) from `INFO`, for crop / punch holes.
    backgrounds: [Option<esci2::BackgroundLevel>; 2],
    model: String,
    serial: String,
    firmware: String,
    battery: Option<String>,
    problems: Vec<String>,
    push_ready: bool,
    /// Automatic feeding mode (`INFO #JOB … AFM`).
    afm: bool,
}

struct SavedPage {
    name: String,
    size: (i64, i64),
    bytes: usize,
    double_feed: bool,
}

enum Msg {
    Log(Level, String),
    Phase(Phase),
    Info(ScannerInfo),
    Progress(Progress),
    Page(SavedPage),
    /// The batch's pages after post-processing (replaces the list).
    Pages(Vec<SavedPage>),
    /// Operation finished: `Ok(Some((sides, dir)))` for scans, `Ok(None)` for queries.
    Done(Result<Option<(usize, PathBuf)>, String>),
    Service(ServiceInfo),
    /// ADF document state (popup).
    Adf(AdfStatus),
}

fn send(tx: &Sender<Msg>, l: Level, s: impl Into<String>) {
    let _ = tx.send(Msg::Log(l, s.into()));
}

/// Turn library errors into something a person can act on.
fn explain(e: &Error) -> String {
    match e {
        Error::Refused(ConnectStatus::Reserved { by }) => {
            let who = by.map_or("another computer".to_string(), |ip| ip.to_string());
            format!("scanner is in use by {who}. Is esci2-daemon running? (systemctl --user stop esci2-daemon)")
        }
        Error::Refused(st) => format!("scanner refused the connection ({st})"),
        Error::Io(io) => match io.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                "scanner did not answer in time; is it switched on and on Wi-Fi?".into()
            }
            std::io::ErrorKind::ConnectionRefused => "connection refused; is the scanner switched on?".into(),
            _ if io.raw_os_error() == Some(113) => "no route to scanner; is it switched on and on Wi-Fi?".into(),
            _ => format!("network error: {io}"),
        },
        Error::Scanner { factor, .. } => format!("scanner reports: {}", describe_factor(factor.as_str())),
        other => other.to_string(),
    }
}

fn utc_stamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}_{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn new_batch_dir(base: &Path) -> std::io::Result<PathBuf> {
    let stamp = utc_stamp();
    let mut dir = base.join(&stamp);
    let mut n = 1;
    while dir.exists() {
        n += 1;
        dir = base.join(format!("{stamp}_{n}"));
    }
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn read_info(s: &mut Scanner, tx: &Sender<Msg>) -> esci2::Result<ScannerInfo> {
    let info = s.info()?;
    let text = |e: &[Entry], k: &str| codec::find(e, k).and_then(|x| x.first_text()).unwrap_or_default().trim().to_string();
    let mut si = ScannerInfo {
        model: text(&info, "#PRD"),
        serial: text(&info, "#S/N"),
        firmware: text(&info, "#VER"),
        push_ready: codec::find(&info, "#SRD").is_some(),
        afm: codec::find(&info, "#JOB").is_some_and(|j| j.has_code("AFM")),
        backgrounds: [esci2::BackgroundLevel::from_info(&info, false), esci2::BackgroundLevel::from_info(&info, true)],
        ..Default::default()
    };
    match s.status() {
        Ok(st) => {
            for e in &st {
                match e.key.as_str() {
                    "#BAT" => si.battery = e.first_code().map(|c| c.as_str().trim().to_string()),
                    "#ERR" | "#WRN" => {
                        let f = e.values.get(1).and_then(|v| v.as_code()).map(|c| describe_factor(c.as_str()).to_string());
                        si.problems.push(f.unwrap_or_else(|| e.to_string()));
                    }
                    _ => {}
                }
            }
        }
        Err(e) => send(tx, Level::Warn, format!("STAT failed: {}", explain(&e))),
    }
    Ok(si)
}

fn connect(host: &str, tx: &Sender<Msg>) -> esci2::Result<Scanner> {
    let _ = tx.send(Msg::Phase(Phase::Connecting));
    send(tx, Level::Info, format!("connecting to {host}…"));
    // `host` or `host:port` (IPv4 / names; the default port is 1865).
    let (host, port) = match host.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h, p.parse().map_err(|_| Error::Protocol(format!("bad port in {host:?}")))?),
        _ => (host, esci2::is::DEFAULT_PORT),
    };
    let opts = ConnectOptions { port, job_timeout_s: 60, ..Default::default() };
    Scanner::connect(host, &opts)
}

fn worker_info(host: String, tx: Sender<Msg>) {
    let r = (|| {
        let mut s = connect(&host, &tx)?;
        let _ = tx.send(Msg::Phase(Phase::Querying));
        let r = read_info(&mut s, &tx);
        let _ = s.close();
        r
    })();
    let done = match r {
        Ok(si) => {
            send(&tx, Level::Good, format!("{} ready (S/N {}, firmware {})", si.model, si.serial, si.firmware));
            for p in &si.problems {
                send(&tx, Level::Warn, format!("scanner status: {p}"));
            }
            let _ = tx.send(Msg::Info(si));
            Ok(None)
        }
        Err(e) => Err(explain(&e)),
    };
    let _ = tx.send(Msg::Done(done));
}

fn worker_scan(settings: Settings, cancel: Arc<AtomicBool>, tx: Sender<Msg>) {
    let mut params = settings.params();
    let base = expand(&settings.out);
    let r = (|| -> esci2::Result<(usize, PathBuf)> {
        let mut s = connect(&settings.host, &tx)?;
        let res = (|| {
            let _ = tx.send(Msg::Phase(Phase::Querying));
            let si = read_info(&mut s, &tx)?;
            let _ = tx.send(Msg::Info(si.clone()));
            // Gamma, colour matrix and double-feed as epsonscan2 sends them,
            // where the scanner advertises them.
            match s.capabilities() {
                Ok(capa) => {
                    for n in params.adapt_to(&capa, settings.double_feed) {
                        send(&tx, Level::Info, n);
                    }
                }
                Err(e) => send(&tx, Level::Warn, format!("CAPA failed ({}); basic parameters only", explain(&e))),
            }
            // Find the plugins before scanning, so a missing one fails early.
            let post = pp::setup(&settings, &si.model, &tx).map_err(Error::PostProcess)?;

            if settings.button {
                if si.push_ready {
                    let _ = s.push_scan_ready(true);
                }
                let _ = tx.send(Msg::Phase(Phase::WaitingButton));
                send(&tx, Level::Info, "load the paper and press the Scan button on the scanner");
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(Error::Cancelled);
                    }
                    s.connection().keepalive_if_due()?;
                    match s.connection().poll_event(Duration::from_millis(250))? {
                        Some(ScanEvent::StartScanning) => break,
                        Some(ev @ (ScanEvent::Disconnect | ScanEvent::Timeout | ScanEvent::ServerError)) => {
                            return Err(Error::Protocol(format!("scanner ended the session ({ev:?})")))
                        }
                        _ => {}
                    }
                }
                send(&tx, Level::Good, "Scan button pressed");
            }

            let dir = new_batch_dir(&base)?;
            let _ = tx.send(Msg::Phase(Phase::Scanning));
            send(&tx, Level::Info, format!("scanning into {}", dir.display()));
            let mut front = 0usize;
            let n = s.scan_with_progress(
                &params,
                |p| {
                    let _ = tx.send(Msg::Progress(*p));
                    if cancel.load(Ordering::SeqCst) {
                        Err(Error::Cancelled)
                    } else {
                        Ok(())
                    }
                },
                |page| {
                    if page.surface.as_str() != "IMGB" {
                        front += 1;
                    }
                    let path = page.save(&dir, front.max(1), &params)?;
                    let _ = tx.send(Msg::Page(SavedPage {
                        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        size: page.size(),
                        bytes: page.data.len(),
                        double_feed: page.double_feed,
                    }));
                    Ok(())
                },
            );
            match n {
                Ok(n) => Ok((n, dir, post, si.backgrounds)),
                Err(e) => {
                    if std::fs::read_dir(&dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
                        let _ = std::fs::remove_dir(&dir);
                    }
                    Err(e)
                }
            }
        })();
        let _ = s.close();
        // The scanner is free again; the rest is local work.
        let (n, dir, post, backgrounds) = res?;
        finish(&settings, &params, &base, dir, n, post, backgrounds, &tx)
    })();
    let done = match r {
        Ok(x) => Ok(Some(x)),
        Err(Error::Cancelled) => Err("cancelled".into()),
        Err(e) => Err(explain(&e)),
    };
    let _ = tx.send(Msg::Done(done));
}

/// State of an ADF document, shown in the popup.
#[derive(Clone, Default)]
struct AdfStatus {
    /// Sheets (front sides) scanned so far.
    sheets: usize,
    /// Sides saved so far (fronts + backs).
    sides: usize,
    /// Last thing that happened (page scanned, no paper, jam, …).
    note: Option<(Level, String)>,
}

/// Popup commands for [`worker_adf`].
enum AdfCmd {
    Next,
    Finalize,
}

/// `STAT` says the feeder is empty (`#ERR ADF PE`).
fn paper_empty(stat: &[Entry]) -> bool {
    codec::find(stat, "#ERR").is_some_and(|e| e.has_code("PE"))
}

/// ADF document mode: keep the session (and, where supported, the scanner's
/// automatic feeding mode, `JOB #AFM`) open and scan one pass per Next /
/// Scan-button press into the same batch, until Finalize or cancel.
fn worker_adf(settings: Settings, cancel: Arc<AtomicBool>, cmds: Receiver<AdfCmd>, tx: Sender<Msg>) {
    let mut params = settings.params();
    let base = expand(&settings.out);
    let r = (|| -> esci2::Result<(usize, PathBuf)> {
        let mut s = connect(&settings.host, &tx)?;
        let mut batch: Option<PathBuf> = None;
        let mut afm = false;
        let mut armed = false;
        let res = (|| {
            let _ = tx.send(Msg::Phase(Phase::Querying));
            let si = read_info(&mut s, &tx)?;
            let _ = tx.send(Msg::Info(si.clone()));
            match s.capabilities() {
                Ok(capa) => {
                    for n in params.adapt_to(&capa, settings.double_feed) {
                        send(&tx, Level::Info, n);
                    }
                }
                Err(e) => send(&tx, Level::Warn, format!("CAPA failed ({}); basic parameters only", explain(&e))),
            }
            let post = pp::setup(&settings, &si.model, &tx).map_err(Error::PostProcess)?;
            let dir = new_batch_dir(&base)?;
            batch = Some(dir.clone());
            if si.afm {
                s.job_mode("#AFM")?;
                afm = true;
                send(&tx, Level::Info, "automatic feeding mode on (JOB #AFM)");
            } else {
                send(&tx, Level::Info, "no automatic feeding mode advertised; scanning pass by pass");
            }
            let mut st = AdfStatus::default();
            loop {
                if si.push_ready && !armed {
                    armed = s.push_scan_ready(true).is_ok();
                }
                let _ = tx.send(Msg::Adf(st.clone()));
                let _ = tx.send(Msg::Phase(Phase::AdfWaiting));
                let finalize = loop {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(Error::Cancelled);
                    }
                    match cmds.try_recv() {
                        Ok(AdfCmd::Next) => break false,
                        Ok(AdfCmd::Finalize) => break true,
                        Err(TryRecvError::Disconnected) => return Err(Error::Cancelled),
                        Err(TryRecvError::Empty) => {}
                    }
                    s.connection().keepalive_if_due()?;
                    match s.connection().poll_event(Duration::from_millis(200))? {
                        Some(ScanEvent::StartScanning) => {
                            send(&tx, Level::Info, "Scan button pressed");
                            break false;
                        }
                        Some(ev @ (ScanEvent::Disconnect | ScanEvent::Timeout | ScanEvent::ServerError)) => {
                            return Err(Error::Protocol(format!("scanner ended the session ({ev:?})")))
                        }
                        _ => {}
                    }
                };
                if finalize {
                    break;
                }
                // Like epsonscan2's AFM: don't start a pass without paper.
                if s.status().is_ok_and(|e| paper_empty(&e)) {
                    st.note = Some((Level::Warn, "no paper in the feeder; insert the next page".into()));
                    continue;
                }
                armed = false;
                st.note = None;
                let _ = tx.send(Msg::Adf(st.clone()));
                let _ = tx.send(Msg::Phase(Phase::Scanning));
                let mut sheet = st.sheets;
                let r = s.scan_with_progress(
                    &params,
                    |p| {
                        let _ = tx.send(Msg::Progress(*p));
                        if cancel.load(Ordering::SeqCst) {
                            Err(Error::Cancelled)
                        } else {
                            Ok(())
                        }
                    },
                    |page| {
                        if page.surface.as_str() != "IMGB" {
                            sheet += 1;
                        }
                        let path = page.save(&dir, sheet.max(st.sheets + 1), &params)?;
                        let _ = tx.send(Msg::Page(SavedPage {
                            name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                            size: page.size(),
                            bytes: page.data.len(),
                            double_feed: page.double_feed,
                        }));
                        Ok(())
                    },
                );
                let added = sheet - st.sheets;
                st.sheets = sheet;
                match r {
                    Ok(n) => {
                        st.sides += n;
                        st.note = Some(match added {
                            0 => (Level::Warn, "no page came through".into()),
                            1 => (Level::Good, format!("page {sheet} scanned")),
                            k => (Level::Good, format!("{k} pages scanned (up to page {sheet})")),
                        });
                    }
                    Err(e) if e.is_paper_empty() => {
                        st.note = Some((Level::Warn, "no paper in the feeder; insert the next page".into()));
                    }
                    Err(e @ (Error::Scanner { .. } | Error::ParameterRejected(_))) => {
                        let msg = explain(&e);
                        send(&tx, Level::Warn, msg.clone());
                        st.note = Some((Level::Warn, format!("{msg}; fix it, then scan the page again")));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok((st.sides, dir, post, si.backgrounds))
        })();
        if armed {
            let _ = s.push_scan_ready(false);
        }
        if afm {
            let _ = s.job_mode("#END");
        }
        let _ = s.close();
        match res {
            Ok((0, dir, ..)) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(Error::Protocol("no pages were scanned".into()))
            }
            Ok((n, dir, post, backgrounds)) => finish(&settings, &params, &base, dir, n, post, backgrounds, &tx),
            Err(e) => {
                if let Some(dir) = batch {
                    if matches!(e, Error::Cancelled) {
                        let _ = std::fs::remove_dir_all(&dir);
                        send(&tx, Level::Warn, "document discarded");
                    } else if std::fs::read_dir(&dir).map(|mut d| d.next().is_none()).unwrap_or(false) {
                        let _ = std::fs::remove_dir(&dir);
                    } else {
                        send(&tx, Level::Warn, format!("pages scanned so far are kept in {}", dir.display()));
                    }
                }
                Err(e)
            }
        }
    })();
    let done = match r {
        Ok(x) => Ok(Some(x)),
        Err(Error::Cancelled) => Err("cancelled".into()),
        Err(e) => Err(explain(&e)),
    };
    let _ = tx.send(Msg::Done(done));
}

/// After the scanner is released: post-processing, page list, PDF.
#[allow(clippy::too_many_arguments)]
fn finish(
    settings: &Settings,
    params: &ScanParams,
    base: &Path,
    dir: PathBuf,
    n: usize,
    post: Option<pp::Post>,
    backgrounds: [Option<esci2::BackgroundLevel>; 2],
    tx: &Sender<Msg>,
) -> esci2::Result<(usize, PathBuf)> {
    let mut count = n;
    if let Some(post) = post {
        let _ = tx.send(Msg::Phase(Phase::Processing));
        match pp::run(&post, &dir, backgrounds, params, tx) {
            Some(0) => {
                send(tx, Level::Warn, format!("every page was blank; removed {}", dir.display()));
                let _ = std::fs::remove_dir(&dir);
                let _ = tx.send(Msg::Pages(Vec::new()));
                return Ok((0, base.to_path_buf()));
            }
            Some(left) => count = left,
            None => {}
        }
    }
    let pages = esci2::pages::list(&dir).unwrap_or_default();
    let _ = tx.send(Msg::Pages(pages.iter().map(|p| saved_page(p)).collect()));
    if settings.pdf != "off" && !pages.is_empty() {
        let pdf = dir.with_extension("pdf");
        esci2::pdf::write_files(&pdf, &pages, params.resolution.0 as f64)?;
        send(tx, Level::Good, format!("wrote {}", tildify(&pdf.to_string_lossy())));
        if settings.pdf == "only" {
            for p in &pages {
                let _ = std::fs::remove_file(p);
            }
            let _ = std::fs::remove_dir(&dir);
            return Ok((count, pdf));
        }
    }
    Ok((count, dir))
}

/// A page file as shown in the page list.
fn saved_page(path: &Path) -> SavedPage {
    let bytes = std::fs::read(path).unwrap_or_default();
    let size = esci2::pdf::image_size(&bytes).map_or((0, 0), |(w, h)| (w as i64, h as i64));
    SavedPage {
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        size,
        bytes: bytes.len(),
        double_feed: false,
    }
}

// ---- post-processing (Epson plugins) ------------------------------------------

mod pp {
    use super::{send, Level, Msg, Settings};
    use esci2::postprocess::{Background, Options, Plugins};
    use esci2::ScanParams;
    use std::path::Path;
    use std::sync::mpsc::Sender;

    pub struct Post {
        plugins: Plugins,
        opts: Options,
    }

    /// `Ok(None)` when no step is switched on; `Err` if the plugins are missing.
    pub fn setup(s: &Settings, product: &str, tx: &Sender<Msg>) -> Result<Option<Post>, String> {
        if !s.postprocess_enabled() {
            return Ok(None);
        }
        let model = if s.model.is_empty() { product } else { &s.model };
        let dir = (!s.plugins.is_empty()).then(|| super::expand(&s.plugins));
        let plugins = Plugins::find(dir.as_deref(), model).map_err(|e| e.to_string())?;
        send(tx, Level::Info, format!("post-processing with Epson plugins for {}", plugins.model));
        let opts = Options {
            skip_blank: s.skip_blank.then_some(s.blank_level),
            auto_color: s.auto_color,
            crop: s.crop,
            punch_holes: s.punch_holes.parse().ok(),
            background: s.background.parse::<Background>().ok(),
            scanner_background: None,
        };
        Ok(Some(Post { plugins, opts }))
    }

    /// Process the batch in place. Returns the number of pages left.
    pub fn run(
        post: &Post,
        dir: &Path,
        backgrounds: [Option<esci2::BackgroundLevel>; 2],
        params: &ScanParams,
        tx: &Sender<Msg>,
    ) -> Option<usize> {
        let dpi = params.resolution.0.clamp(1, u16::MAX as i32) as u16;
        let quality = params.jpeg_quality.unwrap_or(85).clamp(1, 100) as u8;
        match post.plugins.process_batch(dir, &post.opts, backgrounds, dpi, quality, |m| send(tx, Level::Info, m)) {
            Ok(r) => {
                let level = if r.failed > 0 { Level::Warn } else { Level::Good };
                send(tx, level, format!("post-processing: {} page(s), {} blank, {} left", r.pages, r.blank, r.files.len()));
                Some(r.files.len())
            }
            Err(e) => {
                send(tx, Level::Error, format!("post-processing failed: {e}"));
                None
            }
        }
    }
}

// ---- app ------------------------------------------------------------------------

struct App {
    s: Settings,
    sel: usize,
    editing: Option<String>,
    busy: bool,
    phase: Phase,
    cancel: Arc<AtomicBool>,
    info: Option<ScannerInfo>,
    info_error: Option<String>,
    log: Vec<(Level, String)>,
    log_scroll: usize,
    pages: Vec<SavedPage>,
    progress: Option<Progress>,
    last_dir: Option<PathBuf>,
    result: Option<Result<String, String>>,
    started: Instant,
    trace: u8,
    tick: usize,
    quit: bool,
    quit_pending: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    // daemon tab
    tab: Tab,
    dsel: usize,
    dc: DaemonConfig,
    dc_saved: Option<DaemonConfig>,
    dc_path: PathBuf,
    dc_error: Option<String>,
    quadlet: Option<Quadlet>,
    svc: ServiceInfo,
    svc_checked: Instant,
    quit_confirm: bool,
    // ADF document mode
    adf: Option<AdfStatus>,
    adf_cmd: Option<Sender<AdfCmd>>,
    adf_confirm: bool,
}

impl App {
    fn new(s: Settings, dc_path: PathBuf) -> App {
        let (tx, rx) = channel();
        let (dc, dc_saved, dc_error) = match DaemonConfig::load(&dc_path) {
            Ok(c) => (c.clone(), Some(c), None),
            Err(_) if !dc_path.exists() => (DaemonConfig { host: s.host.clone(), ..Default::default() }, None, None),
            Err(e) => (DaemonConfig::default(), None, Some(e)),
        };
        App {
            tab: Tab::Scan,
            dsel: 0,
            dc,
            dc_saved,
            dc_path,
            dc_error,
            quadlet: Quadlet::read(),
            svc: ServiceInfo::query(),
            svc_checked: Instant::now(),
            quit_confirm: false,
            adf: None,
            adf_cmd: None,
            adf_confirm: false,
            sel: if s.host.is_empty() { 0 } else { FIELDS.len() - 1 },
            s,
            editing: None,
            busy: false,
            phase: Phase::Idle,
            cancel: Arc::new(AtomicBool::new(false)),
            info: None,
            info_error: None,
            log: Vec::new(),
            log_scroll: 0,
            pages: Vec::new(),
            progress: None,
            last_dir: None,
            result: None,
            started: Instant::now(),
            trace: 0,
            tick: 0,
            quit: false,
            quit_pending: false,
            tx,
            rx,
        }
    }

    fn field(&self) -> Field {
        FIELDS[self.sel]
    }

    fn log(&mut self, l: Level, s: impl Into<String>) {
        for line in s.into().lines() {
            self.log.push((l, line.to_string()));
        }
        if self.log.len() > 5000 {
            self.log.drain(..1000);
        }
    }

    fn refresh_info(&mut self) {
        if self.busy {
            return;
        }
        if self.s.host.is_empty() {
            self.log(Level::Warn, "enter the scanner's address first");
            self.sel = 0;
            return;
        }
        self.busy = true;
        self.info_error = None;
        let (h, tx) = (self.s.host.clone(), self.tx.clone());
        std::thread::spawn(move || worker_info(h, tx));
    }

    fn start_scan(&mut self) {
        if self.busy {
            return;
        }
        if self.s.host.is_empty() {
            self.log(Level::Warn, "enter the scanner's address first");
            self.sel = 0;
            return;
        }
        self.s.save();
        self.busy = true;
        self.pages.clear();
        self.progress = None;
        self.result = None;
        self.started = Instant::now();
        self.cancel.store(false, Ordering::SeqCst);
        let p = self.s.params();
        self.log(Level::Info, format!("parameters: {}", esci2::trace::ascii(&p.encode(), 200)));
        let (s, c, tx) = (self.s.clone(), self.cancel.clone(), self.tx.clone());
        if self.s.adf {
            let (ctx, crx) = channel();
            self.adf_cmd = Some(ctx);
            self.adf = Some(AdfStatus::default());
            self.adf_confirm = false;
            std::thread::spawn(move || worker_adf(s, c, crx, tx));
        } else {
            std::thread::spawn(move || worker_scan(s, c, tx));
        }
    }

    fn cancel(&mut self) {
        if self.busy && !self.cancel.swap(true, Ordering::SeqCst) {
            self.phase = Phase::Cancelling;
            self.log(Level::Warn, "cancelling…");
        }
    }

    fn dfield(&self) -> DField {
        DFIELDS[self.dsel]
    }

    fn dirty(&self) -> bool {
        self.dc_saved.as_ref() != Some(&self.dc)
    }

    fn save_daemon(&mut self) {
        if self.dc.host.is_empty() {
            self.log(Level::Warn, "set the scanner address before saving");
            self.dsel = 0;
            return;
        }
        match self.dc.save(&self.dc_path) {
            Ok(()) => {
                self.dc_saved = Some(self.dc.clone());
                self.dc_error = None;
                let how = if self.svc.running() || in_container() { "; the running daemon picks it up within a second" } else { "" };
                self.log(Level::Good, format!("wrote {}{how}", tildify(&self.dc_path.to_string_lossy())));
            }
            Err(e) => self.log(Level::Error, format!("cannot write {}: {e}", self.dc_path.display())),
        }
    }

    fn revert_daemon(&mut self) {
        match DaemonConfig::load(&self.dc_path) {
            Ok(c) => {
                self.dc = c.clone();
                self.dc_saved = Some(c);
                self.dc_error = None;
                self.log(Level::Info, "reloaded daemon config from disk");
            }
            Err(e) => self.log(Level::Warn, e),
        }
    }

    fn copy_scan_settings(&mut self) {
        let s = &self.s;
        if !s.host.is_empty() {
            self.dc.host = s.host.clone();
        }
        self.dc.duplex = s.duplex;
        self.dc.dpi = DPIS[s.dpi];
        self.dc.color = COLORS[s.color].0.into();
        self.dc.jpeg = s.jpeg;
        self.dc.quality = s.quality as u16;
        self.dc.size_mm = (PAPERS[s.paper].1, PAPERS[s.paper].2);
        self.dc.out = s.out.clone();
        self.dc.double_feed = s.double_feed;
        self.dc.pdf = s.pdf.clone();
        self.dc.skip_blank = s.skip_blank;
        self.dc.blank_level = s.blank_level;
        self.dc.auto_color = s.auto_color;
        self.dc.crop = s.crop;
        self.dc.punch_holes = s.punch_holes.clone();
        self.dc.background = s.background.clone();
        self.dc.model = s.model.clone();
        self.dc.plugins = s.plugins.clone();
        self.log(Level::Info, "copied settings from the Scan tab (not saved yet)");
    }

    fn systemctl(&mut self, verb: &'static str) {
        if in_container() {
            return self.log(Level::Warn, format!("can't {verb} the service from inside the container; saved changes apply live anyway"));
        }
        let tx = self.tx.clone();
        self.log(Level::Info, format!("systemctl --user {verb} esci2-daemon…"));
        std::thread::spawn(move || {
            let r = std::process::Command::new("systemctl").args(["--user", verb, "esci2-daemon"]).output();
            match r {
                Ok(o) if o.status.success() => send(&tx, Level::Good, format!("esci2-daemon: {verb} ok")),
                Ok(o) => send(&tx, Level::Error, format!("{verb} failed: {}", String::from_utf8_lossy(&o.stderr).trim())),
                Err(e) => send(&tx, Level::Error, format!("systemctl: {e}")),
            }
            let _ = tx.send(Msg::Service(ServiceInfo::query()));
        });
    }

    fn refresh_service(&mut self) {
        if self.svc_checked.elapsed() >= Duration::from_secs(3) {
            self.svc = ServiceInfo::query();
            self.quadlet = Quadlet::read();
            self.svc_checked = Instant::now();
        }
    }

    fn handle_msg(&mut self, m: Msg) {
        match m {
            Msg::Log(l, s) => self.log(l, s),
            Msg::Phase(p) => {
                if self.phase != Phase::Cancelling {
                    self.phase = p
                }
            }
            Msg::Info(i) => self.info = Some(i),
            Msg::Service(s) => {
                self.svc = s;
                self.svc_checked = Instant::now();
            }
            Msg::Progress(p) => self.progress = Some(p),
            Msg::Adf(st) => self.adf = Some(st),
            Msg::Pages(p) => self.pages = p,
            Msg::Page(p) => {
                let side = if p.name.contains('b') { "back" } else { "front" };
                self.log(
                    if p.double_feed { Level::Warn } else { Level::Good },
                    format!(
                        "saved {} ({side}, {}×{}, {}){}",
                        p.name,
                        p.size.0,
                        p.size.1,
                        human(p.bytes),
                        if p.double_feed { " DOUBLE FEED, check this page" } else { "" }
                    ),
                );
                self.pages.push(p);
                self.progress = None;
            }
            Msg::Done(r) => {
                self.busy = false;
                self.adf = None;
                self.adf_cmd = None;
                self.adf_confirm = false;
                self.phase = Phase::Idle;
                self.progress = None;
                match r {
                    Ok(Some((n, dir))) => {
                        let secs = self.started.elapsed().as_secs_f64();
                        let msg = format!("{n} side(s) saved to {} in {secs:.0}s", dir.display());
                        self.log(Level::Good, format!("done: {msg}"));
                        self.result = Some(Ok(msg));
                        self.last_dir = Some(dir);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.log(if e == "cancelled" { Level::Warn } else { Level::Error }, e.clone());
                        if self.info.is_none() {
                            self.info_error = Some(e.clone());
                        }
                        self.result = Some(Err(e));
                    }
                }
                if self.quit_pending {
                    self.quit = true;
                }
            }
        }
    }

    fn key(&mut self, k: KeyEvent) {
        if k.kind != KeyEventKind::Press {
            return;
        }
        if self.editing.is_some() {
            return self.edit_key(k);
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let quit_key = k.code == KeyCode::Char('q') || (ctrl && k.code == KeyCode::Char('c'));
        if !quit_key {
            self.quit_confirm = false;
        }
        match k.code {
            _ if quit_key => {
                if self.busy {
                    self.quit_pending = true;
                    self.cancel();
                } else if self.dirty() && self.dc_saved.is_some() && !self.quit_confirm {
                    self.quit_confirm = true;
                    self.log(Level::Warn, "unsaved daemon config: press w to save, or q again to quit without saving");
                } else {
                    self.quit = true;
                }
                return;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.tab = if self.tab == Tab::Scan { Tab::Daemon } else { Tab::Scan };
                return;
            }
            KeyCode::Char('1') => return self.tab = Tab::Scan,
            KeyCode::Char('2') => return self.tab = Tab::Daemon,
            KeyCode::Char('t') => {
                self.trace = (self.trace + 1) % 3;
                esci2::trace::set_level(self.trace);
                let what = ["off", "ESC/I-2 commands", "every network frame + hex"][self.trace as usize];
                return self.log(Level::Info, format!("protocol trace: {what}"));
            }
            KeyCode::PageUp => return self.log_scroll = (self.log_scroll + 5).min(self.log.len()),
            KeyCode::PageDown => return self.log_scroll = self.log_scroll.saturating_sub(5),
            KeyCode::End => return self.log_scroll = 0,
            _ => {}
        }
        if self.adf.is_some() {
            return self.adf_key(k);
        }
        match self.tab {
            Tab::Scan => self.scan_key(k),
            Tab::Daemon => self.daemon_key(k),
        }
    }

    fn edit_key(&mut self, k: KeyEvent) {
        let Some(buf) = &mut self.editing else { return };
        match k.code {
            KeyCode::Enter => {
                let v = buf.trim().to_string();
                self.editing = None;
                match self.tab {
                    Tab::Scan => match self.field() {
                        Field::Host => {
                            let changed = v != self.s.host;
                            self.s.host = v;
                            if changed {
                                self.info = None;
                                self.s.save();
                                self.refresh_info();
                            }
                        }
                        Field::Out => self.s.out = if v.is_empty() { "~/Scans".into() } else { v },
                        Field::Background => {
                            let v = if v.is_empty() { "auto".to_string() } else { v };
                            if esci2::config::valid_background(&v) {
                                self.s.background = v;
                            } else {
                                self.log(Level::Warn, format!("background must be auto or R,G,B,RANGE, e.g. 200,200,200,20 (got {v:?})"));
                            }
                        }
                        Field::Model => self.s.model = v,
                        Field::Plugins => self.s.plugins = v,
                        _ => {}
                    },
                    Tab::Daemon => match self.dfield() {
                        DField::Host => self.dc.host = v,
                        DField::Out => self.dc.out = if v.is_empty() { "~/Scans".into() } else { v },
                        DField::ExecAfter => self.dc.exec_after = v,
                        DField::Background => {
                            let v = if v.is_empty() { "auto".to_string() } else { v };
                            if esci2::config::valid_background(&v) {
                                self.dc.background = v;
                            } else {
                                self.log(Level::Warn, format!("background must be auto or R,G,B,RANGE, e.g. 200,200,200,20 (got {v:?})"));
                            }
                        }
                        DField::Model => self.dc.model = v,
                        DField::Plugins => self.dc.plugins = v,
                        DField::Paper => match esci2::config::parse_size(&v) {
                            Some(sz) => self.dc.size_mm = sz,
                            None => self.log(Level::Warn, format!("paper size must be WIDTHxHEIGHT in mm, e.g. 210x297 (got {v:?})")),
                        },
                        _ => {}
                    },
                }
            }
            KeyCode::Esc => self.editing = None,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => buf.clear(),
            KeyCode::Char(c) => buf.push(c),
            _ => {}
        }
    }

    /// Keys while the ADF document popup is open.
    fn adf_key(&mut self, k: KeyEvent) {
        let waiting = self.phase == Phase::AdfWaiting;
        let send = |app: &App, c: AdfCmd| {
            if let Some(tx) = &app.adf_cmd {
                let _ = tx.send(c);
            }
        };
        match k.code {
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Char('n') if waiting => {
                self.adf_confirm = false;
                send(self, AdfCmd::Next);
            }
            KeyCode::Char('f') if waiting => {
                self.adf_confirm = false;
                send(self, AdfCmd::Finalize);
            }
            KeyCode::Esc | KeyCode::Char('c') => {
                let sheets = self.adf.as_ref().map_or(0, |a| a.sheets);
                if sheets > 0 && !self.adf_confirm {
                    self.adf_confirm = true;
                } else {
                    self.adf_confirm = false;
                    self.cancel();
                }
            }
            _ => self.adf_confirm = false,
        }
    }

    fn scan_key(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.sel = cycle(self.sel, FIELDS.len(), -1),
            KeyCode::Down | KeyCode::Char('j') => self.sel = cycle(self.sel, FIELDS.len(), 1),
            KeyCode::Left | KeyCode::Char('h') if !self.busy => self.s.adjust(self.field(), -1),
            KeyCode::Right | KeyCode::Char('l') if !self.busy => self.s.adjust(self.field(), 1),
            KeyCode::Enter | KeyCode::Char(' ') => match self.field() {
                Field::ScanButton => {
                    if self.busy {
                        self.cancel()
                    } else {
                        self.start_scan()
                    }
                }
                f if f.is_text() && !self.busy => {
                    self.editing = Some(match f {
                        Field::Host => self.s.host.clone(),
                        Field::Background => self.s.background.clone(),
                        Field::Model => self.s.model.clone(),
                        Field::Plugins => self.s.plugins.clone(),
                        _ => self.s.out.clone(),
                    })
                }
                f if !self.busy => self.s.adjust(f, 1),
                _ => {}
            },
            KeyCode::Char('s') => self.start_scan(),
            KeyCode::Char('i') | KeyCode::Char('r') => self.refresh_info(),
            KeyCode::Char('c') | KeyCode::Esc => self.cancel(),
            KeyCode::Char('o') => {
                if let Some(d) = &self.last_dir {
                    let _ = std::process::Command::new("xdg-open")
                        .arg(d)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                }
            }
            _ => {}
        }
    }

    fn daemon_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let fld = self.dfield();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.dsel = cycle(self.dsel, DFIELDS.len(), -1),
            KeyCode::Down | KeyCode::Char('j') => self.dsel = cycle(self.dsel, DFIELDS.len(), 1),
            KeyCode::Left | KeyCode::Char('h') => dadjust(&mut self.dc, fld, -1),
            KeyCode::Right | KeyCode::Char('l') => dadjust(&mut self.dc, fld, 1),
            KeyCode::Enter | KeyCode::Char(' ') => match self.dfield() {
                DField::Save => self.save_daemon(),
                f if f.is_text() => {
                    self.editing = Some(match f {
                        DField::Host => self.dc.host.clone(),
                        DField::Out => self.dc.out.clone(),
                        DField::ExecAfter => self.dc.exec_after.clone(),
                        DField::Background => self.dc.background.clone(),
                        DField::Model => self.dc.model.clone(),
                        DField::Plugins => self.dc.plugins.clone(),
                        _ => fmt_size(self.dc.size_mm),
                    })
                }
                f => dadjust(&mut self.dc, f, 1),
            },
            KeyCode::Char('w') => self.save_daemon(),
            KeyCode::Char('s') if ctrl => self.save_daemon(),
            KeyCode::Char('u') => self.revert_daemon(),
            KeyCode::Char('y') => self.copy_scan_settings(),
            KeyCode::Char('R') => self.systemctl("restart"),
            KeyCode::Char('X') => self.systemctl(if self.svc.running() { "stop" } else { "start" }),
            _ => {}
        }
    }
}

fn human(b: usize) -> String {
    match b {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.0} KB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

// ---- drawing ----------------------------------------------------------------------

const ACCENT: Color = Color::Cyan;

fn panel(title: &str) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(Color::DarkGray))
        .title(Span::styled(format!(" {title} "), Style::new().fg(ACCENT).bold()))
}

fn draw(f: &mut Frame, app: &App) {
    let log_h = match app.tab {
        Tab::Scan => (f.area().height / 3).clamp(5, 14),
        Tab::Daemon => (f.area().height.saturating_sub(26)).clamp(4, 12),
    };
    let [header, body, log, footer] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(14), Constraint::Length(log_h), Constraint::Length(1)]).areas(f.area());
    let [left, right] = Layout::horizontal([Constraint::Length(48), Constraint::Min(30)]).areas(body);

    draw_header(f, header, app);
    match app.tab {
        Tab::Scan => {
            let [scanner, progress] = Layout::vertical([Constraint::Length(8), Constraint::Min(6)]).areas(right);
            draw_settings(f, left, app);
            draw_scanner(f, scanner, app);
            draw_progress(f, progress, app);
        }
        Tab::Daemon => {
            let [file, svc, preview] = Layout::vertical([Constraint::Length(6), Constraint::Length(8), Constraint::Min(4)]).areas(right);
            draw_daemon_form(f, left, app);
            draw_daemon_file(f, file, app);
            draw_daemon_service(f, svc, app);
            draw_daemon_preview(f, preview, app);
        }
    }
    draw_log(f, log, app);
    draw_footer(f, footer, app);
    draw_adf_popup(f, app);
}

/// Centered popup for an ADF document in progress.
fn draw_adf_popup(f: &mut Frame, app: &App) {
    let Some(st) = &app.adf else { return };
    let full = f.area();
    let (w, h) = (58.min(full.width), 11.min(full.height));
    let area = Rect { x: full.x + (full.width - w) / 2, y: full.y + (full.height - h) / 2, width: w, height: h };
    f.render_widget(Clear, area);
    let spin = SPINNER[app.tick % SPINNER.len()];
    let mut count = format!(" Pages so far: {}", st.sheets);
    if app.s.duplex {
        count += &format!("  ({} sides)", st.sides);
    }
    let status = match app.phase {
        Phase::AdfWaiting => Line::from(vec![
            Span::styled(" ▸ ", Style::new().fg(ACCENT).bold()),
            Span::styled("Insert the next page, then press Enter or Scan.", Style::new().bold()),
        ]),
        Phase::Scanning => {
            let kb = app.progress.as_ref().map(|p| format!("  ·  {}", human(p.bytes))).unwrap_or_default();
            Line::from(vec![
                Span::styled(format!(" {spin} "), Style::new().fg(ACCENT)),
                Span::styled(format!("Scanning page {}…", st.sheets + 1), Style::new().bold()),
                Span::styled(kb, Style::new().fg(Color::Gray)),
            ])
        }
        p => Line::raw(format!(" {spin} {}…", phase_text(p))),
    };
    let note = match &st.note {
        Some((l, n)) => {
            let c = match l {
                Level::Good => Color::Green,
                Level::Warn => Color::Yellow,
                Level::Error => Color::Red,
                _ => Color::Gray,
            };
            Line::styled(format!(" {n}"), Style::new().fg(c))
        }
        None => Line::raw(""),
    };
    let key = |k: &'static str, v: &'static str, on: bool| {
        let st = if on { Style::new().fg(ACCENT).bold() } else { Style::new().fg(Color::DarkGray) };
        vec![Span::styled(k, st), Span::styled(format!(" {v}   "), Style::new().fg(Color::Gray))]
    };
    let waiting = app.phase == Phase::AdfWaiting;
    let mut keys = vec![Span::raw(" ")];
    keys.extend(key("enter", "next page", waiting));
    keys.extend(key("f", "finalize", waiting && st.sheets > 0));
    keys.extend(key("esc", "cancel", true));
    let confirm = if app.adf_confirm {
        Line::styled(format!(" Discard {} page(s)? Press esc again.", st.sheets), Style::new().fg(Color::Yellow).bold())
    } else {
        Line::raw("")
    };
    let lines = vec![
        Line::raw(""),
        Line::styled(count, Style::new().bold()),
        Line::raw(""),
        status,
        note,
        confirm,
        Line::raw(""),
        Line::from(keys),
    ];
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(panel("ADF document")), area);
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let (dot, state) = match (app.busy, &app.info, &app.info_error) {
        (true, ..) => (Span::styled("●", Style::new().fg(Color::Yellow)), phase_text(app.phase)),
        (false, Some(_), _) => (Span::styled("●", Style::new().fg(Color::Green)), "ready".into()),
        (false, None, Some(_)) => (Span::styled("●", Style::new().fg(Color::Red)), "unavailable".into()),
        _ => (Span::styled("○", Style::new().fg(Color::DarkGray)), "not connected".into()),
    };
    let model = app.info.as_ref().map(|i| format!("  {}", i.model)).unwrap_or_default();
    let tab = |t: Tab, label: &'static str| {
        if app.tab == t {
            Span::styled(label, Style::new().fg(ACCENT).bold().underlined())
        } else {
            Span::styled(label, Style::new().fg(Color::Gray))
        }
    };
    let dirty = if app.dirty() && (app.dc_saved.is_some() || app.tab == Tab::Daemon) { "*" } else { "" };
    let left = Line::from(vec![
        Span::styled(" esci2-tui ", Style::new().bg(ACCENT).fg(Color::Black).bold()),
        Span::raw("  "),
        tab(Tab::Scan, "1 Scan"),
        Span::raw("  "),
        tab(Tab::Daemon, "2 Daemon"),
        Span::styled(dirty, Style::new().fg(Color::Yellow).bold()),
        Span::styled(
            format!("   {}{model}", if app.s.host.is_empty() { "no scanner set" } else { &app.s.host }),
            Style::new().fg(Color::Gray),
        ),
    ]);
    let mut rs = vec![];
    if app.svc.running() {
        rs.push(Span::styled(" esci2-daemon running ", Style::new().fg(Color::Black).bg(Color::Yellow)));
        rs.push(Span::raw("  "));
    }
    rs.extend([dot, Span::raw(format!(" {state} "))]);
    let right = Line::from(rs).right_aligned();
    f.render_widget(left, area);
    f.render_widget(right, area);
}

fn phase_text(p: Phase) -> String {
    match p {
        Phase::Idle => "idle",
        Phase::Connecting => "connecting",
        Phase::Querying => "reading scanner status",
        Phase::WaitingButton => "waiting for Scan button",
        Phase::AdfWaiting => "ADF document: waiting for the next page",
        Phase::Scanning => "scanning",
        Phase::Processing => "post-processing",
        Phase::Cancelling => "cancelling",
    }
    .into()
}

fn draw_settings(f: &mut Frame, area: Rect, app: &App) {
    let inner = area.height.saturating_sub(2) as usize;
    // Spacer lines only when everything fits.
    let roomy = inner >= FIELDS.len() + 8;
    let mut lines = if roomy { vec![Line::raw("")] } else { vec![] };
    let mut sel_line = 0;
    for (i, &fld) in FIELDS.iter().enumerate() {
        let sel = i == app.sel;
        if fld.starts_postprocess() {
            if roomy {
                lines.push(Line::raw(""));
            }
            lines.push(Line::styled("   Post-processing (Epson plugins)", Style::new().fg(Color::DarkGray)));
        }
        if sel {
            sel_line = lines.len();
        }
        if fld == Field::ScanButton {
            lines.push(Line::raw(""));
            let label = if app.busy { "  Cancel  " } else { "  Scan  " };
            let style = match (sel, app.busy) {
                (true, false) => Style::new().bg(Color::Green).fg(Color::Black).bold(),
                (true, true) => Style::new().bg(Color::Red).fg(Color::Black).bold(),
                (false, false) => Style::new().fg(Color::Green).bold(),
                (false, true) => Style::new().fg(Color::Red).bold(),
            };
            lines.push(Line::from(vec![Span::raw("  "), Span::styled(format!("[{label}]"), style)]).centered());
            continue;
        }
        let dim = (fld == Field::Quality && !app.s.effective_jpeg())
            || (fld == Field::BlankLevel && !app.s.skip_blank)
            || (fld == Field::Trigger && app.s.adf)
            || (matches!(fld, Field::Background | Field::Model | Field::Plugins) && !app.s.postprocess_enabled());
        let marker = if sel { Span::styled(" ▸ ", Style::new().fg(ACCENT).bold()) } else { Span::raw("   ") };
        let label = Span::styled(format!("{:<12}", fld.label()), if sel { Style::new().bold() } else { Style::new().fg(Color::Gray) });
        let value = if sel && app.editing.is_some() {
            let buf = app.editing.as_deref().unwrap_or("");
            vec![Span::styled(format!("{buf}▏"), Style::new().fg(Color::Black).bg(Color::White))]
        } else {
            let v = app.s.value(fld);
            let vs = if dim {
                Style::new().fg(Color::DarkGray)
            } else if sel {
                Style::new().fg(ACCENT).bold()
            } else {
                Style::new()
            };
            if sel && !fld.is_text() && !dim {
                vec![
                    Span::styled("‹ ", Style::new().fg(Color::DarkGray)),
                    Span::styled(v, vs),
                    Span::styled(" ›", Style::new().fg(Color::DarkGray)),
                ]
            } else {
                vec![Span::styled(v, vs)]
            }
        };
        let mut spans = vec![marker, label];
        spans.extend(value);
        lines.push(Line::from(spans));
    }
    lines.push(Line::raw(""));
    let p = app.s.params();
    if let Some((_, _, w, h)) = p.area {
        lines.push(Line::styled(format!("   {w}×{h} px · one dated folder per scan"), Style::new().fg(Color::DarkGray)));
    }
    // Scroll so the selected field stays visible on short terminals.
    let scroll = if lines.len() > inner { sel_line.saturating_sub(inner / 2).min(lines.len() - inner) } else { 0 };
    f.render_widget(Paragraph::new(lines).block(panel("Settings")).scroll((scroll as u16, 0)), area);
}

fn kv<'a>(k: &'a str, v: impl Into<Span<'a>>) -> Line<'a> {
    Line::from(vec![Span::styled(format!(" {k:<10}"), Style::new().fg(Color::Gray)), v.into()])
}

fn draw_scanner(f: &mut Frame, area: Rect, app: &App) {
    let lines: Vec<Line> = match (&app.info, &app.info_error) {
        (Some(i), _) => {
            let mut v = vec![
                kv("Model", Span::styled(i.model.clone(), Style::new().bold())),
                kv("Serial", i.serial.clone()),
                kv("Firmware", i.firmware.clone()),
                kv(
                    "Battery",
                    match i.battery.as_deref() {
                        Some("LOW") => Span::styled("low", Style::new().fg(Color::Red)),
                        Some(b) => Span::raw(b.to_lowercase()),
                        None => Span::styled("ok / not reported", Style::new().fg(Color::DarkGray)),
                    },
                ),
            ];
            if i.problems.is_empty() {
                v.push(kv("Status", Span::styled("ready", Style::new().fg(Color::Green))));
            } else {
                v.push(kv("Status", Span::styled(i.problems.join(", "), Style::new().fg(Color::Yellow))));
            }
            v
        }
        (None, Some(e)) => vec![
            Line::raw(""),
            Line::styled(format!(" {e}"), Style::new().fg(Color::Red)),
            Line::raw(""),
            Line::styled(" press i to retry", Style::new().fg(Color::DarkGray)),
        ],
        (None, None) if app.busy => vec![Line::raw(""), Line::raw(format!(" {} contacting scanner…", SPINNER[app.tick % SPINNER.len()]))],
        _ => vec![Line::raw(""), Line::styled(" press i to query the scanner", Style::new().fg(Color::DarkGray))],
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(panel("Scanner")), area);
}

fn draw_progress(f: &mut Frame, area: Rect, app: &App) {
    let block = panel("Scan");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [status, gauge, list] = Layout::vertical([Constraint::Length(2), Constraint::Length(2), Constraint::Min(1)]).areas(inner);

    let spin = SPINNER[app.tick % SPINNER.len()];
    let elapsed = app.started.elapsed().as_secs();
    let status_line = match (app.busy, app.phase, &app.result) {
        (true, Phase::WaitingButton, _) => Line::from(vec![
            Span::styled(format!(" {spin} "), Style::new().fg(Color::Yellow)),
            Span::styled("Press the Scan button on the scanner", Style::new().bold()),
            Span::styled("   (c to cancel)", Style::new().fg(Color::DarkGray)),
        ]),
        (true, Phase::Scanning, _) => {
            let side = match &app.progress {
                Some(p) => {
                    let back = p.surface.as_str() == "IMGB";
                    let page = app.pages.iter().filter(|p| !p.name.contains('b')).count() + usize::from(!back);
                    format!("page {} {}  ·  {}", page.max(1), if back { "back" } else { "front" }, human(p.bytes))
                }
                None => "feeding paper…".into(),
            };
            Line::from(vec![
                Span::styled(format!(" {spin} "), Style::new().fg(ACCENT)),
                Span::styled("Scanning ", Style::new().bold()),
                Span::raw(side),
                Span::styled(format!("  ·  {elapsed}s"), Style::new().fg(Color::DarkGray)),
            ])
        }
        (true, p, _) => Line::raw(format!(" {spin} {}…", phase_text(p))),
        (false, _, Some(Ok(m))) => Line::from(vec![
            Span::styled(" ✓ ", Style::new().fg(Color::Green).bold()),
            Span::raw(m.clone()),
            Span::styled("   o: open folder", Style::new().fg(Color::DarkGray)),
        ]),
        (false, _, Some(Err(e))) => Line::from(vec![Span::styled(" ✗ ", Style::new().fg(Color::Red).bold()), Span::raw(e.clone())]),
        _ if app.s.adf => Line::styled(" ADF mode: press s, then feed the document page by page.", Style::new().fg(Color::DarkGray)),
        _ => Line::styled(" Load paper face down in the feeder, then press s.", Style::new().fg(Color::DarkGray)),
    };
    f.render_widget(Paragraph::new(status_line).wrap(Wrap { trim: false }), status);

    // Exact progress is only known for raw data; JPEG size is unknown up front.
    if let (true, Some(p)) = (app.busy, &app.progress) {
        let bits = match COLORS[app.s.color].0 {
            "C024" => 24,
            "M008" => 8,
            _ => 1,
        };
        let line = (p.start.width * bits + 7) / 8 + p.start.dummy_bytes_per_line;
        let total = (line * p.start.height).max(1) as f64;
        let (ratio, label) = if app.s.effective_jpeg() {
            // rough guess: JPEG ≈ 1/10 of raw at q85
            let est = total / 10.0;
            ((p.bytes as f64 / est).min(0.97), format!("{} received (est.)", human(p.bytes)))
        } else {
            ((p.bytes as f64 / total).min(1.0), format!("{:.0}%", 100.0 * p.bytes as f64 / total))
        };
        let g = Gauge::default().gauge_style(Style::new().fg(ACCENT).bg(Color::Black)).ratio(ratio).label(label);
        f.render_widget(g, Rect { height: 1, ..gauge });
    }

    let rows = list.height as usize;
    let skip = app.pages.len().saturating_sub(rows);
    let lines: Vec<Line> = app.pages[skip..]
        .iter()
        .map(|p| {
            Line::from(vec![
                Span::styled(
                    if p.double_feed { " ! " } else { " ✓ " },
                    Style::new().fg(if p.double_feed { Color::Yellow } else { Color::Green }),
                ),
                Span::raw(format!("{:<16}", p.name)),
                Span::styled(format!("{:>5}×{:<5}  {:>8}", p.size.0, p.size.1, human(p.bytes)), Style::new().fg(Color::Gray)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), list);
}

fn draw_daemon_form(f: &mut Frame, area: Rect, app: &App) {
    let saved = app.dc_saved.as_ref();
    let out_overridden = app.quadlet.as_ref().and_then(|q| q.out_override.as_ref()).is_some();
    // Fields + save + hint; blank spacer lines only when everything fits.
    let roomy = area.height as usize >= 2 + DFIELDS.len() + 3 + 5;
    let mut lines = if roomy { vec![Line::raw("")] } else { vec![] };
    let mut sel_line = 0;
    for (i, &fld) in DFIELDS.iter().enumerate() {
        let sel = i == app.dsel;
        if sel {
            sel_line = lines.len();
        }
        if fld.section_break() && roomy {
            lines.push(Line::raw(""));
        }
        if fld == DField::Save {
            lines.push(Line::raw(""));
            let label = if app.dirty() { "  Save config  " } else { "  Saved ✓  " };
            let style = match (sel, app.dirty()) {
                (true, true) => Style::new().bg(Color::Green).fg(Color::Black).bold(),
                (true, false) => Style::new().bg(Color::DarkGray).fg(Color::White).bold(),
                (false, true) => Style::new().fg(Color::Green).bold(),
                (false, false) => Style::new().fg(Color::DarkGray),
            };
            lines.push(Line::from(Span::styled(format!("[{label}]"), style)).centered());
            continue;
        }
        let changed = saved.is_some_and(|sv| dvalue(sv, fld) != dvalue(&app.dc, fld));
        let dim = (fld == DField::Quality && !app.dc.effective_jpeg())
            || (fld == DField::Out && out_overridden)
            || (fld == DField::BlankLevel && !app.dc.skip_blank)
            || (matches!(fld, DField::Background | DField::Model | DField::Plugins) && !app.dc.postprocess_enabled());
        let marker = if sel {
            Span::styled(" ▸ ", Style::new().fg(ACCENT).bold())
        } else if changed {
            Span::styled(" • ", Style::new().fg(Color::Yellow))
        } else {
            Span::raw("   ")
        };
        let label = Span::styled(format!("{:<12}", fld.label()), if sel { Style::new().bold() } else { Style::new().fg(Color::Gray) });
        let mut spans = vec![marker, label];
        if sel && app.editing.is_some() {
            let buf = app.editing.as_deref().unwrap_or("");
            spans.push(Span::styled(format!("{buf}▏"), Style::new().fg(Color::Black).bg(Color::White)));
        } else {
            let mut v = dvalue(&app.dc, fld);
            if fld == DField::Out && out_overridden {
                v.push_str("  (container: --out)");
            }
            let vs = if dim {
                Style::new().fg(Color::DarkGray)
            } else if sel {
                Style::new().fg(ACCENT).bold()
            } else if changed {
                Style::new().fg(Color::Yellow)
            } else {
                Style::new()
            };
            let cyclable = !fld.text_only();
            if sel && cyclable && !dim {
                spans.extend([
                    Span::styled("‹ ", Style::new().fg(Color::DarkGray)),
                    Span::styled(v, vs),
                    Span::styled(" ›", Style::new().fg(Color::DarkGray)),
                ]);
            } else {
                spans.push(Span::styled(v, vs));
            }
        }
        lines.push(Line::from(spans));
    }
    let hint = match app.dfield() {
        DField::Host => "IP or hostname of the scanner",
        DField::Paper => "←→ presets · enter: custom WxH in mm",
        DField::Out => "base folder; one dated subfolder per press",
        DField::ExecAfter => "sh -c after each batch; $SCAN_DIR (and $SCAN_PDF) are set",
        DField::DoubleFeed => "sent only if the scanner lists it (CAPA)",
        DField::Pdf => "writes <batch>.pdf next to the batch folder",
        DField::SkipBlank | DField::AutoColor | DField::Crop | DField::PunchHoles => "Epson plugins, found at runtime (see Plugins)",
        DField::BlankLevel => "sensitivity like epsonscan2's slider (default 10)",
        DField::Background => "auto, or R,G,B,RANGE for crop / punch holes",
        DField::Model => "empty: the scanner reports it (e.g. DS-80W)",
        DField::Plugins => "empty: $ESCI2_PLUGINS, ~/.local/share/esci2/epson-plugins, epsonscan2",
        DField::Ready => "light the panel's push-scan-ready state",
        DField::RetryMax => "longest wait between tries while offline",
        DField::Keepalive => "idle ping interval while connected",
        DField::JobTimeout => "scanner frees itself this long after a crash",
        DField::Trace => "protocol logging in the journal",
        _ => "",
    };
    lines.push(Line::raw(""));
    lines.push(Line::styled(format!("   {hint}"), Style::new().fg(Color::DarkGray)));
    // Scroll so the selected field stays visible on short terminals.
    let inner = area.height.saturating_sub(2) as usize;
    let scroll = if lines.len() > inner { sel_line.saturating_sub(inner / 2).min(lines.len() - inner) } else { 0 };
    f.render_widget(Paragraph::new(lines).block(panel("Daemon settings")).scroll((scroll as u16, 0)), area);
}

fn draw_daemon_file(f: &mut Frame, area: Rect, app: &App) {
    let path = tildify(&app.dc_path.to_string_lossy());
    let state = match (&app.dc_error, &app.dc_saved, app.dirty()) {
        (Some(e), ..) => Span::styled(format!("unreadable: {e}"), Style::new().fg(Color::Red)),
        (None, None, _) => Span::styled("not created yet (press w)", Style::new().fg(Color::Yellow)),
        (None, Some(_), true) => Span::styled("● unsaved changes (press w)", Style::new().fg(Color::Yellow)),
        (None, Some(_), false) => Span::styled("✓ saved", Style::new().fg(Color::Green)),
    };
    let mut warn = vec![];
    if app.dc.host.is_empty() {
        warn.push("scanner address is empty");
    }
    if app.dc.job_timeout as u64 <= app.dc.keepalive {
        warn.push("job timeout should be longer than keep-alive");
    }
    let mut lines = vec![kv("File", Span::raw(path)), kv("State", state)];
    if warn.is_empty() {
        lines.push(Line::styled(" The daemon reloads the file on change; a new address", Style::new().fg(Color::DarkGray)));
        lines.push(Line::styled(" or timeout makes it reconnect. No restart needed.", Style::new().fg(Color::DarkGray)));
    } else {
        for w in warn {
            lines.push(Line::styled(format!(" ! {w}"), Style::new().fg(Color::Yellow)));
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(panel("Config file")), area);
}

fn draw_daemon_service(f: &mut Frame, area: Rect, app: &App) {
    let ok =
        |b: bool| if b { Span::styled("✓ ", Style::new().fg(Color::Green)) } else { Span::styled("✗ ", Style::new().fg(Color::Red)) };
    let svc = &app.svc;
    let state = match &svc.load {
        None => Span::styled("systemctl not available", Style::new().fg(Color::DarkGray)),
        Some(_) if !svc.installed() => {
            Span::styled("not installed (see esci2-systemd or esci2-container)", Style::new().fg(Color::DarkGray))
        }
        Some(_) => {
            let color = match svc.active.as_str() {
                "active" => Color::Green,
                "failed" => Color::Red,
                "activating" | "reloading" | "deactivating" => Color::Yellow,
                _ => Color::Gray,
            };
            Span::styled(format!("{} ({})", svc.active, svc.sub), Style::new().fg(color))
        }
    };
    if in_container() {
        let lines = vec![
            Line::from(vec![Span::styled(" ✓ ", Style::new().fg(Color::Green)), Span::raw("running inside the esci2-daemon container")]),
            Line::styled(" The daemon next to this TUI re-reads the file within", Style::new().fg(Color::Gray)),
            Line::styled(" a second of saving; no restart needed.", Style::new().fg(Color::Gray)),
            Line::styled(" Service control (R/X) only works on the host.", Style::new().fg(Color::DarkGray)),
        ];
        f.render_widget(Paragraph::new(lines).block(panel("Container")), area);
        return;
    }
    let mut lines = vec![kv("Service", state)];
    match &app.quadlet {
        None => {
            lines.push(kv("Quadlet", Span::styled("none found; config is read by a plain esci2-daemon", Style::new().fg(Color::DarkGray))))
        }
        Some(q) => {
            lines.push(kv("Quadlet", Span::raw(tildify(&q.path.to_string_lossy()))));
            let cfg_dir = app.dc_path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            let cfg_in = q.config_arg.as_deref();
            let cfg_src = cfg_in.and_then(|c| Path::new(c).parent()).and_then(|d| q.source_for(&d.to_string_lossy()));
            let mounted = cfg_in
                .and_then(|c| Path::new(c).parent())
                .and_then(|d| q.host_dir_for(&d.to_string_lossy()))
                .is_some_and(|src| Path::new(&src) == Path::new(&cfg_dir));
            lines.push(Line::from(vec![
                Span::raw(" "),
                ok(cfg_in.is_some()),
                Span::raw(match cfg_in {
                    Some(c) => format!("reads --config {c}"),
                    None => "Exec= lacks --config /config/esci2-daemon.conf".into(),
                }),
            ]));
            lines.push(Line::from(vec![
                Span::raw(" "),
                ok(mounted),
                Span::raw(if mounted {
                    match cfg_src.filter(|s| is_named_volume(s)) {
                        Some(v) => format!("volume {v} mounted into the container"),
                        None => format!("{} mounted into the container", tildify(&cfg_dir)),
                    }
                } else if let Some(v) = cfg_src.filter(|s| is_named_volume(s)) {
                    format!("container reads volume {v}; restart without --daemon-config")
                } else {
                    format!("add Volume={}:/config:ro,Z", tildify(&cfg_dir).replacen('~', "%h", 1))
                }),
            ]));
            if let Some(out) = &q.out_override {
                let host = match q.source_for(out) {
                    Some(v) if is_named_volume(v) => format!("volume {v}"),
                    _ => q.host_dir_for(out).as_deref().map(tildify).unwrap_or_else(|| "?".into()),
                };
                lines.push(Line::from(vec![Span::raw(" "), ok(true), Span::raw(format!("scans land in {host}  (container {out})"))]));
            }
        }
    }
    f.render_widget(Paragraph::new(lines).block(panel("Container")), area);
}

fn draw_daemon_preview(f: &mut Frame, area: Rect, app: &App) {
    let saved: Vec<String> = app.dc_saved.as_ref().map(|c| c.to_file_string().lines().map(String::from).collect()).unwrap_or_default();
    let text = app.dc.to_file_string();
    let lines: Vec<Line> = text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| {
            let style = if saved.iter().any(|s| s == l) { Style::new() } else { Style::new().fg(Color::Yellow) };
            match l.split_once(" = ") {
                Some((k, v)) => {
                    Line::from(vec![Span::styled(format!(" {k:<12}"), Style::new().fg(Color::Gray)), Span::styled(v.to_string(), style)])
                }
                None => Line::styled(format!(" {l}"), style),
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(panel("File preview (changes in yellow)")), area);
}

fn draw_log(f: &mut Frame, area: Rect, app: &App) {
    let rows = area.height.saturating_sub(2) as usize;
    let end = app.log.len().saturating_sub(app.log_scroll);
    let start = end.saturating_sub(rows);
    let lines: Vec<Line> = app.log[start..end]
        .iter()
        .map(|(l, s)| {
            let st = match l {
                Level::Info => Style::new(),
                Level::Good => Style::new().fg(Color::Green),
                Level::Warn => Style::new().fg(Color::Yellow),
                Level::Error => Style::new().fg(Color::Red),
                Level::Trace => Style::new().fg(Color::DarkGray),
            };
            Line::styled(format!(" {s}"), st)
        })
        .collect();
    let title = match (app.trace, app.log_scroll) {
        (0, 0) => "Log".to_string(),
        (t, 0) => format!("Log · trace {t}"),
        (t, s) => format!("Log · trace {t} · ↑{s}"),
    };
    f.render_widget(Paragraph::new(lines).block(panel(&title)), area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let keys: &[(&str, &str)] = if app.editing.is_some() {
        &[("enter", "save"), ("esc", "cancel"), ("^u", "clear")]
    } else if app.tab == Tab::Daemon {
        &[
            ("tab", "scan"),
            ("↑↓", "select"),
            ("←→", "change"),
            ("enter", "edit"),
            ("w", "write"),
            ("u", "revert"),
            ("y", "from scan"),
            ("R", "restart"),
            ("X", "start/stop"),
        ]
    } else if app.adf.is_some() {
        &[("enter", "next page"), ("f", "finalize"), ("esc", "cancel"), ("t", "trace"), ("pgup/pgdn", "log")]
    } else if app.busy {
        &[("c", "cancel"), ("t", "trace"), ("pgup/pgdn", "log"), ("q", "quit")]
    } else {
        &[
            ("tab", "daemon"),
            ("↑↓", "select"),
            ("←→", "change"),
            ("enter", "edit"),
            ("s", "scan"),
            ("i", "query"),
            ("o", "open"),
            ("t", "trace"),
            ("q", "quit"),
        ]
    };
    let mut spans = vec![Span::raw(" ")];
    for (k, v) in keys {
        spans.push(Span::styled(*k, Style::new().fg(ACCENT).bold()));
        spans.push(Span::styled(format!(" {v}  "), Style::new().fg(Color::Gray)));
    }
    f.render_widget(Line::from(spans), area);
}

// ---- main ---------------------------------------------------------------------------

fn main() {
    let mut settings = Settings::load();
    let mut dc_path = std::env::var_os("ESCI2_DAEMON_CONFIG").map(PathBuf::from);
    let mut volume: Option<String> = None;
    let mut start_tab = Tab::Scan;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                eprintln!(
                    "usage: esci2-tui [host] [--daemon] [--daemon-config FILE | --daemon-volume NAME]\n\n\
                     Interactive scanning, and an editor for the esci2-daemon config file.\n\
                     Default: $ESCI2_DAEMON_CONFIG, else the Podman volume the installed quadlet\n\
                     mounts at /config (e.g. esci2_config), else {}.\n\
                     Don't scan while esci2-daemon holds the scanner.",
                    DaemonConfig::default_path().display()
                );
                return;
            }
            "--daemon" => start_tab = Tab::Daemon,
            "--daemon-config" => {
                i += 1;
                dc_path = Some(PathBuf::from(args.get(i).cloned().unwrap_or_default()));
            }
            "--daemon-volume" => {
                i += 1;
                volume = args.get(i).cloned();
            }
            h => settings.host = h.to_string(),
        }
        i += 1;
    }
    let mut from_volume = None;
    let dc_path = match (dc_path, volume) {
        (Some(p), _) => p,
        (None, Some(v)) => match podman_volume_dir(&v, true) {
            Some(d) => {
                from_volume = Some(v);
                d.join("esci2-daemon.conf")
            }
            None => {
                eprintln!("esci2-tui: can't find or create the Podman volume {v}");
                std::process::exit(1);
            }
        },
        (None, None) => match Quadlet::read().and_then(|q| q.config_in_volume()) {
            Some((v, p)) if !in_container() => {
                from_volume = Some(v);
                p
            }
            _ => DaemonConfig::default_path(),
        },
    };
    let mut app = App::new(settings, dc_path);
    if let Some(v) = from_volume {
        app.log(Level::Info, format!("daemon config lives in the Podman volume {v}"));
    }
    app.tab = start_tab;

    // Route protocol traces into the log pane instead of stderr.
    esci2::trace::set_level(0);
    let ttx = app.tx.clone();
    esci2::trace::set_sink(move |s| {
        let _ = ttx.send(Msg::Log(Level::Trace, s.to_string()));
    });

    app.log(Level::Info, "welcome. Settings are remembered between runs.");
    if app.svc.running() {
        app.log(Level::Warn, "esci2-daemon is running and holds the scanner; stop it (Daemon tab, X) to scan here");
    } else if !app.s.host.is_empty() {
        app.refresh_info();
    }

    let mut term = ratatui::init();
    while !app.quit {
        if term.draw(|f| draw(f, &app)).is_err() {
            break;
        }
        if event::poll(Duration::from_millis(100)).unwrap_or(false) {
            match event::read() {
                Ok(Event::Key(k)) => app.key(k),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        while let Ok(m) = app.rx.try_recv() {
            app.handle_msg(m);
        }
        app.refresh_service();
        app.tick += 1;
    }
    ratatui::restore();
    app.s.save();
    if let Some(d) = &app.last_dir {
        println!("last scan: {}", d.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn render(app: &App) -> String {
        let mut t = Terminal::new(TestBackend::new(110, 34)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        let b = t.backend().buffer().clone();
        (0..b.area.height)
            .map(|y| (0..b.area.width).map(|x| b[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn scan_worker_against_fake_scanner() {
        use esci2::mock::{Mock, MockConfig, MockPage};
        let mut cfg = MockConfig::ds80w();
        let page = |side| MockPage::raw(side, 48, 64, 3, |x, y| if (x * y) % 7 == 0 { [0; 3] } else { [240; 3] });
        cfg.batches = vec![vec![page("IMGA"), page("IMGB")]];
        let m = Mock::start(cfg);
        let out = std::env::temp_dir().join(format!("esci2-tui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let settings = Settings {
            host: format!("127.0.0.1:{}", m.port),
            duplex: true,
            jpeg: false,
            out: out.to_string_lossy().into_owned(),
            double_feed: esci2::DoubleFeed::High,
            pdf: "also".into(),
            ..Default::default()
        };
        let (tx, rx) = channel();
        worker_scan(settings, Arc::new(AtomicBool::new(false)), tx);
        let msgs: Vec<Msg> = rx.try_iter().collect();
        let pages = msgs.iter().rev().find_map(|m| if let Msg::Pages(p) = m { Some(p.len()) } else { None });
        assert_eq!(pages, Some(2));
        let done = msgs.iter().find_map(|m| if let Msg::Done(d) = m { Some(d.clone()) } else { None }).unwrap();
        let (n, dir) = done.unwrap().unwrap();
        assert_eq!(n, 2);
        assert!(dir.with_extension("pdf").exists(), "batch PDF");
        assert!(dir.join("page0001b.pnm").exists());
        assert!(String::from_utf8_lossy(&m.log().params().concat()).starts_with("#ADFDFL2DPLX"));
        assert_eq!(m.log().end_jobs, 1);
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn adf_document_worker_against_fake_scanner() {
        use esci2::mock::{Mock, MockConfig, MockPage};
        let mut cfg = MockConfig::ds80w();
        let page = || MockPage::raw("IMGA", 32, 40, 3, |x, y| if (x + y) % 5 == 0 { [0; 3] } else { [230; 3] });
        // Two passes with one sheet each; the third pass finds the feeder empty.
        cfg.batches = vec![vec![page()], vec![page()]];
        let m = Mock::start(cfg);
        let out = std::env::temp_dir().join(format!("esci2-tui-adf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let settings = Settings {
            host: format!("127.0.0.1:{}", m.port),
            adf: true,
            jpeg: false,
            out: out.to_string_lossy().into_owned(),
            pdf: "also".into(),
            ..Default::default()
        };
        let (tx, rx) = channel();
        let (ctx, crx) = channel();
        for c in [AdfCmd::Next, AdfCmd::Next, AdfCmd::Next, AdfCmd::Finalize] {
            ctx.send(c).unwrap();
        }
        worker_adf(settings, Arc::new(AtomicBool::new(false)), crx, tx);
        let msgs: Vec<Msg> = rx.try_iter().collect();
        let (n, dir) = msgs.iter().find_map(|m| if let Msg::Done(d) = m { Some(d.clone()) } else { None }).unwrap().unwrap().unwrap();
        assert_eq!(n, 2);
        assert!(dir.join("page0001a.pnm").exists() && dir.join("page0002a.pnm").exists(), "pages numbered across passes");
        let pdf = std::fs::read(dir.with_extension("pdf")).unwrap();
        assert!(pdf.windows(8).any(|w| w == b"/Count 2"), "one document");
        let notes: Vec<String> =
            msgs.iter().filter_map(|m| if let Msg::Adf(a) = m { a.note.as_ref().map(|n| n.1.clone()) } else { None }).collect();
        assert_eq!(notes, ["page 1 scanned", "page 2 scanned", "no paper in the feeder; insert the next page"]);
        let log = m.log();
        let jobs: Vec<&[u8]> = log.requests.iter().filter(|(c, _)| c.trim() == "JOB").map(|(_, p)| &p[..]).collect();
        assert_eq!(jobs, [&b"#AFM"[..], &b"#END"[..]]);
        assert_eq!(log.count("TRDT"), 3);
        assert_eq!(log.end_jobs, 1, "one session for the whole document");
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn adf_document_cancel_discards_pages() {
        use esci2::mock::{Mock, MockConfig, MockPage};
        let mut cfg = MockConfig::ds80w();
        cfg.batches = vec![vec![MockPage::raw("IMGA", 16, 16, 3, |_, _| [200; 3])]];
        let m = Mock::start(cfg);
        let out = std::env::temp_dir().join(format!("esci2-tui-adfc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let settings =
            Settings { host: format!("127.0.0.1:{}", m.port), adf: true, out: out.to_string_lossy().into_owned(), ..Default::default() };
        let (tx, rx) = channel();
        let (ctx, crx) = channel();
        ctx.send(AdfCmd::Next).unwrap();
        drop(ctx); // popup closed without finalizing
        worker_adf(settings, Arc::new(AtomicBool::new(false)), crx, tx);
        let done = rx.try_iter().find_map(|m| if let Msg::Done(d) = m { Some(d) } else { None }).unwrap();
        assert_eq!(done.err().as_deref(), Some("cancelled"));
        assert_eq!(std::fs::read_dir(&out).map(|d| d.count()).unwrap_or(0), 0, "batch removed");
        assert_eq!(m.log().requests.iter().filter(|(c, _)| c.trim() == "JOB").count(), 2);
        let _ = std::fs::remove_dir_all(&out);
    }

    /// With Epson's plugins and real scans: `ESCI2_PLUGINS=DIR ESCI2_TEST_PAGES="a.jpg b.jpg"
    /// cargo test -p esci2-tui -- --ignored`
    #[test]
    #[ignore]
    fn scan_worker_skips_blank_pages() {
        use esci2::mock::{Mock, MockConfig, MockPage};
        let real: Vec<Vec<u8>> = std::env::var("ESCI2_TEST_PAGES").unwrap().split_whitespace().map(|p| std::fs::read(p).unwrap()).collect();
        let page = |d: &Vec<u8>| {
            let (w, h) = esci2::pdf::image_size(d).unwrap();
            MockPage::jpeg("IMGA", d.clone(), w as i64, h as i64, h as i64)
        };
        let (w, h) = esci2::pdf::image_size(&real[0]).unwrap();
        // A white page the size of the real ones, as a PNM-free JPEG via the plugin crate's encoder.
        let white =
            esci2::postprocess::Image { width: w as usize, height: h as usize, channels: 1, dpi: 300, data: vec![255; (w * h) as usize] }
                .encode(esci2::postprocess::Format::Jpeg, 85)
                .unwrap();
        let mut cfg = MockConfig::ds80w();
        cfg.batches = vec![vec![page(&white), page(&real[0]), page(&real[1])]];
        let m = Mock::start(cfg);
        let out = std::env::temp_dir().join(format!("esci2-tui-pp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let settings = Settings {
            host: format!("127.0.0.1:{}", m.port),
            out: out.to_string_lossy().into_owned(),
            skip_blank: true,
            auto_color: true,
            pdf: "only".into(),
            ..Default::default()
        };
        let (tx, rx) = channel();
        worker_scan(settings, Arc::new(AtomicBool::new(false)), tx);
        let msgs: Vec<Msg> = rx.try_iter().collect();
        for m in &msgs {
            if let Msg::Log(_, l) = m {
                println!("{l}");
            }
        }
        let (n, pdf) = msgs.iter().find_map(|m| if let Msg::Done(d) = m { Some(d.clone()) } else { None }).unwrap().unwrap().unwrap();
        assert_eq!(n, 2, "blank first page dropped");
        assert_eq!(pdf.extension().unwrap(), "pdf");
        let bytes = std::fs::read(&pdf).unwrap();
        assert!(bytes.windows(8).any(|w| w == b"/Count 2"));
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn renders_states() {
        let mut app = App::new(
            Settings { host: "192.168.178.35".into(), duplex: true, ..Default::default() },
            PathBuf::from("/nonexistent/esci2-daemon.conf"),
        );
        app.sel = 2;
        app.info = Some(ScannerInfo {
            model: "DS-80W".into(),
            serial: "XXXX000000".into(),
            firmware: "1.00".into(),
            battery: None,
            problems: vec![],
            push_ready: true,
            afm: true,
            backgrounds: [None, None],
        });
        app.log(Level::Good, "DS-80W ready (S/N XXXX000000, firmware 1.00)");
        println!("{}\n", render(&app));

        // The post-processing group scrolls into view; labels don't run into values.
        app.s.skip_blank = true;
        app.s.pdf = "also".into();
        app.sel = FIELDS.iter().position(|f| *f == Field::Plugins).unwrap();
        let out = render(&app);
        println!("{out}\n");
        assert!(out.contains("Plugins     – (default search)"), "selected field visible");
        assert!(out.contains("[  Scan  ]"));
        assert!(!out.contains("Double feedOff"));
        app.sel = 2;

        app.busy = true;
        app.phase = Phase::Scanning;
        app.pages.push(SavedPage { name: "page0001a.jpg".into(), size: (2480, 3508), bytes: 612_000, double_feed: false });
        app.pages.push(SavedPage { name: "page0001b.jpg".into(), size: (2480, 3508), bytes: 401_000, double_feed: false });
        app.progress = Some(Progress {
            surface: Code::new("IMGA"),
            start: esci2::esci2::PageStart { width: 2480, dummy_bytes_per_line: 0, height: 3508 },
            bytes: 1_300_000,
            sides_done: 2,
        });
        println!("{}\n", render(&app));

        // ADF document popup between pages.
        app.s.adf = true;
        app.phase = Phase::AdfWaiting;
        app.adf = Some(AdfStatus { sheets: 3, sides: 6, note: Some((Level::Good, "page 3 scanned".into())) });
        app.adf_confirm = true;
        let r = render(&app);
        println!("{r}\n");
        assert!(r.contains("ADF document") && r.contains("Pages so far: 3") && r.contains("Discard 3 page(s)?"), "{r}");
        app.adf = None;
        app.adf_confirm = false;

        app.busy = false;
        app.tab = Tab::Daemon;
        app.dsel = 2;
        app.dc = DaemonConfig { host: "192.168.178.35".into(), duplex: true, ..Default::default() };
        app.dc_saved = Some(app.dc.clone());
        app.dc.dpi = 600;
        app.svc = ServiceInfo { load: Some("loaded".into()), active: "active".into(), sub: "running".into() };
        let h = home().to_string_lossy().into_owned();
        app.quadlet = Some(Quadlet {
            path: home().join(".config/containers/systemd/esci2-daemon.container"),
            out_override: Some("/scans".into()),
            config_arg: Some("/config/esci2-daemon.conf".into()),
            volumes: vec![(format!("{h}/Scans"), "/scans".into()), (format!("{h}/.config/esci2-daemon"), "/config".into())],
        });
        app.dc_path = home().join(".config/esci2-daemon/esci2-daemon.conf");
        println!("{}", render(&app));

        // Post-processing section, scrolled into view on a short terminal.
        app.dc.skip_blank = true;
        app.dc.punch_holes = "top-bottom".into();
        app.dc.pdf = "also".into();
        app.dsel = DFIELDS.iter().position(|f| *f == DField::PunchHoles).unwrap();
        let out = render(&app);
        println!("{out}");
        assert!(out.contains("Punch holes") && out.contains("Top + bottom"), "selected field visible");
        assert!(out.contains("Pages + PDF"));
        assert_eq!(out.matches("Run after").count(), 1);
    }
}
