use std::mem::ManuallyDrop;
use std::num::NonZeroU32;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::core::w;
use windows::core::BSTR;
use windows::core::HRESULT;
use windows::Win32::Foundation::{
    DISP_E_BADPARAMCOUNT, DISP_E_EXCEPTION, DISP_E_MEMBERNOTFOUND, DISP_E_TYPEMISMATCH,
    DISP_E_UNKNOWNNAME,
};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_UNEXPECTED};
use windows::Win32::Storage::Xps::Printing::PrintDocumentPackageCompletion_Canceled;
use windows::Win32::Storage::Xps::Printing::PrintDocumentPackageCompletion_Completed;
use windows::Win32::Storage::Xps::Printing::PrintDocumentPackageCompletion_Failed;
use windows::Win32::System::Com::DISPATCH_METHOD;
use windows::Win32::System::Ole::DISPID_UNKNOWN;
use windows::Win32::System::Variant::{VARIANT, VT_BYREF};
use windows::Win32::{
    Foundation::E_NOTIMPL,
    Storage::Xps::Printing::{
        IPrintDocumentPackageStatusEvent, IPrintDocumentPackageStatusEvent_Impl,
        PrintDocumentPackageStatus,
    },
    System::Com::{IDispatch, IDispatch_Impl, ITypeInfo, DISPATCH_FLAGS, DISPPARAMS, EXCEPINFO},
};
use windows_implement::implement;

/// A status supplied by the Windows XPS package target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobStatus {
    /// The spooler's job identifier, when Windows assigned one.
    pub job_id: Option<NonZeroU32>,
    /// The native `PrintDocumentPackageCompletion` value.
    pub completion: i32,
    /// The raw package status HRESULT supplied by the driver.
    pub hresult: i32,
}

pub(crate) type StatusObserver = Box<dyn Fn(JobStatus) + Send + Sync>;

#[derive(Default)]
struct StatusState {
    job_id: Option<NonZeroU32>,
    terminal: Option<Result<(), HRESULT>>,
    // Keep the worker alive until the terminal observation has been delivered.
    terminal_delivered: bool,
}

// The waiter owns the state independently of the COM event sink.
type CompletionState = Arc<(Mutex<StatusState>, Condvar)>;
const CANCELED: HRESULT = HRESULT(0x800704C7_u32 as i32);
const TIMED_OUT: HRESULT = HRESULT(0x800705B4_u32 as i32);

#[implement(IPrintDocumentPackageStatusEvent, IDispatch)]
pub struct PrintCompletionSource {
    state: CompletionState,
    observe: Option<StatusObserver>,
}

impl PrintCompletionSource {
    pub fn new() -> windows::core::Result<Self> {
        Self::with_observer(None)
    }
    pub(crate) fn with_observer(observe: Option<StatusObserver>) -> windows::core::Result<Self> {
        Ok(Self {
            state: Arc::new((Mutex::new(StatusState::default()), Condvar::new())),
            observe,
        })
    }
    pub fn waiter(&self) -> PrintCompletionWaiter {
        PrintCompletionWaiter {
            state: self.state.clone(),
        }
    }
    fn record(&self, status: &PrintDocumentPackageStatus) -> windows::core::Result<()> {
        let result = match status.Completion {
            #[allow(non_upper_case_globals)]
            PrintDocumentPackageCompletion_Completed => Some(status.PackageStatus.ok()),
            #[allow(non_upper_case_globals)]
            PrintDocumentPackageCompletion_Canceled => Some(Err(
                windows::core::Error::from_hresult(if status.PackageStatus.is_err() {
                    status.PackageStatus
                } else {
                    CANCELED
                }),
            )),
            #[allow(non_upper_case_globals)]
            PrintDocumentPackageCompletion_Failed => Some(Err(windows::core::Error::from_hresult(
                if status.PackageStatus.is_err() {
                    status.PackageStatus
                } else {
                    E_FAIL
                },
            ))),
            _ => None,
        }
        .map(|result| result.map_err(|e| e.code()));
        let (state, ready) = &*self.state;
        let snapshot = {
            let mut state = state
                .lock()
                .map_err(|_| windows::core::Error::from_hresult(E_UNEXPECTED))?;
            if state.terminal.is_some() {
                return Ok(());
            }
            let first_id = state.job_id.is_none() && status.JobId != 0;
            if first_id {
                state.job_id = NonZeroU32::new(status.JobId);
            }
            state.terminal = result;
            (first_id || result.is_some()).then_some(JobStatus {
                job_id: state.job_id,
                completion: status.Completion.0,
                hresult: status.PackageStatus.0,
            })
        };
        if let (Some(observe), Some(snapshot)) = (&self.observe, snapshot) {
            // Never run application code under the state lock or unwind through COM.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observe(snapshot)));
        }
        if result.is_some() {
            state
                .lock()
                .map_err(|_| windows::core::Error::from_hresult(E_UNEXPECTED))?
                .terminal_delivered = true;
            ready.notify_all();
        }
        Ok(())
    }
}

pub struct PrintCompletionWaiter {
    state: CompletionState,
}

impl PrintCompletionWaiter {
    pub fn wait(&self) -> windows::core::Result<()> {
        self.wait_for(Duration::from_secs(120))
    }
    fn wait_for(&self, timeout: Duration) -> windows::core::Result<()> {
        let (state, ready) = &*self.state;
        let state = state
            .lock()
            .map_err(|_| windows::core::Error::from_hresult(E_UNEXPECTED))?;
        let (state, _) = ready
            .wait_timeout_while(state, timeout, |state| !state.terminal_delivered)
            .map_err(|_| windows::core::Error::from_hresult(E_UNEXPECTED))?;
        match state.terminal.filter(|_| state.terminal_delivered) {
            Some(Ok(())) => Ok(()),
            Some(Err(code)) => Err(windows::core::Error::from_hresult(code)),
            None => Err(windows::core::Error::from_hresult(TIMED_OUT)),
        }
    }
}

impl IPrintDocumentPackageStatusEvent_Impl for PrintCompletionSource_Impl {
    fn PackageStatusUpdated(
        &self,
        packagestatus: *const PrintDocumentPackageStatus,
    ) -> windows::core::Result<()> {
        // COM guarantees this pointer remains valid for the duration of the callback.
        let status = unsafe { packagestatus.as_ref() }
            .ok_or_else(|| windows::core::Error::from_hresult(E_INVALIDARG))?;
        self.record(status)
    }
}

impl IDispatch_Impl for PrintCompletionSource_Impl {
    fn GetTypeInfoCount(&self) -> windows::core::Result<u32> {
        Ok(0)
    }
    fn GetTypeInfo(&self, _itinfo: u32, _lcid: u32) -> windows::core::Result<ITypeInfo> {
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }
    fn GetIDsOfNames(
        &self,
        _riid: *const windows::core::GUID,
        rgsznames: *const windows::core::PCWSTR,
        cnames: u32,
        _lcid: u32,
        rgdispid: *mut i32,
    ) -> windows::core::Result<()> {
        let names = unsafe { std::slice::from_raw_parts(rgsznames, cnames as usize) };
        let dispid = unsafe { std::slice::from_raw_parts_mut(rgdispid, cnames as usize) };
        let mut unknown_found = false;
        for (name, dispid) in names.iter().zip(dispid.iter_mut()) {
            if *name == w!("PackageStatusUpdated") {
                *dispid = 1;
            } else {
                *dispid = DISPID_UNKNOWN;
                unknown_found = true;
            }
        }
        if unknown_found {
            Err(windows::core::Error::from_hresult(DISP_E_UNKNOWNNAME))
        } else {
            Ok(())
        }
    }
    fn Invoke(
        &self,
        dispidmember: i32,
        _riid: *const windows::core::GUID,
        _lcid: u32,
        wflags: DISPATCH_FLAGS,
        pdispparams: *const DISPPARAMS,
        pvarresult: *mut VARIANT,
        pexcepinfo: *mut EXCEPINFO,
        puargerr: *mut u32,
    ) -> windows::core::Result<()> {
        if dispidmember == 1 && wflags == DISPATCH_METHOD {
            if !pvarresult.is_null() {
                unsafe {
                    (*pvarresult) = Default::default();
                }
            }
            let params = unsafe { &*pdispparams };
            if params.cArgs != 1 {
                return Err(windows::core::Error::from_hresult(DISP_E_BADPARAMCOUNT));
            }
            let arg = unsafe { &*params.rgvarg };
            let vt = unsafe { arg.Anonymous.Anonymous.vt };
            if vt.0 & VT_BYREF.0 == 0 {
                if !puargerr.is_null() {
                    unsafe {
                        *puargerr = 0;
                    }
                }
                return Err(windows::core::Error::from_hresult(DISP_E_TYPEMISMATCH));
            }
            let status = unsafe { arg.Anonymous.Anonymous.Anonymous.byref }
                as *const PrintDocumentPackageStatus;
            if let Err(e) = self.PackageStatusUpdated(status) {
                if !pexcepinfo.is_null() {
                    unsafe {
                        (*pexcepinfo).wCode = 0;
                        (*pexcepinfo).bstrSource = ManuallyDrop::new(BSTR::default());
                        (*pexcepinfo).bstrDescription = ManuallyDrop::new(BSTR::default());
                        (*pexcepinfo).bstrHelpFile = ManuallyDrop::new(BSTR::default());
                        (*pexcepinfo).dwHelpContext = 0;
                        (*pexcepinfo).scode = e.code().0;
                    }
                }
                Err(windows::core::Error::from_hresult(DISP_E_EXCEPTION))
            } else {
                Ok(())
            }
        } else {
            Err(windows::core::Error::from_hresult(DISP_E_MEMBERNOTFOUND))
        }
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use windows::Win32::Storage::Xps::Printing::PrintDocumentPackageCompletion_InProgress;

    fn status(
        completion: windows::Win32::Storage::Xps::Printing::PrintDocumentPackageCompletion,
        code: HRESULT,
    ) -> PrintDocumentPackageStatus {
        PrintDocumentPackageStatus {
            Completion: completion,
            PackageStatus: code,
            ..Default::default()
        }
    }

    #[test]
    fn observed_queue_id_is_available_even_without_a_terminal_event() {
        let (sender, received) = std::sync::mpsc::channel();
        let source = PrintCompletionSource::with_observer(Some(Box::new(move |status| {
            sender.send(status).unwrap();
        })))
        .unwrap();
        let waiter = source.waiter();
        let mut queued = status(PrintDocumentPackageCompletion_InProgress, HRESULT(0));
        source.record(&queued).unwrap();
        assert!(received.try_recv().is_err(), "zero is not a queue job ID");
        queued.JobId = 42;
        source.record(&queued).unwrap();
        assert_eq!(received.try_recv().unwrap().job_id, NonZeroU32::new(42));
        drop(source);
        assert_eq!(
            waiter.wait_for(Duration::ZERO).unwrap_err().code(),
            TIMED_OUT
        );
    }

    #[test]
    fn the_first_queue_id_and_terminal_hresult_survive_repeated_callbacks() {
        let (sender, received) = std::sync::mpsc::channel();
        let source = PrintCompletionSource::with_observer(Some(Box::new(move |status| {
            sender.send(status).unwrap();
        })))
        .unwrap();
        let waiter = source.waiter();
        let mut queued = status(PrintDocumentPackageCompletion_InProgress, HRESULT(0));
        queued.JobId = 42;
        source.record(&queued).unwrap();
        queued.JobId = 99;
        source.record(&queued).unwrap();
        let code = HRESULT(0x80040003_u32 as i32);
        let failed = status(PrintDocumentPackageCompletion_Failed, code);
        source.record(&failed).unwrap();
        source
            .record(&status(
                PrintDocumentPackageCompletion_Completed,
                HRESULT(0),
            ))
            .unwrap();
        let reported: Vec<_> = received.try_iter().collect();
        assert_eq!(reported.len(), 2);
        assert_eq!(reported[0].job_id, NonZeroU32::new(42));
        assert_eq!(reported[1].job_id, NonZeroU32::new(42));
        assert_eq!(
            reported[1].completion,
            PrintDocumentPackageCompletion_Failed.0
        );
        assert_eq!(reported[1].hresult, code.0);
        assert_eq!(waiter.wait_for(Duration::ZERO).unwrap_err().code(), code);
    }

    #[test]
    fn late_failure_hresult_is_preserved_after_pages_finish() {
        let source = PrintCompletionSource::new().unwrap();
        let waiter = source.waiter();
        let code = HRESULT(0x80070005_u32 as i32);
        source
            .record(&status(
                PrintDocumentPackageCompletion_InProgress,
                HRESULT(0),
            ))
            .unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(10));
                source
                    .record(&status(PrintDocumentPackageCompletion_Failed, code))
                    .unwrap();
            });
            assert_eq!(waiter.wait().unwrap_err().code(), code);
        });
    }

    #[test]
    fn canceled_and_failed_without_hresult_are_errors() {
        for (completion, expected) in [
            (PrintDocumentPackageCompletion_Canceled, CANCELED),
            (PrintDocumentPackageCompletion_Failed, E_FAIL),
        ] {
            let source = PrintCompletionSource::new().unwrap();
            source.record(&status(completion, HRESULT(0))).unwrap();
            source
                .record(&status(
                    PrintDocumentPackageCompletion_Completed,
                    HRESULT(0),
                ))
                .unwrap();
            assert_eq!(source.waiter().wait().unwrap_err().code(), expected);
        }
    }

    #[test]
    fn missing_terminal_notification_times_out_without_hanging() {
        let source = PrintCompletionSource::new().unwrap();
        let waiter = source.waiter();
        drop(source);
        assert_eq!(
            waiter
                .wait_for(Duration::from_millis(1))
                .unwrap_err()
                .code(),
            TIMED_OUT
        );
    }

    #[test]
    fn completed_checks_hresult_instead_of_blind_success() {
        for code in [HRESULT(0), E_FAIL] {
            let source = PrintCompletionSource::new().unwrap();
            source
                .record(&status(PrintDocumentPackageCompletion_Completed, code))
                .unwrap();
            assert_eq!(
                source.waiter().wait().map_err(|e| e.code()),
                code.ok().map_err(|e| e.code())
            );
        }
    }
}
