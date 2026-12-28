use crate::printer::PrinterDevice;
use crate::ticket::PrintTicket;
use crate::ticket::ToDevModeError;
use crate::utils::com::ComInitializer;
use crate::utils::print_completion_source::PrintCompletionSource;
use crate::utils::print_completion_source::PrintCompletionWaiter;
use crate::utils::print_completion_source::StatusObserver;
use crate::utils::wchar;
use std::cmp::max;
use std::ffi::OsStr;
use std::ptr;
use thiserror::Error;
use windows::core::Interface;
use windows::core::PCWSTR;
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct2D::D2D1CreateFactory;
use windows::Win32::Graphics::Direct2D::ID2D1Device;
use windows::Win32::Graphics::Direct2D::ID2D1DeviceContext;
use windows::Win32::Graphics::Direct2D::ID2D1Factory1;
use windows::Win32::Graphics::Direct2D::ID2D1PrintControl;
use windows::Win32::Graphics::Direct2D::D2D1_DEVICE_CONTEXT_OPTIONS_NONE;
use windows::Win32::Graphics::Direct2D::D2D1_FACTORY_OPTIONS;
use windows::Win32::Graphics::Direct2D::D2D1_FACTORY_TYPE_MULTI_THREADED;
use windows::Win32::Graphics::Direct2D::D2D1_PRINT_CONTROL_PROPERTIES;
use windows::Win32::Graphics::Direct2D::D2D1_PRINT_FONT_SUBSET_MODE;
use windows::Win32::Graphics::Direct2D::D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT;
use windows::Win32::Graphics::Direct2D::D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::D3D11CreateDevice;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext;
use windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_BGRA_SUPPORT;
use windows::Win32::Graphics::Direct3D11::D3D11_SDK_VERSION;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::DEVMODEW;
use windows::Win32::Graphics::Gdi::DM_PRINTQUALITY;
use windows::Win32::Graphics::Gdi::DM_YRESOLUTION;
use windows::Win32::Graphics::Imaging::CLSID_WICImagingFactory2;
use windows::Win32::Graphics::Imaging::D2D::IWICImagingFactory2;
use windows::Win32::Storage::Xps::Printing::IPrintDocumentPackageStatusEvent;
use windows::Win32::Storage::Xps::Printing::IPrintDocumentPackageTarget;
use windows::Win32::Storage::Xps::Printing::IPrintDocumentPackageTargetFactory;
use windows::Win32::Storage::Xps::Printing::PrintDocumentPackageTargetFactory;
use windows::Win32::System::Com::CoCreateInstance;
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Com::{IConnectionPoint, IConnectionPointContainer};
use windows::Win32::UI::Shell::SHCreateMemStream;

#[derive(Error, Debug)]
/// Represents an error occurred while printing via DXGI.
pub enum DxgiPrintContextError {
    /// Print ticket error.
    #[error("Print Ticker Error")]
    PrintTicketError(#[source] ToDevModeError),
    /// Failed to create event.
    #[error("Failed to create event")]
    FailedToCreateEvent(#[source] windows::core::Error),
    /// Failed to initialize DirectX.
    #[error("Failed to initialize DirectX")]
    InitializeDirectX(#[source] windows::core::Error),
    /// The system did not create the job's package target, or the factory that makes it. The
    /// source error says why. No page was sent.
    #[error("No XPS job could be created for the printer")]
    NoPackageTarget(#[source] windows::core::Error),
    /// The job's package target exists and the print control for it could not be created.
    #[error("Failed to start job")]
    FailedToStartJob(#[source] windows::core::Error),
    /// Stream not allocated.
    #[error("Stream not allocated")]
    StreamNotAllocated,
    /// The spooler reported failure/cancellation, or did not finish within two minutes.
    #[error("Print job failed, was canceled, or timed out")]
    CompletionFailed(#[source] windows::core::Error),
    /// Failed to close print control.
    #[error("Failed to close print control")]
    FailedToClosePrintControl(#[source] windows::core::Error),
}

const DEFAULT_DPI: u32 = 300;

/// The resolution that `dev_mode` asks for, taking one axis for the other when it asks for only
/// one, or [`DEFAULT_DPI`] when it asks for none. `dmPrintQuality` can hold a negative `DMRES_*`
/// quality level instead of a resolution; that is not a resolution and is ignored.
fn resolution(dev_mode: &DEVMODEW) -> (u32, u32) {
    let print_quality = unsafe { dev_mode.Anonymous1.Anonymous1.dmPrintQuality };
    let axis = |flag, dpi: i16| (dev_mode.dmFields.contains(flag) && dpi > 0).then_some(dpi as u32);
    match (
        axis(DM_PRINTQUALITY, print_quality),
        axis(DM_YRESOLUTION, dev_mode.dmYResolution),
    ) {
        (Some(x), Some(y)) => (x, y),
        (Some(dpi), None) | (None, Some(dpi)) => (dpi, dpi),
        (None, None) => (DEFAULT_DPI, DEFAULT_DPI),
    }
}

/// The highest resolution Direct2D rasterizes unsupported content at for a driver that does not
/// render XPS itself. Microsoft recommends no value above 300
/// (<https://learn.microsoft.com/windows/win32/direct2d/improving-direct2d-performance>).
pub const GDI_DRIVER_MAX_RASTER_DPI: u32 = 300;

/// How the Direct2D print control embeds fonts for a printer whose driver renders XPS itself
/// (`Some(true)`), does not (`Some(false)`), or could not be asked (`None`).
///
/// A driver that does not render XPS (a v3 GDI driver: most "Universal" PCL and PostScript
/// drivers) prints an XPS job only after Windows converts it to GDI, page by page, while the
/// job is still being written. With [`D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT`] Direct2D may hold a
/// font back and send it with a later page, so a page can reach the conversion before the font
/// its text uses. Such jobs printed only their first sheets on a v3 PCL driver, the rest blank,
/// while the spooler reported success (storytold/craft-libs#4859).
/// [`D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE`] embeds every page's fonts in that page, which
/// "makes sure each page can be printed immediately after it is generated"
/// (<https://learn.microsoft.com/windows/win32/direct2d/improving-direct2d-performance>), at the
/// cost of a somewhat larger job. A driver that can't be asked is treated as a GDI driver.
pub fn font_subset_for(xps_driver: Option<bool>) -> D2D1_PRINT_FONT_SUBSET_MODE {
    match xps_driver {
        Some(true) => D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT,
        Some(false) | None => D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE,
    }
}

/// The resolution Direct2D rasterizes unsupported content at for a job at `dpi`: the job's
/// larger axis, at most [`GDI_DRIVER_MAX_RASTER_DPI`] unless the driver renders XPS itself.
pub fn raster_dpi_for(dpi: (u32, u32), xps_driver: Option<bool>) -> u32 {
    let dpi = max(dpi.0, dpi.1);
    match xps_driver {
        Some(true) => dpi,
        Some(false) | None => dpi.min(GDI_DRIVER_MAX_RASTER_DPI),
    }
}

/// The package target of a new job named `job_name` on the queue `printer`, with the factory that
/// made it. The calling thread must have COM initialized.
fn package_target(
    printer: &OsStr,
    job_name: &OsStr,
    ticket_xml: &[u8],
) -> Result<
    (
        IPrintDocumentPackageTargetFactory,
        IPrintDocumentPackageTarget,
    ),
    DxgiPrintContextError,
> {
    unsafe {
        let factory: IPrintDocumentPackageTargetFactory =
            CoCreateInstance(&PrintDocumentPackageTargetFactory, None, CLSCTX_ALL)
                .map_err(DxgiPrintContextError::NoPackageTarget)?;
        let ticket =
            SHCreateMemStream(Some(ticket_xml)).ok_or(DxgiPrintContextError::StreamNotAllocated)?;
        let target = factory
            .CreateDocumentPackageTargetForPrintJob(
                PCWSTR(wchar::to_wide_chars(printer).as_ptr()),
                PCWSTR(wchar::to_wide_chars(job_name).as_ptr()),
                None,
                &ticket,
            )
            .map_err(DxgiPrintContextError::NoPackageTarget)?;
        Ok((factory, target))
    }
}

/// Represents a print context during printing via DXGI.
#[allow(missing_docs)]
pub struct DxgiPrintContext {
    pub d3d_device: ID3D11Device,
    pub d3d_context: ID3D11DeviceContext,
    pub dxgi_device: IDXGIDevice,
    pub d2d_factory: ID2D1Factory1,
    pub d2d_device: ID2D1Device,
    pub d2d_context: ID2D1DeviceContext,
    pub wic_factory: IWICImagingFactory2,
    pub document_target_factory: IPrintDocumentPackageTargetFactory,
    pub document_target: IPrintDocumentPackageTarget,
    pub print_control: ID2D1PrintControl,
    pub completion_waiter: PrintCompletionWaiter,
    /// The resolution the job's ticket asks for, in dots per inch (x, y).
    pub dpi: (u32, u32),
    /// Whether the printer's driver renders XPS itself ([`PrinterDevice::is_xps_driver`]);
    /// `None` when that could not be read.
    pub xps_driver: Option<bool>,
    /// How the print control embeds fonts ([`font_subset_for`] unless overridden).
    pub font_subset: D2D1_PRINT_FONT_SUBSET_MODE,
    status_connection: IConnectionPoint,
    status_cookie: u32,
    completed: bool,
    // The last field will be dropped last, according to the drop order.
    _com_initializer: ComInitializer,
}

impl DxgiPrintContext {
    /// Create a new print context, used for printing via DXGI.
    pub fn new(
        device: &PrinterDevice,
        options: &PrintTicket,
        job_name: &OsStr,
    ) -> Result<Self, DxgiPrintContextError> {
        Self::new_with_ticket_hook(device, options, job_name, || {})
    }

    /// Create a new print context, like [`DxgiPrintContext::new`], and call `ticket_converted`
    /// once the print ticket has been converted to a `DEVMODE`.
    ///
    /// The conversion is the only step here that opens a PrintTicket provider. `ticket_converted`
    /// runs on the calling thread after that provider is closed, before Direct3D, Direct2D and
    /// the spooler job are set up. If the conversion fails, the error is returned and
    /// `ticket_converted` is dropped without being called.
    pub fn new_with_ticket_hook(
        device: &PrinterDevice,
        options: &PrintTicket,
        job_name: &OsStr,
        ticket_converted: impl FnOnce(),
    ) -> Result<Self, DxgiPrintContextError> {
        Self::new_observing(device, options, job_name, None, None, ticket_converted)
    }

    /// [`DxgiPrintContext::new`], with the print control embedding fonts as `font_subset` asks
    /// instead of as [`font_subset_for`] chooses for the printer's driver.
    pub fn with_font_subset(
        device: &PrinterDevice,
        options: &PrintTicket,
        job_name: &OsStr,
        font_subset: Option<D2D1_PRINT_FONT_SUBSET_MODE>,
    ) -> Result<Self, DxgiPrintContextError> {
        Self::new_observing(device, options, job_name, font_subset, None, || {})
    }

    pub(super) fn new_observing(
        device: &PrinterDevice,
        options: &PrintTicket,
        job_name: &OsStr,
        font_subset: Option<D2D1_PRINT_FONT_SUBSET_MODE>,
        observe: Option<StatusObserver>,
        ticket_converted: impl FnOnce(),
    ) -> Result<Self, DxgiPrintContextError> {
        // Initialize COM before calling any COM functions.
        let _com_initializer = ComInitializer::new();
        unsafe {
            let dev_mode = options
                .to_dev_mode(device)
                .map_err(DxgiPrintContextError::PrintTicketError)?;
            let dpi = resolution(&*(dev_mode.as_ptr() as *const DEVMODEW));
            ticket_converted();
            let xps_driver = device.is_xps_driver().ok();
            let font_subset = font_subset.unwrap_or_else(|| font_subset_for(xps_driver));
            let mut d3d_device: Option<ID3D11Device> = None;
            let mut d3d_context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(ptr::addr_of_mut!(d3d_device)),
                None,
                Some(ptr::addr_of_mut!(d3d_context)),
            )
            .map_err(DxgiPrintContextError::InitializeDirectX)?;
            let d3d_device = d3d_device.ok_or(DxgiPrintContextError::InitializeDirectX(
                windows::core::Error::from_hresult(E_UNEXPECTED),
            ))?;
            let d3d_context = d3d_context.ok_or(DxgiPrintContextError::InitializeDirectX(
                windows::core::Error::from_hresult(E_UNEXPECTED),
            ))?;
            let dxgi_device = d3d_device
                .cast::<IDXGIDevice>()
                .map_err(DxgiPrintContextError::InitializeDirectX)?;

            let d2d_factory_options = D2D1_FACTORY_OPTIONS::default();
            // Windows.Data.Pdf renders a page on several worker threads that share this
            // device context. A single-threaded factory has no locking, so they race inside
            // d2d1.dll (access violations reading near null or calling freed memory).
            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, Some(&d2d_factory_options))
                    .map_err(DxgiPrintContextError::InitializeDirectX)?;

            let d2d_device = d2d_factory
                .CreateDevice(&dxgi_device)
                .map_err(DxgiPrintContextError::InitializeDirectX)?;
            let d2d_context = d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .map_err(DxgiPrintContextError::InitializeDirectX)?;
            d2d_context.SetDpi(dpi.0 as f32, dpi.1 as f32);

            let wic_factory: IWICImagingFactory2 =
                CoCreateInstance(&CLSID_WICImagingFactory2, None, CLSCTX_ALL)
                    .map_err(DxgiPrintContextError::InitializeDirectX)?;

            let (document_target_factory, document_target) =
                package_target(device.os_name(), job_name, options.get_xml())?;
            let print_control_options = D2D1_PRINT_CONTROL_PROPERTIES {
                rasterDPI: raster_dpi_for(dpi, xps_driver) as f32,
                fontSubset: font_subset,
                ..Default::default()
            };
            let print_control = d2d_device
                .CreatePrintControl(
                    &wic_factory,
                    &document_target,
                    Some(ptr::addr_of!(print_control_options)),
                )
                .map_err(DxgiPrintContextError::FailedToStartJob)?;

            let completion_source = match observe {
                Some(observe) => PrintCompletionSource::with_observer(Some(observe)),
                None => PrintCompletionSource::new(),
            }
            .map_err(DxgiPrintContextError::FailedToCreateEvent)?;
            let completion_waiter = completion_source.waiter();
            let completion_source: IPrintDocumentPackageStatusEvent = completion_source.into();
            let cpc: IConnectionPointContainer = document_target
                .cast()
                .map_err(DxgiPrintContextError::FailedToCreateEvent)?;
            let status_connection = cpc
                .FindConnectionPoint(&IPrintDocumentPackageStatusEvent::IID)
                .map_err(DxgiPrintContextError::FailedToCreateEvent)?;
            let status_cookie = status_connection
                .Advise(&completion_source)
                .map_err(DxgiPrintContextError::FailedToCreateEvent)?;

            Ok(Self {
                d3d_device,
                d3d_context,
                dxgi_device,
                d2d_factory,
                d2d_device,
                d2d_context,
                wic_factory,
                document_target_factory,
                document_target,
                print_control,
                completion_waiter,
                dpi,
                xps_driver,
                font_subset,
                status_connection,
                status_cookie,
                completed: false,
                _com_initializer,
            })
        }
    }

    /// Close the print context and wait for the completion of the print job.
    pub fn close_and_wait(mut self) -> Result<(), DxgiPrintContextError> {
        unsafe {
            self.print_control
                .Close()
                .map(|_| ())
                .map_err(DxgiPrintContextError::FailedToClosePrintControl)?;
        }
        self.completion_waiter
            .wait()
            .map_err(DxgiPrintContextError::CompletionFailed)?;
        self.completed = true;
        Ok(())
    }
}

impl Drop for DxgiPrintContext {
    fn drop(&mut self) {
        unsafe {
            // A render/Close/terminal error must not leave an incomplete job behind. Cancel
            // is best effort: report the original failure so callers do not assume success.
            if !self.completed {
                let _ = self.document_target.Cancel();
            }
            // Release the event sink while the COM apartment is still initialized.
            let _ = self.status_connection.Unadvise(self.status_cookie);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        font_subset_for, package_target, raster_dpi_for, resolution, DxgiPrintContext,
        DxgiPrintContextError, DEFAULT_DPI,
    };
    use crate::{test_utils::null_device, ticket::PrintTicket, utils::com::ComInitializer};
    use std::cell::Cell;
    use std::ffi::OsStr;
    use windows::Win32::Graphics::Direct2D::{
        D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT, D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE,
    };
    use windows::Win32::Graphics::Gdi::{DEVMODEW, DMRES_HIGH, DM_PRINTQUALITY, DM_YRESOLUTION};

    #[test]
    fn a_driver_that_does_not_render_xps_gets_each_page_its_own_fonts() {
        assert_eq!(
            font_subset_for(Some(false)),
            D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE
        );
        assert_eq!(font_subset_for(None), D2D1_PRINT_FONT_SUBSET_MODE_EACHPAGE);
        assert_eq!(
            font_subset_for(Some(true)),
            D2D1_PRINT_FONT_SUBSET_MODE_DEFAULT
        );
    }

    #[test]
    fn a_driver_that_does_not_render_xps_rasterizes_at_most_at_300_dpi() {
        assert_eq!(raster_dpi_for((600, 600), Some(false)), 300);
        assert_eq!(raster_dpi_for((600, 1200), None), 300);
        assert_eq!(raster_dpi_for((200, 150), Some(false)), 200);
        assert_eq!(raster_dpi_for((600, 1200), Some(true)), 1200);
    }

    #[test]
    fn ticket_hook_runs_once_when_the_ticket_converts() {
        let device = null_device::thread_local();
        let calls = Cell::new(0);
        let context = DxgiPrintContext::new_with_ticket_hook(
            &device,
            &PrintTicket::default(),
            OsStr::new("ticket hook test"),
            || calls.set(calls.get() + 1),
        )
        .unwrap();
        assert_eq!(calls.get(), 1);
        drop(context);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_queue_without_a_package_target_is_told_from_a_job_that_failed() {
        let device = null_device::thread_local();
        let _com = ComInitializer::new();
        let ticket = PrintTicket::default();
        let job = OsStr::new("package target test");
        let (_, target) = package_target(device.os_name(), job, ticket.get_xml()).unwrap();
        let _ = unsafe { target.Cancel() };
        let missing = package_target(
            OsStr::new("winprint has no queue of this name"),
            job,
            ticket.get_xml(),
        );
        assert!(
            matches!(missing, Err(DxgiPrintContextError::NoPackageTarget(_))),
            "{:?}",
            missing.err()
        );
    }

    #[test]
    fn ticket_hook_is_not_called_when_the_conversion_fails() {
        let device = null_device::thread_local();
        let calls = Cell::new(0);
        let result = DxgiPrintContext::new_with_ticket_hook(
            &device,
            &PrintTicket::from_xml("not a print ticket"),
            OsStr::new("ticket hook test"),
            || calls.set(calls.get() + 1),
        );
        assert!(matches!(
            result,
            Err(DxgiPrintContextError::PrintTicketError(_))
        ));
        assert_eq!(calls.get(), 0);
    }

    fn dev_mode(quality: Option<i16>, y: Option<i16>) -> DEVMODEW {
        let mut dev_mode = DEVMODEW::default();
        if let Some(quality) = quality {
            dev_mode.dmFields |= DM_PRINTQUALITY;
            dev_mode.Anonymous1.Anonymous1.dmPrintQuality = quality;
        }
        if let Some(y) = y {
            dev_mode.dmFields |= DM_YRESOLUTION;
            dev_mode.dmYResolution = y;
        }
        dev_mode
    }

    #[test]
    fn the_resolution_comes_from_the_dev_mode_and_never_from_a_quality_level() {
        assert_eq!(resolution(&dev_mode(Some(600), Some(1200))), (600, 1200));
        assert_eq!(resolution(&dev_mode(Some(300), None)), (300, 300));
        assert_eq!(resolution(&dev_mode(None, Some(360))), (360, 360));
        // `DMRES_HIGH` (-4) is a quality level, not a resolution.
        assert_eq!(
            resolution(&dev_mode(Some(DMRES_HIGH as i16), Some(600))),
            (600, 600)
        );
        assert_eq!(
            resolution(&dev_mode(Some(DMRES_HIGH as i16), None)),
            (DEFAULT_DPI, DEFAULT_DPI)
        );
        assert_eq!(
            resolution(&dev_mode(None, None)),
            (DEFAULT_DPI, DEFAULT_DPI)
        );
    }
}
