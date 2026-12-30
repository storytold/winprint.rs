// SPDX-License-Identifier: MIT OR Apache-2.0
//! The GDI side of [`crate::Document`]: one printer DC, one started document, pages begun and
//! ended in turn.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    COLORONCOLOR, DEVMODEW, DIB_RGB_COLORS, DeleteEnhMetaFile, HALFTONE, HDC, PlayEnhMetaFile,
    ResetDCW, SRCCOPY, SetBrushOrgEx, SetEnhMetaFileBits, SetStretchBltMode, StretchDIBits,
};
use windows_sys::Win32::Storage::Xps::{AbortDoc, DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
use windows_sys::Win32::UI::ColorSystem::{ICM_MODE, SetICMMode};

use super::{Dc, aligned_copy, dib, dib_size, icm_mode, last_error, properties, wide};
use crate::document::{check_device_rect, job_failure, page_bytes, page_settings, touches_page};
use crate::{ColorPolicy, DevMode, DocumentJob, JobOutcome, Page, PrintError, Result, RgbImage};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Between,
    InPage,
    Closed,
}

/// The calls whose failure decides a job's outcome, behind function pointers so tests can fail them.
#[derive(Clone, Copy)]
struct Calls {
    abort_doc: fn(HDC) -> i32,
    end_doc: fn(HDC) -> i32,
    end_page: fn(HDC) -> i32,
}

impl Calls {
    // Callers pass `Doc`'s own DC, which stays valid while the `Doc` lives.
    const SYSTEM: Calls = Calls {
        // SAFETY: aborts the document started on that DC.
        abort_doc: |dc| unsafe { AbortDoc(dc) },
        // SAFETY: ends the document started on that DC.
        end_doc: |dc| unsafe { EndDoc(dc) },
        // SAFETY: ends the page started on that DC.
        end_page: |dc| unsafe { EndPage(dc) },
    };
}

pub struct Doc {
    calls: Calls,
    dc: Dc,
    job_id: u32,
    page: Page,
    /// The bytes drawn on the page that is open.
    page_bytes: usize,
    state: State,
    color_policy: ColorPolicy,
    /// From the policy and the settings in force; set again when a page brings its own.
    color_mode: ICM_MODE,
    manual_copies: bool,
    printer: String,
}

fn closed() -> PrintError {
    PrintError::Invalid("the print job has already ended".into())
}

impl Doc {
    pub fn start_checked(
        job: &DocumentJob<'_>,
        check: impl FnOnce(&DevMode, &Page) -> Result<()>,
    ) -> Result<Self> {
        let title = wide(job.title)?;
        let output = job.output_file.map(wide).transpose()?;
        let (dc, settings) =
            Dc::create_with_settings(job.printer, job.settings, job.manual_copies)?;
        let page = dc.page()?;
        let info = DOCINFOW {
            cbSize: std::mem::size_of::<DOCINFOW>() as i32,
            lpszDocName: title.as_ptr(),
            lpszOutput: output.as_ref().map_or(null(), |o| o.as_ptr()),
            lpszDatatype: null(),
            fwType: 0,
        };
        let color_mode = icm_mode(job.color_policy, &settings);
        check(&settings, &page)?;
        // SAFETY: `info` and the strings it points to are alive for the call; StartDoc copies them.
        let job_id = unsafe { StartDocW(dc.0, &info) };
        let Some(job_id) = u32::try_from(job_id).ok().filter(|&id| id > 0) else {
            return Err(last_error("starting the print job"));
        };
        Ok(Doc {
            calls: Calls::SYSTEM,
            dc,
            job_id,
            page,
            page_bytes: 0,
            state: State::Between,
            color_policy: job.color_policy,
            color_mode,
            manual_copies: job.manual_copies,
            printer: job.printer.to_owned(),
        })
    }

    pub fn page(&self) -> Page {
        self.page
    }

    pub fn job_id(&self) -> u32 {
        self.job_id
    }

    /// Tries to cancel the job; `Err` when the system refused.
    fn try_abort(&mut self) -> Result<()> {
        if self.state == State::Closed {
            return Ok(());
        }
        self.state = State::Closed;
        if (self.calls.abort_doc)(self.dc.0) <= 0 {
            return Err(last_error("cancelling the print job"));
        }
        Ok(())
    }

    /// Cancels the job and hands back `error` with what is known of the job. An error from a
    /// call after the job was already closed passes through unchanged.
    fn abort(&mut self, error: PrintError) -> PrintError {
        if self.state == State::Closed {
            return error;
        }
        let cancel = self.try_abort();
        job_failure(self.job_id, &error, Some(cancel))
    }

    /// After an earlier failure already closed the job this is `closed()`: that error carried the outcome.
    pub fn cancel(mut self) -> Result<()> {
        if self.state == State::Closed {
            return Err(closed());
        }
        self.try_abort().map_err(|e| PrintError::Job {
            id: self.job_id,
            outcome: JobOutcome::CancelFailed,
            detail: e.to_string(),
        })
    }

    fn in_page(&self) -> Result<()> {
        match self.state {
            State::InPage => Ok(()),
            State::Between => Err(PrintError::Invalid("no page has been started".into())),
            State::Closed => Err(closed()),
        }
    }

    pub fn begin_page(&mut self, settings: Option<&DevMode>) -> Result<Page> {
        match self.state {
            State::Between => {}
            State::InPage => return Err(PrintError::Invalid("a page is already started".into())),
            State::Closed => return Err(closed()),
        }
        if let Some(settings) = settings {
            let merged = page_settings(&self.printer, settings, self.manual_copies, |s| {
                properties(&self.printer, Some(s), None, false)
            })?;
            self.reset(&merged).map_err(|e| self.abort(e))?;
        }
        // SAFETY: inside a started document on a valid DC, between pages.
        if unsafe { StartPage(self.dc.0) } <= 0 {
            let e = last_error("starting a page");
            return Err(self.abort(e));
        }
        self.state = State::InPage;
        self.page_bytes = 0;
        // StartPage may reset the DC's state: the color policy is set for every page.
        // SAFETY: a valid printer DC and a documented SetICMMode value.
        if unsafe { SetICMMode(self.dc.0, self.color_mode) } == 0 {
            let e = last_error("setting GDI color policy");
            return Err(self.abort(e));
        }
        Ok(self.page)
    }

    /// Applies driver-validated settings: reads the updated page geometry and follows their ICM
    /// method.
    fn reset(&mut self, settings: &DevMode) -> Result<()> {
        let buf = aligned_copy(settings);
        // SAFETY: a valid printer DC between pages; `buf` is aligned settings from this printer's
        // driver, alive for the call.
        let hdc = unsafe { ResetDCW(self.dc.0, buf.as_ptr().cast::<DEVMODEW>()) };
        if hdc.is_null() {
            return Err(last_error("changing the page setup"));
        }
        self.page = self.dc.page()?;
        self.color_mode = icm_mode(self.color_policy, settings);
        Ok(())
    }

    fn stretch(&mut self, image: &RgbImage<'_>, dest: (i32, i32, i32, i32)) -> Result<()> {
        if !touches_page(&self.page, dest) {
            return Ok(());
        }
        let (x, y, w, h) = dest;
        // A caller's image the job can't hold fails this call only; the job goes on.
        let used = page_bytes(self.page_bytes, dib_size(image)?.1)?;
        let (bmi, bits) = dib(image)?;
        self.page_bytes = used;
        let mode = if crate::is_device_size(image, (w, h)) {
            COLORONCOLOR
        } else {
            HALFTONE
        };
        // SAFETY: a valid page DC and a documented stretch mode; halftoning needs the brush origin.
        let ready = unsafe {
            SetStretchBltMode(self.dc.0, mode) != 0
                && SetBrushOrgEx(self.dc.0, 0, 0, null_mut()) != 0
        };
        if !ready {
            let e = last_error("setting how the image is scaled");
            return Err(self.abort(e));
        }
        // SAFETY: `bits` is a bottom-up DIB exactly as `bmi` describes; the source rectangle is
        // the whole image.
        let lines = unsafe {
            StretchDIBits(
                self.dc.0,
                x,
                y,
                w,
                h,
                0,
                0,
                image.width as i32,
                image.height as i32,
                bits.as_ptr().cast(),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        if lines <= 0 {
            let e = last_error("sending the image to the printer");
            return Err(self.abort(e));
        }
        Ok(())
    }

    pub fn draw_image(&mut self, image: &RgbImage<'_>, rect: (f64, f64, f64, f64)) -> Result<()> {
        self.in_page()?;
        let dest = check_device_rect(crate::device_rect(&self.page, rect))?;
        self.stretch(image, dest)
    }

    pub fn draw_pixels(&mut self, image: &RgbImage<'_>, at: (i32, i32)) -> Result<()> {
        self.in_page()?;
        let dest = (at.0, at.1, image.width as i32, image.height as i32);
        self.stretch(image, check_device_rect(dest)?)
    }

    pub fn play_metafile(&mut self, emf: &[u8], rect: (f64, f64, f64, f64)) -> Result<()> {
        self.in_page()?;
        let (x, y, w, h) = check_device_rect(crate::device_rect(&self.page, rect))?;
        let dest = RECT {
            left: x,
            top: y,
            right: x.saturating_add(w),
            bottom: y.saturating_add(h),
        };
        let Ok(len) = u32::try_from(emf.len()) else {
            return Err(PrintError::Invalid("the page picture is too large".into()));
        };
        let used = page_bytes(self.page_bytes, emf.len())?;
        // SAFETY: `emf` is `len` readable bytes holding a checked metafile; the system copies them.
        let handle = unsafe { SetEnhMetaFileBits(len, emf.as_ptr()) };
        if handle.is_null() {
            return Err(PrintError::Invalid(
                "Windows could not read the page picture".into(),
            ));
        }
        self.page_bytes = used;
        // SAFETY: a valid page DC, the live metafile just made, and a rect alive for the call.
        let played = unsafe { PlayEnhMetaFile(self.dc.0, handle, &dest) } != 0;
        let error = (!played).then(|| last_error("drawing the page picture"));
        // SAFETY: the metafile is deleted once, after its only use.
        unsafe { DeleteEnhMetaFile(handle) };
        match error {
            Some(e) => Err(self.abort(e)),
            None => Ok(()),
        }
    }

    pub fn end_page(&mut self) -> Result<()> {
        self.in_page()?;
        if (self.calls.end_page)(self.dc.0) <= 0 {
            let e = last_error("finishing a page");
            return Err(self.abort(e));
        }
        self.state = State::Between;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        if self.state == State::InPage {
            self.end_page()?;
        }
        if self.state == State::Closed {
            return Err(closed());
        }
        // The job is over whatever the answer: a failed EndDoc is not cancelled (it may already be
        // spooled), its outcome is unknown.
        self.state = State::Closed;
        if (self.calls.end_doc)(self.dc.0) <= 0 {
            let e = last_error("finishing the print job");
            return Err(job_failure(self.job_id, &e, None));
        }
        Ok(())
    }
}

impl Drop for Doc {
    fn drop(&mut self) {
        if self.state != State::Closed {
            (self.calls.abort_doc)(self.dc.0);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::cell::Cell;
    use std::ptr::{null, null_mut};

    use super::{Calls, Doc, State};
    use crate::windows::Dc;
    use crate::{
        ColorPolicy, DevMode, Document, DocumentJob, JobOutcome, Page, PrintError, RgbImage,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateCompatibleDC, DeleteObject, GetPixel, HDC, PatBlt, SelectObject,
        WHITENESS,
    };
    use windows_sys::Win32::UI::ColorSystem::{
        ICM_DONE_OUTSIDEDC, ICM_OFF, ICM_ON, ICM_QUERY, SetICMMode,
    };

    thread_local! {
        static ABORTS: Cell<u32> = const { Cell::new(0) };
        static ENDS: Cell<u32> = const { Cell::new(0) };
    }

    fn abort_fails(_: HDC) -> i32 {
        ABORTS.with(|c| c.set(c.get() + 1));
        0
    }
    fn abort_works(_: HDC) -> i32 {
        ABORTS.with(|c| c.set(c.get() + 1));
        1
    }
    fn end_fails(_: HDC) -> i32 {
        ENDS.with(|c| c.set(c.get() + 1));
        0
    }
    fn end_works(_: HDC) -> i32 {
        ENDS.with(|c| c.set(c.get() + 1));
        1
    }

    /// A job on a null DC whose closing calls are the given fakes: no printer involved.
    fn fake(state: State, calls: Calls) -> Doc {
        ABORTS.with(|c| c.set(0));
        ENDS.with(|c| c.set(0));
        Doc {
            calls,
            dc: Dc(std::ptr::null_mut()),
            job_id: 77,
            page: Page {
                paper: (612.0, 792.0),
                printable: (0.0, 0.0, 612.0, 792.0),
                dpi: (300, 300),
            },
            page_bytes: 0,
            state,
            color_policy: ColorPolicy::Unmanaged,
            color_mode: 0,
            manual_copies: false,
            printer: String::new(),
        }
    }

    fn calls(
        abort_doc: fn(HDC) -> i32,
        end_doc: fn(HDC) -> i32,
        end_page: fn(HDC) -> i32,
    ) -> Calls {
        Calls {
            abort_doc,
            end_doc,
            end_page,
        }
    }

    fn job_outcome(e: PrintError) -> (u32, JobOutcome) {
        job_detail(e).0
    }

    fn job_detail(e: PrintError) -> ((u32, JobOutcome), String) {
        match e {
            PrintError::Job {
                id,
                outcome,
                detail,
            } => ((id, outcome), detail),
            other => panic!("not a job error: {other:?}"),
        }
    }

    #[test]
    fn a_refused_cancel_is_cancel_failed_with_the_job_id() {
        let doc = fake(State::Between, calls(abort_fails, end_works, end_works));
        let (id, outcome) = job_outcome(doc.cancel().unwrap_err());
        assert_eq!((id, outcome), (77, JobOutcome::CancelFailed));
        assert_eq!(ABORTS.with(Cell::get), 1, "no second AbortDoc from Drop");
    }

    #[test]
    fn a_refused_cancel_after_a_failed_page_is_cancel_failed() {
        let mut doc = fake(State::InPage, calls(abort_fails, end_works, end_fails));
        let (kind, detail) = job_detail(doc.end_page().unwrap_err());
        assert_eq!(kind, (77, JobOutcome::CancelFailed));
        assert!(
            detail.contains("finishing a page"),
            "original error kept: {detail}"
        );
        assert!(detail.contains("cancelling it failed"), "{detail}");
        drop(doc);
        assert_eq!(ABORTS.with(Cell::get), 1, "Drop does not abort again");
    }

    #[test]
    fn a_failed_page_with_a_working_cancel_is_cancelled() {
        let mut doc = fake(State::InPage, calls(abort_works, end_works, end_fails));
        let (kind, detail) = job_detail(doc.end_page().unwrap_err());
        assert_eq!(kind, (77, JobOutcome::Cancelled));
        assert!(
            detail.contains("finishing a page"),
            "original error kept: {detail}"
        );
        assert_eq!(ABORTS.with(Cell::get), 1);
    }

    #[test]
    fn finish_returns_the_open_pages_failure() {
        let doc = fake(
            State::InPage,
            calls(
                abort_works,
                |_| panic!("EndDoc called after EndPage failed"),
                end_fails,
            ),
        );
        let (kind, detail) = job_detail(doc.finish().unwrap_err());
        assert_eq!(kind, (77, JobOutcome::Cancelled));
        assert!(detail.contains("finishing a page"), "{detail}");
        assert_eq!(ABORTS.with(Cell::get), 1);
        assert_eq!(ENDS.with(Cell::get), 1);
    }

    #[test]
    fn rejected_page_settings_leave_the_job_between_pages() {
        let mut doc = fake(State::Between, calls(abort_works, end_works, end_works));
        doc.printer = "winprint has no queue of this name".into();
        let settings = crate::document::tests::settings(0, 1, 0);
        assert!(doc.begin_page(Some(&settings)).is_err());
        assert!(doc.state == State::Between);
        assert_eq!(ABORTS.with(Cell::get), 0);
    }

    #[test]
    fn calls_in_the_wrong_page_state_leave_the_job_open() {
        let mut doc = fake(State::Between, calls(abort_works, end_works, end_works));
        let dot = RgbImage {
            width: 1,
            height: 1,
            data: &[0; 3],
        };
        let rect = (0.0, 0.0, 1.0, 1.0);
        let emf = crate::document::tests::emf_with_a_rectangle();
        for result in [
            doc.draw_image(&dot, rect),
            doc.draw_pixels(&dot, (0, 0)),
            doc.play_metafile(&emf, rect),
            doc.end_page(),
        ] {
            assert!(matches!(result, Err(PrintError::Invalid(_))));
        }
        assert!(doc.state == State::Between);
        assert_eq!((ABORTS.with(Cell::get), ENDS.with(Cell::get)), (0, 0));

        let mut doc = fake(State::InPage, calls(abort_works, end_works, end_works));
        assert!(matches!(doc.begin_page(None), Err(PrintError::Invalid(_))));
        assert!(doc.state == State::InPage);
        assert_eq!((ABORTS.with(Cell::get), ENDS.with(Cell::get)), (0, 0));
    }

    #[test]
    fn a_failed_end_doc_is_unknown_and_never_aborted() {
        let doc = fake(State::Between, calls(abort_works, end_fails, end_works));
        let (id, outcome) = job_outcome(doc.finish().unwrap_err());
        assert_eq!((id, outcome), (77, JobOutcome::Unknown));
        assert_eq!(ENDS.with(Cell::get), 1);
        assert_eq!(ABORTS.with(Cell::get), 0, "neither finish nor Drop aborts");
    }

    #[test]
    fn dropping_a_live_job_aborts_it_once() {
        let doc = fake(State::Between, calls(abort_works, end_works, end_works));
        drop(doc);
        assert_eq!(ABORTS.with(Cell::get), 1);
        assert_eq!(ENDS.with(Cell::get), 0);
    }

    /// A page on a white bitmap of 100 by 60 pixels, one per point, in place of a printer's.
    #[test]
    fn a_metafile_and_an_image_are_drawn_where_the_page_places_them() {
        let mut doc = fake(State::InPage, calls(abort_works, end_works, end_works));
        // SAFETY: a memory DC, a bitmap selected into it, and a fill of that bitmap.
        let bitmap = unsafe {
            let dc = CreateCompatibleDC(null_mut());
            let bitmap = CreateBitmap(100, 60, 1, 32, null());
            assert!(!dc.is_null() && !bitmap.is_null());
            SelectObject(dc, bitmap);
            PatBlt(dc, 0, 0, 100, 60, WHITENESS);
            doc.dc = Dc(dc);
            bitmap
        };
        doc.page = Page {
            paper: (100.0, 60.0),
            printable: (0.0, 0.0, 100.0, 60.0),
            dpi: (72, 72),
        };
        let emf = crate::document::tests::emf_with_a_rectangle();
        doc.play_metafile(&emf, (20.0, 5.0, 60.0, 40.0)).unwrap();
        let data = [0u8; 12];
        let dots = RgbImage {
            width: 2,
            height: 2,
            data: &data,
        };
        doc.draw_pixels(&dots, (4, 50)).unwrap();
        // Outside the page nothing is drawn, and the job goes on.
        doc.draw_pixels(&dots, (100, 50)).unwrap();
        let far = doc.draw_pixels(&dots, (i32::MAX, 0));
        assert!(matches!(far, Err(PrintError::Invalid(_))));
        // A scaled image, and one too small to draw.
        doc.draw_image(&dots, (86.0, 48.0, 8.0, 8.0)).unwrap();
        let tiny = doc.draw_image(&dots, (86.0, 48.0, 0.1, 8.0));
        assert!(matches!(tiny, Err(PrintError::Invalid(_))));
        assert!(doc.state == State::InPage);
        // SAFETY: reads a pixel of the bitmap in the live memory DC.
        let black = |x, y| unsafe { GetPixel(doc.dc.0, x, y) } == 0;
        let row: Vec<i32> = (0..100).filter(|&x| black(x, 25)).collect();
        let near = |at: Option<&i32>, x: i32| at.is_some_and(|at| (at - x).abs() <= 1);
        assert!(near(row.first(), 20) && near(row.last(), 80), "{row:?}");
        assert!(row.len() <= 6, "an outline: {row:?}");
        assert!(black(4, 50) && black(5, 51) && !black(6, 50));
        assert!(black(86, 48) && black(93, 55) && !black(85, 48) && !black(94, 55));
        drop(doc);
        // SAFETY: the DC it was selected into is gone; it is deleted once.
        unsafe { DeleteObject(bitmap) };
    }

    #[test]
    fn a_failed_drawing_cancels_the_job_and_every_later_call_says_it_ended() {
        let data = [0u8; 3];
        let dot = RgbImage {
            width: 1,
            height: 1,
            data: &data,
        };
        let failed = || {
            // The null DC draws nothing.
            let mut doc = fake(State::InPage, calls(abort_works, end_works, end_works));
            let error = doc.draw_pixels(&dot, (0, 0)).unwrap_err();
            assert_eq!(job_outcome(error), (77, JobOutcome::Cancelled));
            doc
        };
        let mut doc = failed();
        let ended = |result: Result<(), PrintError>| {
            assert!(matches!(result, Err(PrintError::Invalid(m)) if m.contains("already ended")));
        };
        ended(doc.draw_pixels(&dot, (0, 0)));
        ended(doc.draw_image(&dot, (0.0, 0.0, 9.0, 9.0)));
        ended(doc.end_page());
        ended(doc.begin_page(None).map(drop));
        ended(doc.finish());
        assert_eq!((ABORTS.with(Cell::get), ENDS.with(Cell::get)), (1, 0));
        ended(failed().cancel());
        assert_eq!(ABORTS.with(Cell::get), 1);
    }

    #[test]
    fn a_page_over_its_bytes_refuses_the_drawing_and_stays_open() {
        let mut doc = fake(State::InPage, calls(abort_works, end_works, end_works));
        doc.page_bytes = crate::MAX_PAGE_BYTES - 3;
        let data = [0u8; 3];
        // Three bytes, four in the bitmap.
        let dot = RgbImage {
            width: 1,
            height: 1,
            data: &data,
        };
        let emf = crate::document::tests::emf_with_a_rectangle();
        for refused in [
            doc.draw_pixels(&dot, (0, 0)),
            doc.play_metafile(&emf, (0.0, 0.0, 9.0, 9.0)),
        ] {
            assert!(matches!(refused, Err(PrintError::Invalid(_))));
        }
        assert!(doc.state == State::InPage);
        assert_eq!(ABORTS.with(Cell::get), 0);
    }

    #[test]
    fn a_finished_job_is_not_aborted_on_drop() {
        let doc = fake(State::Between, calls(abort_works, end_works, end_works));
        doc.finish().unwrap();
        assert_eq!(ABORTS.with(Cell::get), 0);
    }

    /// A streamed job through Windows' "Microsoft Print to PDF" driver, written to a file: a page
    /// of pixel bands, then a landscape page holding a metafile (needs that printer; run by hand,
    /// `WINPRINT_TEST_OUT` naming the output folder).
    #[test]
    #[ignore = "needs the Microsoft Print to PDF printer; run by hand"]
    fn streams_bands_and_a_metafile_through_a_real_driver() {
        let printer = "Microsoft Print to PDF";
        let dir =
            std::env::var("WINPRINT_TEST_OUT").map_or_else(|_| std::env::temp_dir(), Into::into);
        let out = dir.join(format!("pc-winprint-doc-{}.pdf", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let out_s = out.to_string_lossy().into_owned();
        let settings = crate::default_settings(printer).unwrap();
        let job = DocumentJob {
            printer,
            settings: Some(&settings),
            title: "winprint document test",
            output_file: Some(&out_s),
            color_policy: ColorPolicy::Unmanaged,
            manual_copies: true,
        };
        let mut doc = Document::start(&job).unwrap();
        let page = doc.begin_page(None).unwrap();
        let (w, h) = (page.dpi.0, page.dpi.1 / 4);
        for band in 0..4u32 {
            let shade = 60 + 40 * band as u8;
            let data = vec![shade; (w * h * 3) as usize];
            let image = RgbImage {
                width: w,
                height: h,
                data: &data,
            };
            doc.draw_pixels(&image, (0, (band * h) as i32)).unwrap();
        }
        assert!(
            matches!(doc.begin_page(None), Err(PrintError::Invalid(_))),
            "one page at a time"
        );
        doc.end_page().unwrap();
        let mut landscape = settings.as_bytes().to_vec();
        landscape[76..78].copy_from_slice(&2i16.to_le_bytes());
        let fields = u32::from_le_bytes(landscape[72..76].try_into().unwrap()) | 1;
        landscape[72..76].copy_from_slice(&fields.to_le_bytes());
        let landscape = crate::DevMode::from_bytes(landscape).unwrap();
        let wide = doc.begin_page(Some(&landscape)).unwrap();
        assert!(
            wide.paper.0 > wide.paper.1,
            "the second page turned: {:?}",
            wide.paper
        );
        let emf = crate::document::tests::emf_with_a_rectangle();
        doc.play_metafile(&emf, (72.0, 72.0, 288.0, 144.0)).unwrap();
        doc.finish().unwrap();
        let pdf = std::fs::read(&out).unwrap();
        assert!(
            pdf.starts_with(b"%PDF") && pdf.len() > 1000,
            "the driver wrote a PDF"
        );
        // `/Type/Page` and not `/Type/Pages`, spaced or not.
        let text = String::from_utf8_lossy(&pdf).replace("/Type /", "/Type/");
        let pages = text
            .match_indices("/Type/Page")
            .filter(|(at, _)| !text[at + 10..].starts_with('s'))
            .count();
        assert_eq!(pages, 2, "one PDF page per page sent");
        assert!(
            text.contains("/Subtype/Image") || text.contains("/Subtype /Image"),
            "the bands reach the file as a picture"
        );
        let boxes: Vec<Vec<f64>> = text
            .match_indices("/MediaBox")
            .filter_map(|(at, _)| {
                let inside = text[at..].split_once('[')?.1.split_once(']')?.0;
                Some(
                    inside
                        .split_whitespace()
                        .filter_map(|n| n.parse().ok())
                        .collect(),
                )
            })
            .collect();
        assert!(
            boxes
                .iter()
                .any(|b| b.len() == 4 && b[2] - b[0] > b[3] - b[1]),
            "the landscape page is wider than tall: {boxes:?}"
        );
        if std::env::var("WINPRINT_TEST_OUT").is_err() {
            let _ = std::fs::remove_file(&out);
        }
    }

    /// The device context's own ICM mode on each page follows the settings in force, also after a
    /// page brings settings with another ICM method. That driver drops the method when it validates
    /// settings, so they go to `reset` directly. The job is cancelled: nothing is written.
    #[test]
    #[ignore = "needs the Microsoft Print to PDF printer; run by hand"]
    fn each_page_follows_its_settings_icm_method() {
        let printer = "Microsoft Print to PDF";
        let defaults = crate::default_settings(printer).unwrap();
        let with_method = |method: u32| {
            let mut b = defaults.as_bytes().to_vec();
            let fields = u32::from_le_bytes(b[72..76].try_into().unwrap()) | 0x0080_0000;
            b[72..76].copy_from_slice(&fields.to_le_bytes());
            b[188..192].copy_from_slice(&method.to_le_bytes());
            DevMode::from_bytes(b).unwrap()
        };
        // DMICMMETHOD_NONE = 1, DMICMMETHOD_SYSTEM = 2.
        let (none, system) = (with_method(1), with_method(2));
        for (policy, expected) in [
            (
                ColorPolicy::DriverManaged,
                [ICM_OFF, ICM_ON, ICM_ON, ICM_OFF],
            ),
            (ColorPolicy::ApplicationManaged, [ICM_DONE_OUTSIDEDC; 4]),
        ] {
            // A file per job: the spooler may still hold the one of a job just cancelled.
            let name = format!("pc-winprint-icm-{}-{policy:?}.pdf", std::process::id());
            let out = std::env::temp_dir().join(name);
            let _ = std::fs::remove_file(&out);
            let out_s = out.to_string_lossy().into_owned();
            let job = DocumentJob {
                printer,
                settings: Some(&none),
                title: "winprint ICM test",
                output_file: Some(&out_s),
                color_policy: policy,
                manual_copies: true,
            };
            let mut doc = Doc::start_checked(&job, |_, _| Ok(())).unwrap();
            let pages = [None, Some(&system), None, Some(&none)];
            for (at, (settings, expected)) in pages.into_iter().zip(expected).enumerate() {
                if let Some(settings) = settings {
                    doc.reset(settings).unwrap();
                }
                doc.begin_page(None).unwrap();
                // SAFETY: ICM_QUERY only reads the mode of the live printer DC.
                let mode = unsafe { SetICMMode(doc.dc.0, ICM_QUERY) };
                assert_eq!(mode, expected, "{policy:?}, page {}", at + 1);
                doc.end_page().unwrap();
            }
            doc.cancel().unwrap();
            let _ = std::fs::remove_file(&out);
        }
    }

    /// Dropping a job before it finishes cancels it, and calls on a page that was never begun fail.
    #[test]
    #[ignore = "needs the Microsoft Print to PDF printer; run by hand"]
    fn an_unfinished_job_is_cancelled() {
        let printer = "Microsoft Print to PDF";
        let dir =
            std::env::var("WINPRINT_TEST_OUT").map_or_else(|_| std::env::temp_dir(), Into::into);
        let out = dir.join(format!("pc-winprint-abort-{}.pdf", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let out_s = out.to_string_lossy().into_owned();
        let job = DocumentJob {
            printer,
            settings: None,
            title: "winprint abort test",
            output_file: Some(&out_s),
            color_policy: ColorPolicy::Unmanaged,
            manual_copies: false,
        };
        let mut doc = Document::start(&job).unwrap();
        assert!(doc.job_id() > 0);
        let data = [0u8; 3];
        let pixel = RgbImage {
            width: 1,
            height: 1,
            data: &data,
        };
        assert!(matches!(
            doc.draw_pixels(&pixel, (0, 0)),
            Err(PrintError::Invalid(_))
        ));
        assert!(matches!(doc.end_page(), Err(PrintError::Invalid(_))));
        drop(doc);
        assert!(
            std::fs::metadata(&out).map_or(true, |m| m.len() == 0),
            "no document was written"
        );
    }

    /// A job has a spooler number, and `cancel` reports success on a printer that accepts it.
    #[test]
    #[ignore = "needs a nul: printer named ZZ-TEST Epson B (no output); run by hand"]
    fn a_job_reports_its_id_and_cancels() {
        let job = DocumentJob {
            printer: "ZZ-TEST Epson B (no output)",
            settings: None,
            title: "winprint cancel test",
            output_file: None,
            color_policy: ColorPolicy::Unmanaged,
            manual_copies: false,
        };
        let doc = Document::start(&job).unwrap();
        assert!(doc.job_id() > 0);
        doc.cancel().unwrap();
    }
}
