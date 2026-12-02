//! A multi-page PDF printed to a v3 (GDI) driver reaches the driver whole: every page, not just
//! the first ones (storytold/craft-libs#4859).
#![cfg(all(windows, feature = "test-utils"))]

use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct2D::{
    D2D1_PRINT_FONT_SUBSET_MODE, D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT,
    D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE,
};
use winprint::printer::{font_subset_for, FilePrinter, WinPdfPrinter};
use winprint::test_utils::file_device::{FilePrinterDevice, GenericTextOnly};

const PAGES: usize = 5;

/// The driver's output once the spooler has stopped writing it.
fn settled_output(path: &Path) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(300);
    let (mut last, mut stable) = (None, 0);
    loop {
        let len = std::fs::metadata(path).map(|m| m.len()).ok();
        if len.is_some_and(|l| l > 0) && len == last {
            stable += 1;
            if stable >= 3 {
                return std::fs::read(path).unwrap();
            }
        } else {
            stable = 0;
            last = len;
        }
        assert!(
            Instant::now() < deadline,
            "the spooler did not finish writing {}",
            path.display()
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The form feeds the driver wrote for a job of the five-page document, one per page.
fn pages_printed(font_subset: Option<D2D1_PRINT_FONT_SUBSET_MODE>) -> usize {
    let device =
        FilePrinterDevice::<GenericTextOnly>::new().expect("install a Generic / Text Only printer");
    assert_eq!(device.device().is_xps_driver().unwrap(), false);
    let mut printer = WinPdfPrinter::new(device.device().clone());
    if let Some(mode) = font_subset {
        printer.override_font_subset(mode);
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("test_data/five_text_pages.pdf");
    printer.print(&path, Default::default()).unwrap();
    let output = settled_output(device.file_path());
    let form_feeds = output.iter().filter(|&&b| b == 0x0c).count();
    eprintln!(
        "font subset {:?}: {} bytes, {form_feeds} form feeds: {:?}",
        font_subset.map(|m| m.0),
        output.len(),
        String::from_utf8_lossy(&output)
    );
    form_feeds
}

#[test]
fn a_v3_driver_gets_each_page_its_own_fonts() {
    assert_eq!(
        font_subset_for(Some(false)),
        D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE
    );
}

#[test]
fn every_page_of_a_text_document_reaches_a_v3_driver() {
    assert_eq!(pages_printed(None), PAGES);
}

#[test]
fn every_page_reaches_a_v3_driver_with_each_page_font_subsets() {
    assert_eq!(
        pages_printed(Some(D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE)),
        PAGES
    );
}

/// Direct2D's default heuristic, which earlier releases used for every driver. Reported, not
/// asserted: whether it loses pages depends on the driver and on Windows' XPS-to-GDI conversion.
#[test]
fn pages_reaching_a_v3_driver_with_the_default_font_subsets() {
    let printed = pages_printed(Some(D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT));
    eprintln!("D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT: {printed} of {PAGES} pages reached the driver");
}
