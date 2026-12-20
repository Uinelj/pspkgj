//! Native PSP network-connection prompt.
//!
//! On real hardware a direct `sceNetApctlConnect` can fail or time out when
//! the console needs the user to choose/confirm a saved infrastructure
//! connection. This wrapper shows the firmware's `sceUtilityNetconf`
//! "Network Connection" dialog so the user can connect using PSP Network
//! Settings, then returns when the connection succeeds or is cancelled.

use core::mem::size_of;

use psp::sys;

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

/// Opens the firmware's Network Connection dialog for the first saved
/// infrastructure connection. The caller must have initialized the PSP
/// network modules and prepared the GE framebuffer overlay first.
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

    let mut shutdown_sent = false;
    loop {
        let status = unsafe { sys::sceUtilityNetconfGetStatus() };
        if status < 0 {
            return NetconfOutcome::Failed(status);
        }
        if status == sys::PspUtilityDialogState::Visible as i32 {
            let code = unsafe { sys::sceUtilityNetconfUpdate(1) };
            if code < 0 {
                unsafe {
                    sys::sceUtilityNetconfShutdownStart();
                }
                return NetconfOutcome::Failed(code);
            }
            unsafe {
                sys::sceDisplaySetFrameBuf(
                    displayed,
                    crate::ui::STRIDE,
                    sys::DisplayPixelFormat::Psm8888,
                    sys::DisplaySetBufSync::NextFrame,
                );
                sys::sceDisplayWaitVblankStart();
            }
        } else if status == sys::PspUtilityDialogState::Quit as i32 {
            if !shutdown_sent {
                let code = unsafe { sys::sceUtilityNetconfShutdownStart() };
                shutdown_sent = true;
                if code < 0 {
                    return NetconfOutcome::Failed(code);
                }
            }
            unsafe {
                sys::sceDisplayWaitVblankStart();
            }
        } else if status == sys::PspUtilityDialogState::None as i32 {
            break;
        } else {
            // Init and Finished advance on the utility timer.
            unsafe {
                sys::sceDisplayWaitVblankStart();
            }
        }
    }

    if data.base.result != 0 {
        NetconfOutcome::Cancelled
    } else {
        NetconfOutcome::Connected
    }
}
