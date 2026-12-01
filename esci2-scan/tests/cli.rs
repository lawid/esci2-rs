//! `esci2-scan` against the fake scanner.

use esci2::mock::{Mock, MockConfig, MockPage};
use std::path::PathBuf;
use std::process::Command;

fn tempdir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("esci2-scan-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn page(surface: &'static str, n: u8) -> MockPage {
    MockPage::raw(surface, 64, 80, 3, move |x, y| if (x + y) as u8 % 9 == n { [0, 0, 0] } else { [250, 250, 245] })
}

fn esci2_scan(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_esci2-scan")).args(args).output().unwrap();
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn scan_duplex_to_pnm_and_pdf() {
    let mut cfg = MockConfig::ds80w();
    cfg.batches = vec![vec![page("IMGA", 1), page("IMGB", 2), page("IMGA", 3), page("IMGB", 4)]];
    let m = Mock::start(cfg);
    let dir = tempdir("scan");
    let pdf = dir.join("all.pdf");
    let port = m.port.to_string();
    let (ok, log) = esci2_scan(&[
        "127.0.0.1",
        "scan",
        "--port",
        &port,
        "--duplex",
        "--format",
        "raw",
        "--double-feed",
        "low",
        "--out",
        dir.to_str().unwrap(),
        "--pdf",
        pdf.to_str().unwrap(),
    ]);
    assert!(ok, "{log}");
    for n in ["page0001a.pnm", "page0001b.pnm", "page0002a.pnm", "page0002b.pnm"] {
        let b = std::fs::read(dir.join(n)).unwrap();
        assert!(b.starts_with(b"P6\n64 80\n255\n"), "{n}");
    }
    let bytes = std::fs::read(&pdf).unwrap();
    assert!(bytes.windows(8).any(|w| w == b"/Count 4"), "{log}");
    assert!(log.contains("double-feed detection low (DFL1)"), "{log}");
    let para = String::from_utf8_lossy(&m.log().params().concat()).into_owned();
    assert!(para.starts_with("#ADFDFL1DPLX"), "{para:.40}");
    assert_eq!(m.log().end_jobs, 1);

    // The `pdf` subcommand on the same files, in another order.
    let again = dir.join("again.pdf");
    let (ok, log) = esci2_scan(&[
        "pdf",
        again.to_str().unwrap(),
        dir.join("page0002a.pnm").to_str().unwrap(),
        dir.join("page0001a.pnm").to_str().unwrap(),
    ]);
    assert!(ok, "{log}");
    assert!(std::fs::read(&again).unwrap().windows(8).any(|w| w == b"/Count 2"));

    // Unsupported double-feed level is reported, not sent.
    let mut cfg = MockConfig::ds80w();
    cfg.batches = vec![vec![page("IMGA", 1)]];
    let m = Mock::start(cfg);
    let (ok, log) = esci2_scan(&[
        "127.0.0.1",
        "scan",
        "--port",
        &m.port.to_string(),
        "--format",
        "raw",
        "--double-feed",
        "very-low",
        "--out",
        dir.to_str().unwrap(),
    ]);
    assert!(ok, "{log}");
    assert!(log.contains("not supported"), "{log}");
    assert!(!String::from_utf8_lossy(&m.log().params().concat()).contains("DFL3"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bad_input_is_reported() {
    let dir = tempdir("bad");
    std::fs::write(dir.join("x.txt"), "not an image").unwrap();
    let (ok, log) = esci2_scan(&["pdf", dir.join("o.pdf").to_str().unwrap(), dir.join("x.txt").to_str().unwrap()]);
    assert!(!ok && log.contains("neither JPEG nor PNM"), "{log}");
    assert!(!dir.join("o.pdf").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With Epson's plugins and real scans: a blank sheet between two real pages is
/// dropped and the rest renumbered.
/// `ESCI2_PLUGINS=DIR ESCI2_TEST_PAGES="a.jpg b.jpg" cargo test -p esci2-scan -- --ignored`
#[test]
#[ignore]
fn scan_with_blank_page_removal() {
    let real: Vec<Vec<u8>> =
        std::env::var("ESCI2_TEST_PAGES").expect("set ESCI2_TEST_PAGES").split_whitespace().map(|p| std::fs::read(p).unwrap()).collect();
    let info = |b: &[u8]| esci2::pdf::jpeg_info(b).unwrap();
    let (w, h) = (info(&real[0]).width as u16, info(&real[0]).height as u16);
    let mut white = Vec::new();
    jpeg_encoder::Encoder::new(&mut white, 85).encode(&vec![255u8; w as usize * h as usize], w, h, jpeg_encoder::ColorType::Luma).unwrap();
    let page = |d: &Vec<u8>| {
        let i = info(d);
        MockPage::jpeg("IMGA", d.clone(), i.width as i64, i.height as i64, i.height as i64)
    };
    let mut cfg = MockConfig::ds80w();
    cfg.batches = vec![vec![page(&real[0]), page(&white), page(&real[1])]];
    let m = Mock::start(cfg);
    let dir = tempdir("blank");
    let (ok, log) = esci2_scan(&["127.0.0.1", "scan", "--port", &m.port.to_string(), "--skip-blank", "--out", dir.to_str().unwrap()]);
    assert!(ok, "{log}");
    let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["page0001a.jpg", "page0002a.jpg"], "{log}");
    assert_eq!(std::fs::read(dir.join("page0002a.jpg")).unwrap(), real[1], "third sheet became the second, unchanged\n{log}");
    println!("{log}");
    std::fs::remove_dir_all(&dir).unwrap();
}
