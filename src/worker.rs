//! Background PKG -> ISO extraction worker.
//!
//! The main thread keeps downloading the next queue item while this worker
//! reparses/decrypts the previous downloaded PKG and writes its temporary ISO.
//! Only one extraction runs at a time, and the UI only polls atomics until it
//! joins the worker thread.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use psp::sys;

use pkgp::pkg;
use pkgp::psar;

use crate::sysio::{self, File};

const MAX_PATH: usize = 192;
const STATE_IDLE: u32 = 0;
const STATE_RUNNING: u32 = 1;
const STATE_DONE: u32 = 2;
const STATE_FAILED: u32 = 3;
const STATE_CANCELED: u32 = 4;

#[derive(Clone, Copy)]
pub enum Failure {
    OpenPkg,
    CreateIso,
    SaveIso,
    Pkg(pkg::Error),
}

impl core::fmt::Display for Failure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Failure::OpenPkg => f.write_str("Could not open downloaded PKG"),
            Failure::CreateIso => f.write_str("Could not create temporary ISO"),
            Failure::SaveIso => f.write_str("Could not save ISO image"),
            Failure::Pkg(err) => write!(f, "{err}"),
        }
    }
}

pub enum Outcome {
    Done,
    Failed(Failure),
    Canceled,
}

struct Paths {
    part: [u8; MAX_PATH],
    part_len: usize,
    temp: [u8; MAX_PATH],
    temp_len: usize,
    final_path: [u8; MAX_PATH],
    final_len: usize,
}

impl Paths {
    const fn new() -> Self {
        Self {
            part: [0u8; MAX_PATH],
            part_len: 0,
            temp: [0u8; MAX_PATH],
            temp_len: 0,
            final_path: [0u8; MAX_PATH],
            final_len: 0,
        }
    }
}

struct SharedPaths(UnsafeCell<Paths>);
unsafe impl Sync for SharedPaths {}

struct SharedError(UnsafeCell<Option<pkg::Error>>);
unsafe impl Sync for SharedError {}

static PATHS: SharedPaths = SharedPaths(UnsafeCell::new(Paths::new()));
static ERROR: SharedError = SharedError(UnsafeCell::new(None));
static STATE: AtomicU32 = AtomicU32::new(STATE_IDLE);
static WRITTEN: AtomicU32 = AtomicU32::new(0);
static CANCEL: AtomicBool = AtomicBool::new(false);
static FAILURE_CODE: AtomicU32 = AtomicU32::new(0);

fn copy_path(dst: &mut [u8; MAX_PATH], text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_PATH {
        return None;
    }
    dst[..bytes.len()].copy_from_slice(bytes);
    Some(bytes.len())
}

struct WorkerSink {
    file: File,
    written: u64,
    canceled: bool,
}

impl psar::Sink for WorkerSink {
    fn write(&mut self, data: &[u8]) -> Result<(), psar::Error> {
        if CANCEL.load(Ordering::Relaxed) {
            self.canceled = true;
            return Err(psar::Error::Output);
        }
        if !self.file.write_all(data) {
            return Err(psar::Error::Output);
        }
        self.written += data.len() as u64;
        WRITTEN.store(self.written.min(u32::MAX as u64) as u32, Ordering::Relaxed);
        Ok(())
    }
}

fn extract_to_iso(part: &str, temp: &str, final_path: &str) -> Result<(), Failure> {
    let _ = sysio::remove(temp);
    let Some(pkg_file) = File::open(part) else {
        return Err(Failure::OpenPkg);
    };
    let Some(temp_file) = File::create(temp) else {
        return Err(Failure::CreateIso);
    };
    let mut sink = WorkerSink {
        file: temp_file,
        written: 0,
        canceled: false,
    };
    let result = pkg::extract_eboot_iso(&pkg_file, &mut sink);
    let canceled = sink.canceled || CANCEL.load(Ordering::Relaxed);
    drop(sink);
    drop(pkg_file);

    if canceled {
        let _ = sysio::remove(temp);
        // Signal cancellation through the dedicated state below.
        return Err(Failure::OpenPkg);
    }
    if let Err(err) = result {
        let _ = sysio::remove(temp);
        // A complete but corrupt / unsupported PKG cannot be repaired by
        // resuming it.
        let _ = sysio::remove(part);
        return Err(Failure::Pkg(err));
    }
    if sysio::exists(final_path) {
        let _ = sysio::remove(temp);
        return Ok(());
    }
    if !sysio::rename(temp, final_path) {
        let _ = sysio::remove(temp);
        return Err(Failure::SaveIso);
    }
    let _ = sysio::remove(part);
    Ok(())
}

unsafe extern "C" fn extract_entry(_args: usize, _argp: *mut c_void) -> i32 {
    let paths = unsafe { &*PATHS.0.get() };
    let part = unsafe { core::str::from_utf8_unchecked(&paths.part[..paths.part_len]) };
    let temp = unsafe { core::str::from_utf8_unchecked(&paths.temp[..paths.temp_len]) };
    let final_path =
        unsafe { core::str::from_utf8_unchecked(&paths.final_path[..paths.final_len]) };

    let canceled = CANCEL.load(Ordering::Relaxed);
    if canceled {
        STATE.store(STATE_CANCELED, Ordering::Release);
        return 0;
    }
    match extract_to_iso(part, temp, final_path) {
        Ok(()) => {
            // The final ISO is already renamed into place; a late cancel must
            // not turn a completed extraction back into a queued item.
            STATE.store(STATE_DONE, Ordering::Release);
        }
        Err(failure) => {
            if CANCEL.load(Ordering::Relaxed) {
                STATE.store(STATE_CANCELED, Ordering::Release);
            } else {
                let code = match failure {
                    Failure::OpenPkg => 1,
                    Failure::CreateIso => 2,
                    Failure::SaveIso => 3,
                    Failure::Pkg(err) => {
                        unsafe {
                            *ERROR.0.get() = Some(err);
                        }
                        4
                    }
                };
                FAILURE_CODE.store(code, Ordering::Release);
                STATE.store(STATE_FAILED, Ordering::Release);
            }
        }
    }
    0
}

pub struct ExtractWorker {
    thid: Option<sys::SceUid>,
}

impl ExtractWorker {
    pub fn new() -> Self {
        Self { thid: None }
    }

    pub fn start(&mut self, part: &str, temp: &str, final_path: &str) -> bool {
        if self.thid.is_some() {
            return false;
        }
        let paths = unsafe { &mut *PATHS.0.get() };
        let Some(part_len) = copy_path(&mut paths.part, part) else {
            return false;
        };
        let Some(temp_len) = copy_path(&mut paths.temp, temp) else {
            return false;
        };
        let Some(final_len) = copy_path(&mut paths.final_path, final_path) else {
            return false;
        };
        paths.part_len = part_len;
        paths.temp_len = temp_len;
        paths.final_len = final_len;

        WRITTEN.store(0, Ordering::Relaxed);
        CANCEL.store(false, Ordering::Relaxed);
        FAILURE_CODE.store(0, Ordering::Release);
        unsafe {
            *ERROR.0.get() = None;
        }
        STATE.store(STATE_RUNNING, Ordering::Release);

        let id = unsafe {
            sys::sceKernelCreateThread(
                b"pkgp_extract\0".as_ptr(),
                extract_entry,
                40,
                0x20000,
                sys::ThreadAttributes::USER | sys::ThreadAttributes::VFPU,
                ptr::null_mut(),
            )
        };
        if id.0 < 0 {
            STATE.store(STATE_IDLE, Ordering::Release);
            return false;
        }
        let started = unsafe { sys::sceKernelStartThread(id, 0, ptr::null_mut()) };
        if started < 0 {
            unsafe {
                sys::sceKernelDeleteThread(id);
            }
            STATE.store(STATE_IDLE, Ordering::Release);
            return false;
        }
        self.thid = Some(id);
        true
    }

    pub fn written(&self) -> u64 {
        WRITTEN.load(Ordering::Relaxed) as u64
    }

    fn current_outcome(&self) -> Option<Outcome> {
        match STATE.load(Ordering::Acquire) {
            STATE_RUNNING => None,
            STATE_CANCELED => Some(Outcome::Canceled),
            STATE_FAILED => {
                let pkg_err = unsafe { *ERROR.0.get() };
                let failure = match FAILURE_CODE.load(Ordering::Acquire) {
                    1 => Failure::OpenPkg,
                    2 => Failure::CreateIso,
                    3 => Failure::SaveIso,
                    _ => match pkg_err {
                        Some(err) => Failure::Pkg(err),
                        None => Failure::Pkg(pkg::Error::Io),
                    },
                };
                Some(Outcome::Failed(failure))
            }
            _ => Some(Outcome::Done),
        }
    }

    /// Checks whether the worker has finished without blocking.
    pub fn poll(&self) -> Option<Outcome> {
        self.current_outcome()
    }

    pub fn cancel(&self) {
        CANCEL.store(true, Ordering::Relaxed);
    }

    /// Waits for the worker to exit, deletes the thread and reports the result.
    pub fn finish(&mut self) -> Outcome {
        if let Some(id) = self.thid.take() {
            unsafe {
                sys::sceKernelWaitThreadEnd(id, ptr::null_mut());
                sys::sceKernelDeleteThread(id);
            }
        }
        self.current_outcome().unwrap_or(Outcome::Canceled)
    }
}

impl Drop for ExtractWorker {
    fn drop(&mut self) {
        if self.thid.is_some() {
            self.cancel();
            let _ = self.finish();
        }
    }
}
