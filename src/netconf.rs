//! Native PSP Network Connection wizard via `sceUtilityNetconf`.
//!
//! Real PSP homebrew (pkgi-psp, Apollo, etc.) drives utility dialogs while a
//! GU direct display list is active and calls `sceGuSwapBuffers()` each frame.
//! pkgp normally draws directly into a CPU framebuffer, so for the dialog we
//! temporarily configure GU on the same two EDRAM buffers and restore the
//! app's display framebuffer afterward.

use core::ffi::c_void;
use core::mem::size_of;

use psp::sys;

use crate::ui::{HEIGHT, STRIDE, WIDTH};

#[repr(C, align(64))]
struct Align64<T>(T);

static mut DISPLAY_LIST: Align64<[u32; 0x4000]> = Align64([0; 0x4000]);
static mut GU_READY: bool = false;

pub enum NetconfOutcome {
    Connected,
    Cancelled,
    Failed(i32),
}

fn system_language() -> sys::SystemParamLanguage {
    let mut value = 1i32;
    unsafe {
        sys::sceUtilityGetSystemParamInt(sys::SystemParamId::Language, &mut value);
    }
    match value {
        0 => sys::SystemParamLanguage::Japanese,
        2 => sys::SystemParamLanguage::French,
        3 => sys::SystemParamLanguage::Spanish,
        4 => sys::SystemParamLanguage::German,
        5 => sys::SystemParamLanguage::Italian,
        6 => sys::SystemParamLanguage::Dutch,
        7 => sys::SystemParamLanguage::Portugese,
        8 => sys::SystemParamLanguage::Russian,
        9 => sys::SystemParamLanguage::Korean,
        10 => sys::SystemParamLanguage::ChineseTraditional,
        11 => sys::SystemParamLanguage::ChineseSimplified,
        _ => sys::SystemParamLanguage::English,
    }
}

fn list_ptr() -> *mut c_void {
    unsafe { core::ptr::addr_of_mut!(DISPLAY_LIST.0) as *mut c_void }
}

/// Sets up GU draw/display buffers using pkgp's two EDRAM framebuffers and
/// enables the display. Only called from the UI thread while a dialog is open.
fn prepare_gu() {
    unsafe {
        if !GU_READY {
            sys::sceGuInit();
            GU_READY = true;
        }
        let fb1_offset = (STRIDE * HEIGHT * 4) as u32;
        sys::sceGuStart(sys::GuContextType::Direct, list_ptr());
        sys::sceGuDrawBuffer(
            sys::DisplayPixelFormat::Psm8888,
            core::ptr::null_mut(),
            STRIDE as i32,
        );
        sys::sceGuDispBuffer(
            WIDTH as i32,
            HEIGHT as i32,
            fb1_offset as *mut c_void,
            STRIDE as i32,
        );
        sys::sceGuOffset(2048 - (WIDTH as u32 / 2), 2048 - (HEIGHT as u32 / 2));
        sys::sceGuViewport(2048, 2048, WIDTH as i32, HEIGHT as i32);
        sys::sceGuScissor(0, 0, WIDTH as i32, HEIGHT as i32);
        sys::sceGuEnable(sys::GuState::ScissorTest);
        sys::sceGuFinish();
        sys::sceGuSync(sys::GuSyncMode::Finish, sys::GuSyncBehavior::Wait);
        sys::sceDisplayWaitVblankStart();
        sys::sceGuDisplay(true);
    }
}

fn dialog_frame() {
    unsafe {
        sys::sceGuStart(sys::GuContextType::Direct, list_ptr());
        sys::sceGuClearColor(0xff00_0000);
        sys::sceGuClear(sys::ClearBuffer::COLOR_BUFFER_BIT);
        sys::sceGuFinish();
        sys::sceGuSync(sys::GuSyncMode::Finish, sys::GuSyncBehavior::Wait);
    }
}

fn restore_app_display(displayed: *const u8) {
    unsafe {
        sys::sceDisplaySetFrameBuf(
            displayed,
            STRIDE,
            sys::DisplayPixelFormat::Psm8888,
            sys::DisplaySetBufSync::NextFrame,
        );
        sys::sceDisplayWaitVblankStart();
    }
}

/// Opens the firmware's Network Connection wizard for a saved infrastructure
/// connection. Caller must have initialized the PSP network modules.
pub fn prompt_connect(displayed: *const u8) -> NetconfOutcome {
    let mut adhoc = sys::UtilityNetconfAdhoc {
        name: [0; 8],
        timeout: 0,
    };
    let mut data = sys::UtilityNetconfData {
        base: sys::UtilityDialogCommon {
            size: size_of::<sys::UtilityNetconfData>() as u32,
            language: system_language(),
            button_accept: sys::UtilityDialogButtonAccept::Cross,
            graphics_thread: 17,
            access_thread: 19,
            font_thread: 18,
            sound_thread: 16,
            result: 0,
            reserved: [0; 4],
        },
        action: sys::UtilityNetconfAction::ConnectAP,
        adhocparam: &mut adhoc as *mut sys::UtilityNetconfAdhoc,
        hotspot: 0,
        hotspot_connected: 0,
        wifisp: 0,
    };

    let init = unsafe { sys::sceUtilityNetconfInitStart(&mut data) };
    if init < 0 {
        return NetconfOutcome::Failed(init);
    }

    prepare_gu();

    let mut shutdown_sent = false;
    let mut result = NetconfOutcome::Connected;
    loop {
        dialog_frame();
        let status = unsafe { sys::sceUtilityNetconfGetStatus() };
        if status < 0 {
            result = NetconfOutcome::Failed(status);
            break;
        }
        if status == sys::PspUtilityDialogState::Visible as i32 {
            let code = unsafe { sys::sceUtilityNetconfUpdate(1) };
            if code < 0 {
                result = NetconfOutcome::Failed(code);
                break;
            }
        } else if status == sys::PspUtilityDialogState::Quit as i32 {
            if !shutdown_sent {
                let code = unsafe { sys::sceUtilityNetconfShutdownStart() };
                shutdown_sent = true;
                if code < 0 {
                    result = NetconfOutcome::Failed(code);
                    break;
                }
            }
        } else if status == sys::PspUtilityDialogState::None as i32 {
            break;
        }
        unsafe {
            sys::sceDisplayWaitVblankStart();
            sys::sceGuSwapBuffers();
        }
    }

    if !shutdown_sent {
        unsafe {
            let _ = sys::sceUtilityNetconfShutdownStart();
        }
    }
    restore_app_display(displayed);

    if data.base.result != 0 {
        NetconfOutcome::Cancelled
    } else {
        result
    }
}
