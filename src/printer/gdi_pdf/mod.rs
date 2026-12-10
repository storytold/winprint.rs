mod job;
mod layout;

use crate::printer::win_pdf::{load_document, WinPdfPrinterError};
use crate::printer::FilePrinter;
use crate::printer::PrinterDevice;
use crate::ticket::PrintTicket;
use crate::ticket::ToDevModeError;
use crate::utils::com::ComInitializer;
use crate::utils::wchar;
use job::{JobEnd, JobWatch};
pub use layout::GdiPdfScaling;
use layout::{DeviceCaps, Placement};
use std::collections::TryReserveError;
use std::mem;
use std::path::Path;
use std::time::Duration;
use thiserror::Error;
use windows::core::{w, PCWSTR};
use windows::Data::Pdf::{PdfPage, PdfPageRenderOptions};
use windows::Storage::Streams::InMemoryRandomAccessStream;
use windows::Win32::Graphics::Gdi::{
    CreateDCW, DeleteDC, GetDeviceCaps, SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DEVMODEW, DIB_RGB_COLORS, GDI_ERROR, HALFTONE, HDC,
    HORZRES, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT, PHYSICALOFFSETX, PHYSICALOFFSETY,
    PHYSICALWIDTH, SRCCOPY, VERTRES,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat24bppBGR, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::Xps::{AbortDoc, EndDoc, EndPage, StartDocW, StartPage, DOCINFOW};
use windows::Win32::System::Com::{CoCreateInstance, IStream, CLSCTX_INPROC_SERVER};
use windows::Win32::System::WinRT::CreateStreamOverRandomAccessStream;

/// How long the spooler may report nothing new about a finished document before
/// [`GdiPdfPrinter`] stops waiting for it to print: two minutes, as long as
/// [`WinPdfPrinter`](super::WinPdfPrinter) waits for an XPS job's final status.
const JOB_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a failed job may take to leave the queue after its document is aborted.
const ABORTED_JOB_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Error, Debug)]
/// Represents an error from [`GdiPdfPrinter`].
pub enum GdiPdfPrinterError {
    /// The document could not be opened: its path is invalid
    /// ([`WinPdfPrinterError::InvalidPath`]) or `Windows.Data.Pdf` could not load it
    /// ([`WinPdfPrinterError::FailedToOpenDocument`]). No print job was created.
    #[error("Failed to open the document")]
    OpenDocument(#[source] WinPdfPrinterError),
    /// The print ticket could not be turned into a DEVMODE.
    #[error("Print ticket error")]
    PrintTicketError(#[source] ToDevModeError),
    /// Failed to open printer.
    #[error("Failed to open printer")]
    FailedToOpenPrinter(#[source] windows::core::Error),
    /// StartDoc failed.
    #[error("StartDocW failed (returned {0})")]
    StartDocFailed(i32, #[source] windows::core::Error),
    /// The page or the printer reports a size that cannot be printed.
    #[error("Unusable page or printer size for page {0}")]
    UnusableSize(u32),
    /// The page's bitmap could not be allocated.
    #[error("Failed to allocate the bitmap for page {0}")]
    AllocationFailed(u32, #[source] TryReserveError),
    /// Render error.
    #[error("Render error")]
    RenderError(#[source] windows::core::Error),
    /// StartPage failed.
    #[error("StartPage failed for page {0} (returned {1})")]
    StartPageFailed(u32, i32, #[source] windows::core::Error),
    /// StretchDIBits failed.
    #[error("StretchDIBits failed for page {0} (returned {1})")]
    DrawFailed(u32, i32, #[source] windows::core::Error),
    /// EndPage failed.
    #[error("EndPage failed for page {0} (returned {1})")]
    EndPageFailed(u32, i32, #[source] windows::core::Error),
    /// EndDoc failed.
    #[error("EndDoc failed (returned {0})")]
    EndDocFailed(i32, #[source] windows::core::Error),
    /// The spooler's notifications about the job, or its status, could not be read. When this
    /// happens before the document ends, the document is aborted; after it ends, the job may
    /// still print.
    #[error("Failed to follow print job {job_id} in the spooler")]
    JobUnreadable {
        /// The spooler's job ID.
        job_id: u32,
        /// The failing call's error.
        #[source]
        source: windows::core::Error,
    },
    /// The job is being deleted, or was deleted, without having printed.
    #[error("Print job {job_id} was deleted before it printed (status {status:#x})")]
    JobDropped {
        /// The spooler's job ID.
        job_id: u32,
        /// The last `JOB_STATUS_*` flags the spooler reported for the job.
        status: u32,
    },
    /// The job left the queue with neither a printed nor a deleted status reported, so whether
    /// it printed is not known. Printing it again may print it twice.
    #[error("Print job {job_id} left the queue without a printed status (status {status:#x})")]
    JobUnconfirmed {
        /// The spooler's job ID.
        job_id: u32,
        /// The last `JOB_STATUS_*` flags the spooler reported for the job.
        status: u32,
    },
    /// The spooler reported nothing new about the job for two minutes. The job is still in the
    /// queue: a paused queue or an offline printer keeps it there, and it may print later.
    #[error("Print job {job_id} did not print within two minutes and is still queued (status {status:#x})")]
    JobStalled {
        /// The spooler's job ID.
        job_id: u32,
        /// The last `JOB_STATUS_*` flags the spooler reported for the job.
        status: u32,
    },
}

/// A printer that renders each page of a PDF with
/// [`Windows.Data.Pdf`](https://learn.microsoft.com/en-us/uwp/api/windows.data.pdf) to a bitmap
/// and draws it on a GDI printer DC.
///
/// It is an alternative to [`WinPdfPrinter`](super::WinPdfPrinter) for a printer whose driver
/// does not render XPS itself ([`PrinterDevice::is_xps_driver`] is `false`, a v3 GDI driver)
/// and whose XPS path refuses a job, for example with `E_PRINTTICKET_FORMAT` (0x80040003). For a
/// driver that renders XPS itself, use [`WinPdfPrinter`](super::WinPdfPrinter): Windows would
/// convert this printer's GDI output back to XPS for it. Nothing in this crate chooses it
/// automatically.
///
/// The output is raster: text and vector art reach the printer as pixels, so it is not suited to
/// devices that follow vector paths, such as cutters and plotters. Each page is a bitmap at the
/// device's resolution, at most [`GDI_DRIVER_MAX_RASTER_DPI`](super::GDI_DRIVER_MAX_RASTER_DPI)
/// per axis and 12 megapixels, sized as [`GdiPdfPrinter::scaling`] sets, and drawn in horizontal
/// bands of at most 4 MiB, or of one row where a row is larger. One document holds every page,
/// so copies, collation and two-sided printing from the ticket's DEVMODE apply to the job as a
/// whole.
///
/// Printing returns once the spooler reports the job printed or sent to the printer whole. A job
/// deleted before that is an error ([`GdiPdfPrinterError::JobDropped`]), and so is a job that
/// leaves the queue without either status ([`GdiPdfPrinterError::JobUnconfirmed`]) and a job the
/// spooler reports nothing about for two minutes ([`GdiPdfPrinterError::JobStalled`]). Any
/// failure before the document ends aborts it and waits up to 30 seconds for the job to leave
/// the queue; pages a printer has already taken from a job that prints while it spools may still
/// come out. A failed GDI call reports the thread's last error as its source.
pub struct GdiPdfPrinter {
    printer: PrinterDevice,
    scaling: GdiPdfScaling,
    idle_timeout: Duration,
}

impl GdiPdfPrinter {
    /// Create a new [`GdiPdfPrinter`] for the given printer device. Pages are printed at their
    /// own size ([`GdiPdfScaling::ActualSize`]).
    pub fn new(printer: PrinterDevice) -> Self {
        Self {
            printer,
            scaling: GdiPdfScaling::default(),
            idle_timeout: JOB_IDLE_TIMEOUT,
        }
    }

    /// Size each page on the sheet as `scaling` asks.
    pub fn scaling(&mut self, scaling: GdiPdfScaling) {
        self.scaling = scaling;
    }
}

impl FilePrinter for GdiPdfPrinter {
    type Options = PrintTicket;
    type Error = GdiPdfPrinterError;
    fn print(&self, path: &Path, options: PrintTicket) -> Result<(), GdiPdfPrinterError> {
        self.print_with_progress(path, options, |_, _| {})
    }
}

/// A printer DC, deleted on drop; a document started on it that did not end is aborted first.
struct PrinterDc {
    hdc: HDC,
    document_open: bool,
}

impl PrinterDc {
    /// Abort the open document.
    fn abort(&mut self) {
        if self.document_open {
            // SAFETY: `hdc` is the open printer DC with a started document.
            let _ = unsafe { AbortDoc(self.hdc) };
            self.document_open = false;
        }
    }
}

impl Drop for PrinterDc {
    fn drop(&mut self) {
        self.abort();
        // SAFETY: `hdc` was created by CreateDCW and is deleted only here.
        let _ = unsafe { DeleteDC(self.hdc) };
    }
}

/// Renders one page to a bitmap: [`render_page`], or a stand-in in tests.
type RenderPage<'a> = dyn FnMut(&IWICImagingFactory, &PdfPage, Placement, u32) -> Result<Bitmap, GdiPdfPrinterError>
    + 'a;

impl GdiPdfPrinter {
    /// Print one PDF as one GDI document, reporting each page after `EndPage` accepts it.
    ///
    /// Reports `(0, total)` once the document has started, then `(processed, total)` after each
    /// page. Counts describe pages processed, not physical output. The callback runs
    /// synchronously on the calling thread; it does not require `Send`.
    pub fn print_with_progress(
        &self,
        path: &Path,
        options: PrintTicket,
        progress: impl FnMut(u32, u32),
    ) -> Result<(), GdiPdfPrinterError> {
        self.print_with_progress_and_ticket_hook(path, options, || {}, progress)
    }

    /// Print one PDF like [`GdiPdfPrinter::print_with_progress`], and call `ticket_converted`
    /// once the print ticket has been converted to a `DEVMODE`, as
    /// [`WinPdfPrinter::print_with_progress_and_ticket_hook`](super::WinPdfPrinter::print_with_progress_and_ticket_hook)
    /// does.
    ///
    /// `ticket_converted` runs once, on the calling thread, after the PrintTicket provider used
    /// for the conversion is closed and before the printer DC and the spooler job are created.
    /// If the document cannot be opened or the conversion fails, the error is returned and
    /// `ticket_converted` is dropped without being called.
    pub fn print_with_progress_and_ticket_hook(
        &self,
        path: &Path,
        options: PrintTicket,
        ticket_converted: impl FnOnce(),
        mut progress: impl FnMut(u32, u32),
    ) -> Result<(), GdiPdfPrinterError> {
        self.print_rendering(
            path,
            options,
            ticket_converted,
            &mut progress,
            &mut render_page,
        )
    }

    fn print_rendering(
        &self,
        path: &Path,
        options: PrintTicket,
        ticket_converted: impl FnOnce(),
        progress: &mut dyn FnMut(u32, u32),
        render: &mut RenderPage<'_>,
    ) -> Result<(), GdiPdfPrinterError> {
        // Declared first so that it is dropped last, after every COM and WinRT object.
        let _com_initializer = ComInitializer::new();
        // The document is opened before the job, so a file that cannot be read creates none.
        let pdf_document = load_document(path).map_err(GdiPdfPrinterError::OpenDocument)?;
        let page_count = pdf_document
            .PageCount()
            .map_err(GdiPdfPrinterError::RenderError)?;
        // SAFETY: a plain COM activation on this thread's initialized apartment.
        let wic_factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(GdiPdfPrinterError::RenderError)?;

        // The same conversion the Direct2D/XPS path uses. A ticket the driver cannot turn into a
        // DEVMODE is an error, never the queue's defaults: those could print other paper, copies
        // or sides than were asked for.
        let dev_mode = options
            .to_dev_mode(&self.printer)
            .map_err(GdiPdfPrinterError::PrintTicketError)?;
        ticket_converted();
        let printer_name = wchar::to_wide_chars(self.printer.os_name());
        // SAFETY: the names are NUL-terminated wide strings and `dev_mode` holds the driver's
        // DEVMODE; all outlive the call. "WINSPOOL" as the driver, as PdfiumPrinter does.
        let hdc = unsafe {
            CreateDCW(
                w!("WINSPOOL"),
                PCWSTR(printer_name.as_ptr()),
                None,
                Some(dev_mode.as_ptr() as *const DEVMODEW),
            )
        };
        if hdc.is_invalid() {
            return Err(GdiPdfPrinterError::FailedToOpenPrinter(
                windows::core::Error::from_thread(),
            ));
        }
        let mut dc = PrinterDc {
            hdc,
            document_open: false,
        };
        // SAFETY: `hdc` is the printer DC created above.
        let caps = unsafe {
            SetStretchBltMode(hdc, HALFTONE);
            // After setting HALFTONE, the brush origin must be set or brushes misalign.
            let _ = SetBrushOrgEx(hdc, 0, 0, None);
            DeviceCaps {
                dpi: (
                    GetDeviceCaps(Some(hdc), LOGPIXELSX),
                    GetDeviceCaps(Some(hdc), LOGPIXELSY),
                ),
                physical: (
                    GetDeviceCaps(Some(hdc), PHYSICALWIDTH),
                    GetDeviceCaps(Some(hdc), PHYSICALHEIGHT),
                ),
                offset: (
                    GetDeviceCaps(Some(hdc), PHYSICALOFFSETX),
                    GetDeviceCaps(Some(hdc), PHYSICALOFFSETY),
                ),
                printable: (
                    GetDeviceCaps(Some(hdc), HORZRES),
                    GetDeviceCaps(Some(hdc), VERTRES),
                ),
            }
        };

        let doc_name = wchar::to_wide_chars(path.file_name().unwrap_or(path.as_ref()));
        let doc_info = DOCINFOW {
            cbSize: mem::size_of::<DOCINFOW>() as i32,
            lpszDocName: PCWSTR(doc_name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: `hdc` is the printer DC; `doc_info` and the name it points to outlive the call.
        let job_id = unsafe { StartDocW(hdc, &doc_info) };
        if job_id <= 0 {
            return Err(GdiPdfPrinterError::StartDocFailed(
                job_id,
                windows::core::Error::from_thread(),
            ));
        }
        dc.document_open = true;
        let job_id = job_id as u32;
        // Set up before the document ends, so no status the spooler reports is missed. When the
        // job cannot be followed, `dc` aborts the document.
        let mut watch = JobWatch::new(&self.printer, job_id)
            .map_err(|source| GdiPdfPrinterError::JobUnreadable { job_id, source })?;

        let drawn = (|| {
            progress(0, page_count);
            for i in 0..page_count {
                let pdf_page = pdf_document
                    .GetPage(i)
                    .map_err(GdiPdfPrinterError::RenderError)?;
                let size = pdf_page.Size().map_err(GdiPdfPrinterError::RenderError)?;
                let placement = layout::place(
                    (f64::from(size.Width), f64::from(size.Height)),
                    caps,
                    self.scaling,
                )
                .ok_or(GdiPdfPrinterError::UnusableSize(i))?;
                // Rendered before StartPage, so a page that cannot be rendered never starts one.
                let bitmap = render(&wic_factory, &pdf_page, placement, i)?;
                print_bitmap(hdc, &bitmap, placement, caps.printable, i)?;
                progress(i + 1, page_count);
            }
            // SAFETY: `hdc` is the open printer DC with a started document.
            let end_doc_ret = unsafe { EndDoc(hdc) };
            if end_doc_ret <= 0 {
                return Err(GdiPdfPrinterError::EndDocFailed(
                    end_doc_ret,
                    windows::core::Error::from_thread(),
                ));
            }
            Ok(())
        })();
        if let Err(error) = drawn {
            dc.abort();
            // Best effort: the aborted job normally leaves the queue at once.
            watch.wait_until_removed(ABORTED_JOB_TIMEOUT);
            return Err(error);
        }
        dc.document_open = false;
        drop(dc);
        watch
            .wait_until_finished(self.idle_timeout)
            .map_err(|end| match end {
                JobEnd::Dropped { status } => GdiPdfPrinterError::JobDropped { job_id, status },
                JobEnd::Gone { status } => GdiPdfPrinterError::JobUnconfirmed { job_id, status },
                JobEnd::Stalled { status } => GdiPdfPrinterError::JobStalled { job_id, status },
                JobEnd::Unreadable(source) => GdiPdfPrinterError::JobUnreadable { job_id, source },
            })
    }
}

/// A top-down 24-bit bitmap.
struct Bitmap {
    width: u32,
    height: u32,
    /// Bytes per row, padded to four.
    stride: u32,
    pixels: Vec<u8>,
}

/// Render a page at `placement`'s raster size: Windows.Data.Pdf encodes it (PNG, on its default
/// white background) into a memory stream, and WIC decodes that into 24-bit BGR rows. This keeps
/// to the in-box PDF renderer the Direct2D/XPS path uses, and needs no Direct3D device or GPU
/// texture limits; the encoded stream of a mostly white page is small.
fn render_page(
    wic_factory: &IWICImagingFactory,
    page: &PdfPage,
    placement: Placement,
    index: u32,
) -> Result<Bitmap, GdiPdfPrinterError> {
    let render_error = GdiPdfPrinterError::RenderError;
    let stream = InMemoryRandomAccessStream::new().map_err(render_error)?;
    let render_options = PdfPageRenderOptions::new().map_err(render_error)?;
    render_options
        .SetDestinationWidth(placement.raster.0)
        .map_err(render_error)?;
    render_options
        .SetDestinationHeight(placement.raster.1)
        .map_err(render_error)?;
    render_options
        .SetIsIgnoringHighContrast(true)
        .map_err(render_error)?;
    page.RenderWithOptionsToStreamAsync(&stream, &render_options)
        .map_err(render_error)?
        .join()
        .map_err(render_error)?;
    stream.Seek(0).map_err(render_error)?;
    // SAFETY: plain COM calls on live interfaces; `CopyPixels` gets a buffer of exactly
    // `stride` × `height` bytes, the size `dib_24bpp` computed for the converter's own size.
    unsafe {
        let com_stream: IStream =
            CreateStreamOverRandomAccessStream(&stream).map_err(render_error)?;

        let decoder = wic_factory
            .CreateDecoderFromStream(
                &com_stream,
                std::ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(render_error)?;
        let frame = decoder.GetFrame(0).map_err(render_error)?;
        let converter = wic_factory.CreateFormatConverter().map_err(render_error)?;
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat24bppBGR,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(render_error)?;
        let (mut width, mut height) = (0, 0);
        converter
            .GetSize(&mut width, &mut height)
            .map_err(render_error)?;
        // The decoded size is what the renderer produced; it is checked against the cap again.
        let (stride, length) =
            layout::dib_24bpp(width, height).ok_or(GdiPdfPrinterError::UnusableSize(index))?;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(length)
            .map_err(|e| GdiPdfPrinterError::AllocationFailed(index, e))?;
        pixels.resize(length, 0);
        converter
            .CopyPixels(std::ptr::null(), stride, &mut pixels)
            .map_err(render_error)?;
        Ok(Bitmap {
            width,
            height,
            stride,
            pixels,
        })
    }
}

/// Draw one page's bitmap over its placement as one GDI page, in bands of whole rows so that no
/// `StretchDIBits` call carries more than [`layout::MAX_BAND_BYTES`] of it. Bands wholly outside
/// the `printable` area (`HORZRES`, `VERTRES`) are not drawn. A band that fails returns at once,
/// without `EndPage`, and the caller aborts the document with the page still open.
fn print_bitmap(
    hdc: HDC,
    bitmap: &Bitmap,
    placement: Placement,
    printable: (i32, i32),
    index: u32,
) -> Result<(), GdiPdfPrinterError> {
    // `dib_24bpp` capped the bitmap at MAX_PIXELS, so its width fits in an i32.
    let Ok(width) = i32::try_from(bitmap.width) else {
        return Err(GdiPdfPrinterError::UnusableSize(index));
    };
    let bands = layout::bands(
        bitmap.height,
        bitmap.stride,
        placement.top,
        placement.height,
    )
    .ok_or(GdiPdfPrinterError::UnusableSize(index))?;
    // SAFETY: `hdc` is the open printer DC.
    let start_page_ret = unsafe { StartPage(hdc) };
    if start_page_ret <= 0 {
        return Err(GdiPdfPrinterError::StartPageFailed(
            index,
            start_page_ret,
            windows::core::Error::from_thread(),
        ));
    }
    for band in bands
        .iter()
        .filter(|band| layout::visible(band, &placement, printable))
    {
        // The band's rows, given to GDI as a top-down DIB of their own.
        let offset = |row: u32| {
            usize::try_from(row)
                .ok()?
                .checked_mul(bitmap.stride as usize)
        };
        let bits = offset(band.row)
            .zip(offset(band.row + band.rows))
            .and_then(|(start, end)| bitmap.pixels.get(start..end));
        let (Some(bits), Ok(rows)) = (bits, i32::try_from(band.rows)) else {
            return Err(GdiPdfPrinterError::UnusableSize(index));
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // Negative: rows run top-down, as WIC wrote them.
                biHeight: -rows,
                biPlanes: 1,
                biBitCount: 24,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: `bits` holds exactly `rows` rows of `bitmap.stride` bytes, the four-byte-aligned
        // 24-bit rows `info` describes, and outlives the call.
        let lines = unsafe {
            StretchDIBits(
                hdc,
                placement.left,
                band.top,
                placement.width,
                band.height,
                0,
                0,
                width,
                rows,
                Some(bits.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        if lines == 0 || lines == GDI_ERROR {
            return Err(GdiPdfPrinterError::DrawFailed(
                index,
                lines,
                windows::core::Error::from_thread(),
            ));
        }
    }
    // SAFETY: `hdc` is the open printer DC, with the page started above.
    let end_page_ret = unsafe { EndPage(hdc) };
    if end_page_ret <= 0 {
        return Err(GdiPdfPrinterError::EndPageFailed(
            index,
            end_page_ret,
            windows::core::Error::from_thread(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
