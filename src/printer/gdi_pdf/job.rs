//! Following a GDI print job through the spooler until it has printed or left the queue.

use crate::printer::PrinterDevice;
use crate::utils::wchar;
use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_INVALID_PARAMETER, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Graphics::Printing::{
    ClosePrinter, FindClosePrinterChangeNotification, FindFirstPrinterChangeNotification,
    FindNextPrinterChangeNotification, FreePrinterNotifyInfo, GetJobW, OpenPrinterW, JOB_INFO_1W,
    JOB_NOTIFY_FIELD_BYTES_PRINTED, JOB_NOTIFY_FIELD_PAGES_PRINTED, JOB_NOTIFY_FIELD_STATUS,
    JOB_NOTIFY_TYPE, JOB_STATUS_COMPLETE, JOB_STATUS_DELETED, JOB_STATUS_DELETING,
    JOB_STATUS_PRINTED, PRINTER_CHANGE_DELETE_JOB, PRINTER_CHANGE_JOB, PRINTER_HANDLE,
    PRINTER_NOTIFY_INFO, PRINTER_NOTIFY_INFO_DISCARDED, PRINTER_NOTIFY_OPTIONS,
    PRINTER_NOTIFY_OPTIONS_REFRESH, PRINTER_NOTIFY_OPTIONS_TYPE,
};
use windows::Win32::System::Threading::WaitForSingleObject;

/// Where a job stands, from the statuses the spooler has reported for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    /// Still spooling, waiting or printing.
    Pending,
    /// Printed, or sent to the printer whole (`JOB_STATUS_PRINTED` or `JOB_STATUS_COMPLETE`).
    Finished,
    /// Deleted or being deleted without having printed (`JOB_STATUS_DELETING` or
    /// `JOB_STATUS_DELETED`).
    Dropped,
    /// Gone from the queue with neither a printed nor a deleted status reported. The spooler
    /// merges changes to a field that the watch has not read yet, so whether the job printed is
    /// not known.
    Gone,
}

/// The progress of a job whose reported statuses, combined, are `seen`; `removed` when the job
/// is no longer in the queue. A job that printed counts as printed even when the spooler then
/// deletes it, as it does with every printed job unless the queue keeps printed jobs.
pub(crate) fn progress(seen: u32, removed: bool) -> Progress {
    if seen & (JOB_STATUS_PRINTED | JOB_STATUS_COMPLETE) != 0 {
        Progress::Finished
    } else if seen & (JOB_STATUS_DELETING | JOB_STATUS_DELETED) != 0 {
        Progress::Dropped
    } else if removed {
        Progress::Gone
    } else {
        Progress::Pending
    }
}

/// Why a job did not finish.
#[derive(Debug)]
pub(crate) enum JobEnd {
    /// The job is being deleted, or was deleted, without having printed. `status` is the last
    /// status the spooler reported for it.
    Dropped { status: u32 },
    /// The job left the queue with neither a printed nor a deleted status reported, so whether it
    /// printed is not known. `status` is the last status the spooler reported for it.
    Gone { status: u32 },
    /// The spooler reported nothing new about the job for the whole wait; it is still in the
    /// queue (a paused queue or an offline printer keeps it there). `status` is its last status.
    Stalled { status: u32 },
    /// The spooler's notifications or the job's status could not be read.
    Unreadable(windows::core::Error),
}

/// A spooler change notification for one job, set up before the job's document ends so that no
/// status change is missed.
pub(crate) struct JobWatch {
    printer: PRINTER_HANDLE,
    change: HANDLE,
    job_id: u32,
    /// Every status reported for the job, combined.
    seen: u32,
    /// The last status reported for the job.
    status: u32,
}

/// The job fields the watch asks to be told about: its status, and the pages and bytes printed,
/// which change while a long job prints.
const FIELDS: [u16; 3] = [
    JOB_NOTIFY_FIELD_STATUS as u16,
    JOB_NOTIFY_FIELD_PAGES_PRINTED as u16,
    JOB_NOTIFY_FIELD_BYTES_PRINTED as u16,
];

/// Call `f` with notification options asking for [`FIELDS`] of every job, with `flags`.
fn with_options<T>(flags: u32, f: impl FnOnce(*const c_void) -> T) -> T {
    let mut fields = FIELDS;
    let mut job_type = PRINTER_NOTIFY_OPTIONS_TYPE {
        Type: JOB_NOTIFY_TYPE as u16,
        Count: fields.len() as u32,
        pFields: fields.as_mut_ptr(),
        ..Default::default()
    };
    let options = PRINTER_NOTIFY_OPTIONS {
        Version: 2,
        Flags: flags,
        Count: 1,
        pTypes: ptr::addr_of_mut!(job_type),
    };
    f(ptr::addr_of!(options).cast())
}

impl JobWatch {
    /// Watch job `job_id` of `device`'s queue.
    pub(crate) fn new(device: &PrinterDevice, job_id: u32) -> windows::core::Result<Self> {
        let name = wchar::to_wide_chars(device.os_name());
        let mut printer = PRINTER_HANDLE::default();
        // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
        unsafe { OpenPrinterW(PCWSTR(name.as_ptr()), ptr::addr_of_mut!(printer), None) }?;
        // SAFETY: `printer` is open; the options are valid for the call, and the spooler
        // copies them.
        let change = with_options(0, |options| unsafe {
            FindFirstPrinterChangeNotification(printer, PRINTER_CHANGE_JOB, 0, Some(options))
        });
        if change.is_invalid() {
            let error = windows::core::Error::from_thread();
            // SAFETY: `printer` is open and used nowhere else.
            let _ = unsafe { ClosePrinter(printer) };
            return Err(error);
        }
        let mut watch = Self {
            printer,
            change,
            job_id,
            seen: 0,
            status: 0,
        };
        // A change made before the notification was set up is never reported, so the watch
        // starts from the job's current status. The document has not ended yet, so a job that is
        // already gone was deleted, not printed.
        match watch.job_status()? {
            Some(status) => {
                watch.status = status;
                watch.seen = status;
            }
            None => watch.seen = JOB_STATUS_DELETED,
        }
        Ok(watch)
    }

    /// Wait until the job has printed or has been sent to the printer whole. The wait ends with
    /// [`JobEnd::Stalled`] once the spooler has reported nothing new about the job for `idle`,
    /// with [`JobEnd::Dropped`] as soon as the job is being deleted unprinted, and with
    /// [`JobEnd::Gone`] when it leaves the queue with neither a printed nor a deleted status.
    pub(crate) fn wait_until_finished(&mut self, idle: Duration) -> Result<(), JobEnd> {
        let mut deadline = Instant::now() + idle;
        let mut removed = false;
        loop {
            match progress(self.seen, removed) {
                Progress::Finished => return Ok(()),
                Progress::Dropped => {
                    return Err(JobEnd::Dropped {
                        status: self.status,
                    })
                }
                Progress::Gone => {
                    return Err(JobEnd::Gone {
                        status: self.status,
                    })
                }
                Progress::Pending => {}
            }
            let Some(now_removed) = self.next(deadline).map_err(JobEnd::Unreadable)? else {
                return Err(JobEnd::Stalled {
                    status: self.status,
                });
            };
            removed = now_removed;
            deadline = Instant::now() + idle;
        }
    }

    /// Wait at most `limit` for the job to leave the queue. Whether it did.
    pub(crate) fn wait_until_removed(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        if matches!(self.job_status(), Ok(None)) {
            return true;
        }
        while let Ok(Some(removed)) = self.next(deadline) {
            if removed {
                return true;
            }
        }
        false
    }

    /// Wait until `deadline` for a notification about the job, and record what it reports.
    /// `Some(removed)` once one came, `removed` when the job is no longer in the queue; `None`
    /// when the deadline passed first. Notifications about other jobs of the queue are skipped.
    fn next(&mut self, deadline: Instant) -> windows::core::Result<Option<bool>> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let millis = u32::try_from(remaining.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: `change` is the open notification handle.
            match unsafe { WaitForSingleObject(self.change, millis) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => continue,
                _ => return Err(windows::core::Error::from_thread()),
            }
            let (changes, mut ours, discarded) = self.read_notifications(0)?;
            if discarded {
                // Lost notifications stop the spooler sending more until the client asks for
                // everything again.
                let (_, refreshed, _) = self.read_notifications(PRINTER_NOTIFY_OPTIONS_REFRESH)?;
                ours |= refreshed;
            }
            // A deletion names no job, and lost notifications may have held the job's deletion:
            // the job's own status tells.
            if discarded || changes & PRINTER_CHANGE_DELETE_JOB != 0 {
                match self.job_status()? {
                    None => return Ok(Some(true)),
                    Some(status) => {
                        ours |= status != self.status;
                        self.status = status;
                        self.seen |= status;
                    }
                }
            }
            if ours {
                return Ok(Some(false));
            }
        }
    }

    /// Read the pending notifications, or with [`PRINTER_NOTIFY_OPTIONS_REFRESH`] in `flags`
    /// the current values of every watched field, and record the job's status from them. The
    /// change flags, whether any entry was about the job, and whether notifications were lost.
    fn read_notifications(&mut self, flags: u32) -> windows::core::Result<(u32, bool, bool)> {
        let mut changes = 0u32;
        let mut info: *mut PRINTER_NOTIFY_INFO = ptr::null_mut();
        // SAFETY: `change` is the open notification handle; the out pointers and the options
        // are valid for the call.
        let read = with_options(flags, |options| unsafe {
            FindNextPrinterChangeNotification(
                self.change,
                Some(ptr::addr_of_mut!(changes)),
                (flags != 0).then_some(options),
                Some(ptr::addr_of_mut!(info).cast::<*mut c_void>()),
            )
        });
        if !read.as_bool() {
            return Err(windows::core::Error::from_thread());
        }
        if info.is_null() {
            return Ok((changes, false, true));
        }
        let mut ours = false;
        // SAFETY: the spooler allocated `info` with `Count` entries; it is freed below, after
        // the last read.
        let discarded = unsafe {
            let notify = &*info;
            let data = std::slice::from_raw_parts(notify.aData.as_ptr(), notify.Count as usize);
            for entry in data
                .iter()
                .filter(|e| u32::from(e.Type) == JOB_NOTIFY_TYPE && e.Id == self.job_id)
            {
                ours = true;
                if u32::from(entry.Field) == JOB_NOTIFY_FIELD_STATUS {
                    self.status = entry.NotifyData.adwData[0];
                    self.seen |= self.status;
                }
            }
            let discarded = notify.Flags & PRINTER_NOTIFY_INFO_DISCARDED != 0;
            let _ = FreePrinterNotifyInfo(info);
            discarded
        };
        Ok((changes, ours, discarded))
    }

    /// The job's status, or `None` when it is no longer in the queue.
    fn job_status(&self) -> windows::core::Result<Option<u32>> {
        let mut needed = 0u32;
        // SAFETY: the first call only says how large the information is.
        let found = unsafe {
            GetJobW(
                self.printer,
                self.job_id,
                1,
                None,
                ptr::addr_of_mut!(needed),
            )
        };
        if !found.as_bool() {
            let error = windows::core::Error::from_thread();
            if error.code() == ERROR_INVALID_PARAMETER.to_hresult() {
                return Ok(None);
            }
            if needed < std::mem::size_of::<JOB_INFO_1W>() as u32 {
                return Err(error);
            }
        }
        // u64 words, so the structure at the start of the buffer is aligned.
        let mut words = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `words` is a writable buffer of at least `needed` bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8)
        };
        // SAFETY: `bytes` is large enough for the job's JOB_INFO_1W and its strings.
        let read = unsafe {
            GetJobW(
                self.printer,
                self.job_id,
                1,
                Some(bytes),
                ptr::addr_of_mut!(needed),
            )
        };
        if !read.as_bool() {
            let error = windows::core::Error::from_thread();
            return if error.code() == ERROR_INVALID_PARAMETER.to_hresult() {
                Ok(None)
            } else {
                Err(error)
            };
        }
        // SAFETY: GetJobW wrote a JOB_INFO_1W at the start of the aligned buffer.
        Ok(Some(unsafe {
            (*words.as_ptr().cast::<JOB_INFO_1W>()).Status
        }))
    }
}

impl Drop for JobWatch {
    fn drop(&mut self) {
        // SAFETY: both handles were opened by `new` and are closed only here.
        unsafe {
            let _ = FindClosePrinterChangeNotification(self.change);
            let _ = ClosePrinter(self.printer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{progress, Progress};
    use windows::Win32::Graphics::Printing::{
        JOB_STATUS_COMPLETE, JOB_STATUS_DELETED, JOB_STATUS_DELETING, JOB_STATUS_ERROR,
        JOB_STATUS_PAUSED, JOB_STATUS_PRINTED, JOB_STATUS_PRINTING, JOB_STATUS_SPOOLING,
    };

    #[test]
    fn a_job_that_printed_is_finished_even_once_it_is_deleted() {
        assert_eq!(progress(JOB_STATUS_PRINTED, false), Progress::Finished);
        assert_eq!(progress(JOB_STATUS_COMPLETE, false), Progress::Finished);
        assert_eq!(
            progress(
                JOB_STATUS_PRINTING | JOB_STATUS_PRINTED | JOB_STATUS_DELETING,
                true
            ),
            Progress::Finished
        );
    }

    #[test]
    fn a_job_deleted_before_it_printed_is_dropped() {
        assert_eq!(progress(JOB_STATUS_DELETING, false), Progress::Dropped);
        assert_eq!(progress(JOB_STATUS_DELETED, false), Progress::Dropped);
        assert_eq!(
            progress(JOB_STATUS_PRINTING | JOB_STATUS_DELETING, true),
            Progress::Dropped
        );
    }

    #[test]
    fn a_job_gone_without_a_printed_or_deleted_status_is_not_called_printed() {
        assert_eq!(progress(0, true), Progress::Gone);
        assert_eq!(progress(JOB_STATUS_PRINTING, true), Progress::Gone);
    }

    #[test]
    fn a_job_still_in_the_queue_is_pending_even_in_error() {
        assert_eq!(progress(0, false), Progress::Pending);
        assert_eq!(progress(JOB_STATUS_SPOOLING, false), Progress::Pending);
        // A printer that is out of paper or paused keeps the job; it may still print.
        assert_eq!(
            progress(JOB_STATUS_PRINTING | JOB_STATUS_ERROR, false),
            Progress::Pending
        );
        assert_eq!(progress(JOB_STATUS_PAUSED, false), Progress::Pending);
    }
}
