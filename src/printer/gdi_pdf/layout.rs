//! Where a page goes on a GDI printer DC, how many pixels its raster gets, and how it is cut
//! into bands. Plain arithmetic on what `GetDeviceCaps` reports, kept free of Windows types so
//! it is tested alone.

use crate::printer::GDI_DRIVER_MAX_RASTER_DPI;

/// The most pixels one page's raster may have: 12 MP. US Legal (10.7 MP) and A4 (8.7 MP) fit at
/// [`GDI_DRIVER_MAX_RASTER_DPI`]; larger sheets are rastered at a lower resolution. A page's
/// 24-bit bitmap takes at most 36 MB plus row padding. Every page is a bitmap in the spool file,
/// and `EndPage`'s documentation warns that a spooled page over about 350 MB may fail to print
/// without an error.
pub(crate) const MAX_PIXELS: u64 = 12_000_000;

/// The most DIB data one `StretchDIBits` call is given: 4 MiB, or one row of the raster where a
/// row is larger. A page is drawn in horizontal bands of whole rows, so the driver and the
/// spooler never take its whole bitmap at once.
pub(crate) const MAX_BAND_BYTES: u32 = 4 << 20;

/// Device-independent pixels per inch, the unit of `Windows.Data.Pdf` page sizes.
const DIPS_PER_INCH: f64 = 96.0;

/// How [`GdiPdfPrinter`](super::GdiPdfPrinter) sizes a page on the sheet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GdiPdfScaling {
    /// Draw the page at its own size from the sheet's top-left corner, as
    /// [`WinPdfPrinter`](crate::printer::WinPdfPrinter) does. A page larger than the sheet, or
    /// content in the hardware margins, is cut off.
    #[default]
    ActualSize,
    /// Scale the page to the whole physical sheet, keeping its proportions, and center it.
    FitToSheet,
}

/// What `GetDeviceCaps` reports for the printer DC, in device units.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DeviceCaps {
    /// `LOGPIXELSX`, `LOGPIXELSY`.
    pub dpi: (i32, i32),
    /// `PHYSICALWIDTH`, `PHYSICALHEIGHT`: the whole sheet.
    pub physical: (i32, i32),
    /// `PHYSICALOFFSETX`, `PHYSICALOFFSETY`: the sheet edge to the printable area's origin.
    pub offset: (i32, i32),
    /// `HORZRES`, `VERTRES`: the printable area.
    pub printable: (i32, i32),
}

/// A page's destination on the DC and the size of its raster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    /// Left edge in device units, from the printable area's origin (negative: in the margin).
    pub left: i32,
    /// Top edge in device units, from the printable area's origin (negative: in the margin).
    pub top: i32,
    /// Width in device units.
    pub width: i32,
    /// Height in device units.
    pub height: i32,
    /// Raster width and height in pixels; never larger than the destination.
    pub raster: (u32, u32),
}

/// Place a page of `page` size, in DIPs, on the physical sheet as `scaling` asks. The raster has
/// the device's resolution, capped at [`GDI_DRIVER_MAX_RASTER_DPI`] per axis and [`MAX_PIXELS`]
/// in all. `None` when the page or the device reports an unusable size, or the page does not fit
/// a device coordinate.
pub(crate) fn place(
    page: (f64, f64),
    caps: DeviceCaps,
    scaling: GdiPdfScaling,
) -> Option<Placement> {
    let (page_width, page_height) = page;
    let usable = |v: f64| v.is_finite() && v > 0.0;
    if !usable(page_width) || !usable(page_height) {
        return None;
    }
    let (sheet_width, sheet_height) = caps.physical;
    let (dpi_x, dpi_y) = caps.dpi;
    let (offset_x, offset_y) = caps.offset;
    if sheet_width <= 0
        || sheet_height <= 0
        || dpi_x <= 0
        || dpi_y <= 0
        || offset_x < 0
        || offset_y < 0
        || caps.printable.0 <= 0
        || caps.printable.1 <= 0
    {
        return None;
    }
    // Inches per DIP of the page, as placed: a device can have a different resolution on each
    // axis, so the page is sized in inches.
    let inches = |length: i32, dpi: i32| f64::from(length) / f64::from(dpi);
    let scale = match scaling {
        GdiPdfScaling::ActualSize => 1.0 / DIPS_PER_INCH,
        GdiPdfScaling::FitToSheet => f64::min(
            inches(sheet_width, dpi_x) / page_width,
            inches(sheet_height, dpi_y) / page_height,
        ),
    };
    let device = |length: f64, dpi: i32| (length * scale * f64::from(dpi)).round();
    let (device_width, device_height) = (device(page_width, dpi_x), device(page_height, dpi_y));
    let (width, height, left, top) = match scaling {
        GdiPdfScaling::ActualSize => {
            // Not clamped to the sheet: what lies past it is cut off, never shrunk.
            let side = |device: f64| {
                (device.is_finite() && device <= f64::from(i32::MAX))
                    .then(|| device.max(1.0) as i32)
            };
            (
                side(device_width)?,
                side(device_height)?,
                -offset_x,
                -offset_y,
            )
        }
        GdiPdfScaling::FitToSheet => {
            // Clamped to [1, sheet] before the cast, so it is exact.
            let side = |device: f64, sheet: i32| {
                device
                    .is_finite()
                    .then(|| device.clamp(1.0, f64::from(sheet)) as i32)
            };
            let width = side(device_width, sheet_width)?;
            let height = side(device_height, sheet_height)?;
            let left = ((sheet_width - width) / 2).checked_sub(offset_x)?;
            let top = ((sheet_height - height) / 2).checked_sub(offset_y)?;
            (width, height, left, top)
        }
    };

    let max_dpi = f64::from(GDI_DRIVER_MAX_RASTER_DPI);
    let per_axis =
        |length: i32, dpi: i32| f64::from(length) * f64::min(1.0, max_dpi / f64::from(dpi));
    let (mut raster_x, mut raster_y) = (per_axis(width, dpi_x), per_axis(height, dpi_y));
    let pixels = raster_x * raster_y;
    if pixels > MAX_PIXELS as f64 {
        let shrink = (MAX_PIXELS as f64 / pixels).sqrt();
        raster_x *= shrink;
        raster_y *= shrink;
    }
    // Rounded down, at least one pixel each way, and at most `width` × `height`. A side below
    // one pixel is raised to one, so the other is limited again to keep within MAX_PIXELS.
    let x = (raster_x.floor().max(1.0) as u64).min(MAX_PIXELS);
    let y = (raster_y.floor().max(1.0) as u64).min(MAX_PIXELS / x);
    // Both are at most MAX_PIXELS, so they fit in a u32.
    let raster = (u32::try_from(x).ok()?, u32::try_from(y).ok()?);
    Some(Placement {
        left,
        top,
        width,
        height,
        raster,
    })
}

/// The row stride and buffer length of a top-down 24-bit DIB of `width` × `height`: rows are
/// padded to four bytes. `None` when it is empty or over [`MAX_PIXELS`].
pub(crate) fn dib_24bpp(width: u32, height: u32) -> Option<(u32, usize)> {
    if width == 0 || height == 0 || u64::from(width).checked_mul(u64::from(height))? > MAX_PIXELS {
        return None;
    }
    let stride = width.checked_mul(3)?.checked_add(3)? & !3;
    let length = usize::try_from(stride)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    Some((stride, length))
}

/// One horizontal band of a page's raster and the device rows it is stretched over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Band {
    /// The band's first raster row.
    pub row: u32,
    /// Its number of raster rows, at least one.
    pub rows: u32,
    /// Top edge on the DC, in device units.
    pub top: i32,
    /// Height on the DC in device units, at least one.
    pub height: i32,
}

/// Cut a raster of `rows` rows of `stride` bytes into bands of at most [`MAX_BAND_BYTES`] (one
/// row when a row is larger), stretched over the `height` device rows from `top`. A band's edges
/// are its raster rows scaled with integer arithmetic, so consecutive bands share edges exactly:
/// no device row is left out or drawn twice. A band that covers no device row (a raster taller
/// than its destination) is left out. `None` when the raster or the destination is empty, or an
/// edge is out of a device coordinate's range.
pub(crate) fn bands(rows: u32, stride: u32, top: i32, height: i32) -> Option<Vec<Band>> {
    if rows == 0 || stride == 0 || height <= 0 {
        return None;
    }
    let per_band = (MAX_BAND_BYTES / stride).max(1);
    // The device row of the edge above raster row `row`: `top` for row 0, `top + height` for
    // `rows`. `None` past the range of a device coordinate.
    let edge = |row: u32| {
        i32::try_from(i64::from(top) + i64::from(row) * i64::from(height) / i64::from(rows)).ok()
    };
    let mut bands = Vec::new();
    let mut row = 0;
    while row < rows {
        let end = row.saturating_add(per_band).min(rows);
        let (from, to) = (edge(row)?, edge(end)?);
        if to > from {
            bands.push(Band {
                row,
                rows: end - row,
                top: from,
                height: to - from,
            });
        }
        row = end;
    }
    Some(bands)
}

/// Whether `band` of a page at `placement` draws anything inside a printable area of `printable`
/// (`HORZRES`, `VERTRES`) device units from its origin. A page at its actual size can run past
/// the sheet, and drawing wholly outside the printable area draws no line.
pub(crate) fn visible(band: &Band, placement: &Placement, printable: (i32, i32)) -> bool {
    let overlaps = |start: i32, length: i32, end: i32| {
        i64::from(start) < i64::from(end) && i64::from(start) + i64::from(length) > 0
    };
    overlaps(placement.left, placement.width, printable.0)
        && overlaps(band.top, band.height, printable.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use GdiPdfScaling::{ActualSize, FitToSheet};

    /// A4 portrait at 600 dpi with 1/6 inch hardware margins, as a laser driver reports it.
    const A4_600: DeviceCaps = DeviceCaps {
        dpi: (600, 600),
        physical: (4961, 7016),
        offset: (100, 100),
        printable: (4761, 6816),
    };

    /// A4 in DIPs, as `Windows.Data.Pdf` reports a page of 595.28 × 841.89 points.
    const A4_DIPS: (f64, f64) = (793.71, 1122.52);

    #[test]
    fn a_sheet_sized_page_fills_the_physical_sheet() {
        let placed = place(A4_DIPS, A4_600, FitToSheet).unwrap();
        assert_eq!((placed.left, placed.top), (-100, -100));
        assert_eq!((placed.width, placed.height), (4961, 7016));
        // Rastered at 300 dpi and stretched over the 600 dpi sheet.
        assert_eq!(placed.raster, (2480, 3508));
    }

    #[test]
    fn a_sheet_sized_page_at_actual_size_covers_the_sheet_from_its_corner() {
        let actual = place(A4_DIPS, A4_600, ActualSize).unwrap();
        let fitted = place(A4_DIPS, A4_600, FitToSheet).unwrap();
        assert_eq!(actual, fitted);
    }

    #[test]
    fn actual_size_keeps_a_smaller_page_its_size_at_the_sheet_corner() {
        // A5 on A4: half the area, from the sheet's top-left corner, not scaled up or centered.
        let a5 = (A4_DIPS.0 / 2f64.sqrt(), A4_DIPS.1 / 2f64.sqrt());
        let actual = place(a5, A4_600, ActualSize).unwrap();
        let fitted = place(a5, A4_600, FitToSheet).unwrap();
        assert_eq!(
            (actual.left, actual.top),
            (-A4_600.offset.0, -A4_600.offset.1)
        );
        assert!(actual.width < fitted.width && actual.height < fitted.height);
        // Its width in inches is the page's.
        let inches = f64::from(actual.width) / f64::from(A4_600.dpi.0);
        assert!((inches - a5.0 / 96.0).abs() < 1.0 / f64::from(A4_600.dpi.0));
    }

    #[test]
    fn actual_size_lets_a_page_larger_than_the_sheet_run_past_it() {
        // A3 on an A4 sheet: cut off at the sheet's edges, never shrunk.
        let a3 = (A4_DIPS.1, A4_DIPS.0 * 2.0);
        let placed = place(a3, A4_600, ActualSize).unwrap();
        assert!(placed.width > A4_600.physical.0 && placed.height > A4_600.physical.1);
        let fitted = place(a3, A4_600, FitToSheet).unwrap();
        assert!(fitted.width <= A4_600.physical.0 && fitted.height <= A4_600.physical.1);
    }

    #[test]
    fn a_printable_area_smaller_than_the_page_moves_the_origin_into_the_margin() {
        // The wider the hardware margins, the further left and up the page starts from the
        // printable area's origin; the page keeps its size.
        let narrow = place(A4_DIPS, A4_600, ActualSize).unwrap();
        let wide = place(
            A4_DIPS,
            DeviceCaps {
                offset: (300, 250),
                ..A4_600
            },
            ActualSize,
        )
        .unwrap();
        assert!(wide.left < narrow.left && wide.top < narrow.top);
        assert_eq!((wide.width, wide.height), (narrow.width, narrow.height));
    }

    #[test]
    fn the_raster_is_capped_at_the_gdi_driver_resolution_per_axis() {
        // 1200 × 2400 dpi: the sheet is 9922 × 28064 device units, a different shape from A4.
        let caps = DeviceCaps {
            dpi: (1200, 2400),
            physical: (9922, 28064),
            offset: (0, 0),
            printable: (9922, 28064),
        };
        for scaling in [ActualSize, FitToSheet] {
            let placed = place(A4_DIPS, caps, scaling).unwrap();
            let per_inch = |raster: u32, device: i32, dpi: i32| {
                f64::from(raster) / (f64::from(device) / f64::from(dpi))
            };
            let x = per_inch(placed.raster.0, placed.width, caps.dpi.0);
            let y = per_inch(placed.raster.1, placed.height, caps.dpi.1);
            let max = f64::from(GDI_DRIVER_MAX_RASTER_DPI);
            assert!(x <= max && x > max - 1.0, "{scaling:?}: {x}");
            assert!(y <= max && y > max - 1.0, "{scaling:?}: {y}");
        }
    }

    #[test]
    fn a_large_sheet_is_capped_in_pixels_keeping_its_shape() {
        // A2 at 600 dpi: 9921 × 14031 device units, 34.8 MP once rastered at 300 dpi.
        let caps = DeviceCaps {
            dpi: (600, 600),
            physical: (9921, 14031),
            offset: (0, 0),
            printable: (9921, 14031),
        };
        let placed = place((1587.4, 2245.0), caps, FitToSheet).unwrap();
        let (x, y) = placed.raster;
        assert!(u64::from(x) * u64::from(y) <= MAX_PIXELS);
        assert!(u64::from(x) * u64::from(y) > MAX_PIXELS * 99 / 100);
        let shape = f64::from(x) / f64::from(y);
        assert!((shape - 9921.0 / 14031.0).abs() < 0.001);
    }

    #[test]
    fn a_low_resolution_device_gets_its_own_resolution() {
        let caps = DeviceCaps {
            dpi: (300, 300),
            physical: (2480, 3508),
            offset: (50, 50),
            printable: (2380, 3408),
        };
        for scaling in [ActualSize, FitToSheet] {
            let placed = place(A4_DIPS, caps, scaling).unwrap();
            let destination = (placed.width as u32, placed.height as u32);
            assert_eq!(placed.raster, destination, "{scaling:?}");
        }
    }

    #[test]
    fn a_page_of_another_shape_is_centered_without_distortion() {
        // A landscape page on a portrait sheet: full width, centered vertically.
        let placed = place((A4_DIPS.1, A4_DIPS.0), A4_600, FitToSheet).unwrap();
        assert_eq!(placed.width, A4_600.physical.0);
        assert!(placed.height < A4_600.physical.1);
        let above = placed.top + A4_600.offset.1;
        let below = A4_600.physical.1 - (above + placed.height);
        assert!((above - below).abs() <= 1, "{above} above, {below} below");
    }

    #[test]
    fn unusable_sizes_are_refused() {
        for scaling in [ActualSize, FitToSheet] {
            assert!(place((0.0, 842.0), A4_600, scaling).is_none());
            assert!(place((f64::NAN, 842.0), A4_600, scaling).is_none());
            assert!(place((595.0, f64::INFINITY), A4_600, scaling).is_none());
            assert!(place((-595.0, 842.0), A4_600, scaling).is_none());
            for caps in [
                DeviceCaps {
                    dpi: (0, 600),
                    ..A4_600
                },
                DeviceCaps {
                    physical: (0, 7016),
                    ..A4_600
                },
                DeviceCaps {
                    physical: (4961, -1),
                    ..A4_600
                },
                DeviceCaps {
                    offset: (-1, 0),
                    ..A4_600
                },
                DeviceCaps {
                    printable: (0, 6816),
                    ..A4_600
                },
                DeviceCaps {
                    printable: (4761, -1),
                    ..A4_600
                },
            ] {
                assert!(place(A4_DIPS, caps, scaling).is_none());
            }
        }
        // A subnormal page has no usable shape to fit.
        assert!(place((1.0e-310, 1.0e-310), A4_600, FitToSheet).is_none());
        // A page wider than a device coordinate cannot be drawn at its size.
        assert!(place((1.0e12, 842.0), A4_600, ActualSize).is_none());
    }

    #[test]
    fn extreme_device_values_stay_in_range() {
        let placed = place(
            A4_DIPS,
            DeviceCaps {
                offset: (i32::MAX, 0),
                ..A4_600
            },
            FitToSheet,
        )
        .unwrap();
        assert_eq!(placed.left, -i32::MAX);
        let huge = DeviceCaps {
            dpi: (600, 600),
            physical: (i32::MAX, i32::MAX),
            offset: (0, 0),
            printable: (i32::MAX, i32::MAX),
        };
        let placed = place((1.0, 1.0), huge, FitToSheet).unwrap();
        assert_eq!((placed.width, placed.height), (i32::MAX, i32::MAX));
        let (x, y) = placed.raster;
        assert!(u64::from(x) * u64::from(y) <= MAX_PIXELS);
    }

    #[test]
    fn an_extreme_page_shape_on_a_huge_sheet_stays_within_the_cap() {
        let huge = DeviceCaps {
            dpi: (600, 600),
            physical: (i32::MAX, i32::MAX),
            offset: (0, 0),
            printable: (i32::MAX, i32::MAX),
        };
        for page in [(1.0, 1.0e9), (1.0e9, 1.0)] {
            let (x, y) = place(page, huge, FitToSheet).unwrap().raster;
            assert!(x >= 1 && y >= 1);
            assert!(u64::from(x) * u64::from(y) <= MAX_PIXELS);
        }
    }

    #[test]
    fn an_extreme_page_shape_keeps_at_least_one_pixel() {
        for scaling in [ActualSize, FitToSheet] {
            let placed = place((1.0e-3, 1.0e6), A4_600, scaling).unwrap();
            assert!(placed.width >= 1 && placed.raster.0 >= 1, "{scaling:?}");
            assert!(placed.raster.1 >= 1, "{scaling:?}");
        }
    }

    #[test]
    fn dib_rows_are_padded_to_four_bytes() {
        assert_eq!(dib_24bpp(1, 1), Some((4, 4)));
        assert_eq!(dib_24bpp(5, 2), Some((16, 32)));
        assert_eq!(dib_24bpp(2481, 3508), Some((7444, 7444 * 3508)));
    }

    #[test]
    fn dib_sizes_outside_the_cap_are_refused() {
        assert_eq!(dib_24bpp(0, 10), None);
        assert_eq!(dib_24bpp(10, 0), None);
        assert_eq!(dib_24bpp(u32::MAX, u32::MAX), None);
        assert_eq!(dib_24bpp(4000, 3001), None);
        assert!(dib_24bpp(4000, 3000).is_some());
    }

    /// Every raster row is in exactly one band, in order, and the bands tile the destination.
    fn assert_tiles(bands: &[Band], rows: u32, top: i32, height: i32) {
        let mut next_row = 0;
        let mut next_top = top;
        for band in bands {
            assert!(
                band.row >= next_row && band.rows >= 1 && band.height >= 1,
                "{band:?}"
            );
            assert_eq!(band.top, next_top, "{band:?}");
            next_row = band.row + band.rows;
            next_top = band.top + band.height;
        }
        assert_eq!(next_row, rows);
        assert_eq!(next_top, top + height);
    }

    #[test]
    fn an_a4_page_is_drawn_in_bands_of_at_most_4_mib() {
        let placed = place(A4_DIPS, A4_600, ActualSize).unwrap();
        let (stride, _) = dib_24bpp(placed.raster.0, placed.raster.1).unwrap();
        let bands = bands(placed.raster.1, stride, placed.top, placed.height).unwrap();
        assert!(bands.len() > 1);
        assert!(bands.iter().all(|b| b.rows * stride <= MAX_BAND_BYTES));
        // Raster rows run back to back, so no row is skipped or drawn twice.
        assert!(bands.windows(2).all(|w| w[0].row + w[0].rows == w[1].row));
        assert_tiles(&bands, placed.raster.1, placed.top, placed.height);
    }

    #[test]
    fn band_edges_are_shared_at_any_scale() {
        // Raster heights that do and do not divide into the band height and the destination.
        for (rows, height) in [
            (3508, 7016),
            (3507, 7016),
            (2480, 4961),
            (1, 7016),
            (997, 1000),
        ] {
            for stride in [4, 7440, 14884, MAX_BAND_BYTES, MAX_BAND_BYTES + 4] {
                for top in [-100, 0, 37] {
                    let bands = bands(rows, stride, top, height).unwrap();
                    assert_tiles(&bands, rows, top, height);
                    let per_band = (MAX_BAND_BYTES / stride).max(1);
                    assert!(bands.iter().all(|b| b.rows <= per_band));
                }
            }
        }
    }

    #[test]
    fn a_raster_taller_than_its_destination_leaves_out_empty_bands() {
        // One row per band: three of every four cover no device row.
        let bands = bands(400, MAX_BAND_BYTES, 10, 100).unwrap();
        assert_eq!(bands.len(), 100);
        assert!(bands.iter().all(|b| b.rows == 1 && b.height == 1));
        assert_tiles(&bands, 400, 10, 100);
    }

    #[test]
    fn bands_of_a_page_past_the_printable_area_are_not_drawn() {
        // A3 at its actual size on an A4 sheet: the lower bands lie below the printable area.
        let printable = A4_600.printable;
        let placed = place((A4_DIPS.1, A4_DIPS.0 * 2.0), A4_600, ActualSize).unwrap();
        let (stride, _) = dib_24bpp(placed.raster.0, placed.raster.1).unwrap();
        let bands = bands(placed.raster.1, stride, placed.top, placed.height).unwrap();
        let (shown, hidden): (Vec<&Band>, Vec<&Band>) =
            bands.iter().partition(|b| visible(b, &placed, printable));
        assert!(!shown.is_empty() && !hidden.is_empty());
        assert!(hidden.iter().all(|b| b.top >= printable.1));
        assert!(shown.iter().all(|b| b.top < printable.1));
        // A band in the top margin that reaches into the printable area is drawn.
        assert!(shown.first().is_some_and(|b| b.top < 0));
    }

    #[test]
    fn a_page_wholly_outside_the_printable_area_draws_no_band() {
        let printable = A4_600.printable;
        let band = Band {
            row: 0,
            rows: 1,
            top: 0,
            height: 10,
        };
        let placed = |left, width| Placement {
            left,
            top: 0,
            width,
            height: 10,
            raster: (1, 1),
        };
        assert!(visible(&band, &placed(-100, 101), printable));
        assert!(!visible(&band, &placed(-100, 100), printable));
        assert!(!visible(&band, &placed(printable.0, 10), printable));
        let above = Band { top: -10, ..band };
        assert!(!visible(&above, &placed(0, 10), printable));
        let below = Band {
            top: printable.1,
            ..band
        };
        assert!(!visible(&below, &placed(0, 10), printable));
    }

    #[test]
    fn empty_rasters_and_destinations_have_no_bands() {
        assert_eq!(bands(0, 4, 0, 10), None);
        assert_eq!(bands(10, 0, 0, 10), None);
        assert_eq!(bands(10, 4, 0, 0), None);
        assert_eq!(bands(10, 4, 0, -1), None);
        // An edge past i32::MAX cannot be drawn.
        assert_eq!(bands(10, 4, i32::MAX, 10), None);
    }
}
