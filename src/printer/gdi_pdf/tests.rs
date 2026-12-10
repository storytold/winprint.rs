use super::job::{JobEnd, JobWatch};
use super::layout::Placement;
use super::{render_page, GdiPdfPrinter, GdiPdfPrinterError, JOB_IDLE_TIMEOUT};
use crate::printer::{FilePrinter, PrinterDevice};
use crate::test_utils::file_device::{FilePrinterDevice, GenericTextOnly};
use crate::test_utils::null_device;
use crate::ticket::PrintTicket;
use crate::utils::wchar;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Data::Pdf::PdfPage;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Imaging::IWICImagingFactory;
use windows::Win32::Graphics::Printing::{
    ClosePrinter, EnumJobsW, OpenPrinterW, SetJobW, SetPrinterW, JOB_CONTROL_DELETE, JOB_INFO_1W,
    PRINTER_ACCESS_ADMINISTER, PRINTER_CONTROL_PAUSE, PRINTER_DEFAULTSW, PRINTER_HANDLE,
};

fn test_data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test_data")
        .join(name)
}

/// The pages of `five_text_pages.pdf`.
const FIVE_PAGES: u32 = 5;

/// A one-page PDF of `width` × `height` points, filled gray, with its cross-reference table.
fn one_page_pdf(width: u32, height: u32) -> Vec<u8> {
    let content = format!("0.5 g 0 0 {width} {height} re f");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents 4 0 R >>"),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

/// An administrator's handle to `device`'s queue, closed on drop.
struct Queue(PRINTER_HANDLE);

impl Queue {
    fn open(device: &PrinterDevice) -> Self {
        let name = wchar::to_wide_chars(device.os_name());
        let defaults = PRINTER_DEFAULTSW {
            DesiredAccess: PRINTER_ACCESS_ADMINISTER,
            ..Default::default()
        };
        let mut handle = PRINTER_HANDLE::default();
        unsafe {
            OpenPrinterW(
                PCWSTR(name.as_ptr()),
                ptr::addr_of_mut!(handle),
                Some(ptr::addr_of!(defaults)),
            )
        }
        .unwrap();
        Self(handle)
    }

    fn pause(&self) {
        unsafe { SetPrinterW(self.0, 0, None, PRINTER_CONTROL_PAUSE) }.unwrap();
    }

    /// The IDs of the jobs in the queue.
    fn jobs(&self) -> Vec<u32> {
        let (mut needed, mut count) = (0u32, 0u32);
        let _ = unsafe { EnumJobsW(self.0, 0, u32::MAX, 1, None, &mut needed, &mut count) };
        if needed == 0 {
            return Vec::new();
        }
        let mut words = vec![0u64; (needed as usize).div_ceil(8)];
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8)
        };
        unsafe { EnumJobsW(self.0, 0, u32::MAX, 1, Some(bytes), &mut needed, &mut count) }.unwrap();
        let jobs = unsafe {
            std::slice::from_raw_parts(words.as_ptr().cast::<JOB_INFO_1W>(), count as usize)
        };
        jobs.iter().map(|job| job.JobId).collect()
    }

    fn delete_job(&self, job_id: u32) {
        assert!(unsafe { SetJobW(self.0, job_id, 0, None, JOB_CONTROL_DELETE) }.as_bool());
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _ = unsafe { ClosePrinter(self.0) };
    }
}

#[test]
fn ticket_hook_runs_once_before_progress_that_counts_every_page() {
    let device = null_device::thread_local();
    let printer = GdiPdfPrinter::new(device);
    let events = RefCell::new(Vec::new());
    printer
        .print_with_progress_and_ticket_hook(
            &test_data("five_text_pages.pdf"),
            Default::default(),
            || events.borrow_mut().push(None),
            |processed, total| events.borrow_mut().push(Some((processed, total))),
        )
        .unwrap();
    let events = events.into_inner();
    assert_eq!(events.first(), Some(&None));
    let progress: Vec<_> = events[1..].iter().map(|e| e.unwrap()).collect();
    let expected: Vec<_> = (0..=FIVE_PAGES).map(|done| (done, FIVE_PAGES)).collect();
    assert_eq!(progress, expected);
}

/// `Path::canonicalize` gives a `\\?\` path, which the storage broker refused.
#[test]
fn a_verbatim_path_prints() {
    let device = null_device::thread_local();
    let printer = GdiPdfPrinter::new(device);
    let path = test_data("test_document.pdf").canonicalize().unwrap();
    assert!(path.to_string_lossy().starts_with(r"\\?\"), "{path:?}");
    printer.print(&path, Default::default()).unwrap();
}

/// An A3 page at its actual size runs past an A4 or Letter sheet: the part outside the printable
/// area is cut off, and the job still prints.
#[test]
fn a_page_larger_than_the_sheet_prints_at_actual_size() {
    let device =
        FilePrinterDevice::<GenericTextOnly>::new().expect("install a Generic / Text Only printer");
    let path = std::env::temp_dir().join(format!("winprint-a3-{}.pdf", uuid::Uuid::new_v4()));
    std::fs::write(&path, one_page_pdf(842, 1191)).unwrap();
    let path = scopeguard::guard(path, |path| {
        let _ = std::fs::remove_file(path);
    });
    let printer = GdiPdfPrinter::new(device.device().clone());
    let mut reported = Vec::new();
    printer
        .print_with_progress(&path, Default::default(), |processed, total| {
            reported.push((processed, total))
        })
        .unwrap();
    assert_eq!(reported, [(0, 1), (1, 1)]);
    let output = std::fs::read(device.file_path()).unwrap();
    assert_eq!(output.iter().filter(|&&b| b == 0x0c).count(), 1);
}

#[test]
fn a_missing_document_is_an_error_before_the_ticket_is_converted() {
    let device = null_device::thread_local();
    let printer = GdiPdfPrinter::new(device);
    let path = std::env::temp_dir().join(format!("winprint-missing-{}.pdf", uuid::Uuid::new_v4()));
    let converted = Cell::new(false);
    let result = printer.print_with_progress_and_ticket_hook(
        &path,
        Default::default(),
        || converted.set(true),
        |_, _| panic!("no page is processed"),
    );
    assert!(matches!(result, Err(GdiPdfPrinterError::OpenDocument(_))));
    assert!(!converted.get());
}

#[test]
fn a_ticket_that_does_not_convert_creates_no_job() {
    let device =
        FilePrinterDevice::<GenericTextOnly>::new().expect("install a Generic / Text Only printer");
    let printer = GdiPdfPrinter::new(device.device().clone());
    let converted = Cell::new(false);
    let result = printer.print_with_progress_and_ticket_hook(
        &test_data("five_text_pages.pdf"),
        PrintTicket::from_xml("not a print ticket"),
        || converted.set(true),
        |_, _| panic!("no page is processed"),
    );
    assert!(matches!(
        result,
        Err(GdiPdfPrinterError::PrintTicketError(_))
    ));
    assert!(!converted.get());
    assert_eq!(Queue::open(device.device()).jobs(), Vec::<u32>::new());
}

/// Generic / Text Only is an in-box v3 driver that does not render XPS. It writes each page's
/// text and a form feed, so the form feeds count the pages that reached it. Printing returns
/// only once the spooler reports the job printed, so the output is complete by then.
#[test]
fn every_page_reaches_a_driver_that_does_not_render_xps() {
    let device =
        FilePrinterDevice::<GenericTextOnly>::new().expect("install a Generic / Text Only printer");
    assert!(!device.device().is_xps_driver().unwrap());
    let printer = GdiPdfPrinter::new(device.device().clone());
    printer
        .print(&test_data("five_text_pages.pdf"), Default::default())
        .unwrap();
    let output = std::fs::read(device.file_path()).unwrap();
    let form_feeds = output.iter().filter(|&&b| b == 0x0c).count();
    assert_eq!(
        form_feeds,
        FIVE_PAGES as usize,
        "{:?}",
        String::from_utf8_lossy(&output)
    );
}

#[test]
fn a_page_that_fails_aborts_the_job_and_leaves_none_in_the_queue() {
    let device =
        FilePrinterDevice::<GenericTextOnly>::new().expect("install a Generic / Text Only printer");
    let printer = GdiPdfPrinter::new(device.device().clone());
    let mut reported = Vec::new();
    let mut render =
        |wic: &IWICImagingFactory, page: &PdfPage, placement: Placement, index: u32| {
            if index == 1 {
                Err(GdiPdfPrinterError::RenderError(E_FAIL.into()))
            } else {
                render_page(wic, page, placement, index)
            }
        };
    let result = printer.print_rendering(
        &test_data("five_text_pages.pdf"),
        Default::default(),
        || {},
        &mut |processed, total| reported.push((processed, total)),
        &mut render,
    );
    assert!(
        matches!(&result, Err(GdiPdfPrinterError::RenderError(e)) if e.code() == E_FAIL),
        "{result:?}"
    );
    assert_eq!(reported, [(0, FIVE_PAGES), (1, FIVE_PAGES)]);
    assert_eq!(Queue::open(device.device()).jobs(), Vec::<u32>::new());
}

/// A paused queue keeps the job: printing reports it as still queued, and a job deleted from
/// the queue before it prints is an error, never success.
#[test]
fn a_job_that_does_not_print_is_never_reported_as_printed() {
    let device =
        FilePrinterDevice::<GenericTextOnly>::new().expect("install a Generic / Text Only printer");
    let queue = Queue::open(device.device());
    queue.pause();
    let mut printer = GdiPdfPrinter::new(device.device().clone());
    // Nothing new is ever reported in time, so the wait gives up at once.
    printer.idle_timeout = Duration::ZERO;
    let result = printer.print(&test_data("five_text_pages.pdf"), Default::default());
    let Err(GdiPdfPrinterError::JobStalled { job_id, .. }) = result else {
        panic!("expected a stalled job, got {result:?}");
    };
    assert_eq!(queue.jobs(), [job_id]);

    let mut watch = JobWatch::new(device.device(), job_id).unwrap();
    queue.delete_job(job_id);
    let end = watch.wait_until_finished(JOB_IDLE_TIMEOUT);
    assert!(matches!(end, Err(JobEnd::Dropped { .. })), "{end:?}");
    drop(watch);

    // A watch set up after the deletion starts from the job's current state, so it does not
    // wait for a notification that already came.
    let mut late = JobWatch::new(device.device(), job_id).unwrap();
    let end = late.wait_until_finished(JOB_IDLE_TIMEOUT);
    assert!(matches!(end, Err(JobEnd::Dropped { .. })), "{end:?}");
}
