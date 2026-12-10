use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

#[non_exhaustive]
pub struct ComInitializer {
    /// Whether `CoInitializeEx` succeeded (`S_OK` or `S_FALSE`), which a `CoUninitialize` must
    /// balance. It fails with `RPC_E_CHANGED_MODE` on a thread already in a single-threaded
    /// apartment; COM then stays as the thread's owner set it up, and is not uninitialized here.
    initialized: bool,
}
impl ComInitializer {
    pub fn new() -> ComInitializer {
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        ComInitializer { initialized }
    }
}
impl Drop for ComInitializer {
    fn drop(&mut self) {
        if self.initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ComInitializer;
    use windows::Win32::Foundation::S_FALSE;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

    /// On a thread its owner put in a single-threaded apartment, the initializer's
    /// multithreaded request fails, and dropping it must leave the owner's apartment in place.
    #[test]
    fn a_failed_initialization_leaves_the_threads_apartment_in_place() {
        std::thread::spawn(|| unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            drop(ComInitializer::new());
            // S_FALSE: the apartment is still initialized; S_OK would mean it had been torn down.
            let again = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            CoUninitialize();
            CoUninitialize();
            assert_eq!(again, S_FALSE);
        })
        .join()
        .unwrap();
    }
}
