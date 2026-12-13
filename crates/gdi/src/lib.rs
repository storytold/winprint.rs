//! Safe Windows driver settings, printable geometry and RGB/GDI transport.
//! Callers own ICC conversion and page composition; this crate draws their pixels and strokes.
// SPDX-License-Identifier: MIT OR Apache-2.0
// Derived from Moiztermind's PhotoCraft printing proposal (#3013), with qualification fixes.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;

use std::fmt;

/// Why a printing call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintError {
    /// Not on Windows.
    Unsupported,
    /// Bad input (an unknown printer, a malformed DEVMODE, an empty image).
    Invalid(String),
    /// A Win32 call failed.
    System(String),
}

impl fmt::Display for PrintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrintError::Unsupported => f.write_str("printing to a printer needs Windows here"),
            PrintError::Invalid(m) | PrintError::System(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for PrintError {}

pub type Result<T> = std::result::Result<T, PrintError>;

/// One installed printer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Printer {
    pub name: String,
    pub default: bool,
}

/// A printer driver's settings (a Win32 DEVMODEW with the driver's private part), as bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevMode(Vec<u8>);

/// Offsets inside DEVMODEW: `dmSize` and `dmDriverExtra` follow the 32-wchar device name and
/// two version words.
const DM_SIZE_AT: usize = 68;
const DM_EXTRA_AT: usize = 70;
/// The smallest public part of a DEVMODEW: the members up to `dmFields`.
const DM_MIN: usize = 76;
/// Larger blobs are not driver settings.
const DM_MAX: usize = 1 << 20;

impl DevMode {
    /// Validates driver settings bytes: the header's own sizes must add up to the length.
    pub fn from_bytes(b: Vec<u8>) -> Result<Self> {
        let word = |at: usize| {
            b.get(at..at + 2)
                .map(|w| usize::from(u16::from_le_bytes([w[0], w[1]])))
        };
        let (Some(size), Some(extra)) = (word(DM_SIZE_AT), word(DM_EXTRA_AT)) else {
            return Err(PrintError::Invalid("printer settings are too short".into()));
        };
        if b.len() > DM_MAX || size < DM_MIN || size.checked_add(extra) != Some(b.len()) {
            return Err(PrintError::Invalid(
                "printer settings are damaged; choose Print Settings again".into(),
            ));
        }
        Ok(DevMode(b))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The settings a spooler buffer holds at `offset` (where its `pDevMode` points, from the
    /// buffer's start), as many bytes as their own `dmSize` and `dmDriverExtra` say. `None` when
    /// that runs past the buffer or the settings fail [`DevMode::from_bytes`].
    #[cfg(any(windows, test))]
    pub(crate) fn in_buffer(buf: &[u8], offset: usize) -> Option<Self> {
        let word = |at: usize| {
            let at = offset.checked_add(at)?;
            buf.get(at..at.checked_add(2)?)
                .map(|w| usize::from(u16::from_le_bytes([w[0], w[1]])))
        };
        let len = word(DM_SIZE_AT)?.checked_add(word(DM_EXTRA_AT)?)?;
        let bytes = buf.get(offset..offset.checked_add(len)?)?;
        DevMode::from_bytes(bytes.to_vec()).ok()
    }

    /// The byte range of the public member at `at`, two bytes long, when the settings' own
    /// `dmSize` covers it. An older DEVMODEW ends earlier, and its driver's private part starts
    /// where the later members would be.
    #[cfg(any(windows, test))]
    fn public_word(&self, at: usize) -> Option<std::ops::Range<usize>> {
        let size = self
            .0
            .get(DM_SIZE_AT..DM_SIZE_AT + 2)
            .map(|w| usize::from(u16::from_le_bytes([w[0], w[1]])))?;
        (at + 2 <= size.min(self.0.len())).then_some(at..at + 2)
    }

    /// The application emits every copy as a page. Disable driver copies/collation too,
    /// preserving the driver's private settings and all other public fields. A member the
    /// settings are too old to have loses its `dmFields` flag instead.
    #[cfg(any(windows, test))]
    pub(crate) fn for_manual_copies(&self) -> Result<Self> {
        let invalid = || PrintError::Invalid("printer settings are too short".into());
        let mut fields = self
            .0
            .get(72..76)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(u32::from_le_bytes)
            .ok_or_else(invalid)?;
        let mut bytes = self.0.clone();
        // DM_COPIES with dmCopies 1, DM_COLLATE with dmCollate DMCOLLATE_FALSE.
        for (flag, at, value) in [(0x100u32, 86, 1i16), (0x8000, 100, 0)] {
            match self.public_word(at) {
                Some(range) => {
                    fields |= flag;
                    bytes
                        .get_mut(range)
                        .ok_or_else(invalid)?
                        .copy_from_slice(&value.to_le_bytes());
                }
                None => fields &= !flag,
            }
        }
        bytes
            .get_mut(72..76)
            .ok_or_else(invalid)?
            .copy_from_slice(&fields.to_le_bytes());
        Ok(Self(bytes))
    }

    #[cfg(any(windows, test))]
    pub(crate) fn has_manual_copies(&self) -> bool {
        let fields = self
            .0
            .get(72..76)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(u32::from_le_bytes);
        // dmFields identifies valid fields. A driver without hardware copies/collation may
        // clear their flags and return unspecified values; those cannot multiply our pages,
        // and neither can a member past `dmSize`, which these settings do not have.
        let is = |at: usize, value: i16| {
            self.public_word(at)
                .is_none_or(|r| self.0.get(r) == Some(value.to_le_bytes().as_slice()))
        };
        fields.is_some_and(|f| (f & 0x100 == 0 || is(86, 1)) && (f & 0x8000 == 0 || is(100, 0)))
    }

    /// Hex, for JSON parameters and remembered print settings.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn from_hex(s: &str) -> Result<Self> {
        if !s.len().is_multiple_of(2) || s.len() > DM_MAX * 2 {
            return Err(PrintError::Invalid(
                "printer settings are damaged; choose Print Settings again".into(),
            ));
        }
        let bytes: Option<Vec<u8>> = (0..s.len())
            .step_by(2)
            .map(|i| s.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .collect();
        Self::from_bytes(bytes.ok_or_else(|| {
            PrintError::Invalid("printer settings are damaged; choose Print Settings again".into())
        })?)
    }
}

/// What a printer will print on with given settings. Points (1/72 in), origin top-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Page {
    /// The whole sheet.
    pub paper: (f64, f64),
    /// The area the printer can reach: (x, y, width, height).
    pub printable: (f64, f64, f64, f64),
    /// Device resolution (dots per inch).
    pub dpi: (u32, u32),
}

/// An 8-bit RGB image, rows top to bottom, `width * 3` bytes each.
pub struct RgbImage<'a> {
    pub width: u32,
    pub height: u32,
    pub data: &'a [u8],
}

/// A vector shape in points from the sheet's top-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    /// A straight line.
    Line { from: (f64, f64), to: (f64, f64) },
    /// An unfilled ellipse, (left, top, width, height).
    Ellipse { bounds: (f64, f64, f64, f64) },
}

/// A caller-composed vector stroke. No document layout or print-mark policy lives here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Primitive {
    pub shape: Shape,
    /// Stroke width in points.
    pub width: f64,
    /// RGB color (GDI COLORREF).
    pub color: [u8; 3],
}

impl Primitive {
    fn valid(&self) -> bool {
        if !self.width.is_finite() || self.width <= 0.0 || self.width > 72.0 {
            return false;
        }
        match self.shape {
            Shape::Line {
                from: (x, y),
                to: (u, v),
            } => [x, y, u, v].iter().all(|v| v.is_finite()),
            Shape::Ellipse {
                bounds: (x, y, w, h),
            } => [x, y, w, h].iter().all(|v| v.is_finite()) && w > 0.0 && h > 0.0,
        }
    }
}

/// One print job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorPolicy {
    /// The driver applies its color settings to the RGB image.
    DriverManaged,
    /// The caller has converted the pixels into the printer's RGB space.
    ApplicationManaged,
    /// The caller deliberately requests no DC color correction.
    Unmanaged,
}

/// One print job.
pub struct Job<'a> {
    pub printer: &'a str,
    pub settings: Option<&'a DevMode>,
    /// The name in the print queue.
    pub title: &'a str,
    /// Print to this file instead of the device (drivers that write files, and tests).
    pub output_file: Option<&'a str>,
    pub copies: u32,
    pub color_policy: ColorPolicy,
    pub primitives: &'a [Primitive],
}

/// Where a job went: the image box in device pixels and the device resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Printed {
    pub device_rect: (i32, i32, i32, i32),
    pub dpi: (u32, u32),
}

/// Maps an image box in points (origin top-left of the sheet) to device pixels (origin at the
/// printable area's corner, as GDI draws).
pub fn device_rect(page: &Page, rect: (f64, f64, f64, f64)) -> (i32, i32, i32, i32) {
    let (dx, dy) = (f64::from(page.dpi.0) / 72.0, f64::from(page.dpi.1) / 72.0);
    let px = |v: f64| {
        if v.is_finite() {
            v.round().clamp(-1e8, 1e8) as i32
        } else {
            0
        }
    };
    let (x, y, w, h) = rect;
    (
        px((x - page.printable.0) * dx),
        px((y - page.printable.1) * dy),
        px(w * dx),
        px(h * dy),
    )
}

/// The printers installed for this user, the default first.
pub fn printers() -> Result<Vec<Printer>> {
    #[cfg(windows)]
    {
        let mut v = windows::printers()?;
        v.sort_by(|a, b| {
            b.default
                .cmp(&a.default)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(v)
    }
    #[cfg(not(windows))]
    Err(PrintError::Unsupported)
}

/// The default printer's name.
pub fn default_printer() -> Result<Option<String>> {
    #[cfg(windows)]
    {
        windows::default_printer()
    }
    #[cfg(not(windows))]
    Err(PrintError::Unsupported)
}

/// A printer's settings as its driver starts them.
pub fn default_settings(printer: &str) -> Result<DevMode> {
    #[cfg(windows)]
    {
        windows::properties(printer, None, None, false)?
            .ok_or_else(|| PrintError::System("the printer driver gave no settings".into()))
    }
    #[cfg(not(windows))]
    {
        let _ = printer;
        Err(PrintError::Unsupported)
    }
}

/// The signed-in user's own settings for `printer`: what they saved in its Printing Preferences
/// (GetPrinter level 9), settled by the driver, else the printer's defaults. Programs such as
/// Acrobat print with these; the printer's Printing Defaults can hold another stock, darkness
/// or cutter setting. Level 9 is only served to an interactive session.
pub fn user_settings(printer: &str) -> Result<DevMode> {
    #[cfg(windows)]
    {
        windows::user_settings(printer)
    }
    #[cfg(not(windows))]
    {
        let _ = printer;
        Err(PrintError::Unsupported)
    }
}

/// Shows the driver's Print Settings dialog (modal; `parent` is a window handle). `None` when
/// the user cancels.
pub fn settings_dialog(
    printer: &str,
    current: Option<&DevMode>,
    parent: Option<isize>,
) -> Result<Option<DevMode>> {
    #[cfg(windows)]
    {
        windows::properties(printer, current, parent, true)
    }
    #[cfg(not(windows))]
    {
        let _ = (printer, current, parent);
        Err(PrintError::Unsupported)
    }
}

/// The sheet and printable area for `printer` with `settings`.
pub fn page(printer: &str, settings: Option<&DevMode>) -> Result<Page> {
    #[cfg(windows)]
    {
        windows::page(printer, settings)
    }
    #[cfg(not(windows))]
    {
        let _ = (printer, settings);
        Err(PrintError::Unsupported)
    }
}

/// Prints `image` into `rect` (points, origin top-left of the sheet), `job.copies` pages.
pub fn print(job: &Job<'_>, image: &RgbImage<'_>, rect: (f64, f64, f64, f64)) -> Result<Printed> {
    print_pages(job, &[(image, rect)])
}

/// One page of a [`print_pages`] job: the picture and where it goes on the sheet (points, origin
/// top-left: x, y, width, height).
pub type PagePicture<'a, 'b> = (&'a RgbImage<'b>, (f64, f64, f64, f64));

/// The most pages one [`print_pages`] job takes.
pub const MAX_PAGES: usize = 10_000;

/// Prints each `(image, rect)` as one page of a single job (rect in points, origin top-left of the
/// sheet), the whole set `job.copies` times. When the job prints more than one copy, each page's
/// image is converted for the printer once and reused for every copy, up to 256 MiB of converted
/// pages; pages past that are converted again for each copy. An image whose pixels are exactly the device pixels
/// of its rect (rendered at the printer's resolution) is copied pixel for pixel; a scaled one is
/// resampled with halftoning. Copying matters on thermal label printers: their drivers dither
/// any grey, and resampling a black-and-white picture makes greys at every edge.
pub fn print_pages(job: &Job<'_>, pages: &[PagePicture<'_, '_>]) -> Result<Printed> {
    if pages.is_empty() || pages.len() > MAX_PAGES {
        return Err(PrintError::Invalid("nothing to print".into()));
    }
    let mut total = 0usize;
    for (image, rect) in pages {
        let row = (image.width as usize)
            .checked_mul(3)
            .ok_or_else(|| PrintError::Invalid("image too large".into()))?;
        if image.width == 0
            || image.height == 0
            || row.checked_mul(image.height as usize) != Some(image.data.len())
        {
            return Err(PrintError::Invalid("nothing to print".into()));
        }
        if ![rect.0, rect.1, rect.2, rect.3]
            .iter()
            .all(|v| v.is_finite())
            || !(rect.2 > 0.0 && rect.3 > 0.0)
        {
            return Err(PrintError::Invalid("the print size is empty".into()));
        }
        total = total.saturating_add(image.data.len());
    }
    if total > 512 * 1024 * 1024
        || job.primitives.len() > 10_000
        || job.primitives.iter().any(|p| !p.valid())
    {
        return Err(PrintError::Invalid(
            "print image or vector strokes exceed supported limits".into(),
        ));
    }
    #[cfg(windows)]
    {
        windows::print(job, pages)
    }
    #[cfg(not(windows))]
    {
        let _ = job;
        Err(PrintError::Unsupported)
    }
}

/// One sheet for [`print_postscript`].
#[derive(Clone, Copy, Debug)]
pub struct PostScriptSheet<'a> {
    /// The sheet as one Encapsulated PostScript file in points from its own lower-left corner,
    /// as Ghostscript's `eps2write` writes it: plain text starting with a `%!PS-Adobe-… EPSF-…`
    /// line and a `%%BoundingBox` (not a DOS EPS with a binary preview header), at most
    /// [`MAX_EPS_BYTES`]. `showpage` in it is ignored.
    pub eps: &'a [u8],
    /// The sheet's width and height in points.
    pub size: (f64, f64),
    /// Where it is drawn: (x, y, width, height) in points from the paper's top-left corner.
    pub rect: (f64, f64, f64, f64),
}

/// The most bytes one [`PostScriptSheet`]'s EPS may have.
pub const MAX_EPS_BYTES: usize = 256 * 1024 * 1024;

/// The most bytes of EPS one [`print_postscript`] job may have, all sheets together.
pub const MAX_POSTSCRIPT_JOB_BYTES: usize = 1024 * 1024 * 1024;

/// A PostScript job. The driver applies `settings` as they are (paper, orientation, copies,
/// collation, two-sided, finishing): it makes the copies, so a two-sided job's copies each start
/// on a new sheet.
#[derive(Clone, Copy, Debug)]
pub struct PostScriptJob<'a> {
    pub printer: &'a str,
    pub settings: Option<&'a DevMode>,
    /// The name in the print queue.
    pub title: &'a str,
    /// Print to this file instead of the device (drivers that write files, and tests).
    pub output_file: Option<&'a str>,
}

/// Whether `printer`'s driver passes PostScript through to the printer
/// (`POSTSCRIPT_PASSTHROUGH`): Windows' PostScript driver (PScript5) and drivers built on it do.
pub fn postscript_passthrough(printer: &str, settings: Option<&DevMode>) -> Result<bool> {
    #[cfg(windows)]
    {
        windows::postscript_passthrough(printer, settings)
    }
    #[cfg(not(windows))]
    {
        let _ = (printer, settings);
        Err(PrintError::Unsupported)
    }
}

/// Prints each sheet's EPS, one page per sheet, through a PostScript driver: the document's
/// colours (CMYK, spot colours, overprint) reach the printer as they are, where a GDI or XPS
/// page would be RGB. `progress` hears each sheet once the driver has taken it.
///
/// The EPS is passed to the driver as it is, so it must come from a source the caller trusts to
/// print; this only checks that each sheet is one EPS file with a bounding box and within
/// [`MAX_EPS_BYTES`], and the whole job within [`MAX_POSTSCRIPT_JOB_BYTES`] and [`MAX_PAGES`].
pub fn print_postscript(
    job: &PostScriptJob<'_>,
    sheets: &[PostScriptSheet<'_>],
    progress: &mut dyn FnMut(usize),
) -> Result<()> {
    if sheets.is_empty() || sheets.len() > MAX_PAGES {
        return Err(PrintError::Invalid("nothing to print".into()));
    }
    let finite = |v: &[f64]| v.iter().all(|v| v.is_finite());
    if sheets.iter().any(|s| {
        s.eps.is_empty()
            || !finite(&[s.size.0, s.size.1, s.rect.0, s.rect.1, s.rect.2, s.rect.3])
            || !(s.size.0 > 0.0 && s.size.1 > 0.0 && s.rect.2 > 0.0 && s.rect.3 > 0.0)
    }) {
        return Err(PrintError::Invalid(
            "a sheet is empty or has no size".into(),
        ));
    }
    let mut total = 0usize;
    for sheet in sheets {
        check_eps(sheet.eps)?;
        total = total.saturating_add(sheet.eps.len());
    }
    if total > MAX_POSTSCRIPT_JOB_BYTES {
        return Err(PrintError::Invalid(
            "the PostScript job is larger than supported".into(),
        ));
    }
    #[cfg(windows)]
    {
        windows::print_postscript(job, sheets, progress)
    }
    #[cfg(not(windows))]
    {
        let _ = (job, progress);
        Err(PrintError::Unsupported)
    }
}

/// Checks that `eps` is one plain EPS file of at most [`MAX_EPS_BYTES`]: an `EPSF` header line,
/// a well-formed `%%BoundingBox` (in the header, or at the end when the header says `(atend)`),
/// and no second PostScript file after it except inside `%%BeginDocument`/`%%EndDocument`.
pub(crate) fn check_eps(eps: &[u8]) -> Result<()> {
    let invalid = |why: &str| Err(PrintError::Invalid(format!("a sheet's EPS {why}")));
    if eps.len() > MAX_EPS_BYTES {
        return invalid("is larger than supported");
    }
    let mut lines = eps
        .split(|&b| b == b'\n' || b == b'\r')
        .filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    if !(first.starts_with(b"%!PS-Adobe-") && first.windows(6).any(|w| w == b" EPSF-")) {
        return invalid("does not start with an EPSF header line");
    }
    let mut bbox: Option<&[u8]> = None;
    let mut in_header = true;
    let mut depth = 0usize;
    for line in lines {
        if in_header {
            if !line.starts_with(b"%") || line.starts_with(b"%%EndComments") {
                in_header = false;
            } else if bbox.is_none()
                && let Some(value) = line.strip_prefix(b"%%BoundingBox:")
            {
                bbox = Some(value);
            }
        }
        if line.starts_with(b"%%BeginDocument") {
            depth += 1;
        } else if line.starts_with(b"%%EndDocument") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && line.starts_with(b"%!") {
            return invalid("holds more than one PostScript file");
        } else if !in_header
            && depth == 0
            && bbox.is_some_and(|b| b.trim_ascii() == b"(atend)")
            && let Some(value) = line.strip_prefix(b"%%BoundingBox:")
        {
            bbox = Some(value);
        }
    }
    let numbers: Vec<f64> = bbox
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(|b| b.split_ascii_whitespace().map(str::parse).collect())
        .and_then(|n: std::result::Result<Vec<f64>, _>| n.ok())
        .unwrap_or_default();
    match numbers[..] {
        [llx, lly, urx, ury] if finite_box(llx, lly, urx, ury) => Ok(()),
        _ => invalid("has no bounding box"),
    }
}

fn finite_box(llx: f64, lly: f64, urx: f64, ury: f64) -> bool {
    [llx, lly, urx, ury].iter().all(|v| v.is_finite()) && urx > llx && ury > lly
}

/// The `ExtEscape` codes (wingdi.h) [`send_postscript`] uses.
#[cfg(any(windows, test))]
pub(crate) const QUERYESCSUPPORT: i32 = 8;
#[cfg(any(windows, test))]
pub(crate) const POSTSCRIPT_PASSTHROUGH: i32 = 4115;
/// The most PostScript bytes one `POSTSCRIPT_PASSTHROUGH` escape carries: its data starts with a
/// 16-bit byte count, so longer PostScript goes in chunks.
#[cfg(any(windows, test))]
pub(crate) const PASSTHROUGH_CHUNK: usize = 32 * 1024;

/// What [`send_postscript`] needs from a printer device context. The Win32 module implements it
/// on a real DC; the tests implement it with a fake driver.
#[cfg(any(windows, test))]
pub(crate) trait EscapeDevice {
    /// `ExtEscape` with no output buffer: the driver's result, > 0 for success.
    fn escape(&mut self, code: i32, input: &[u8]) -> i32;
    /// The page geometry of the DC.
    fn page(&self) -> Result<Page>;
    fn start_doc(&mut self, title: &str, output_file: Option<&str>) -> Result<()>;
    fn start_page(&mut self) -> Result<()>;
    fn end_page(&mut self) -> Result<()>;
    fn end_doc(&mut self) -> Result<()>;
    fn abort_doc(&mut self);
    /// The error for a failed escape, with the system's reason when it has one.
    fn escape_error(&self, what: &str) -> PrintError;
}

/// Whether the driver supports the escape `code` (`QUERYESCSUPPORT`).
#[cfg(any(windows, test))]
pub(crate) fn escape_supported(dc: &mut dyn EscapeDevice, code: i32) -> bool {
    dc.escape(QUERYESCSUPPORT, &code.to_le_bytes()) > 0
}

/// Sends `data` with `POSTSCRIPT_PASSTHROUGH` escapes of at most [`PASSTHROUGH_CHUNK`] bytes,
/// each led by its 16-bit little-endian byte count.
#[cfg(any(windows, test))]
pub(crate) fn pass_through(dc: &mut dyn EscapeDevice, data: &[u8]) -> Result<()> {
    let mut buffer = Vec::with_capacity(PASSTHROUGH_CHUNK + 2);
    for chunk in data.chunks(PASSTHROUGH_CHUNK) {
        let count = u16::try_from(chunk.len())
            .map_err(|_| PrintError::Invalid("a PostScript chunk is too long".into()))?;
        buffer.clear();
        buffer.extend_from_slice(&count.to_le_bytes());
        buffer.extend_from_slice(chunk);
        if dc.escape(POSTSCRIPT_PASSTHROUGH, &buffer) <= 0 {
            return Err(dc.escape_error("sending PostScript to the printer"));
        }
    }
    Ok(())
}

/// Prints `sheets` on `dc` as one document, one page per sheet, each sheet's EPS wrapped by
/// [`postscript_wrapper`]. Any failure after the document started aborts it, so no half page is
/// left in the spooler.
#[cfg(any(windows, test))]
pub(crate) fn send_postscript(
    dc: &mut dyn EscapeDevice,
    job: &PostScriptJob<'_>,
    sheets: &[PostScriptSheet<'_>],
    progress: &mut dyn FnMut(usize),
) -> Result<()> {
    if !escape_supported(dc, POSTSCRIPT_PASSTHROUGH) {
        return Err(PrintError::Invalid(format!(
            "the driver of “{}” does not take PostScript",
            job.printer
        )));
    }
    let page = dc.page()?;
    dc.start_doc(job.title, job.output_file)?;
    for (i, sheet) in sheets.iter().enumerate() {
        let (head, tail) = postscript_wrapper(&page, sheet);
        let sent = dc.start_page().and_then(|()| {
            for part in [head.as_bytes(), sheet.eps, tail.as_bytes()] {
                pass_through(dc, part)?;
            }
            dc.end_page()
        });
        if let Err(error) = sent {
            dc.abort_doc();
            return Err(error);
        }
        progress(i + 1);
    }
    dc.end_doc()
}

/// The PostScript before and after a sheet's EPS. The driver's user space at that point is
/// GDI's (device pixels from the printable corner, y down); the sheet goes to its box, y up, in
/// points, clipped to its edges. It runs on a dictionary stack of only the permanent
/// dictionaries — the driver's own (Pscript_WinNT_Compat's short names among them) are set aside
/// and put back after, since EPS procedures look some of the same names up — inside save and
/// restore, with whatever it leaves on the operand stack removed.
#[cfg(any(windows, test))]
pub(crate) fn postscript_wrapper(page: &Page, sheet: &PostScriptSheet<'_>) -> (String, String) {
    let (dx, dy) = (f64::from(page.dpi.0) / 72.0, f64::from(page.dpi.1) / 72.0);
    let (x, y, w, h) = sheet.rect;
    let left = (x - page.printable.0) * dx;
    let bottom = (y + h - page.printable.1) * dy;
    let (sx, sy) = (w / sheet.size.0 * dx, -h / sheet.size.1 * dy);
    let (sw, sh) = sheet.size;
    let head = format!(
        "\nuserdict /CraftSheet save put count userdict /CraftOps 3 -1 roll put\n\
         userdict /CraftBase /globaldict where {{pop 3}} {{2}} ifelse put userdict /CraftStack countdictstack array dictstack put\n\
         countdictstack CraftBase sub {{end}} repeat userdict begin /showpage {{}} def\n\
         0 setgray 0 setlinecap 1 setlinewidth 0 setlinejoin 10 setmiterlimit [] 0 setdash newpath\n\
         {left:.3} {bottom:.3} translate {sx:.6} {sy:.6} scale\n\
         0 0 moveto {sw:.3} 0 lineto {sw:.3} {sh:.3} lineto 0 {sh:.3} lineto closepath clip newpath\n\
         %%BeginDocument: sheet.eps\n"
    );
    let tail = "\n%%EndDocument\ncount CraftOps sub {pop} repeat countdictstack CraftBase sub {end} repeat\n\
                CraftStack CraftBase 1 index length CraftBase sub getinterval {begin} forall CraftSheet restore\n"
        .to_string();
    (head, tail)
}

/// Whether an image drawn at `device` (width, height in device pixels) needs no resampling.
pub fn is_device_size(image: &RgbImage<'_>, device: (i32, i32)) -> bool {
    i64::from(image.width) == i64::from(device.0) && i64::from(image.height) == i64::from(device.1)
}

/// The page indexes a job of `pages` pages prints, in order: the whole set once per copy
/// (collated), with `copies` clamped to 1..=999.
#[cfg(any(windows, test))]
pub(crate) fn job_order(copies: u32, pages: usize) -> impl Iterator<Item = usize> {
    (0..copies.clamp(1, 999)).flat_map(move |_| 0..pages)
}

/// The most bytes of converted pages a job with more than one copy keeps for its later copies.
#[cfg(windows)]
pub(crate) const KEPT_PAGES_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Each page's converted picture. A page is converted the first time the job prints it. When the
/// job prints more than one copy, the result is kept and reused for every later copy while the
/// kept pages' sizes add up to at most the budget; a page past it is converted again for each
/// copy. Otherwise only the page being printed is held.
#[cfg(any(windows, test))]
pub(crate) struct ConvertedPages<T> {
    slots: Vec<Option<T>>,
    /// How many bytes the kept pages may hold: 0 for a single-copy job.
    budget: usize,
    kept: usize,
    size: fn(&T) -> usize,
    /// The page held only while it prints.
    passing: Option<usize>,
}

#[cfg(any(windows, test))]
impl<T> ConvertedPages<T> {
    pub(crate) fn new(pages: usize, copies: u32, budget: usize, size: fn(&T) -> usize) -> Self {
        Self {
            slots: std::iter::repeat_with(|| None).take(pages).collect(),
            budget: if copies.clamp(1, 999) > 1 { budget } else { 0 },
            kept: 0,
            size,
            passing: None,
        }
    }

    /// Page `index`'s converted picture, converting it with `convert` when it has none yet.
    pub(crate) fn get<E>(
        &mut self,
        index: usize,
        convert: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<&T, E> {
        if let Some(passing) = self.passing
            && passing != index
        {
            self.passing = None;
            if let Some(slot) = self.slots.get_mut(passing) {
                *slot = None;
            }
        }
        if index >= self.slots.len() {
            self.slots.resize_with(index + 1, || None);
        }
        let slot = &mut self.slots[index];
        let value = match slot.take() {
            Some(value) => value,
            None => {
                let value = convert()?;
                match self.kept.checked_add((self.size)(&value)) {
                    Some(kept) if kept <= self.budget => self.kept = kept,
                    _ => self.passing = Some(index),
                }
                value
            }
        };
        Ok(slot.insert(value))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn devmode(size: u16, extra: u16) -> Vec<u8> {
        let mut b = vec![0u8; usize::from(size) + usize::from(extra)];
        b[DM_SIZE_AT..DM_SIZE_AT + 2].copy_from_slice(&size.to_le_bytes());
        b[DM_EXTRA_AT..DM_EXTRA_AT + 2].copy_from_slice(&extra.to_le_bytes());
        b
    }

    #[test]
    fn devmode_checks_its_own_sizes_and_round_trips_hex() {
        let d = DevMode::from_bytes(devmode(220, 1200)).unwrap();
        assert_eq!(DevMode::from_hex(&d.to_hex()).unwrap(), d);
        // An older, shorter DEVMODEW is settings as long as its public part reaches `dmFields`.
        for short in [devmode(76, 0), devmode(76, 40), devmode(100, 0)] {
            let d = DevMode::from_bytes(short).unwrap();
            assert_eq!(DevMode::from_hex(&d.to_hex()).unwrap(), d);
        }
        for bad in [vec![], vec![0; 40], devmode(75, 0), devmode(74, 40), {
            let mut b = devmode(220, 10);
            b.pop();
            b
        }] {
            assert!(DevMode::from_bytes(bad).is_err());
        }
        for bad in ["", "abc", "zz", &"00".repeat(300)] {
            assert!(DevMode::from_hex(bad).is_err(), "{bad}");
        }
    }

    /// The user's settings as GetPrinter level 9 returns them: a PRINTER_INFO_9W whose
    /// `pDevMode` points further into the same buffer.
    #[test]
    fn settings_are_read_from_a_spooler_buffer_only_within_it() {
        let settings = devmode(220, 1200);
        let mut buf = vec![0xa5u8; 8];
        buf.extend_from_slice(&settings);
        assert_eq!(
            DevMode::in_buffer(&buf, 8),
            Some(DevMode::from_bytes(settings.clone()).unwrap())
        );
        // A driver's private part past the end of the buffer, or an offset past it.
        assert_eq!(DevMode::in_buffer(&buf[..buf.len() - 1], 8), None);
        assert_eq!(DevMode::in_buffer(&buf, buf.len()), None);
        assert_eq!(DevMode::in_buffer(&buf, usize::MAX), None);
        // An empty buffer, and settings whose own sizes are too small to be settings.
        assert_eq!(DevMode::in_buffer(&[], 0), None);
        let mut short = vec![0u8; 8];
        short.extend_from_slice(&devmode(75, 0));
        assert_eq!(DevMode::in_buffer(&short, 8), None);
        let mut older = vec![0u8; 8];
        older.extend_from_slice(&devmode(76, 24));
        assert_eq!(
            DevMode::in_buffer(&older, 8).map(|d| d.as_bytes().len()),
            Some(100)
        );
        // The largest private part a header can describe is read whole, and nothing after it.
        let mut big = devmode(220, u16::MAX);
        big.extend_from_slice(&[0xa5; 16]);
        assert_eq!(
            DevMode::in_buffer(&big, 0).map(|d| d.as_bytes().len()),
            Some(220 + usize::from(u16::MAX))
        );
    }

    #[test]
    fn manual_copies_disable_driver_multiplication_without_losing_private_settings() {
        let mut bytes = devmode(220, 32);
        bytes[72..76].copy_from_slice(&0x8100u32.to_le_bytes());
        bytes[86..88].copy_from_slice(&7i16.to_le_bytes());
        bytes[100..102].copy_from_slice(&1i16.to_le_bytes());
        bytes[220..].fill(0x5a);
        let original = DevMode::from_bytes(bytes).unwrap();
        let normalized = original.for_manual_copies().unwrap();
        assert!(normalized.has_manual_copies());
        assert!(!original.has_manual_copies());
        assert_eq!(&normalized.as_bytes()[220..], &original.as_bytes()[220..]);
        assert_eq!(normalized.for_manual_copies().unwrap(), normalized);
        let mut ignored = normalized.as_bytes().to_vec();
        ignored[72..76].copy_from_slice(&0u32.to_le_bytes());
        ignored[86..88].copy_from_slice(&0i16.to_le_bytes());
        ignored[100..102].copy_from_slice(&1i16.to_le_bytes());
        assert!(
            DevMode::from_bytes(ignored.clone())
                .unwrap()
                .has_manual_copies(),
            "drivers may omit unsupported copy/collation fields"
        );
        ignored[72..76].copy_from_slice(&0x8100u32.to_le_bytes());
        assert!(
            !DevMode::from_bytes(ignored).unwrap().has_manual_copies(),
            "active driver fields must retain our copy policy"
        );
    }

    /// An older DEVMODEW ends before `dmCopies` or `dmCollate`; the bytes where those members
    /// would be belong to the driver's private part.
    #[test]
    fn manual_copies_leave_a_short_devmode_private_part_alone() {
        for (size, copies_in_public_part) in [(76u16, false), (88, true), (100, true)] {
            let mut bytes = devmode(size, 32);
            bytes[72..76].copy_from_slice(&0x8100u32.to_le_bytes());
            if copies_in_public_part {
                bytes[86..88].copy_from_slice(&7i16.to_le_bytes());
            }
            bytes[usize::from(size)..].fill(0x5a);
            let original = DevMode::from_bytes(bytes).unwrap();
            assert_eq!(
                original.has_manual_copies(),
                !copies_in_public_part,
                "{size}: only a dmCopies in the public part can multiply pages"
            );
            let normalized = original.for_manual_copies().unwrap();
            let b = normalized.as_bytes();
            assert_eq!(
                &b[usize::from(size)..],
                &original.as_bytes()[usize::from(size)..],
                "{size}: private part changed"
            );
            let fields = u32::from_le_bytes(b[72..76].try_into().unwrap());
            assert_eq!(
                fields & 0x8000,
                0,
                "{size}: dmCollate is not in the public part"
            );
            if copies_in_public_part {
                assert_eq!(fields & 0x100, 0x100, "{size}");
                assert_eq!(&b[86..88], &1i16.to_le_bytes(), "{size}");
            } else {
                assert_eq!(
                    fields & 0x100,
                    0,
                    "{size}: dmCopies is not in the public part"
                );
            }
            assert!(normalized.has_manual_copies(), "{size}");
            assert_eq!(normalized.for_manual_copies().unwrap(), normalized);
        }
    }

    #[test]
    fn only_a_picture_at_the_device_pixels_counts_as_device_size() {
        let data = vec![255u8; 4 * 2 * 3];
        let image = RgbImage {
            width: 4,
            height: 2,
            data: &data,
        };
        assert!(is_device_size(&image, (4, 2)));
        assert!(
            !is_device_size(&image, (4, 3))
                && !is_device_size(&image, (8, 4))
                && !is_device_size(&image, (-4, 2))
        );
    }

    #[test]
    fn a_multi_page_job_checks_every_page() {
        let job = Job {
            printer: "none",
            settings: None,
            title: "t",
            output_file: None,
            copies: 1,
            color_policy: ColorPolicy::Unmanaged,
            primitives: &[],
        };
        let good = vec![0u8; 2 * 2 * 3];
        let bad = vec![0u8; 5];
        let ok = RgbImage {
            width: 2,
            height: 2,
            data: &good,
        };
        let broken = RgbImage {
            width: 2,
            height: 2,
            data: &bad,
        };
        let rect = (0.0, 0.0, 72.0, 72.0);
        assert!(matches!(
            print_pages(&job, &[]),
            Err(PrintError::Invalid(_))
        ));
        assert!(matches!(
            print_pages(&job, &[(&ok, rect), (&broken, rect)]),
            Err(PrintError::Invalid(_))
        ));
        assert!(matches!(
            print_pages(&job, &[(&ok, (0.0, 0.0, 0.0, 72.0))]),
            Err(PrintError::Invalid(_))
        ));
    }

    /// Walks a job the way the Windows transport does, converting each page through
    /// [`ConvertedPages`], and returns the pages printed in order and the conversions made.
    fn run_job(copies: u32, pages: usize, budget: usize) -> (Vec<(usize, usize)>, Vec<usize>) {
        // Each converted page counts 100 bytes.
        let mut converted = ConvertedPages::new(pages, copies, budget, |_| 100);
        let mut conversions = Vec::new();
        let mut printed = Vec::new();
        for index in job_order(copies, pages) {
            let picture = converted
                .get(index, || {
                    conversions.push(index);
                    Ok::<_, PrintError>(index * 10)
                })
                .unwrap();
            printed.push((index, *picture));
        }
        (printed, conversions)
    }

    #[test]
    fn a_job_converts_each_page_once_and_reuses_it_for_every_copy() {
        let (printed, conversions) = run_job(3, 2, 1000);
        assert_eq!(
            conversions,
            [0, 1],
            "each page converted once for three copies"
        );
        assert_eq!(
            printed,
            [(0, 0), (1, 10), (0, 0), (1, 10), (0, 0), (1, 10)],
            "every copy prints the whole set, in order, with the same pictures"
        );
        let (printed, conversions) = run_job(1, 3, 1000);
        assert_eq!(conversions, [0, 1, 2]);
        assert_eq!(printed, [(0, 0), (1, 10), (2, 20)]);
        // 0 copies prints one; more than 999 prints 999, each page still converted once.
        assert_eq!(run_job(0, 2, 1000).0.len(), 2);
        let (printed, conversions) = run_job(5000, 2, 1000);
        assert_eq!((printed.len(), conversions.len()), (1998, 2));
    }

    #[test]
    fn pages_past_the_budget_are_converted_again_for_each_copy() {
        // Room for two of three pages: the third is converted for each copy, and prints the same.
        let (printed, conversions) = run_job(3, 3, 250);
        assert_eq!(conversions, [0, 1, 2, 2, 2]);
        assert_eq!(
            printed,
            [0, 10, 20, 0, 10, 20, 0, 10, 20]
                .into_iter()
                .enumerate()
                .map(|(i, p)| (i % 3, p))
                .collect::<Vec<_>>()
        );
        // A one-page job over the budget keeps its page while it prints copy after copy.
        assert_eq!(run_job(4, 1, 50).1, [0]);
    }

    #[test]
    fn a_single_copy_job_keeps_only_the_page_it_is_printing() {
        let mut converted = ConvertedPages::new(3, 1, usize::MAX, |_| 1);
        for index in 0..3 {
            converted.get(index, || Ok::<_, PrintError>(index)).unwrap();
            let held = converted.slots.iter().filter(|s| s.is_some()).count();
            assert_eq!(held, 1, "page {index}");
        }
        let mut converted = ConvertedPages::new(3, 2, usize::MAX, |_| 1);
        for index in 0..3 {
            converted.get(index, || Ok::<_, PrintError>(index)).unwrap();
        }
        assert!(converted.slots.iter().all(Option::is_some));
    }

    #[test]
    fn a_failed_conversion_is_returned_and_tried_again_on_the_next_copy() {
        let mut converted = ConvertedPages::new(1, 2, usize::MAX, |_| 1);
        assert!(
            converted
                .get(0, || Err::<u32, _>(PrintError::Invalid("x".into())))
                .is_err()
        );
        assert_eq!(converted.get(0, || Ok::<_, PrintError>(7)), Ok(&7));
        assert_eq!(converted.get(0, || Ok::<_, PrintError>(8)), Ok(&7));
    }

    #[test]
    fn a_postscript_sheet_lands_in_its_box_in_device_pixels() {
        // A5 centred on A4 at 600 dpi, 12 pt hard margins: the EPS's origin goes to the box's
        // lower-left corner in device pixels from the printable corner, y flipped.
        let page = Page {
            paper: (595.0, 842.0),
            printable: (12.0, 12.0, 571.0, 818.0),
            dpi: (600, 600),
        };
        let sheet = PostScriptSheet {
            eps: b"%!PS-Adobe-3.0 EPSF-3.0",
            size: (420.0, 595.0),
            rect: (87.5, 123.5, 420.0, 595.0),
        };
        let (head, tail) = postscript_wrapper(&page, &sheet);
        assert!(
            head.contains("629.167 5887.500 translate 8.333333 -8.333333 scale"),
            "{head}"
        );
        assert!(
            head.contains(
                "0 0 moveto 420.000 0 lineto 420.000 595.000 lineto 0 595.000 lineto closepath clip"
            ),
            "{head}"
        );
        assert!(
            head.contains(
                "countdictstack CraftBase sub {end} repeat userdict begin /showpage {} def"
            ),
            "{head}"
        );
        assert!(head.ends_with("%%BeginDocument: sheet.eps\n"));
        assert!(
            tail.ends_with("getinterval {begin} forall CraftSheet restore\n"),
            "{tail}"
        );
        // Half size: the scale halves, the corner stays.
        let half = PostScriptSheet {
            rect: (87.5, 123.5, 210.0, 297.5),
            ..sheet
        };
        assert!(
            postscript_wrapper(&page, &half)
                .0
                .contains("629.167 3408.333 translate 4.166667 -4.166667 scale")
        );
    }

    const EPS: &[u8] =
        b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 420 595\n%%EndComments\n0 0 moveto\n%%EOF\n";

    #[test]
    fn check_eps_takes_one_eps_with_a_bounding_box() {
        assert!(check_eps(EPS).is_ok());
        assert!(
            check_eps(b"%!PS-Adobe-3.0 EPSF-3.0\r\n%%BoundingBox: (atend)\r\nq\r\n%%Trailer\r\n%%BoundingBox: 1 2 3 4\r\n")
                .is_ok()
        );
        // A placed EPS inside the sheet is fine.
        assert!(
            check_eps(b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 1 1\n%%BeginDocument: x.eps\n%!PS-Adobe-3.0 EPSF-3.0\n%%EndDocument\n").is_ok()
        );
        for bad in [
            &b"%!PS-Adobe-3.0\n%%BoundingBox: 0 0 1 1\n"[..],
            b"\xC5\xD0\xD3\xC6 binary preview",
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%Title: x\n",
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 0 1\n",
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 a 1\n",
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: (atend)\n",
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%EndComments\n%%BoundingBox: 0 0 1 1\n",
            b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 1 1\nshowpage\n%!PS-Adobe-3.0\n",
        ] {
            assert!(
                matches!(check_eps(bad), Err(PrintError::Invalid(_))),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        let mut big = EPS.to_vec();
        big.resize(MAX_EPS_BYTES + 1, b' ');
        assert!(matches!(check_eps(&big), Err(PrintError::Invalid(_))));
    }

    /// A fake PostScript driver: it records what the transport does, and fails where told to.
    #[derive(Default)]
    struct FakeDriver {
        takes_postscript: bool,
        /// Fail the n-th `POSTSCRIPT_PASSTHROUGH` escape (0-based).
        fail_escape: Option<usize>,
        escapes: Vec<(i32, Vec<u8>)>,
        calls: Vec<&'static str>,
        /// The PostScript the driver received, the count words removed.
        received: Vec<u8>,
    }

    impl EscapeDevice for FakeDriver {
        fn escape(&mut self, code: i32, input: &[u8]) -> i32 {
            self.escapes.push((code, input.to_vec()));
            match code {
                QUERYESCSUPPORT => {
                    let asked = i32::from_le_bytes(input.try_into().unwrap());
                    i32::from(self.takes_postscript && asked == POSTSCRIPT_PASSTHROUGH)
                }
                POSTSCRIPT_PASSTHROUGH => {
                    let sent = self
                        .escapes
                        .iter()
                        .filter(|(c, _)| *c == POSTSCRIPT_PASSTHROUGH)
                        .count();
                    if self.fail_escape == Some(sent - 1) {
                        return -1;
                    }
                    let count = usize::from(u16::from_le_bytes([input[0], input[1]]));
                    assert_eq!(
                        count,
                        input.len() - 2,
                        "the count word is the data's length"
                    );
                    self.received.extend_from_slice(&input[2..]);
                    1
                }
                _ => 0,
            }
        }
        fn page(&self) -> Result<Page> {
            Ok(Page {
                paper: (595.0, 842.0),
                printable: (0.0, 0.0, 595.0, 842.0),
                dpi: (600, 600),
            })
        }
        fn start_doc(&mut self, _: &str, _: Option<&str>) -> Result<()> {
            self.calls.push("StartDoc");
            Ok(())
        }
        fn start_page(&mut self) -> Result<()> {
            self.calls.push("StartPage");
            Ok(())
        }
        fn end_page(&mut self) -> Result<()> {
            self.calls.push("EndPage");
            Ok(())
        }
        fn end_doc(&mut self) -> Result<()> {
            self.calls.push("EndDoc");
            Ok(())
        }
        fn abort_doc(&mut self) {
            self.calls.push("AbortDoc");
        }
        fn escape_error(&self, what: &str) -> PrintError {
            PrintError::System(what.into())
        }
    }

    fn ps_job() -> PostScriptJob<'static> {
        PostScriptJob {
            printer: "fake",
            settings: None,
            title: "t",
            output_file: None,
        }
    }

    #[test]
    fn the_escape_support_query_sends_the_escape_code() {
        let mut driver = FakeDriver {
            takes_postscript: true,
            ..FakeDriver::default()
        };
        assert!(escape_supported(&mut driver, POSTSCRIPT_PASSTHROUGH));
        assert_eq!(
            driver.escapes,
            vec![(QUERYESCSUPPORT, 4115i32.to_le_bytes().to_vec())]
        );
        assert!(!escape_supported(&mut driver, 4116));
        let mut rgb_only = FakeDriver::default();
        assert!(!escape_supported(&mut rgb_only, POSTSCRIPT_PASSTHROUGH));
    }

    #[test]
    fn a_driver_without_passthrough_gets_no_job() {
        let mut driver = FakeDriver::default();
        let sheet = PostScriptSheet {
            eps: EPS,
            size: (420.0, 595.0),
            rect: (0.0, 0.0, 420.0, 595.0),
        };
        let result = send_postscript(&mut driver, &ps_job(), &[sheet], &mut |_| {});
        assert!(matches!(result, Err(PrintError::Invalid(_))));
        assert!(driver.calls.is_empty());
    }

    #[test]
    fn postscript_goes_in_counted_chunks_one_page_per_sheet() {
        let mut long = EPS.to_vec();
        long.resize(PASSTHROUGH_CHUNK * 2 + 5, b' ');
        let sheets = [
            PostScriptSheet {
                eps: &long,
                size: (420.0, 595.0),
                rect: (0.0, 0.0, 420.0, 595.0),
            },
            PostScriptSheet {
                eps: EPS,
                size: (420.0, 595.0),
                rect: (0.0, 0.0, 420.0, 595.0),
            },
        ];
        let mut driver = FakeDriver {
            takes_postscript: true,
            ..FakeDriver::default()
        };
        let mut heard = Vec::new();
        send_postscript(&mut driver, &ps_job(), &sheets, &mut |n| heard.push(n)).unwrap();
        assert_eq!(heard, [1, 2]);
        assert_eq!(
            driver.calls,
            [
                "StartDoc",
                "StartPage",
                "EndPage",
                "StartPage",
                "EndPage",
                "EndDoc"
            ]
        );
        let chunks: Vec<usize> = driver
            .escapes
            .iter()
            .filter(|(c, _)| *c == POSTSCRIPT_PASSTHROUGH)
            .map(|(_, d)| d.len() - 2)
            .collect();
        assert!(chunks.iter().all(|&n| n > 0 && n <= PASSTHROUGH_CHUNK));
        // The long sheet's EPS took three escapes: two full ones and the rest.
        assert!(
            chunks
                .windows(3)
                .any(|w| w == [PASSTHROUGH_CHUNK, PASSTHROUGH_CHUNK, 5])
        );
        let page = driver.page().unwrap();
        let mut expected = Vec::new();
        for sheet in &sheets {
            let (head, tail) = postscript_wrapper(&page, sheet);
            expected.extend_from_slice(head.as_bytes());
            expected.extend_from_slice(sheet.eps);
            expected.extend_from_slice(tail.as_bytes());
        }
        assert!(
            driver.received == expected,
            "the driver got the PostScript in order"
        );
    }

    #[test]
    fn a_failed_escape_aborts_the_job() {
        let sheet = PostScriptSheet {
            eps: EPS,
            size: (420.0, 595.0),
            rect: (0.0, 0.0, 420.0, 595.0),
        };
        let mut driver = FakeDriver {
            takes_postscript: true,
            fail_escape: Some(1),
            ..FakeDriver::default()
        };
        let mut heard = Vec::new();
        let result = send_postscript(&mut driver, &ps_job(), &[sheet, sheet], &mut |n| {
            heard.push(n)
        });
        assert!(matches!(result, Err(PrintError::System(_))));
        assert_eq!(driver.calls, ["StartDoc", "StartPage", "AbortDoc"]);
        assert!(heard.is_empty());
    }

    #[test]
    fn print_postscript_rejects_empty_sheets_before_any_system_call() {
        let job = PostScriptJob {
            printer: "nobody",
            settings: None,
            title: "t",
            output_file: None,
        };
        let sheet = PostScriptSheet {
            eps: EPS,
            size: (100.0, 100.0),
            rect: (0.0, 0.0, 100.0, 100.0),
        };
        let mut heard = |_| {};
        for bad in [
            PostScriptSheet { eps: b"", ..sheet },
            PostScriptSheet {
                size: (0.0, 100.0),
                ..sheet
            },
            PostScriptSheet {
                rect: (0.0, f64::NAN, 100.0, 100.0),
                ..sheet
            },
            PostScriptSheet {
                rect: (0.0, 0.0, -1.0, 100.0),
                ..sheet
            },
            PostScriptSheet {
                eps: b"%!PS-Adobe-3.0\nshowpage\n",
                ..sheet
            },
        ] {
            assert!(matches!(
                print_postscript(&job, &[bad], &mut heard),
                Err(PrintError::Invalid(_))
            ));
        }
        assert!(matches!(
            print_postscript(&job, &[], &mut heard),
            Err(PrintError::Invalid(_))
        ));
    }

    #[test]
    fn device_rect_is_relative_to_the_printable_corner() {
        // A3 at 360 dpi with a 3 mm (8.5 pt) unprintable margin.
        let page = Page {
            paper: (841.89, 1190.55),
            printable: (8.5, 8.5, 824.89, 1173.55),
            dpi: (360, 360),
        };
        assert_eq!(device_rect(&page, (8.5, 8.5, 72.0, 36.0)), (0, 0, 360, 180));
        assert_eq!(
            device_rect(&page, (72.0, 144.0, 144.0, 72.0)),
            (318, 678, 720, 360)
        );
        assert_eq!(device_rect(&page, (f64::NAN, f64::INFINITY, 1.0, 1.0)).0, 0);
    }

    #[test]
    fn print_rejects_empty_or_short_images_before_any_system_call() {
        let job = Job {
            printer: "x",
            settings: None,
            title: "t",
            output_file: None,
            copies: 1,
            color_policy: ColorPolicy::Unmanaged,
            primitives: &[],
        };
        let short = RgbImage {
            width: 2,
            height: 2,
            data: &[0; 11],
        };
        assert!(matches!(
            print(&job, &short, (0.0, 0.0, 10.0, 10.0)),
            Err(PrintError::Invalid(_))
        ));
        let ok = RgbImage {
            width: 2,
            height: 2,
            data: &[0; 12],
        };
        assert!(matches!(
            print(&job, &ok, (0.0, 0.0, 0.0, 10.0)),
            Err(PrintError::Invalid(_))
        ));
        for rect in [(f64::NAN, 0.0, 10.0, 10.0), (0.0, 0.0, f64::INFINITY, 10.0)] {
            assert!(matches!(
                print(&job, &ok, rect),
                Err(PrintError::Invalid(_))
            ));
        }
    }

    #[test]
    fn hostile_vector_geometry_is_rejected_before_opening_a_printer() {
        let image = RgbImage {
            width: 1,
            height: 1,
            data: &[0; 3],
        };
        for shape in [
            Shape::Line {
                from: (f64::NAN, 0.0),
                to: (1.0, 1.0),
            },
            Shape::Ellipse {
                bounds: (0.0, 0.0, -1.0, 1.0),
            },
        ] {
            let primitives = [Primitive {
                shape,
                width: 0.3,
                color: [0; 3],
            }];
            let job = Job {
                printer: "not a printer",
                settings: None,
                title: "test",
                output_file: None,
                copies: 1,
                color_policy: ColorPolicy::Unmanaged,
                primitives: &primitives,
            };
            assert!(matches!(
                print(&job, &image, (0.0, 0.0, 10.0, 10.0)),
                Err(PrintError::Invalid(_))
            ));
        }
    }
}
