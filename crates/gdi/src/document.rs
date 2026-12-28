// SPDX-License-Identifier: MIT OR Apache-2.0
//! A print job sent page by page: each page is started, drawn with pixels and metafiles where the
//! caller places them, and ended before the next one is made, so no job holds every page in
//! memory. A page may change the paper or orientation (`ResetDC`) before it starts.

use crate::{ColorPolicy, DevMode, JobOutcome, Page, PrintError, Result, RgbImage};

/// The most bytes of pixels and metafiles one page takes. A page of about 350 MB in a spooled job
/// can fail to print with no error
/// (<https://learn.microsoft.com/windows/win32/api/wingdi/nf-wingdi-endpage>), so a draw call
/// that would pass this is refused. The pixels of an image count as the bitmap the driver gets: 24
/// bits each, every row padded to four bytes.
pub const MAX_PAGE_BYTES: usize = 340_000_000;

/// The largest coordinate or side of a drawing, in points (about 350 m).
pub(crate) const MAX_POINTS: f64 = 1_000_000.0;

/// Record types, the `" EMF"` signature, and the header's smallest size ([MS-EMF] 2.3.4.2).
const EMR_HEADER: u32 = 1;
const EMR_EOF: u32 = 14;
/// `EMR_EOF`'s size without a palette ([MS-EMF] 2.3.4.1).
const EMR_EOF_MIN: u32 = 20;
const EMR_COMMENT: u32 = 70;
/// The identifier `"EMF+"` of a comment that holds EMF+ records ([MS-EMF] 2.3.3.2).
const EMF_PLUS_COMMENT: u32 = 0x2B46_4D45;
/// The `EmfPlusHeader` record type; its flags' lowest bit says that the file also holds the
/// picture as EMF records ([MS-EMFPLUS] 2.3.3.3).
const EMF_PLUS_HEADER: u32 = 0x4001;
const EMF_PLUS_DUAL: u32 = 0x0001_0000;
const EMF_SIGNATURE: u32 = 0x464D_4520;
const EMF_HEADER_MIN: usize = 88;

/// How a [`Document`] is opened.
pub struct DocumentJob<'a> {
    /// The printer's name, as [`crate::printers`] lists it.
    pub printer: &'a str,
    /// The settings to print with; `None` takes the printer's defaults.
    pub settings: Option<&'a DevMode>,
    /// The name in the print queue.
    pub title: &'a str,
    /// Print to this file instead of the device (drivers that write files, and tests).
    pub output_file: Option<&'a str>,
    /// Who converts the colors of the drawings to the printer's.
    pub color_policy: ColorPolicy,
    /// The caller sends every copy as pages: the driver is told to make one copy, and a driver
    /// that refuses that fails the job before anything is sent.
    pub manual_copies: bool,
}

/// An open print job. Dropping it before [`Document::finish`] tries to cancel the job; a drop
/// cannot report that the cancel failed, so use [`Document::cancel`] when that matters.
pub struct Document {
    #[cfg(windows)]
    inner: crate::windows::document::Doc,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl Document {
    /// Opens the printer and starts the job. The driver validates `job.settings` first and a
    /// refusal is an error, never a job on the defaults.
    pub fn start(job: &DocumentJob<'_>) -> Result<Self> {
        Self::start_checked(job, |_, _| Ok(()))
    }

    /// Opens the printer and passes the driver-completed settings used to create the device
    /// context and its page to `check`. If `check` fails, returns its error without starting a job.
    pub fn start_checked(
        job: &DocumentJob<'_>,
        check: impl FnOnce(&DevMode, &Page) -> Result<()>,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self {
                inner: crate::windows::document::Doc::start_checked(job, check)?,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (job, check);
            Err(PrintError::Unsupported)
        }
    }

    /// The spooler's number for this job, to find it in the print queue. A job that fails reports
    /// the same number in [`PrintError::Job`].
    pub fn job_id(&self) -> u32 {
        #[cfg(windows)]
        {
            self.inner.job_id()
        }
        #[cfg(not(windows))]
        match self._never {}
    }

    /// The sheet the next page prints on, as the current settings make it.
    pub fn page(&self) -> Page {
        #[cfg(windows)]
        {
            self.inner.page()
        }
        #[cfg(not(windows))]
        match self._never {}
    }

    /// Starts a page. `settings` (paper, orientation) replace the current ones from this page on;
    /// the driver completes them first, and can change a value it does not support. Returns the
    /// sheet the page prints on. [`crate::merged_settings`] shows beforehand how the driver
    /// completes them; the driver is asked again here.
    pub fn begin_page(&mut self, settings: Option<&DevMode>) -> Result<Page> {
        #[cfg(windows)]
        {
            self.inner.begin_page(settings)
        }
        #[cfg(not(windows))]
        {
            let _ = settings;
            match self._never {}
        }
    }

    /// Draws `image` into `rect` (points from the sheet's top-left: x, y, width, height). An image
    /// at the rect's device pixels is copied as it is; a scaled one is resampled with halftoning.
    /// An image wholly outside the printable area draws nothing.
    pub fn draw_image(&mut self, image: &RgbImage<'_>, rect: (f64, f64, f64, f64)) -> Result<()> {
        check_image(image)?;
        check_rect(rect)?;
        #[cfg(windows)]
        {
            self.inner.draw_image(image, rect)
        }
        #[cfg(not(windows))]
        match self._never {}
    }

    /// Copies `image` pixel for pixel with its top-left corner at `at`, in device pixels from the
    /// printable area's corner (as [`crate::device_rect`] maps points). Bands of one picture
    /// rendered at the device's resolution meet exactly.
    pub fn draw_pixels(&mut self, image: &RgbImage<'_>, at: (i32, i32)) -> Result<()> {
        check_image(image)?;
        #[cfg(windows)]
        {
            self.inner.draw_pixels(image, at)
        }
        #[cfg(not(windows))]
        {
            let _ = at;
            match self._never {}
        }
    }

    /// Plays an enhanced metafile into `rect` (points from the sheet's top-left), its header frame
    /// stretched onto the rect. Vector content reaches the driver as vector calls.
    pub fn play_metafile(&mut self, emf: &[u8], rect: (f64, f64, f64, f64)) -> Result<()> {
        check_emf(emf)?;
        check_rect(rect)?;
        #[cfg(windows)]
        {
            self.inner.play_metafile(emf, rect)
        }
        #[cfg(not(windows))]
        match self._never {}
    }

    /// Ends the page started last.
    pub fn end_page(&mut self) -> Result<()> {
        #[cfg(windows)]
        {
            self.inner.end_page()
        }
        #[cfg(not(windows))]
        match self._never {}
    }

    /// Cancels the job. [`PrintError::Job`] with [`JobOutcome::CancelFailed`] means that the system
    /// refused and the job may still print. [`PrintError::Invalid`] means that an earlier failure
    /// had already closed the job and nothing was done here: that failure's own error has the
    /// job's outcome.
    pub fn cancel(self) -> Result<()> {
        #[cfg(windows)]
        {
            self.inner.cancel()
        }
        #[cfg(not(windows))]
        match self._never {}
    }

    /// Ends the job (a page still open is ended first). A [`JobOutcome::Unknown`] failure means
    /// the job may have been sent: do not resend it before checking the queue.
    pub fn finish(self) -> Result<()> {
        #[cfg(windows)]
        {
            self.inner.finish()
        }
        #[cfg(not(windows))]
        match self._never {}
    }
}

/// The error for a failed job. `cancel` is the result of the cancellation tried after `cause`,
/// or `None` when none was possible (ending the job failed: its outcome is unknown).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn job_failure(id: u32, cause: &PrintError, cancel: Option<Result<()>>) -> PrintError {
    match cancel {
        Some(Ok(())) => PrintError::Job {
            id,
            outcome: JobOutcome::Cancelled,
            detail: cause.to_string(),
        },
        Some(Err(e)) => PrintError::Job {
            id,
            outcome: JobOutcome::CancelFailed,
            detail: format!("{cause}; cancelling it failed: {e}"),
        },
        None => PrintError::Job {
            id,
            outcome: JobOutcome::Unknown,
            detail: cause.to_string(),
        },
    }
}

pub(crate) fn check_image(image: &RgbImage<'_>) -> Result<()> {
    let len = (image.width as usize)
        .checked_mul(3)
        .and_then(|row| row.checked_mul(image.height as usize));
    if image.width == 0
        || image.height == 0
        || image.width > i32::MAX as u32
        || image.height > i32::MAX as u32
        || len != Some(image.data.len())
    {
        return Err(PrintError::Invalid("nothing to print".into()));
    }
    if image.data.len() > MAX_PAGE_BYTES {
        return Err(PrintError::Invalid(
            "print image exceeds supported limits".into(),
        ));
    }
    Ok(())
}

pub(crate) fn check_rect(rect: (f64, f64, f64, f64)) -> Result<()> {
    let (x, y, w, h) = rect;
    if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
        return Err(PrintError::Invalid("the print size is empty".into()));
    }
    // Device pixels are clamped far outside any page: a rect that reaches there would be drawn at
    // another size.
    if [x, y, w, h].iter().any(|v| v.abs() > MAX_POINTS) {
        return Err(PrintError::Invalid("the print size is out of range".into()));
    }
    Ok(())
}

/// Checks that the destination fits within the device coordinate range and has at least one
/// device pixel on each side.
#[cfg(any(windows, test))]
pub(crate) fn check_device_rect(dest: (i32, i32, i32, i32)) -> Result<(i32, i32, i32, i32)> {
    let (x, y, w, h) = dest;
    let limit = crate::DEVICE_RECT_LIMIT;
    if [x, y, w, h].into_iter().any(|v| v <= -limit || v >= limit) {
        return Err(PrintError::Invalid("the print size is out of range".into()));
    }
    if w <= 0 || h <= 0 {
        return Err(PrintError::Invalid(
            "the print size is smaller than one printer dot".into(),
        ));
    }
    Ok(dest)
}

/// Whether a drawing at `dest` (device pixels from the printable area's corner) touches the
/// printable area. GDI copies no rows of a picture that lies wholly outside it, which looks like a
/// failure.
#[cfg(any(windows, test))]
pub(crate) fn touches_page(page: &Page, dest: (i32, i32, i32, i32)) -> bool {
    let (_, _, width, height) = crate::device_rect(page, page.printable);
    let (x, y, w, h) = dest;
    x < width && y < height && x.saturating_add(w) > 0 && y.saturating_add(h) > 0
}

/// The bytes of a page that holds `used` once `more` are drawn on it, refused past
/// [`MAX_PAGE_BYTES`].
#[cfg(any(windows, test))]
pub(crate) fn page_bytes(used: usize, more: usize) -> Result<usize> {
    used.checked_add(more)
        .filter(|&total| total <= MAX_PAGE_BYTES)
        .ok_or_else(|| {
            PrintError::Invalid(
                "the page holds more than a print job can take; draw it at a lower resolution"
                    .into(),
            )
        })
}

/// An EMF the system will play whole: a header record with the right signature and the length
/// given, then records that fill the file and end with `EMR_EOF`. A file whose picture is only in
/// EMF+ records is refused, because GDI would play it as a blank page.
pub(crate) fn check_emf(emf: &[u8]) -> Result<()> {
    let invalid = || PrintError::Invalid("the page picture is not a valid metafile".into());
    let word = |at: usize| {
        emf.get(at..at.checked_add(4)?)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(u32::from_le_bytes)
    };
    let header = emf.len() <= MAX_PAGE_BYTES
        && word(0) == Some(EMR_HEADER)
        && word(4).is_some_and(|size| size as usize >= EMF_HEADER_MIN)
        && word(40) == Some(EMF_SIGNATURE)
        && word(48).map(|n| n as usize) == Some(emf.len());
    if !header {
        return Err(invalid());
    }
    let mut at = 0usize;
    let mut plus_seen = false;
    loop {
        let (Some(kind), Some(size)) = (word(at), word(at + 4)) else {
            return Err(invalid());
        };
        let next = at.checked_add(size as usize).filter(|&n| n <= emf.len());
        let Some(next) = next.filter(|_| size >= 8 && size.is_multiple_of(4)) else {
            return Err(invalid());
        };
        match kind {
            EMR_EOF if next == emf.len() && size >= EMR_EOF_MIN => return Ok(()),
            EMR_EOF => return Err(invalid()),
            // Type, size and data size, then the identifier and the first EMF+ record's type and
            // flags.
            EMR_COMMENT if !plus_seen && size >= 20 && word(at + 12) == Some(EMF_PLUS_COMMENT) => {
                plus_seen = true;
                if word(at + 16).is_some_and(|first| {
                    first & 0xFFFF == EMF_PLUS_HEADER && first & EMF_PLUS_DUAL == 0
                }) {
                    return Err(PrintError::Invalid(
                        "the page picture holds only EMF+ records, which a printer job cannot play"
                            .into(),
                    ));
                }
            }
            _ => {}
        }
        at = next;
    }
}

/// A page's new settings as the driver merged them. With manual copies the request asks for one
/// uncollated copy, and settings the driver returns that would multiply pages are refused, as
/// when the job's DC is made: the caller already sends every copy.
#[cfg(any(windows, test))]
pub(crate) fn page_settings(
    printer: &str,
    requested: &DevMode,
    manual_copies: bool,
    driver: impl FnOnce(&DevMode) -> Result<Option<DevMode>>,
) -> Result<DevMode> {
    let request = if manual_copies {
        requested.for_manual_copies()?
    } else {
        requested.clone()
    };
    let merged = driver(&request)?.ok_or_else(|| {
        PrintError::Invalid(format!("printer “{printer}” refused this page's settings"))
    })?;
    if manual_copies && !merged.has_manual_copies() {
        return Err(PrintError::Invalid(format!(
            "printer “{printer}” changed this page's single-copy settings"
        )));
    }
    Ok(merged)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_cancelled_job_says_so() {
        let cause = PrintError::System("finishing a page failed: x".into());
        let e = job_failure(7, &cause, Some(Ok(())));
        assert!(matches!(
            e,
            PrintError::Job {
                id: 7,
                outcome: JobOutcome::Cancelled,
                ..
            }
        ));
        assert!(e.to_string().contains("was cancelled"));
    }

    #[test]
    fn a_failed_cancel_is_not_reported_as_cancelled() {
        let cause = PrintError::System("finishing a page failed: x".into());
        let cancel = Err(PrintError::System(
            "cancelling the print job failed: y".into(),
        ));
        let e = job_failure(7, &cause, Some(cancel));
        assert!(matches!(
            e,
            PrintError::Job {
                id: 7,
                outcome: JobOutcome::CancelFailed,
                ..
            }
        ));
        let text = e.to_string();
        assert!(text.contains("finishing a page failed: x"), "{text}");
        assert!(
            text.contains("cancelling the print job failed: y"),
            "{text}"
        );
        assert!(
            text.contains("may still print") && !text.contains("was cancelled"),
            "{text}"
        );
    }

    #[test]
    fn an_unfinished_end_is_unknown() {
        let cause = PrintError::System("finishing the print job failed: z".into());
        let e = job_failure(9, &cause, None);
        assert!(matches!(
            e,
            PrintError::Job {
                id: 9,
                outcome: JobOutcome::Unknown,
                ..
            }
        ));
        let text = e.to_string();
        assert!(
            text.contains("may or may not have been sent") && text.contains('9'),
            "{text}"
        );
    }

    /// A one-rectangle EMF: header, `EMR_RECTANGLE` (0,0)-(100,50), `EMR_EOF`.
    pub(crate) fn emf_with_a_rectangle() -> Vec<u8> {
        let mut out = Vec::new();
        let put = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
        let total = 88 + 24 + 20;
        put(&mut out, EMR_HEADER);
        put(&mut out, 88);
        for v in [0i32, 0, 100, 50] {
            put(&mut out, v as u32); // rclBounds, device units
        }
        for v in [0i32, 0, 2540, 1270] {
            put(&mut out, v as u32); // rclFrame, 0.01 mm
        }
        put(&mut out, EMF_SIGNATURE);
        put(&mut out, 0x0001_0000); // version
        put(&mut out, total); // nBytes
        put(&mut out, 3); // nRecords
        out.extend_from_slice(&1u16.to_le_bytes()); // nHandles
        out.extend_from_slice(&0u16.to_le_bytes());
        for v in [0u32, 0, 0, 1000, 1000, 254, 254] {
            put(&mut out, v); // description, palette, reference device (pixels, mm)
        }
        assert_eq!(out.len(), 88);
        put(&mut out, 43); // EMR_RECTANGLE
        put(&mut out, 24);
        for v in [0i32, 0, 100, 50] {
            put(&mut out, v as u32);
        }
        put(&mut out, 14); // EMR_EOF
        put(&mut out, 20);
        for v in [0u32, 16, 20] {
            put(&mut out, v);
        }
        out
    }

    #[test]
    fn only_a_whole_metafile_with_its_header_is_played() {
        let good = emf_with_a_rectangle();
        assert_eq!(check_emf(&good), Ok(()));
        let mut truncated = good.clone();
        truncated.pop();
        let mut not_emf = good.clone();
        not_emf[40] = b'X';
        let mut no_header = good.clone();
        no_header[0] = 2;
        let mut header_too_long = good.clone();
        header_too_long[4..8].copy_from_slice(&10_000u32.to_le_bytes());
        for bad in [
            vec![],
            good[..87].to_vec(),
            truncated,
            not_emf,
            no_header,
            header_too_long,
        ] {
            assert!(matches!(check_emf(&bad), Err(PrintError::Invalid(_))));
        }
    }

    #[test]
    fn a_metafile_whose_records_do_not_fill_it_is_refused() {
        let good = emf_with_a_rectangle();
        // The header alone, the rectangle's record made longer than the file, shorter than a
        // record can be, and not a multiple of four, and a record after the end.
        let mut header_only = good[..88].to_vec();
        header_only[48..52].copy_from_slice(&88u32.to_le_bytes());
        let with_size = |size: u32| {
            let mut emf = good.clone();
            emf[92..96].copy_from_slice(&size.to_le_bytes());
            emf
        };
        let mut early_end = good.clone();
        early_end[88..92].copy_from_slice(&EMR_EOF.to_le_bytes());
        // An end record without its own fields.
        let mut short_end = good[..120].to_vec();
        short_end[116..120].copy_from_slice(&8u32.to_le_bytes());
        short_end[48..52].copy_from_slice(&120u32.to_le_bytes());
        for bad in [
            header_only,
            short_end,
            with_size(1000),
            with_size(u32::MAX),
            with_size(0),
            with_size(22),
            early_end,
        ] {
            assert!(matches!(check_emf(&bad), Err(PrintError::Invalid(_))));
        }
    }

    #[test]
    fn a_metafile_with_only_emf_plus_records_is_refused() {
        let with_plus = |flags: u32| {
            let good = emf_with_a_rectangle();
            let mut emf = good[..88].to_vec();
            for v in [
                EMR_COMMENT,
                20,
                8,
                EMF_PLUS_COMMENT,
                EMF_PLUS_HEADER | flags,
            ] {
                emf.extend_from_slice(&v.to_le_bytes());
            }
            emf.extend_from_slice(&good[88..]);
            let len = emf.len() as u32;
            emf[48..52].copy_from_slice(&len.to_le_bytes());
            emf
        };
        assert!(check_emf(&with_plus(0)).is_err());
        assert_eq!(check_emf(&with_plus(EMF_PLUS_DUAL)), Ok(()));
    }

    #[test]
    fn a_rect_past_what_device_pixels_hold_is_refused() {
        assert_eq!(check_rect((-MAX_POINTS, 0.0, MAX_POINTS, 1.0)), Ok(()));
        for v in [MAX_POINTS + 1.0, f64::MAX] {
            for bad in [
                (v, 0.0, 1.0, 1.0),
                (0.0, -v, 1.0, 1.0),
                (0.0, 0.0, v, 1.0),
                (0.0, 0.0, 1.0, v),
            ] {
                assert!(check_rect(bad).is_err(), "{bad:?}");
            }
        }
    }

    #[test]
    fn a_page_takes_a_bounded_number_of_bytes_over_all_its_drawings() {
        let bands = page_bytes(MAX_PAGE_BYTES - 10, 10).unwrap();
        assert_eq!(bands, MAX_PAGE_BYTES);
        assert!(page_bytes(bands, 1).is_err());
        assert!(page_bytes(1, usize::MAX).is_err());
    }

    #[test]
    fn a_drawing_outside_the_printable_area_is_told_from_one_that_touches_it() {
        // The printable area is 72 by 144 device pixels, inside margins.
        let page = crate::Page {
            paper: (100.0, 180.0),
            printable: (14.0, 18.0, 72.0, 144.0),
            dpi: (72, 72),
        };
        for inside in [(0, 0, 1, 1), (-9, -9, 10, 10), (71, 143, 5, 5)] {
            assert!(touches_page(&page, inside), "{inside:?}");
        }
        for outside in [(-9, 0, 9, 5), (0, -9, 5, 9), (72, 0, 5, 5), (0, 144, 5, 5)] {
            assert!(!touches_page(&page, outside), "{outside:?}");
        }
    }

    #[test]
    fn images_and_rects_are_checked_before_any_system_call() {
        let data = [0u8; 12];
        let ok = RgbImage {
            width: 2,
            height: 2,
            data: &data,
        };
        assert_eq!(check_image(&ok), Ok(()));
        for (width, height, len) in [(2, 2, 11), (0, 2, 0), (2, 0, 0), (u32::MAX, 1, 12)] {
            let data = vec![0u8; len];
            let bad = RgbImage {
                width,
                height,
                data: &data,
            };
            assert!(check_image(&bad).is_err(), "{width}x{height}");
        }
        assert_eq!(check_rect((0.0, 0.0, 1.0, 1.0)), Ok(()));
        for bad in [
            (f64::NAN, 0.0, 1.0, 1.0),
            (0.0, 0.0, 0.0, 1.0),
            (0.0, 0.0, 1.0, -1.0),
            (0.0, 0.0, f64::INFINITY, 1.0),
        ] {
            assert!(check_rect(bad).is_err());
        }
    }

    #[test]
    fn a_rect_under_one_printer_dot_is_refused() {
        let page = crate::Page {
            paper: (612.0, 792.0),
            printable: (0.0, 0.0, 612.0, 792.0),
            dpi: (72, 72),
        };
        let tiny = crate::device_rect(&page, (10.0, 10.0, 0.25, 40.0));
        assert!(check_device_rect(tiny).is_err(), "{tiny:?}");
        let dot = crate::device_rect(&page, (10.0, 10.0, 1.0, 1.0));
        assert_eq!(check_device_rect(dot), Ok(dot));
    }

    #[test]
    fn a_rect_at_the_device_coordinate_limit_is_refused() {
        let page = Page {
            paper: (612.0, 792.0),
            printable: (0.0, 0.0, 612.0, 792.0),
            dpi: (9600, 9600),
        };
        let rect = (0.0, 0.0, 1_000_000.0, 1.0);
        assert_eq!(check_rect(rect), Ok(()));
        let dest = crate::device_rect(&page, rect);
        assert_eq!(dest.2, crate::DEVICE_RECT_LIMIT);
        assert!(matches!(
            check_device_rect(dest),
            Err(PrintError::Invalid(_))
        ));
    }

    /// Settings with `dmFields`, `dmCopies` and `dmCollate` set, 220 bytes with no private part.
    pub(crate) fn settings(fields: u32, copies: i16, collate: i16) -> DevMode {
        let mut b = vec![0u8; 220];
        b[68..70].copy_from_slice(&220u16.to_le_bytes());
        b[72..76].copy_from_slice(&fields.to_le_bytes());
        b[86..88].copy_from_slice(&copies.to_le_bytes());
        b[100..102].copy_from_slice(&collate.to_le_bytes());
        DevMode::from_bytes(b).unwrap()
    }

    #[test]
    fn a_page_reset_the_driver_turns_back_to_driver_copies_is_refused() {
        let asked = settings(0x8100, 3, 1);
        // The driver is asked for one uncollated copy, and answering with copies stops the page.
        let mut seen = None;
        let back = page_settings("p", &asked, true, |s| {
            seen = Some(s.clone());
            Ok(Some(settings(0x8100, 3, 0)))
        });
        assert!(matches!(back, Err(PrintError::Invalid(_))), "{back:?}");
        assert!(seen.is_some_and(|s| s.has_manual_copies()));
        let collated = page_settings("p", &asked, true, |_| Ok(Some(settings(0x8100, 1, 1))));
        assert!(matches!(collated, Err(PrintError::Invalid(_))));
        // A driver that keeps one copy, or drops copy fields it can't honour, prints the page.
        let kept = settings(0x8100, 1, 0);
        assert_eq!(
            page_settings("p", &asked, true, |_| Ok(Some(kept.clone()))),
            Ok(kept)
        );
        let dropped = settings(0, 9, 1);
        assert_eq!(
            page_settings("p", &asked, true, |_| Ok(Some(dropped.clone()))),
            Ok(dropped)
        );
        // Refused settings stop the page; without manual copies the driver's answer stands.
        assert!(page_settings("p", &asked, true, |_| Ok(None)).is_err());
        let driver_copies = settings(0x8100, 3, 1);
        assert_eq!(
            page_settings("p", &asked, false, |_| Ok(Some(driver_copies.clone()))),
            Ok(driver_copies)
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn documents_need_windows() {
        let job = DocumentJob {
            printer: "x",
            settings: None,
            title: "t",
            output_file: None,
            color_policy: ColorPolicy::Unmanaged,
            manual_copies: true,
        };
        assert!(matches!(
            Document::start(&job),
            Err(PrintError::Unsupported)
        ));
        assert!(matches!(
            Document::start_checked(&job, |_, _| panic!("check called without Windows")),
            Err(PrintError::Unsupported)
        ));
        assert_eq!(crate::papers("x"), Err(PrintError::Unsupported));
        assert_eq!(
            crate::merged_settings("x", &settings(0, 1, 0)),
            Err(PrintError::Unsupported)
        );
    }
}
