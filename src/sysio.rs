//! Thin wrappers over the PSP file APIs.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_void;

use psp::sys::{self, SceUid};

use pkgp::iso9660::{self, ReadAt};
use pkgp::psar;

const PATH_BUF_LEN: usize = 1024;

/// Copies `path` and a trailing NUL into `buf`, returning a pointer to it.
fn c_path(path: &str, buf: &mut [u8; PATH_BUF_LEN]) -> Option<*const u8> {
    let bytes = path.as_bytes();
    if bytes.len() + 1 > PATH_BUF_LEN {
        return None;
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    buf[bytes.len()] = 0;
    Some(buf.as_ptr())
}

pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// Lists a directory, skipping `.` and `..`.
pub fn read_dir(path: &str) -> Result<Vec<DirEntry>, i32> {
    let mut buf = [0u8; PATH_BUF_LEN];
    let Some(path_ptr) = c_path(path, &mut buf) else {
        return Err(-1);
    };

    let fd = unsafe { sys::sceIoDopen(path_ptr) };
    if fd.0 < 0 {
        return Err(fd.0);
    }

    let mut entries = Vec::new();
    let mut error = None;
    loop {
        let mut dirent: sys::SceIoDirent = unsafe { core::mem::zeroed() };
        let result = unsafe { sys::sceIoDread(fd, &mut dirent) };
        if result < 0 {
            error = Some(result);
            break;
        }
        if result == 0 {
            break;
        }

        let name_bytes = &dirent.d_name;
        let len = name_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_bytes.len());
        if len == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&name_bytes[..len]).into_owned();
        if name == "." || name == ".." {
            continue;
        }

        entries.push(DirEntry {
            name,
            is_dir: dirent.d_stat.st_mode.contains(sys::IoStatMode::IFDIR),
            size: u64::try_from(dirent.d_stat.st_size).unwrap_or(0),
        });
    }

    unsafe { sys::sceIoDclose(fd) };
    match error {
        Some(code) => Err(code),
        None => Ok(entries),
    }
}

/// An open file on the memory stick or internal storage.
pub struct File {
    fd: SceUid,
}

impl File {
    fn open_with_flags(path: &str, flags: sys::IoOpenFlags) -> Option<File> {
        let mut buf = [0u8; PATH_BUF_LEN];
        let path_ptr = c_path(path, &mut buf)?;
        let fd = unsafe { sys::sceIoOpen(path_ptr, flags, 0o777) };
        (fd.0 >= 0).then_some(File { fd })
    }

    pub fn open(path: &str) -> Option<File> {
        Self::open_with_flags(path, sys::IoOpenFlags::RD_ONLY)
    }

    /// Creates or truncates a file for writing.
    pub fn create(path: &str) -> Option<File> {
        Self::open_with_flags(
            path,
            sys::IoOpenFlags::WR_ONLY | sys::IoOpenFlags::CREAT | sys::IoOpenFlags::TRUNC,
        )
    }

    /// Opens a file for appending, creating it if necessary.
    pub fn append(path: &str) -> Option<File> {
        Self::open_with_flags(
            path,
            sys::IoOpenFlags::WR_ONLY | sys::IoOpenFlags::CREAT | sys::IoOpenFlags::APPEND,
        )
    }

    /// Reads until end of file, appending to `out`.
    pub fn read_to_end(&mut self, out: &mut Vec<u8>) -> bool {
        let mut buf = [0u8; 8192];
        loop {
            let read = unsafe {
                sys::sceIoRead(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len() as u32)
            };
            if read < 0 {
                return false;
            }
            if read == 0 {
                return true;
            }
            out.extend_from_slice(&buf[..read as usize]);
        }
    }

    /// Writes all of `data` or reports failure.
    pub fn write_all(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let len = data.len().min(u32::MAX as usize);
            let written = unsafe { sys::sceIoWrite(self.fd, data.as_ptr() as *const c_void, len) };
            if written <= 0 {
                return false;
            }
            let written = written as usize;
            data = &data[written..];
        }
        true
    }
}

impl Drop for File {
    fn drop(&mut self) {
        unsafe { sys::sceIoClose(self.fd) };
    }
}

impl psar::Sink for File {
    fn write(&mut self, data: &[u8]) -> Result<(), psar::Error> {
        self.write_all(data)
            .then_some(())
            .ok_or(psar::Error::Output)
    }
}

impl ReadAt for File {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, iso9660::Error> {
        let offset = i64::try_from(offset).map_err(|_| iso9660::Error::Io)?;
        if unsafe { sys::sceIoLseek(self.fd, offset, sys::IoWhence::Set) } < 0 {
            return Err(iso9660::Error::Io);
        }
        let wanted = buf.len().min(u32::MAX as usize) as u32;
        let read = unsafe { sys::sceIoRead(self.fd, buf.as_mut_ptr() as *mut c_void, wanted) };
        if read < 0 {
            Err(iso9660::Error::Io)
        } else {
            Ok(read as usize)
        }
    }
}

/// Whether a file or directory exists at `path`.
pub fn exists(path: &str) -> bool {
    let mut buf = [0u8; PATH_BUF_LEN];
    let Some(path_ptr) = c_path(path, &mut buf) else {
        return false;
    };
    let mut stat: sys::SceIoStat = unsafe { core::mem::zeroed() };
    unsafe { sys::sceIoGetstat(path_ptr, &mut stat) >= 0 }
}

/// Size of a file in bytes.
pub fn file_size(path: &str) -> Option<u64> {
    let mut buf = [0u8; PATH_BUF_LEN];
    let path_ptr = c_path(path, &mut buf)?;
    let mut stat: sys::SceIoStat = unsafe { core::mem::zeroed() };
    if unsafe { sys::sceIoGetstat(path_ptr, &mut stat) } < 0 {
        return None;
    }
    u64::try_from(stat.st_size).ok()
}

/// Creates `path` and any missing parent directories.
pub fn mkdir_all(path: &str) -> bool {
    if exists(path) {
        return true;
    }
    if let Some((parent, _)) = path.rsplit_once('/') {
        if !parent.is_empty() && !parent.ends_with(':') && !mkdir_all(parent) {
            return false;
        }
    }
    let mut buf = [0u8; PATH_BUF_LEN];
    let Some(path_ptr) = c_path(path, &mut buf) else {
        return false;
    };
    let result = unsafe { sys::sceIoMkdir(path_ptr, 0o777) };
    result >= 0 || exists(path)
}

/// Deletes a file. Succeeds if it was already gone.
pub fn remove(path: &str) -> bool {
    if !exists(path) {
        return true;
    }
    let mut buf = [0u8; PATH_BUF_LEN];
    let Some(path_ptr) = c_path(path, &mut buf) else {
        return false;
    };
    unsafe { sys::sceIoRemove(path_ptr) >= 0 }
}

/// Renames a file within a storage device.
pub fn rename(old_path: &str, new_path: &str) -> bool {
    let mut old_buf = [0u8; PATH_BUF_LEN];
    let mut new_buf = [0u8; PATH_BUF_LEN];
    let Some(old_ptr) = c_path(old_path, &mut old_buf) else {
        return false;
    };
    let Some(new_ptr) = c_path(new_path, &mut new_buf) else {
        return false;
    };
    unsafe { sys::sceIoRename(old_ptr, new_ptr) >= 0 }
}

#[repr(C)]
struct DeviceSize {
    max_clusters: u32,
    free_clusters: u32,
    max_sectors: u32,
    sector_size: u32,
    sector_count: u32,
}

/// Free bytes reported by the storage device (Memory Stick or PSP Go storage).
/// Returns `None` when the device does not support the capacity query.
pub fn free_space(device: &str) -> Option<u64> {
    let mut buf = [0u8; PATH_BUF_LEN];
    let device_name = if device.ends_with(':') {
        String::from(device)
    } else {
        format!("{device}:")
    };
    let Some(dev_ptr) = c_path(&device_name, &mut buf) else {
        return None;
    };
    let mut info = DeviceSize {
        max_clusters: 0,
        free_clusters: 0,
        max_sectors: 0,
        sector_size: 0,
        sector_count: 0,
    };
    let info_ptr = &mut info as *mut DeviceSize as u32;
    let mut arg = info_ptr;
    let code = unsafe {
        sys::sceIoDevctl(
            dev_ptr,
            0x0242_5818,
            &mut arg as *mut u32 as *mut c_void,
            4,
            core::ptr::null_mut(),
            0,
        )
    };
    if code < 0 {
        return None;
    }
    let cluster = u64::from(info.sector_size).checked_mul(u64::from(info.sector_count))?;
    if cluster == 0 {
        return None;
    }
    u64::from(info.free_clusters).checked_mul(cluster)
}
