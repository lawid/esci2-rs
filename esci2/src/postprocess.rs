//! Post-processing with Epson's proprietary epsonscan2 image plugins.
//!
//! The plugins are *not* part of this crate: extract them from your own
//! epsonscan2 bundle with `esci2-plugins/extract.sh`. They are run as
//! separate processes exactly like epsonscan2 runs them (see its GPL source,
//! `Controller/Src/Filter/DTR.cpp`): raw interleaved 8-bit pixels go in via a
//! temp file, the verdict comes back as the exit code, and processed pixels
//! come back via an output file.
//!
//! Supported (all through `dtrplugin` + `libesdtr.so`):
//! - blank-page detection (`--skip-blank`)
//! - colour / grey / black-and-white detection (`--auto-color`)
//! - auto-crop + deskew (`--crop`)
//! - punch-hole removal (`--punch-holes`)

use crate::{Error, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

fn err(msg: impl Into<String>) -> Error {
    Error::PostProcess(msg.into())
}

// ---------------------------------------------------------------- images ---

/// Decoded page: interleaved 8-bit samples, 1 (grey) or 3 (RGB) channels.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    pub dpi: u16,
    pub data: Vec<u8>,
}

/// File format a page came in as; output is written in the same format.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Jpeg,
    /// `mono`: the input was 1-bit PBM (`P4`) and is written back as such.
    Pnm {
        mono: bool,
    },
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Jpeg => "jpg",
            Format::Pnm { .. } => "pnm",
        }
    }
}

impl Image {
    /// Decode a JPEG or binary PNM (`P4`/`P5`/`P6`, 8-bit). `dpi` is used when
    /// the file doesn't say (PNM never does).
    pub fn decode(bytes: &[u8], dpi: u16) -> Result<(Image, Format)> {
        match bytes.get(..2) {
            Some([0xFF, 0xD8]) => Ok((Image::decode_jpeg(bytes, dpi)?, Format::Jpeg)),
            Some([b'P', b'4' | b'5' | b'6']) => Image::decode_pnm(bytes, dpi),
            _ => Err(err("not a JPEG or binary PNM file")),
        }
    }

    fn decode_jpeg(bytes: &[u8], dpi: u16) -> Result<Image> {
        use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
        use zune_jpeg::JpegDecoder;
        let mut probe = JpegDecoder::new(ZCursor::new(bytes));
        probe.decode_headers().map_err(|e| err(format!("JPEG: {e:?}")))?;
        let info = probe.info().ok_or_else(|| err("JPEG: no frame header"))?;
        let channels = if info.components == 1 { 1 } else { 3 };
        let cs = if channels == 1 { ColorSpace::Luma } else { ColorSpace::RGB };
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(cs);
        let mut d = JpegDecoder::new_with_options(ZCursor::new(bytes), opts);
        let data = d.decode().map_err(|e| err(format!("JPEG: {e:?}")))?;
        let (width, height) = (info.width as usize, info.height as usize);
        if data.len() != width * height * channels {
            return Err(err(format!("JPEG: decoded {} bytes for {width}x{height}x{channels}", data.len())));
        }
        let dpi = jfif_dpi(bytes).unwrap_or(dpi);
        Ok(Image { width, height, channels, dpi, data })
    }

    fn decode_pnm(bytes: &[u8], dpi: u16) -> Result<(Image, Format)> {
        let magic = bytes[1];
        // Header: magic, width, height, [maxval], each separated by whitespace/comments.
        let mut pos = 2;
        let mut fields = Vec::new();
        let wanted = if magic == b'4' { 2 } else { 3 };
        while fields.len() < wanted {
            while pos < bytes.len() && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b'#') {
                if bytes[pos] == b'#' {
                    while pos < bytes.len() && bytes[pos] != b'\n' {
                        pos += 1;
                    }
                }
                pos += 1;
            }
            let start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            let v: usize =
                std::str::from_utf8(&bytes[start..pos]).ok().and_then(|s| s.parse().ok()).ok_or_else(|| err("PNM: bad header"))?;
            fields.push(v);
        }
        pos += 1; // single whitespace before the raster
        let (width, height) = (fields[0], fields[1]);
        if magic != b'4' && fields[2] != 255 {
            return Err(err("PNM: only 8-bit (maxval 255) is supported"));
        }
        let raster = bytes.get(pos..).unwrap_or_default();
        let (channels, data) = match magic {
            b'4' => {
                let bpl = width.div_ceil(8);
                if raster.len() < bpl * height {
                    return Err(err("PNM: truncated raster"));
                }
                let mut out = Vec::with_capacity(width * height);
                for y in 0..height {
                    let row = &raster[y * bpl..(y + 1) * bpl];
                    out.extend((0..width).map(|x| if row[x / 8] & (0x80 >> (x % 8)) != 0 { 0 } else { 255 }));
                }
                (1, out)
            }
            m => {
                let ch = if m == b'5' { 1 } else { 3 };
                let n = width * height * ch;
                if raster.len() < n {
                    return Err(err("PNM: truncated raster"));
                }
                (ch, raster[..n].to_vec())
            }
        };
        Ok((Image { width, height, channels, dpi, data }, Format::Pnm { mono: magic == b'4' }))
    }

    /// ITU-R BT.601 luma.
    pub fn to_gray(&self) -> Image {
        if self.channels == 1 {
            return self.clone();
        }
        let data =
            self.data.as_chunks::<3>().0.iter().map(|p| ((77 * p[0] as u32 + 150 * p[1] as u32 + 29 * p[2] as u32) >> 8) as u8).collect();
        Image { channels: 1, data, ..*self }
    }

    /// Encode in `format`. Grey images become greyscale JPEG / PGM; a
    /// mono `Format::Pnm` writes 1-bit PBM thresholded at 50 %.
    pub fn encode(&self, format: Format, quality: u8) -> Result<Vec<u8>> {
        match format {
            Format::Jpeg => {
                use jpeg_encoder::{ColorType, Encoder, PixelDensity};
                let (w, h) = (u16::try_from(self.width), u16::try_from(self.height));
                let (Ok(w), Ok(h)) = (w, h) else { return Err(err("image too large for JPEG")) };
                let mut out = Vec::new();
                let mut enc = Encoder::new(&mut out, quality.clamp(1, 100));
                enc.set_density(PixelDensity::dpi(self.dpi));
                let ct = if self.channels == 1 { ColorType::Luma } else { ColorType::Rgb };
                enc.encode(&self.data, w, h, ct).map_err(|e| err(format!("JPEG encode: {e}")))?;
                Ok(out)
            }
            Format::Pnm { mono: true } => {
                let g = self.to_gray();
                let bpl = g.width.div_ceil(8);
                let mut out = format!("P4\n{} {}\n", g.width, g.height).into_bytes();
                for row in g.data.chunks_exact(g.width) {
                    let mut line = vec![0u8; bpl];
                    for (x, &v) in row.iter().enumerate() {
                        if v < 128 {
                            line[x / 8] |= 0x80 >> (x % 8);
                        }
                    }
                    out.extend(line);
                }
                Ok(out)
            }
            Format::Pnm { mono: false } => {
                let magic = if self.channels == 1 { "P5" } else { "P6" };
                let mut out = format!("{magic}\n{} {}\n255\n", self.width, self.height).into_bytes();
                out.extend_from_slice(&self.data);
                Ok(out)
            }
        }
    }
}

/// Resolution from the JFIF APP0 segment (density unit 1 = dots per inch).
fn jfif_dpi(b: &[u8]) -> Option<u16> {
    // FFD8 FFE0 len(2) "JFIF\0" version(2) units(1) xdensity(2)
    if b.get(2..4)? != [0xFF, 0xE0] || b.get(6..11)? != b"JFIF\0" || *b.get(13)? != 1 {
        return None;
    }
    let d = u16::from_be_bytes([*b.get(14)?, *b.get(15)?]);
    (d > 1).then_some(d)
}

// --------------------------------------------------------------- plugins ---

/// Plugin directory (`dtrplugin` + `libesdtr.so`) and models directory under `d`.
fn locate(d: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let bin = [d.join("bin"), d.join("non-free-exec"), d.to_path_buf()]
        .into_iter()
        .find(|b| b.join("dtrplugin").is_file() && b.join("libesdtr.so").is_file())?;
    let has_dti = |m: &Path| {
        std::fs::read_dir(m).ok().is_some_and(|mut it| {
            it.any(|e| {
                e.ok().is_some_and(|e| {
                    let n = e.file_name();
                    e.path().join(Path::new(&n).with_extension("dti")).is_file()
                })
            })
        })
    };
    let parent = bin.parent().map(Path::to_path_buf).unwrap_or_default();
    let models = [d.join("models"), d.join("Resources/Models"), parent.join("models"), parent.join("Resources/Models")]
        .into_iter()
        .find(|m| has_dti(m));
    Some((bin, models))
}

/// Model directory for a product name: `index.tsv` from `extract.sh`, else
/// the `ESProductName` list in each installed model's JSON.
fn model_for_product(models: &Path, product: &str) -> Option<String> {
    let matches = |names: Vec<String>| names.iter().any(|n| n.trim().eq_ignore_ascii_case(product));
    if let Ok(index) = std::fs::read_to_string(models.join("index.tsv")) {
        return index
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .find(|(_, names)| matches(names.split('|').map(String::from).collect()))
            .map(|(id, _)| id.to_string());
    }
    let mut dirs: Vec<_> = std::fs::read_dir(models).ok()?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    dirs.sort();
    dirs.into_iter().find_map(|m| {
        let id = m.file_name()?.to_str()?.to_string();
        let json =
            std::fs::read_dir(m.join("ALL")).ok()?.filter_map(|e| e.ok()).find(|e| e.path().extension().is_some_and(|x| x == "json"))?;
        let text = std::fs::read_to_string(json.path()).ok()?;
        matches(product_names(&text)).then_some(id)
    })
}

/// `"ESProductName": { "array_str": [ "DS-80W", … ] }` → names.
fn product_names(json: &str) -> Vec<String> {
    let Some(at) = json.find("\"ESProductName\"") else { return Vec::new() };
    let rest = &json[at..];
    let (Some(open), Some(close)) = (rest.find('['), rest.find(']')) else { return Vec::new() };
    if close < open {
        return Vec::new();
    }
    rest[open + 1..close].split(',').map(|s| s.trim().trim_matches('"').to_string()).filter(|s| !s.is_empty()).collect()
}

/// What `--auto-color` decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorKind {
    Color,
    Gray,
    Mono,
}

impl std::fmt::Display for ColorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ColorKind::Color => "colour",
            ColorKind::Gray => "grey",
            ColorKind::Mono => "black & white",
        })
    }
}

/// Which edges to search for punch holes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PunchArea {
    All = 1,
    TopBottom = 2,
    LeftRight = 3,
}

impl std::str::FromStr for PunchArea {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "all" => Ok(PunchArea::All),
            "top-bottom" | "tb" => Ok(PunchArea::TopBottom),
            "left-right" | "lr" => Ok(PunchArea::LeftRight),
            _ => Err(format!("punch-hole area must be all, top-bottom or left-right, not {s:?}")),
        }
    }
}

/// Scanner background level used by crop / punch-hole detection. epsonscan2
/// reads it from the scanner (`INFO #ADF BGLF/BGLB`); zeros work acceptably.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Background {
    pub r: i64,
    pub g: i64,
    pub b: i64,
    pub range: i64,
}

impl std::str::FromStr for Background {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let v: Vec<i64> = s
            .split(',')
            .map(|x| x.trim().parse())
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| "background must be R,G,B,RANGE".to_string())?;
        match v[..] {
            [r, g, b, range] => Ok(Background { r, g, b, range }),
            _ => Err("background must be R,G,B,RANGE".into()),
        }
    }
}

/// What to do with each page.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Blank-page skip level 1–30 as in epsonscan2's slider (default there: 10).
    pub skip_blank: Option<u8>,
    pub auto_color: bool,
    pub crop: bool,
    pub punch_holes: Option<PunchArea>,
    /// Fixed background for crop / punch holes. `None`: use `scanner_background`
    /// (converted like epsonscan2 does), or zeros if the scanner didn't report one.
    pub background: Option<Background>,
    /// The scanner's measured ADF background for this side (`INFO #ADF BGLF/BGLB`).
    pub scanner_background: Option<crate::BackgroundLevel>,
}

impl Options {
    /// Background to pass to dtrplugin for an image with `channels` samples.
    pub fn background_for(&self, channels: usize) -> Background {
        self.background.unwrap_or_else(|| {
            self.scanner_background
                .map(|l| {
                    let (r, g, b, range) = l.for_dtr(channels);
                    Background { r, g, b, range }
                })
                .unwrap_or_default()
        })
    }
}

impl Options {
    pub fn any(&self) -> bool {
        self.skip_blank.is_some() || self.auto_color || self.crop || self.punch_holes.is_some()
    }
}

/// What [`Plugins::process_batch`] did.
#[derive(Debug, Default)]
pub struct BatchReport {
    /// Pages before processing.
    pub pages: usize,
    pub blank: usize,
    pub failed: usize,
    /// Page files left, renumbered, in order.
    pub files: Vec<PathBuf>,
}

/// Result for one page.
#[derive(Debug)]
pub struct Processed {
    pub image: Image,
    pub blank: bool,
    pub color: Option<ColorKind>,
    /// Pixels differ from the input (crop, punch holes, colour conversion).
    pub changed: bool,
    /// Human-readable list of what happened.
    pub notes: Vec<String>,
}

/// Located, extracted plugin set for one scanner model.
#[derive(Clone, Debug)]
pub struct Plugins {
    /// Directory holding `dtrplugin` + `libesdtr.so`.
    pub dir: PathBuf,
    /// Model directory name, e.g. `ES0180`.
    pub model: String,
    model_id: u16,
    dti: PathBuf,
}

/// epsonscan2's `CustomSkipLevelAsPercent`: slider 1–30 → plugin percent.
pub fn blank_level_percent(level: u8) -> u32 {
    match level {
        0..=9 => level as u32,
        10..=18 => 10 * (level as u32 - 9),
        _ => 100 * (level.min(30) as u32 - 18),
    }
}

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Temp file removed on drop.
struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        Tmp(std::env::temp_dir().join(format!("esci2-{}-{n}-{tag}.raw", std::process::id())))
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Plugins {
    /// `$ESCI2_PLUGINS`, else `$XDG_DATA_HOME/esci2/epson-plugins`
    /// (`~/.local/share/esci2/epson-plugins`), where `extract.sh` puts them.
    pub fn default_dir() -> PathBuf {
        if let Some(d) = std::env::var_os("ESCI2_PLUGINS") {
            return PathBuf::from(d);
        }
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".local/share"))
            .join("esci2/epson-plugins")
    }

    /// Where to look when no directory is given: the extracted copy first,
    /// then an installed epsonscan2 (Debian/Ubuntu, Arch/AUR, Fedora/openSUSE).
    pub fn search_dirs() -> Vec<PathBuf> {
        let mut v = vec![Plugins::default_dir()];
        v.extend(
            [
                "/usr/lib/x86_64-linux-gnu/epsonscan2",
                "/usr/lib/aarch64-linux-gnu/epsonscan2",
                "/usr/lib/epsonscan2",
                "/usr/lib64/epsonscan2",
                "/usr/local/lib/epsonscan2",
            ]
            .map(PathBuf::from),
        );
        v
    }

    /// Find the plugins by their files rather than a fixed layout. `dir` may be
    /// an `extract.sh` output (`bin/`, `models/`), an epsonscan2 library
    /// directory (`non-free-exec/`, `Resources/Models/`) or the plugin
    /// directory itself. Without `dir`, [`Plugins::search_dirs`] are tried.
    ///
    /// `model` is a model directory (`ES0180`) or a product name (`DS-80W`, as
    /// the scanner reports in INFO `#PRD`).
    pub fn find(dir: Option<&Path>, model: &str) -> Result<Plugins> {
        let dirs = dir.map_or_else(Plugins::search_dirs, |d| vec![d.to_path_buf()]);
        let found = dirs.iter().find_map(|d| locate(d));
        let Some((bin, models)) = found else {
            let tried: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
            return Err(err(format!(
                "Epson plugins (dtrplugin + libesdtr.so) not found in {} — extract them with esci2-plugins/extract.sh or install epsonscan2 with its non-free plugin",
                tried.join(", ")
            )));
        };
        let models = models
            .ok_or_else(|| err(format!("no per-model .dti files next to {} (need the core epsonscan2 package too)", bin.display())))?;
        let m = model.trim();
        let is_id = m.len() == 6 && m[..2].eq_ignore_ascii_case("ES") && m[2..].chars().all(|c| c.is_ascii_hexdigit());
        let id = if is_id {
            m.to_ascii_uppercase()
        } else {
            model_for_product(&models, m)
                .ok_or_else(|| err(format!("unknown scanner model {m:?} (use --model ESxxxx, see {})", models.display())))?
        };
        let dti = models.join(&id).join(format!("{id}.dti"));
        if !dti.is_file() {
            return Err(err(format!("{} missing", dti.display())));
        }
        let model_id = u16::from_str_radix(&id[2..], 16).map_err(|_| err("bad model id"))?;
        Ok(Plugins { dir: bin, model: id, model_id, dti })
    }

    /// [`Plugins::find`] in exactly `dir`.
    pub fn open(dir: &Path, model: &str) -> Result<Plugins> {
        Plugins::find(Some(dir), model)
    }

    /// Run `dtrplugin`; returns (exit code, stdout).
    fn dtr(&self, action: u8, img: &Image, bg: Background, out: Option<&Path>, level: &str, extra: &[String]) -> Result<(i32, String)> {
        let input = Tmp::new("in");
        std::fs::write(&input.0, &img.data)?;
        let mut cmd = Command::new(self.dir.join("dtrplugin"));
        cmd.arg(self.model_id.to_string())
            .arg(&self.dti)
            .arg(action.to_string())
            .args([bg.r, bg.g, bg.b, bg.range, 0].map(|v| v.to_string())) // last: carrier sheet
            .arg(&input.0)
            .args([img.width, img.height, img.channels, 8, img.dpi as usize].map(|v| v.to_string()))
            .arg(out.map_or_else(|| "none".into(), |p| p.as_os_str().to_owned()))
            .arg(level)
            .arg(self.dir.join("libesdtr.so"))
            .args(extra)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        trace!(1, "dtrplugin action {action}: {}x{}x{} @{}dpi", img.width, img.height, img.channels, img.dpi);
        let o = cmd.output().map_err(|e| err(format!("dtrplugin: {e}")))?;
        let code = o.status.code().ok_or_else(|| err(format!("dtrplugin killed ({})", o.status)))?;
        Ok((code, String::from_utf8_lossy(&o.stdout).trim().to_string()))
    }

    /// Plugin writes a new raster plus `W_H` on stdout.
    fn dtr_image(&self, action: u8, img: &Image, bg: Background, extra: &[String]) -> Result<Image> {
        let out = Tmp::new("out");
        let (code, stdout) = self.dtr(action, img, bg, Some(&out.0), "70", extra)?;
        if code != 0 {
            return Err(err(format!("dtrplugin action {action} failed (exit {code})")));
        }
        let (w, h) = stdout
            .split_once('_')
            .and_then(|(w, h)| Some((w.trim().parse::<usize>().ok()?, h.trim().parse::<usize>().ok()?)))
            .unwrap_or((img.width, img.height));
        let data = std::fs::read(&out.0)?;
        if data.len() != w * h * img.channels {
            return Err(err(format!("dtrplugin returned {} bytes for {w}x{h}x{}", data.len(), img.channels)));
        }
        Ok(Image { width: w, height: h, data, ..*img })
    }

    pub fn is_blank(&self, img: &Image, level: u8) -> Result<bool> {
        match self.dtr(1, img, Background::default(), None, &blank_level_percent(level).to_string(), &[])?.0 {
            10 => Ok(true),
            11 => Ok(false),
            c => Err(err(format!("blank-page check failed (exit {c})"))),
        }
    }

    pub fn color_kind(&self, img: &Image) -> Result<ColorKind> {
        if img.channels == 1 {
            return Ok(ColorKind::Gray);
        }
        // extra: unused, pixel type auto (grey vs mono), pixel level (epsonscan2 default 2)
        let extra = ["0", "1", "2"].map(String::from);
        match self.dtr(2, img, Background::default(), None, "0", &extra)?.0 {
            20 => Ok(ColorKind::Color),
            22 => Ok(ColorKind::Gray),
            21 => Ok(ColorKind::Mono),
            c => Err(err(format!("colour check failed (exit {c})"))),
        }
    }

    pub fn auto_crop(&self, img: &Image, bg: Background) -> Result<Image> {
        self.dtr_image(0, img, bg, &[])
    }

    pub fn remove_punch_holes(&self, img: &Image, bg: Background, area: PunchArea) -> Result<Image> {
        self.dtr_image(3, img, bg, &[(area as i32 - 1).to_string()])
    }

    /// epsonscan2's order: crop → punch holes → blank check → colour.
    pub fn process(&self, mut img: Image, o: &Options) -> Result<Processed> {
        let mut notes = Vec::new();
        let mut changed = false;
        if o.crop {
            let (w, h) = (img.width, img.height);
            img = self.auto_crop(&img, o.background_for(img.channels))?;
            if (img.width, img.height) != (w, h) {
                notes.push(format!("cropped {w}x{h} → {}x{}", img.width, img.height));
            }
            changed = true;
        }
        if let Some(area) = o.punch_holes {
            img = self.remove_punch_holes(&img, o.background_for(img.channels), area)?;
            notes.push("punch holes removed".into());
            changed = true;
        }
        if let Some(level) = o.skip_blank {
            if self.is_blank(&img, level)? {
                notes.push("blank".into());
                return Ok(Processed { image: img, blank: true, color: None, changed, notes });
            }
        }
        let mut color = None;
        if o.auto_color {
            let k = self.color_kind(&img)?;
            if k != ColorKind::Color && img.channels == 3 {
                img = img.to_gray();
                changed = true;
            }
            notes.push(k.to_string());
            color = Some(k);
        }
        Ok(Processed { image: img, blank: false, color, changed, notes })
    }

    /// Decode → process → re-encode in the same format. Returns `None` for a
    /// blank page. Untouched pages keep their original bytes (no recompression).
    /// Process the page files of a finished batch folder in place, in scan
    /// order: blank pages are deleted, changed pages rewritten (via a temp file),
    /// and if anything was deleted the rest are renumbered without gaps. A page
    /// the plugins fail on is kept as scanned. `backgrounds` are the scanner's
    /// measured levels for front and back pages. Progress goes to `log`.
    pub fn process_batch(
        &self,
        dir: &Path,
        opts: &Options,
        backgrounds: [Option<crate::BackgroundLevel>; 2],
        dpi: u16,
        quality: u8,
        mut log: impl FnMut(String),
    ) -> Result<BatchReport> {
        let pages = crate::pages::list(dir)?;
        let mut r = BatchReport { pages: pages.len(), ..Default::default() };
        for page in &pages {
            let name = page.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let back = crate::pages::PageName::parse(&name).is_some_and(|n| n.side == 'b');
            let o = Options { scanner_background: backgrounds[back as usize], ..opts.clone() };
            match std::fs::read(page).map_err(Error::from).and_then(|b| self.process_bytes(&b, dpi, quality, &o)) {
                Ok((None, _, _)) => {
                    r.blank += 1;
                    log(format!("{name}: blank, removed"));
                    if let Err(e) = std::fs::remove_file(page) {
                        log(format!("{name}: {e}"));
                    }
                }
                Ok((Some(data), _, p)) => {
                    if !p.notes.is_empty() {
                        log(format!("{name}: {}", p.notes.join(", ")));
                    }
                    if p.changed {
                        let tmp = page.with_extension("pp.tmp");
                        if let Err(e) = std::fs::write(&tmp, &data).and_then(|()| std::fs::rename(&tmp, page)) {
                            log(format!("{name}: {e}; kept as scanned"));
                            let _ = std::fs::remove_file(&tmp);
                        }
                    }
                }
                Err(e) => {
                    r.failed += 1;
                    log(format!("{name}: post-processing failed, kept as scanned: {e}"));
                }
            }
        }
        r.files = if r.blank > 0 { crate::pages::renumber(dir)? } else { crate::pages::list(dir)? };
        Ok(r)
    }

    pub fn process_bytes(&self, bytes: &[u8], dpi: u16, quality: u8, o: &Options) -> Result<(Option<Vec<u8>>, Format, Processed)> {
        let (img, mut format) = Image::decode(bytes, dpi)?;
        let p = self.process(img, o)?;
        if p.blank {
            return Ok((None, format, p));
        }
        if p.color == Some(ColorKind::Mono) {
            if let Format::Pnm { .. } = format {
                format = Format::Pnm { mono: true };
            }
        }
        let out = if p.changed { p.image.encode(format, quality)? } else { bytes.to_vec() };
        Ok((Some(out), format, p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_match_epsonscan2() {
        assert_eq!(blank_level_percent(5), 5);
        assert_eq!(blank_level_percent(10), 10);
        assert_eq!(blank_level_percent(18), 90);
        assert_eq!(blank_level_percent(19), 100);
        assert_eq!(blank_level_percent(30), 1200);
    }

    #[test]
    fn pnm_and_jpeg_roundtrip() {
        let img = Image { width: 17, height: 3, channels: 3, dpi: 300, data: (0..17 * 3 * 3).map(|i| (i * 5) as u8).collect() };
        let pnm = img.encode(Format::Pnm { mono: false }, 85).unwrap();
        assert_eq!(Image::decode(&pnm, 300).unwrap(), (img.clone(), Format::Pnm { mono: false }));
        let pbm = img.to_gray().encode(Format::Pnm { mono: true }, 85).unwrap();
        let (m, f) = Image::decode(&pbm, 300).unwrap();
        assert_eq!((m.width, m.height, m.channels, f), (17, 3, 1, Format::Pnm { mono: true }));
        let jpg = img.encode(Format::Jpeg, 90).unwrap();
        let (j, f) = Image::decode(&jpg, 150).unwrap();
        assert_eq!((j.width, j.height, j.channels, j.dpi, f), (17, 3, 3, 300, Format::Jpeg));
    }

    #[test]
    fn product_names_from_model_json() {
        let j = "{\"HardwareInfo\": [{\n\t\"ESProductName\": {\n\t\t\"array_str\": [\n\t\t\t\"DS-80W\",\n \"DS-80X\"\n\t\t]\n\t}}]}";
        assert_eq!(product_names(j), ["DS-80W", "DS-80X"]);
        assert!(product_names("{}").is_empty());
    }

    #[test]
    fn parse_options() {
        assert_eq!("top-bottom".parse::<PunchArea>(), Ok(PunchArea::TopBottom));
        assert_eq!("1, 2,3,4".parse::<Background>(), Ok(Background { r: 1, g: 2, b: 3, range: 4 }));
        assert!("1,2".parse::<Background>().is_err());
    }
}
