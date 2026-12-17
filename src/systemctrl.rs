//! Imports of the `SystemCtrlForUser` functions used to launch a disc image.
//!
//! The `psp` crate's FFI macro is private, so the import tables are declared
//! here by hand, following the same section layout the macro emits. ARK-4
//! exports these functions to user-mode modules, and its `arkMenu` launcher
//! starts an ISO with this same sequence.

use alloc::format;
use alloc::string::String;
use core::ffi::c_void;

use psp::sys;

/// `"SystemCtrlForUser"` padded with NULs to a multiple of 4 bytes.
#[unsafe(link_section = ".rodata.sceResident.SystemCtrlForUser")]
#[used]
static LIB_NAME: [u8; 20] = *b"SystemCtrlForUser\0\0\0";

/// NIDs are the first four bytes of SHA-1(name), read little-endian.
#[unsafe(link_section = ".rodata.sceNid.SystemCtrlForUser")]
#[used]
static NID_TABLE: [u32; 4] = [
    0x31C6_160D, // sctrlSESetDiscType
    0xBC93_9DC1, // sctrlSESetBootConfFileIndex
    0x5A35_C948, // sctrlSESetUmdFile
    0x2D10_FB28, // sctrlKernelLoadExecVSHWithApitype
];

/// An 8-byte import stub. At runtime the loader replaces it with a syscall
/// stub; the references keep the NID and library entry alive at link time.
#[repr(C)]
struct ImportStub {
    #[allow(dead_code)]
    lib: &'static sys::SceStubLibraryEntry,
    #[allow(dead_code)]
    nid: &'static u32,
}

const _: () = assert!(core::mem::size_of::<ImportStub>() == 8);

#[unsafe(link_section = ".sceStub.text.SystemCtrlForUser")]
#[used]
static STUB_TABLE: [ImportStub; 4] = [
    ImportStub {
        lib: &LIB_ENTRY,
        nid: &NID_TABLE[0],
    },
    ImportStub {
        lib: &LIB_ENTRY,
        nid: &NID_TABLE[1],
    },
    ImportStub {
        lib: &LIB_ENTRY,
        nid: &NID_TABLE[2],
    },
    ImportStub {
        lib: &LIB_ENTRY,
        nid: &NID_TABLE[3],
    },
];

/// The imported library's descriptor. `stub_count` is patched by cargo-psp
/// after linking, because it depends on link-time layout.
#[unsafe(link_section = ".lib.stub.entry.SystemCtrlForUser")]
#[used]
static LIB_ENTRY: sys::SceStubLibraryEntry = sys::SceStubLibraryEntry {
    name: &LIB_NAME[0],
    version: [0, 0],
    flags: 0x4001,
    len: 5,
    v_stub_count: 0,
    stub_count: 0,
    nid_table: NID_TABLE.as_ptr(),
    stub_table: STUB_TABLE.as_ptr() as *const c_void,
};

fn stub(index: usize) -> *const () {
    core::ptr::addr_of!(STUB_TABLE[index]) as *const ImportStub as *const ()
}

#[repr(C)]
struct SceKernelLoadExecVshParam {
    size: u32,
    args: u32,
    argp: *const u8,
    key: *const u8,
    vshmain_args_size: u32,
    vshmain_args: *mut c_void,
    configfile: *mut u8,
    unk4: u32,
    unk5: u32,
}

const _: () = assert!(core::mem::size_of::<SceKernelLoadExecVshParam>() == 36);

fn c_string<'a>(s: &str, buf: &'a mut [u8]) -> Option<*const u8> {
    let bytes = s.as_bytes();
    if bytes.len() + 1 > buf.len() {
        return None;
    }
    buf[..bytes.len()].copy_from_slice(bytes);
    buf[bytes.len()] = 0;
    Some(buf.as_ptr())
}

/// Looks for an update `PBOOT.PBP` next to the installed game data, as
/// ARK-4's launcher does.
fn find_pboot(title_id: Option<&str>) -> Option<String> {
    let id = title_id?;
    let mut compact = String::new();
    for ch in id.chars() {
        if ch != '-' {
            compact.push(ch);
        }
    }
    if compact.is_empty() {
        return None;
    }

    for device in ["ms0:", "ef0:"] {
        let path = format!("{device}/PSP/GAME/{compact}/PBOOT.PBP");
        if crate::sysio::exists(&path) {
            return Some(path);
        }
    }
    None
}

/// Launches an ISO `iso_path` from the memory stick or internal storage.
///
/// On success the kernel switches to the game and this never returns. On
/// failure, returns the error code reported by the last launcher call.
pub fn launch_iso(iso_path: &str, has_eboot_old: bool, title_id: Option<&str>) -> i32 {
    const PSP_UMD_TYPE_GAME: u32 = 0x10;
    const ISO_DRIVER: u32 = 3;
    const EBOOT_BIN: &[u8] = b"disc0:/PSP_GAME/SYSDIR/EBOOT.BIN\0";
    const EBOOT_OLD: &[u8] = b"disc0:/PSP_GAME/SYSDIR/EBOOT.OLD\0";
    const KEY: &[u8] = b"umdemu\0";
    const PATH_BUF_LEN: usize = 1024;

    let mut iso_buf = [0u8; PATH_BUF_LEN];
    let Some(iso) = c_string(iso_path, &mut iso_buf) else {
        return -1;
    };

    let pboot = find_pboot(title_id);
    let mut pboot_buf = [0u8; PATH_BUF_LEN];
    let (argp, args, is_pboot) = match &pboot {
        Some(path) => {
            let Some(ptr) = c_string(path, &mut pboot_buf) else {
                return -1;
            };
            (ptr, (path.len() + 1) as u32, true)
        }
        None if has_eboot_old => (EBOOT_OLD.as_ptr(), EBOOT_OLD.len() as u32, false),
        None => (EBOOT_BIN.as_ptr(), EBOOT_BIN.len() as u32, false),
    };

    // Run levels used by ARK-4's launcher: ms0 gets 0x123/0x124, ef0 gets
    // 0x125/0x126, with the higher value when booting through PBOOT.PBP.
    let from_ms = iso_path.starts_with("ms");
    let apitype: u32 = match (from_ms, is_pboot) {
        (true, false) => 0x123,
        (true, true) => 0x124,
        (false, false) => 0x125,
        (false, true) => 0x126,
    };

    let mut param = SceKernelLoadExecVshParam {
        size: core::mem::size_of::<SceKernelLoadExecVshParam>() as u32,
        args,
        argp,
        key: KEY.as_ptr(),
        vshmain_args_size: 0,
        vshmain_args: core::ptr::null_mut(),
        configfile: core::ptr::null_mut(),
        unk4: 0,
        unk5: 0,
    };

    unsafe {
        let set_disc_type: unsafe extern "C" fn(u32) = core::mem::transmute(stub(0));
        let set_boot_conf: unsafe extern "C" fn(u32) = core::mem::transmute(stub(1));
        let set_umd_file: unsafe extern "C" fn(*const u8) = core::mem::transmute(stub(2));
        let load_exec: unsafe extern "C" fn(u32, *const u8, *mut SceKernelLoadExecVshParam) -> i32 =
            core::mem::transmute(stub(3));

        // All three setters return void in ARK-4's SystemCtrlForUser.
        set_disc_type(PSP_UMD_TYPE_GAME);
        set_boot_conf(ISO_DRIVER);
        set_umd_file(iso);
        load_exec(apitype, iso, &mut param)
    }
}
