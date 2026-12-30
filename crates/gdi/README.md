# craft-winprint-gdi

Safe Windows driver settings, printable geometry and RGB/GDI transport. Other platforms return Unsupported. Callers compose page pixels and vector strokes and perform ICC conversion; the transport owns no app or document state. Manual copies use a validated single-copy DEVMODE. Application-managed and unmanaged RGB use ICM_DONE_OUTSIDEDC, reapplied after StartPage; driver-managed RGB follows the validated DEVMODE: ICM_ON when its dmICMMethod asks for color matching (System, Driver or Device), so the sRGB image is matched as the settings ask, else ICM_OFF. Driver automatic color correction still belongs to its settings.

`Document` sends a job page by page, so no job holds every page in memory: each page is begun (optionally with new paper or orientation, applied with ResetDC after the driver validates it), drawn with RGB images placed in points or pixel bands placed in device pixels, and enhanced metafiles played into a rect (their vector calls reach the driver as vector calls), then ended. Dropping an unfinished document tries to cancel the job; `Document::cancel` reports whether it did. `Document::job_id` is the spooler's job number. A call that fails before the job starts, or is given bad input, returns another error; after bad input the job goes on. A failure that ends a started job, also one of `print` and `print_pages`, returns `PrintError::Job` with a `JobOutcome`: `Cancelled`, `CancelFailed` (it may still print) or `Unknown` (ending it failed; it may have been sent). Check the queue before retrying such a job.

One page of a `Document` takes at most `MAX_PAGE_BYTES` of pixels and metafiles. A metafile whose records do not fill it, or whose picture is only in EMF+ records, is refused before GDI reads it.

`Document::start_checked` passes the exact driver-completed settings used to create the printer device context and the resulting page geometry to a callback before starting the job. If the callback returns an error, the job never starts and the error is returned unchanged.

`papers` lists the paper numbers and sizes a driver offers. `merged_settings` returns a caller's DEVMODE as the driver completes it, so a caller can check that the driver kept the paper, sides or color it needs before it starts a job.

The Win32 module is isolated; no unsafe code is required in consumers. This package is a separate Cargo workspace, so tests do not enable the root package's PDFium feature. Run cargo test --manifest-path crates/gdi/Cargo.toml. Run ignored driver tests only in a task-owned Windows test environment. `a_job_reports_its_id_and_cancels` needs a printer queue named `ZZ-TEST Epson B (no output)`. The PDF driver tests need Microsoft Print to PDF.

Derived from @Moiztermind's MIT OR Apache-2.0 PhotoCraft proposal https://github.com/storytold/photocraft/pull/3013, with qualification fixes by @skylartaylor. This package retains its source licenses; the root winprint package remains BSD-3-Clause.
