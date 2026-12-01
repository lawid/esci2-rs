//! `esci2-daemon` against the fake scanner: a simulated panel button press
//! produces a batch folder, a PDF and a hook call.

use esci2::mock::{Mock, MockConfig, MockPage};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn jpeg_page(surface: &'static str, w: u16, h: u16, shade: u8) -> MockPage {
    let mut px = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        for x in 0..w {
            let ink = (x / 8 + y / 8) % 2 == 0;
            px.extend_from_slice(&if ink { [shade, 40, 40] } else { [240, 240, 235] });
        }
    }
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 85).encode(&px, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
    MockPage::jpeg(surface, out, w as i64, h as i64, h as i64)
}

fn tempdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("esci2-daemon-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Stop with SIGTERM like systemd does, so the daemon sends EndJob.
fn stop(mut child: Child) -> String {
    let _ = Command::new("kill").arg("-TERM").arg(child.id().to_string()).status();
    let t0 = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if t0.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn daemon(m: &Mock, out: &Path, extra: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_esci2-daemon"))
        .args(["127.0.0.1", "--port", &m.port.to_string(), "--out", out.to_str().unwrap()])
        .args(["--config", out.join("none.conf").to_str().unwrap(), "--keepalive", "5"])
        .args(extra)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn batch_dirs(out: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(out).unwrap().filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir()).collect();
    v.sort();
    v
}

#[test]
fn button_press_scans_a_duplex_batch_with_pdf_and_hook() {
    let mut cfg = MockConfig::ds80w();
    cfg.button_after_ready = true;
    cfg.block = 4096;
    cfg.batches = vec![vec![
        jpeg_page("IMGA", 160, 220, 200),
        jpeg_page("IMGB", 160, 220, 30),
        jpeg_page("IMGA", 160, 220, 120),
        jpeg_page("IMGB", 160, 220, 60),
    ]];
    let m = Mock::start(cfg);
    let out = tempdir("duplex");
    let hook = out.join("hook.txt");
    let child = daemon(
        &m,
        &out,
        &["--duplex", "--pdf", "also", "--double-feed", "high", "--exec-after", &format!("echo \"$SCAN_PDF\" > {}", hook.display())],
    );
    wait_for("the hook", Duration::from_secs(20), || hook.exists() && std::fs::metadata(&hook).map(|m| m.len() > 0).unwrap_or(false));
    let log = stop(child);

    let dirs = batch_dirs(&out);
    assert_eq!(dirs.len(), 1, "one batch folder\n{log}");
    let mut names: Vec<String> =
        std::fs::read_dir(&dirs[0]).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["page0001a.jpg", "page0001b.jpg", "page0002a.jpg", "page0002b.jpg"], "{log}");

    let pdf = dirs[0].with_extension("pdf");
    let bytes = std::fs::read(&pdf).expect("batch PDF");
    assert!(bytes.starts_with(b"%PDF") && bytes.windows(8).any(|w| w == b"/Count 4"));
    assert_eq!(std::fs::read_to_string(&hook).unwrap().trim(), pdf.to_str().unwrap(), "hook gets $SCAN_PDF");

    let ml = m.log();
    assert_eq!(ml.button_events, 1);
    let para = String::from_utf8_lossy(&ml.params().concat()).into_owned();
    assert!(para.starts_with("#ADFDFL2DPLX"), "double-feed + duplex: {para:.40}");
    assert!(para.contains("#GMMUG18") && para.contains("#CMXUNIT"), "{para:.200}");
    assert!(ml.end_jobs >= 1, "EndJob on SIGTERM\n{log}");
    assert!(log.contains("ADF background level"), "{log}");
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn pdf_only_keeps_just_the_pdf_and_survives_an_empty_feeder() {
    let mut cfg = MockConfig::ds80w();
    cfg.button_after_ready = true;
    cfg.batches = vec![vec![MockPage::raw("IMGA", 120, 160, 1, |x, y| if (x + y) % 16 < 3 { [10; 3] } else { [230; 3] })]];
    let m = Mock::start(cfg);
    let out = tempdir("pdfonly");
    let child = daemon(&m, &out, &["--pdf", "only", "--color", "M008", "--format", "pnm"]);
    wait_for("the PDF", Duration::from_secs(20), || {
        std::fs::read_dir(&out).unwrap().any(|e| e.unwrap().path().extension().is_some_and(|x| x == "pdf"))
    });
    // A second press with an empty feeder must not end the session.
    m.add_batch(Vec::new());
    m.press_button();
    wait_for("the second TRDT", Duration::from_secs(10), || m.log().count("TRDT") == 2);
    // …and the daemon re-arms the panel afterwards.
    wait_for("SRDY after the failed scan", Duration::from_secs(10), || m.log().count("SRDY") >= 3);
    let log = stop(child);
    assert!(batch_dirs(&out).is_empty(), "page files and folder removed with pdf=only\n{log}");
    let pdf = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().path()).find(|p| p.extension().is_some_and(|x| x == "pdf")).unwrap();
    let bytes = std::fs::read(pdf).unwrap();
    assert!(bytes.windows(16).any(|w| w == b"/DeviceGray /Bit"), "greyscale PNM page embedded");
    assert_eq!(m.log().connections, 1, "stayed connected\n{log}");
    assert!(log.contains("scan failed"), "{log}");
}
