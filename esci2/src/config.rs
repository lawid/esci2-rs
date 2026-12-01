//! `esci2-daemon` configuration file: plain `key = value` lines, `#` comments.
//!
//! Written by `esci2-tui` (Daemon tab), read by `esci2-daemon --config FILE`,
//! which re-reads it automatically when it changes. Command-line options given
//! to `esci2-daemon` override values from the file.

use crate::esci2::{DoubleFeed, ScanParams, Source};
use crate::Code;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct DaemonConfig {
    /// Scanner address. Empty = not configured yet (the daemon waits).
    pub host: String,
    pub port: u16,
    /// Base output directory (`~` is expanded by the daemon).
    pub out: String,
    pub dpi: i32,
    /// `C024`, `M008` or `M001`.
    pub color: String,
    /// JPEG (`true`) or raw/PNM.
    pub jpeg: bool,
    pub quality: u16,
    pub duplex: bool,
    /// Acquisition area in millimetres.
    pub size_mm: (f64, f64),
    /// Double-feed detection (only sent if the scanner supports it).
    pub double_feed: DoubleFeed,
    /// `off`, `also` (pages + `<batch>.pdf`) or `only` (just the PDF).
    pub pdf: String,
    /// Shell command run after each batch (`$SCAN_DIR` = batch directory).
    pub exec_after: String,
    pub job_timeout: u32,
    pub keepalive: u64,
    pub retry_max: u64,
    /// Send `SRDY #ON` (panel "push scan ready").
    pub ready: bool,
    /// Trace level 0–3.
    pub trace: u8,
    /// Post-processing with Epson's plugins; the plugins are found at runtime.
    pub skip_blank: bool,
    /// Blank-page sensitivity 1–30 (epsonscan2's slider).
    pub blank_level: u8,
    pub auto_color: bool,
    pub crop: bool,
    /// `off`, `all`, `top-bottom` or `left-right`.
    pub punch_holes: String,
    /// Scanner background `R,G,B,RANGE` for crop / punch holes, or `auto`
    /// (measured by the scanner, `INFO #ADF BGLF/BGLB`).
    pub background: String,
    /// Plugin directory; empty = default search.
    pub plugins: String,
    /// Model (`ES0180` / `DS-80W`); empty = ask the scanner.
    pub model: String,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        DaemonConfig {
            host: String::new(),
            port: crate::is::DEFAULT_PORT,
            out: "~/Scans".into(),
            dpi: 300,
            color: "C024".into(),
            jpeg: true,
            quality: 85,
            duplex: false,
            size_mm: (210.0, 297.0),
            double_feed: DoubleFeed::Off,
            pdf: "off".into(),
            exec_after: String::new(),
            job_timeout: 300,
            keepalive: 60,
            retry_max: 30,
            ready: true,
            trace: 0,
            skip_blank: false,
            blank_level: 10,
            auto_color: false,
            crop: false,
            punch_holes: "off".into(),
            background: "auto".into(),
            plugins: String::new(),
            model: String::new(),
        }
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

pub fn valid_punch_holes(v: &str) -> bool {
    matches!(v, "off" | "all" | "top-bottom" | "left-right")
}

pub fn valid_pdf(v: &str) -> bool {
    matches!(v, "off" | "also" | "only")
}

pub fn valid_background(v: &str) -> bool {
    if v == "auto" {
        return true;
    }
    let parts: Vec<&str> = v.split(',').collect();
    parts.len() == 4 && parts.iter().all(|p| p.trim().parse::<i64>().is_ok())
}

pub fn parse_size(v: &str) -> Option<(f64, f64)> {
    let (w, h) = v.split_once(['x', 'X', '×'])?;
    let (w, h) = (w.trim().parse::<f64>().ok()?, h.trim().parse::<f64>().ok()?);
    (w > 0.0 && h > 0.0).then_some((w, h))
}

fn fmt_mm(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v}")
    }
}

impl DaemonConfig {
    /// `$XDG_CONFIG_HOME/esci2-daemon/esci2-daemon.conf` (default `~/.config/…`).
    pub fn default_path() -> PathBuf {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".config"))
            .join("esci2-daemon/esci2-daemon.conf")
    }

    /// Parse file contents on top of the defaults. Errors name the offending line.
    pub fn parse(text: &str) -> Result<DaemonConfig, String> {
        let mut c = DaemonConfig::default();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let err = |what: &str| format!("line {}: {what}: {raw}", n + 1);
            let (k, v) = line.split_once('=').ok_or_else(|| err("expected key = value"))?;
            let (k, v) = (k.trim(), v.trim());
            let num = || v.parse::<u64>().map_err(|_| err("expected a number"));
            let boolean = || parse_bool(v).ok_or_else(|| err("expected true/false"));
            match k {
                "host" => c.host = v.into(),
                "port" => c.port = num()?.try_into().map_err(|_| err("port out of range"))?,
                "out" => c.out = v.into(),
                "dpi" => c.dpi = num()?.clamp(50, 1200) as i32,
                "color" => match v {
                    "C024" | "M008" | "M001" => c.color = v.into(),
                    _ => return Err(err("color must be C024, M008 or M001")),
                },
                "format" => match v {
                    "jpg" | "jpeg" => c.jpeg = true,
                    "raw" | "pnm" => c.jpeg = false,
                    _ => return Err(err("format must be jpg or pnm")),
                },
                "quality" => c.quality = num()?.clamp(1, 100) as u16,
                "duplex" => c.duplex = boolean()?,
                "double_feed" => c.double_feed = v.parse().map_err(|e: String| err(&e))?,
                "pdf" if valid_pdf(v) => c.pdf = v.into(),
                "pdf" => return Err(err("pdf must be off, also or only")),
                "size" => c.size_mm = parse_size(v).ok_or_else(|| err("size must be WIDTHxHEIGHT in mm"))?,
                "exec_after" => c.exec_after = v.into(),
                "job_timeout" => c.job_timeout = num()?.clamp(10, 86400) as u32,
                "keepalive" => c.keepalive = num()?.clamp(5, 3600),
                "retry_max" => c.retry_max = num()?.clamp(2, 3600),
                "ready" => c.ready = boolean()?,
                "trace" => c.trace = num()?.min(3) as u8,
                "skip_blank" => c.skip_blank = boolean()?,
                "blank_level" => c.blank_level = num()?.clamp(1, 30) as u8,
                "auto_color" => c.auto_color = boolean()?,
                "crop" => c.crop = boolean()?,
                "punch_holes" if valid_punch_holes(v) => c.punch_holes = v.into(),
                "punch_holes" => return Err(err("punch_holes must be off, all, top-bottom or left-right")),
                "background" if valid_background(v) => c.background = v.into(),
                "background" => return Err(err("background must be auto or R,G,B,RANGE")),
                "plugins" => c.plugins = v.into(),
                "model" => c.model = v.into(),
                _ => return Err(err("unknown key")),
            }
        }
        Ok(c)
    }

    pub fn load(path: &Path) -> Result<DaemonConfig, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        DaemonConfig::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn to_file_string(&self) -> String {
        format!(
            "# esci2-daemon configuration. Written by esci2-tui; safe to edit by hand.\n\
             # The daemon re-reads this file automatically when it changes.\n\
             # Command-line options to esci2-daemon override these values\n\
             # (the container passes --out /scans).\n\
             \n\
             # scanner address (IP or hostname) and IS port\n\
             host = {}\n\
             port = {}\n\
             \n\
             # scan settings\n\
             dpi = {}\n\
             # C024 colour, M008 grayscale, M001 black & white\n\
             color = {}\n\
             # jpg or pnm (black & white is always pnm)\n\
             format = {}\n\
             quality = {}\n\
             duplex = {}\n\
             # acquisition area in mm (WIDTHxHEIGHT)\n\
             size = {}x{}\n\
             # double-feed detection: off, low, high, very-low (if the scanner supports it)\n\
             double_feed = {}\n\
             # PDF per batch: off, also (pages + <batch>.pdf), only (just the PDF)\n\
             pdf = {}\n\
             \n\
             # output: one timestamped folder per button press\n\
             out = {}\n\
             # shell command after each batch; $SCAN_DIR = batch folder\n\
             exec_after = {}\n\
             \n\
             # session tuning (seconds)\n\
             job_timeout = {}\n\
             keepalive = {}\n\
             retry_max = {}\n\
             # show \"push scan ready\" on the scanner panel\n\
             ready = {}\n\
             # 0 off, 1 commands, 2 frames, 3 full dumps\n\
             trace = {}\n\
             \n\
             # post-processing with Epson's own plugins (bring your own, see\n\
             # esci2-plugins; the plugins are found at runtime)\n\
             skip_blank = {}\n\
             # blank-page sensitivity 1-30 (epsonscan2's slider, default 10)\n\
             blank_level = {}\n\
             # save grey / black-and-white pages as greyscale\n\
             auto_color = {}\n\
             # auto-crop and deskew\n\
             crop = {}\n\
             # off, all, top-bottom or left-right\n\
             punch_holes = {}\n\
             # scanner background for crop and punch holes: auto (measured by the\n\
             # scanner) or R,G,B,RANGE\n\
             background = {}\n\
             # plugin directory; empty = $ESCI2_PLUGINS, ~/.local/share/esci2/epson-plugins,\n\
             # then an installed epsonscan2\n\
             plugins = {}\n\
             # model, e.g. DS-80W; empty = ask the scanner\n\
             model = {}\n",
            self.host,
            self.port,
            self.dpi,
            self.color,
            if self.jpeg { "jpg" } else { "pnm" },
            self.quality,
            self.duplex,
            fmt_mm(self.size_mm.0),
            fmt_mm(self.size_mm.1),
            self.double_feed,
            self.pdf,
            self.out,
            self.exec_after,
            self.job_timeout,
            self.keepalive,
            self.retry_max,
            self.ready,
            self.trace,
            self.skip_blank,
            self.blank_level,
            self.auto_color,
            self.crop,
            self.punch_holes,
            self.background,
            self.plugins,
            self.model,
        )
    }

    /// Write atomically (temp file + rename) so the daemon never sees half a file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("conf.tmp");
        std::fs::write(&tmp, self.to_file_string())?;
        std::fs::rename(&tmp, path)
    }

    /// Any post-processing step switched on?
    pub fn postprocess_enabled(&self) -> bool {
        self.skip_blank || self.auto_color || self.crop || self.punch_holes != "off"
    }

    /// The post-processing steps as plugin options.
    pub fn postprocess_options(&self) -> crate::postprocess::Options {
        crate::postprocess::Options {
            skip_blank: self.skip_blank.then_some(self.blank_level),
            auto_color: self.auto_color,
            crop: self.crop,
            punch_holes: self.punch_holes.parse().ok(),
            background: self.background.parse().ok(),
            scanner_background: None,
        }
    }

    /// 1-bit black & white can't be JPEG-compressed.
    pub fn effective_jpeg(&self) -> bool {
        self.jpeg && self.color != "M001"
    }

    pub fn scan_params(&self) -> ScanParams {
        let jpeg = self.effective_jpeg();
        ScanParams {
            source: Source::Adf { duplex: self.duplex },
            resolution: (self.dpi, self.dpi),
            color: Code::new(&self.color),
            format: Code::new(if jpeg { "JPG" } else { "RAW" }),
            jpeg_quality: jpeg.then_some(self.quality),
            pages: Some(0),
            ..Default::default()
        }
        .with_area_mm(self.size_mm.0, self.size_mm.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let c = DaemonConfig {
            host: "192.168.178.35".into(),
            duplex: true,
            size_mm: (215.9, 279.4),
            exec_after: "img2pdf \"$SCAN_DIR\"/*.jpg -o \"$SCAN_DIR.pdf\"".into(),
            skip_blank: true,
            blank_level: 14,
            punch_holes: "top-bottom".into(),
            background: "10,10,10,5".into(),
            double_feed: DoubleFeed::High,
            pdf: "also".into(),
            model: "DS-80W".into(),
            ..Default::default()
        };
        assert_eq!(DaemonConfig::parse(&c.to_file_string()).unwrap(), c);
    }

    #[test]
    fn errors_name_the_line() {
        let e = DaemonConfig::parse("host = x\ncolour = C024\n").unwrap_err();
        assert!(e.starts_with("line 2: unknown key"), "{e}");
    }
}
