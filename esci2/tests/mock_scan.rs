//! The client against the fake scanner (`esci2::mock`) with synthetic pages.

use esci2::esci2::{DoubleFeed, ScanParams, Source};
use esci2::mock::{Mock, MockConfig, MockPage};
use esci2::{BackgroundLevel, Code, ConnectOptions, ConnectStatus, Error, Scanner};

fn connect(m: &Mock) -> Scanner {
    Scanner::connect("127.0.0.1", &ConnectOptions { port: m.port, job_timeout_s: 30, ..Default::default() }).unwrap()
}

/// A grey page with a dark diagonal band, so content is position dependent.
fn grey_page(surface: &'static str, w: i64, h: i64) -> MockPage {
    MockPage::raw(surface, w, h, 1, |x, y| if (x - y).abs() < 8 { [20; 3] } else { [235; 3] })
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn duplex_raw_scan_with_capabilities() {
    let mut cfg = MockConfig::ds80w();
    cfg.block = 1000; // force several IMG blocks per side
    cfg.batches =
        vec![vec![grey_page("IMGA", 120, 90), grey_page("IMGB", 120, 90), grey_page("IMGA", 120, 60), grey_page("IMGB", 120, 60)]];
    let m = Mock::start(cfg.clone());
    let mut s = connect(&m);
    let info = s.info().unwrap();
    assert_eq!(s.max_param_size(), Some(1536));
    let capa = s.capabilities().unwrap();

    let mut p = ScanParams {
        source: Source::Adf { duplex: true },
        color: Code::new("M008"),
        format: Code::new("RAW"),
        jpeg_quality: None,
        ..Default::default()
    }
    .with_area_mm(210.0, 297.0);
    let notes = p.adapt_to(&capa, DoubleFeed::High);
    assert!(notes.iter().any(|n| n.contains("UG18")), "{notes:?}");

    let mut pages = Vec::new();
    let n = s
        .scan(&p, |pg| {
            pages.push(pg);
            Ok(())
        })
        .unwrap();
    assert_eq!(n, 4);
    let expect = &cfg.batches[0];
    for (got, want) in pages.iter().zip(expect) {
        assert_eq!(got.surface.as_str(), want.surface);
        assert_eq!(got.size(), want.end);
        assert_eq!(got.data, want.data, "page data must arrive intact across IMG blocks");
    }
    s.close().unwrap();

    let log = m.log();
    assert_eq!((log.start_jobs, log.end_jobs), (1, 1));
    let para = log.params();
    assert_eq!(para.len(), 1, "fits in #DSZ: one PARA");
    let para = text(&para[0]);
    // ADF sub-codes sorted like epsonscan2's std::set; then key order.
    assert!(para.starts_with("#ADFDFL2DPLX#RSMi0000300#RSSi0000300#COLM008#FMTRAW #GMMUG18#GMTMONOh100"), "{para}");
    assert!(!para.contains("#CMX"), "no colour matrix for greyscale");
    let mono_table = &log.params()[0][para.find("h100").unwrap() + 4..][..256];
    assert!(mono_table.iter().enumerate().all(|(i, &v)| v as usize == i), "identity gamma table");

    // Background levels from INFO, converted like epsonscan2's ConvertBackground10To18.
    let front = BackgroundLevel::from_info(&info, false).unwrap();
    assert_eq!(front.mono, (200, 10));
    assert_eq!(front.for_dtr(1), (222, 222, 222, 12));
    assert_eq!(front.for_dtr(3), (222, 223, 221, 15));
    assert_eq!(BackgroundLevel::from_info(&info, true).unwrap().red, (190, 8));
}

#[test]
fn colour_parameters_are_split_to_fit_the_device_buffer() {
    let mut cfg = MockConfig::ds80w();
    // Shrink the device buffer: INFO says 600 and the scanner rejects bigger blocks.
    let info = text(&cfg.info).replace("#DSZi0001536", "#DSZi0000600");
    cfg.info = info.into_bytes();
    cfg.max_param = 600;
    cfg.batches = vec![vec![MockPage::raw("IMGA", 40, 30, 3, |x, _| [x as u8, 128, 255 - x as u8])]];
    let m = Mock::start(cfg);
    let mut s = connect(&m);
    s.info().unwrap();
    let capa = s.capabilities().unwrap();
    let mut p = ScanParams { color: Code::new("C024"), format: Code::new("RAW"), jpeg_quality: None, ..Default::default() };
    p.adapt_to(&capa, DoubleFeed::Off);
    let whole = p.encode();
    assert!(whole.len() > 600, "three gamma tables don't fit 600 bytes");
    let n = s.scan(&p, |pg| {
        assert_eq!(pg.data.len(), 40 * 30 * 3);
        Ok(())
    });
    assert_eq!(n.unwrap(), 1);
    let log = m.log();
    let para = log.params();
    assert!(para.len() >= 2, "split into several PARA requests");
    assert!(para.iter().all(|b| b.len() <= 600));
    assert_eq!(para.concat(), whole, "split only between keys, nothing lost");
    let all = text(&whole);
    assert!(all.contains("#ADFDFL0#RSM"), "double-feed off is sent explicitly when the scanner lists DFL0");
    assert!(all.contains("#GMTBLU h100") && all.contains("#GMTGRN h100") && all.contains("#GMTRED h100"));
    assert!(all.contains("#CMXUNIT"));
}

#[test]
fn oversized_parameters_without_dsz_are_rejected() {
    let mut cfg = MockConfig::ds80w();
    cfg.max_param = 100;
    cfg.batches = vec![vec![grey_page("IMGA", 10, 10)]];
    let m = Mock::start(cfg);
    let mut s = connect(&m);
    // No INFO → no #DSZ known → one block, which this scanner refuses.
    let capa = s.capabilities().unwrap();
    let mut p = ScanParams { color: Code::new("M008"), format: Code::new("RAW"), jpeg_quality: None, ..Default::default() };
    p.adapt_to(&capa, DoubleFeed::Off);
    match s.scan(&p, |_| Ok(())) {
        Err(Error::ParameterRejected(c)) => assert_eq!(c.as_str(), "FAIL"),
        other => panic!("expected #par FAIL, got {other:?}"),
    }
}

#[test]
fn short_jpeg_page_gets_its_real_height() {
    // A real 64x48 JPEG whose SOF claims 96 lines, as when the paper ends early.
    let mut jpeg = Vec::new();
    let pixels: Vec<u8> = (0..64 * 48).map(|i| (i % 64 * 4) as u8).collect();
    jpeg_encoder::Encoder::new(&mut jpeg, 80).encode(&pixels, 64, 48, jpeg_encoder::ColorType::Luma).unwrap();
    let sof = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    jpeg[sof + 5..sof + 7].copy_from_slice(&96u16.to_be_bytes());

    let mut cfg = MockConfig::ds80w();
    cfg.batches = vec![vec![MockPage::jpeg("IMGA", jpeg, 64, 96, 48)]];
    let m = Mock::start(cfg);
    let mut s = connect(&m);
    let p = ScanParams { color: Code::new("M008"), ..Default::default() };
    let dir = std::env::temp_dir().join(format!("esci2-mock-jpeg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut saved = None;
    s.scan(&p, |pg| {
        saved = Some(pg.save(&dir, 1, &p)?);
        Ok(())
    })
    .unwrap();
    let file = std::fs::read(saved.unwrap()).unwrap();
    let info = esci2::pdf::jpeg_info(&file).unwrap();
    assert_eq!((info.width, info.height), (64, 48), "SOF patched to the #pen height");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn empty_feeder_and_reserved_scanner() {
    let m = Mock::start(MockConfig::ds80w());
    let mut s = connect(&m);
    let e = s.scan(&ScanParams::default(), |_| Ok(())).unwrap_err();
    assert!(e.is_paper_empty(), "{e}");
    s.close().unwrap();

    let mut cfg = MockConfig::ds80w();
    cfg.reserved_by = Some([192, 168, 1, 50].into());
    let m = Mock::start(cfg);
    match Scanner::connect("127.0.0.1", &ConnectOptions { port: m.port, ..Default::default() }) {
        Err(Error::Refused(ConnectStatus::Reserved { by })) => assert_eq!(by, Some([192, 168, 1, 50].into())),
        Err(e) => panic!("expected reserved, got {e}"),
        Ok(_) => panic!("expected reserved, got a session"),
    }
}

#[test]
fn panel_button_event_after_ready() {
    let mut cfg = MockConfig::ds80w();
    cfg.button_after_ready = true;
    cfg.batches = vec![vec![grey_page("IMGA", 16, 16)]];
    let m = Mock::start(cfg);
    let mut s = connect(&m);
    s.push_scan_ready(true).unwrap();
    assert_eq!(s.wait_event().unwrap(), esci2::Event::StartScanning);
    assert_eq!(s.scan(&ScanParams { format: Code::new("RAW"), jpeg_quality: None, ..Default::default() }, |_| Ok(())).unwrap(), 1);
}
