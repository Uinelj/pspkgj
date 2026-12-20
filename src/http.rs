//! Minimal PSP HTTP client for resumable NoPayStation PKG downloads.
//!
//! The stack is initialized lazily the first time a game is downloaded. Each
//! request uses `sceHttp` with an HTTP `Range` header when a partial file is
//! being resumed, and streams the response directly to disk in small chunks so
//! large packages do not need to fit in memory.

use alloc::format;
use alloc::vec;
use core::ffi::c_void;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use psp::sys::{self, NetModule};

use pkgp::download::{self, ResumePlan};

use crate::sysio::{self, File};

const CHUNK_SIZE: usize = 64 * 1024;
// PPSSPP's sceHttp HLE buffers a whole response in memory and refuses bodies
// over 64 MiB. If a large open-ended transfer comes back empty, retry it as
// bounded Range requests (each well under that cap). Real PSP hardware keeps
// using the normal streaming path.
const RANGE_FALLBACK_THRESHOLD: u64 = 48 * 1024 * 1024;
const RANGE_CHUNK_SIZE: u64 = 8 * 1024 * 1024;
const RANGE_READ_SIZE: usize = 256 * 1024;
const URL_BUF_LEN: usize = 2048;
const WIFI_TIMEOUT_US: i64 = 20_000_000;
const WIFI_POLL_US: u32 = 50_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Loading one of the PSP network modules failed.
    ModuleLoad {
        module: &'static str,
        code: i32,
    },
    /// One of the network stack initialization calls failed.
    StackInit {
        stage: &'static str,
        code: i32,
    },
    /// Creating the HTTP template failed.
    Template(i32),
    /// Only plain `http://` URLs are supported.
    UnsupportedUrl,
    UrlTooLong,
    /// Querying the access-point state failed.
    WifiState(i32),
    /// Asking the PSP to connect to the saved access point failed.
    WifiConnect(i32),
    WifiTimeout,
    Connection(i32),
    Request(i32),
    RangeHeader(i32),
    Send(i32),
    StatusQuery(i32),
    BadStatus(i32),
    Read(i32),
    /// Reading or writing the local partial file failed.
    Io,
    /// The server sent more bytes than the catalog size.
    SizeMismatch {
        expected: u64,
        actual: u64,
    },
    /// The connection ended before the catalog size was reached.
    Incomplete {
        expected: u64,
        received: u64,
    },
    /// The server answered a bounded Range request with the full body.
    RangeNotSupported,
    /// A zero-length PKG was received when the catalog had no size.
    Empty,
    Canceled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::ModuleLoad { module, code } => {
                write!(f, "Could not load {module} (0x{:08X})", *code as u32)
            }
            Error::StackInit { stage, code } => {
                write!(f, "{stage} failed (0x{:08X})", *code as u32)
            }
            Error::Template(code) => write!(f, "HTTP init failed (0x{:08X})", *code as u32),
            Error::UnsupportedUrl => f.write_str("Only http:// NPS links are supported"),
            Error::UrlTooLong => f.write_str("Download URL is too long"),
            Error::WifiState(code) => write!(f, "Wi-Fi state failed (0x{:08X})", *code as u32),
            Error::WifiConnect(code) => write!(f, "Wi-Fi connect failed (0x{:08X})", *code as u32),
            Error::WifiTimeout => f.write_str("Wi-Fi connection timed out"),
            Error::Connection(code) => write!(f, "HTTP connect failed (0x{:08X})", *code as u32),
            Error::Request(code) => write!(f, "HTTP request failed (0x{:08X})", *code as u32),
            Error::RangeHeader(code) => write!(f, "Range request failed (0x{:08X})", *code as u32),
            Error::Send(code) => write!(f, "HTTP send failed (0x{:08X})", *code as u32),
            Error::StatusQuery(code) => {
                write!(f, "HTTP status query failed (0x{:08X})", *code as u32)
            }
            Error::BadStatus(status) => write!(f, "Server returned HTTP {status}"),
            Error::Read(code) => write!(f, "HTTP read failed (0x{:08X})", *code as u32),
            Error::Io => f.write_str("Memory Stick read/write failed"),
            Error::SizeMismatch { expected, actual } => {
                write!(f, "Wrong download size ({actual} vs {expected})")
            }
            Error::Incomplete { expected, received } => {
                write!(f, "Download stopped at {received} of {expected} bytes")
            }
            Error::RangeNotSupported => {
                f.write_str("Server ignored Range request needed for large downloads")
            }
            Error::Empty => f.write_str("Server sent an empty response"),
            Error::Canceled => f.write_str("Download canceled"),
        }
    }
}

fn write_c_buf(text: &str, buf: &mut [u8]) -> Option<*mut u8> {
    let bytes = text.as_bytes();
    if bytes.len() + 1 > buf.len() {
        return None;
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    buf[bytes.len()] = 0;
    Some(buf.as_mut_ptr())
}

struct ConnectionGuard(i32);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        unsafe {
            sys::sceHttpDeleteConnection(self.0);
        }
    }
}

struct RequestGuard(i32);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        unsafe {
            sys::sceHttpDeleteRequest(self.0);
        }
    }
}

static NET_STATE_LOCK: AtomicBool = AtomicBool::new(false);
static NET_REFCOUNT: AtomicU32 = AtomicU32::new(0);
static NET_BASE_HELD: AtomicBool = AtomicBool::new(false);

fn lock_net_state() {
    while NET_STATE_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        unsafe {
            sys::sceKernelDelayThread(100);
        }
    }
}

fn unlock_net_state() {
    NET_STATE_LOCK.store(false, Ordering::Release);
}

/// Initializes the PSP network stack and keeps one reference alive for the
/// rest of the session. This lets the UI open the native network connection
/// dialog without tearing down the APCTL connection when temporary clients
/// are dropped.
pub fn ensure_network_base() -> Result<(), Error> {
    if NET_BASE_HELD.load(Ordering::Acquire) {
        return Ok(());
    }
    acquire_network_stack()?;
    NET_BASE_HELD.store(true, Ordering::Release);
    Ok(())
}

/// Whether APCTL currently reports an infrastructure connection with an IP.
pub fn is_online() -> bool {
    let mut state = sys::ApctlState::Disconnected;
    let code = unsafe { sys::sceNetApctlGetState(&mut state) };
    code >= 0 && matches!(state, sys::ApctlState::GotIp)
}

/// Initializes the shared PSP network/HTTP stack once. Queue and icon HTTP
/// clients share it, so a slow icon fetch can never block a queue download.
fn acquire_network_stack() -> Result<(), Error> {
    lock_net_state();
    let count = NET_REFCOUNT.load(Ordering::Relaxed);
    if count > 0 {
        NET_REFCOUNT.store(count + 1, Ordering::Relaxed);
        unlock_net_state();
        return Ok(());
    }

    let result = (|| -> Result<(), Error> {
        // rust-psp's NetModule enum omits PSP_NET_MODULE_PARSEHTTP (5),
        // so its `NetHttp` discriminant is actually ParseHTTP and `NetSsl`
        // is actually PSP_NET_MODULE_HTTP (6). The real HTTP module must
        // be loaded or `sceHttpInit` fails on PSP hardware.
        let modules = [
            (NetModule::NetCommon, "NetCommon"),
            (NetModule::NetInet, "NetInet"),
            (NetModule::NetParseUri, "NetParseUri"),
            (NetModule::NetHttp, "NetParseHttp"),
            (NetModule::NetSsl, "NetHttp"),
        ];
        for (module, name) in modules {
            let code = unsafe { sys::sceUtilityLoadNetModule(module) };
            if code < 0 {
                return Err(Error::ModuleLoad { module: name, code });
            }
        }
        unsafe {
            let code = sys::sceNetInit(128 * 1024, 42, 4 * 1024, 42, 4 * 1024);
            if code < 0 {
                return Err(Error::StackInit {
                    stage: "sceNetInit",
                    code,
                });
            }
            let code = sys::sceNetInetInit();
            if code < 0 {
                return Err(Error::StackInit {
                    stage: "sceNetInetInit",
                    code,
                });
            }
            let code = sys::sceNetResolverInit();
            if code < 0 {
                return Err(Error::StackInit {
                    stage: "sceNetResolverInit",
                    code,
                });
            }
            let code = sys::sceNetApctlInit(0x8000, 48);
            if code < 0 {
                return Err(Error::StackInit {
                    stage: "sceNetApctlInit",
                    code,
                });
            }
            let code = sys::sceHttpInit(0x40000);
            if code < 0 {
                return Err(Error::StackInit {
                    stage: "sceHttpInit",
                    code,
                });
            }
        }
        Ok(())
    })();

    match &result {
        Ok(()) => NET_REFCOUNT.store(1, Ordering::Relaxed),
        Err(_) => NET_REFCOUNT.store(0, Ordering::Relaxed),
    }
    unlock_net_state();
    result
}

fn release_network_stack() {
    lock_net_state();
    let count = NET_REFCOUNT.load(Ordering::Relaxed);
    if count <= 1 {
        NET_REFCOUNT.store(0, Ordering::Relaxed);
        unsafe {
            sys::sceHttpEnd();
            sys::sceNetApctlTerm();
            sys::sceNetResolverTerm();
            sys::sceNetInetTerm();
            sys::sceNetTerm();
            sys::sceUtilityUnloadNetModule(NetModule::NetSsl);
            sys::sceUtilityUnloadNetModule(NetModule::NetHttp);
            sys::sceUtilityUnloadNetModule(NetModule::NetParseUri);
            sys::sceUtilityUnloadNetModule(NetModule::NetInet);
            sys::sceUtilityUnloadNetModule(NetModule::NetCommon);
        }
    } else {
        NET_REFCOUNT.store(count - 1, Ordering::Relaxed);
    }
    unlock_net_state();
}

/// Initialized PSP network stack and HTTP template.
pub struct HttpClient {
    template: i32,
}

impl HttpClient {
    pub fn new() -> Result<Self, Error> {
        Self::new_with_timeouts(15_000_000, 15_000_000, 30_000_000)
    }

    /// Short-timeout client for background icon fetches. Icon transfers yield
    /// to the queue manager and must not hold the network for long.
    pub fn new_icon() -> Result<Self, Error> {
        Self::new_with_timeouts(3_000_000, 3_000_000, 2_500_000)
    }

    fn new_with_timeouts(connect_us: u32, send_us: u32, recv_us: u32) -> Result<Self, Error> {
        acquire_network_stack()?;
        let mut agent = *b"pkgp/0.3.4\0";
        let template = unsafe { sys::sceHttpCreateTemplate(agent.as_mut_ptr(), 1, 0) };
        if template < 0 {
            release_network_stack();
            return Err(Error::Template(template));
        }
        unsafe {
            // These are best-effort: the PSP ignores unsupported options and
            // still applies the stack defaults.
            let _ = sys::sceHttpEnableRedirect(template);
            let _ = sys::sceHttpSetConnectTimeOut(template, connect_us);
            let _ = sys::sceHttpSetSendTimeOut(template, send_us);
            let _ = sys::sceHttpSetRecvTimeOut(template, recv_us);
            let _ = sys::sceHttpSetResolveRetry(template, 2);
            let _ = sys::sceHttpSetResolveTimeOut(template, 10_000_000);
        }
        Ok(Self { template })
    }

    fn wait_online(
        &self,
        should_cancel: &mut dyn FnMut() -> bool,
        on_network: &mut dyn FnMut(bool),
    ) -> Result<(), Error> {
        let mut state = sys::ApctlState::Disconnected;
        let code = unsafe { sys::sceNetApctlGetState(&mut state) };
        if code < 0 {
            return Err(Error::WifiState(code));
        }
        if matches!(state, sys::ApctlState::GotIp) {
            on_network(false);
            return Ok(());
        }
        on_network(true);

        if matches!(state, sys::ApctlState::Disconnected) {
            let code = unsafe { sys::sceNetApctlConnect(1) };
            if code < 0 {
                return Err(Error::WifiConnect(code));
            }
        }

        let start = unsafe { sys::sceKernelGetSystemTimeWide() };
        loop {
            if should_cancel() {
                return Err(Error::Canceled);
            }
            let mut state = sys::ApctlState::Disconnected;
            let code = unsafe { sys::sceNetApctlGetState(&mut state) };
            if code < 0 {
                return Err(Error::WifiState(code));
            }
            if matches!(state, sys::ApctlState::GotIp) {
                on_network(false);
                return Ok(());
            }
            let now = unsafe { sys::sceKernelGetSystemTimeWide() };
            if now.saturating_sub(start) >= WIFI_TIMEOUT_US {
                return Err(Error::WifiTimeout);
            }
            unsafe {
                sys::sceKernelDelayThread(WIFI_POLL_US);
            }
        }
    }

    /// Downloads `url` to `path`, resuming a partial file when possible.
    ///
    /// Large transfers first try the normal streaming request. If an HTTP HLE
    /// (PPSSPP) returns an empty body because its 64 MiB response buffer cannot
    /// hold the whole file, the download transparently falls back to bounded
    /// Range requests so it still streams to disk in chunks.
    ///
    /// `on_progress` receives `(bytes_on_disk, expected_total)` and returns
    /// `false` to cancel. `should_cancel` is polled while waiting for Wi-Fi.
    pub fn download_to_file(
        &self,
        url: &str,
        path: &str,
        expected_size: u64,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
        should_cancel: &mut dyn FnMut() -> bool,
        on_network: &mut dyn FnMut(bool),
    ) -> Result<(), Error> {
        let existing = if sysio::exists(path) {
            sysio::file_size(path).ok_or(Error::Io)?
        } else {
            0
        };
        match self.download_streaming(
            url,
            path,
            expected_size,
            on_progress,
            should_cancel,
            on_network,
        ) {
            Err(Error::Incomplete { expected, received })
                if expected_size > RANGE_FALLBACK_THRESHOLD && received <= existing =>
            {
                if should_cancel() {
                    return Err(Error::Canceled);
                }
                self.download_in_ranges(url, path, expected, on_progress, should_cancel, on_network)
            }
            other => other,
        }
    }

    fn download_streaming(
        &self,
        url: &str,
        path: &str,
        expected_size: u64,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
        should_cancel: &mut dyn FnMut() -> bool,
        on_network: &mut dyn FnMut(bool),
    ) -> Result<(), Error> {
        let existing = if sysio::exists(path) {
            sysio::file_size(path).ok_or(Error::Io)?
        } else {
            0
        };
        let plan = download::plan_resume(existing, expected_size);
        if matches!(plan, ResumePlan::Complete) {
            return if on_progress(expected_size, expected_size) {
                Ok(())
            } else {
                Err(Error::Canceled)
            };
        }

        if !url.starts_with("http://") {
            return Err(Error::UnsupportedUrl);
        }
        let mut url_buf = [0u8; URL_BUF_LEN];
        let Some(url_ptr) = write_c_buf(url, &mut url_buf) else {
            return Err(Error::UrlTooLong);
        };

        self.wait_online(should_cancel, on_network)?;
        if should_cancel() {
            return Err(Error::Canceled);
        }

        let offset = match plan {
            ResumePlan::Resume(offset) => offset,
            ResumePlan::Start | ResumePlan::Restart | ResumePlan::Complete => 0,
        };

        let connection = unsafe { sys::sceHttpCreateConnectionWithURL(self.template, url_ptr, 0) };
        if connection < 0 {
            return Err(Error::Connection(connection));
        }
        let _connection_guard = ConnectionGuard(connection);

        let request = unsafe {
            sys::sceHttpCreateRequestWithURL(connection, sys::HttpMethod::Get, url_ptr, 0)
        };
        if request < 0 {
            return Err(Error::Request(request));
        }
        let _request_guard = RequestGuard(request);

        if offset > 0 {
            let range = format!("bytes={offset}-");
            let mut range_buf = [0u8; 64];
            let Some(range_ptr) = write_c_buf(&range, &mut range_buf) else {
                return Err(Error::UrlTooLong);
            };
            let mut name_buf = *b"Range\0";
            let code =
                unsafe { sys::sceHttpAddExtraHeader(request, name_buf.as_mut_ptr(), range_ptr, 0) };
            if code < 0 {
                return Err(Error::RangeHeader(code));
            }
        }

        let code = unsafe { sys::sceHttpSendRequest(request, core::ptr::null_mut(), 0) };
        if code < 0 {
            return Err(Error::Send(code));
        }

        let mut status = 0i32;
        let code = unsafe { sys::sceHttpGetStatusCode(request, &mut status) };
        if code < 0 {
            return Err(Error::StatusQuery(code));
        }
        if status != 200 && status != 206 {
            return Err(Error::BadStatus(status));
        }

        // If a Range was requested and the server answers 206, append to the
        // partial file. A 200 response means the server ignored Range (or this
        // is a fresh attempt), so start the file over from byte zero.
        let append = offset > 0 && status == 206;
        let start_offset = if append { offset } else { 0 };

        if !on_progress(start_offset, expected_size) {
            return Err(Error::Canceled);
        }
        if should_cancel() {
            return Err(Error::Canceled);
        }

        let mut file = if append {
            File::append(path).ok_or(Error::Io)?
        } else {
            File::create(path).ok_or(Error::Io)?
        };

        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut pending = 0usize;
        let mut received = start_offset;
        loop {
            if should_cancel() {
                unsafe {
                    sys::sceHttpAbortRequest(request);
                }
                return Err(Error::Canceled);
            }
            let space = CHUNK_SIZE - pending;
            let read = unsafe {
                sys::sceHttpReadData(
                    request,
                    buf.as_mut_ptr().add(pending) as *mut c_void,
                    space as u32,
                )
            };
            if read < 0 {
                return Err(Error::Read(read));
            }
            if read == 0 {
                break;
            }
            let read = read as usize;
            let next = received.saturating_add(read as u64);
            if expected_size > 0 && next > expected_size {
                drop(file);
                let _ = sysio::remove(path);
                return Err(Error::SizeMismatch {
                    expected: expected_size,
                    actual: next,
                });
            }
            pending += read;
            received = next;
            if pending == CHUNK_SIZE {
                if !file.write_all(&buf[..pending]) {
                    return Err(Error::Io);
                }
                pending = 0;
            }
            if !on_progress(received, expected_size) {
                unsafe {
                    sys::sceHttpAbortRequest(request);
                }
                return Err(Error::Canceled);
            }
        }
        if pending > 0 && !file.write_all(&buf[..pending]) {
            return Err(Error::Io);
        }

        drop(file);
        if expected_size > 0 && received != expected_size {
            return Err(Error::Incomplete {
                expected: expected_size,
                received,
            });
        }
        if expected_size == 0 && received == 0 {
            let _ = sysio::remove(path);
            return Err(Error::Empty);
        }
        Ok(())
    }

    /// Continues a large download using bounded `Range: bytes=a-b` requests.
    /// Each response is at most `RANGE_CHUNK_SIZE`, keeping it below the HTTP
    /// response buffer used by PPSSPP and writing bytes directly to disk.
    fn download_in_ranges(
        &self,
        url: &str,
        path: &str,
        expected_size: u64,
        on_progress: &mut dyn FnMut(u64, u64) -> bool,
        should_cancel: &mut dyn FnMut() -> bool,
        on_network: &mut dyn FnMut(bool),
    ) -> Result<(), Error> {
        if expected_size == 0 {
            return Err(Error::Incomplete {
                expected: expected_size,
                received: 0,
            });
        }
        if !url.starts_with("http://") {
            return Err(Error::UnsupportedUrl);
        }
        let mut url_buf = [0u8; URL_BUF_LEN];
        let Some(url_ptr) = write_c_buf(url, &mut url_buf) else {
            return Err(Error::UrlTooLong);
        };

        let existing = if sysio::exists(path) {
            sysio::file_size(path).ok_or(Error::Io)?
        } else {
            0
        };
        let mut offset = match download::plan_resume(existing, expected_size) {
            ResumePlan::Complete => {
                return if on_progress(expected_size, expected_size) {
                    Ok(())
                } else {
                    Err(Error::Canceled)
                };
            }
            ResumePlan::Resume(offset) => offset,
            ResumePlan::Start | ResumePlan::Restart => 0,
        };

        self.wait_online(should_cancel, on_network)?;
        if should_cancel() {
            return Err(Error::Canceled);
        }
        if !on_progress(offset, expected_size) {
            return Err(Error::Canceled);
        }

        let mut file = if offset > 0 {
            File::append(path).ok_or(Error::Io)?
        } else {
            File::create(path).ok_or(Error::Io)?
        };
        let mut buf = vec![0u8; RANGE_READ_SIZE];

        while offset < expected_size {
            if should_cancel() {
                return Err(Error::Canceled);
            }
            let chunk_end = offset
                .saturating_add(RANGE_CHUNK_SIZE - 1)
                .min(expected_size - 1);
            let chunk_len = chunk_end - offset + 1;
            let range = format!("bytes={offset}-{chunk_end}");

            let connection =
                unsafe { sys::sceHttpCreateConnectionWithURL(self.template, url_ptr, 0) };
            if connection < 0 {
                return Err(Error::Connection(connection));
            }
            let _connection_guard = ConnectionGuard(connection);
            let request = unsafe {
                sys::sceHttpCreateRequestWithURL(connection, sys::HttpMethod::Get, url_ptr, 0)
            };
            if request < 0 {
                return Err(Error::Request(request));
            }
            let _request_guard = RequestGuard(request);

            let mut range_buf = [0u8; 64];
            let Some(range_ptr) = write_c_buf(&range, &mut range_buf) else {
                return Err(Error::UrlTooLong);
            };
            let mut name_buf = *b"Range\0";
            let code =
                unsafe { sys::sceHttpAddExtraHeader(request, name_buf.as_mut_ptr(), range_ptr, 0) };
            if code < 0 {
                return Err(Error::RangeHeader(code));
            }
            let code = unsafe { sys::sceHttpSendRequest(request, core::ptr::null_mut(), 0) };
            if code < 0 {
                return Err(Error::Send(code));
            }
            let mut status = 0i32;
            let code = unsafe { sys::sceHttpGetStatusCode(request, &mut status) };
            if code < 0 {
                return Err(Error::StatusQuery(code));
            }
            if status == 200 {
                return Err(Error::RangeNotSupported);
            }
            if status != 206 {
                return Err(Error::BadStatus(status));
            }

            let mut chunk_received = 0u64;
            loop {
                if should_cancel() {
                    unsafe {
                        sys::sceHttpAbortRequest(request);
                    }
                    return Err(Error::Canceled);
                }
                let read = unsafe {
                    sys::sceHttpReadData(
                        request,
                        buf.as_mut_ptr() as *mut c_void,
                        RANGE_READ_SIZE as u32,
                    )
                };
                if read < 0 {
                    return Err(Error::Read(read));
                }
                if read == 0 {
                    break;
                }
                let read = read as u64;
                if chunk_received.saturating_add(read) > chunk_len {
                    unsafe {
                        sys::sceHttpAbortRequest(request);
                    }
                    return Err(Error::SizeMismatch {
                        expected: expected_size,
                        actual: offset.saturating_add(chunk_received).saturating_add(read),
                    });
                }
                if !file.write_all(&buf[..read as usize]) {
                    return Err(Error::Io);
                }
                chunk_received += read;
                offset += read;
                if !on_progress(offset, expected_size) {
                    unsafe {
                        sys::sceHttpAbortRequest(request);
                    }
                    return Err(Error::Canceled);
                }
            }

            if chunk_received != chunk_len {
                return Err(Error::Incomplete {
                    expected: expected_size,
                    received: offset,
                });
            }
        }

        drop(file);
        Ok(())
    }
}

impl Drop for HttpClient {
    fn drop(&mut self) {
        unsafe {
            sys::sceHttpDeleteTemplate(self.template);
        }
        release_network_stack();
    }
}
