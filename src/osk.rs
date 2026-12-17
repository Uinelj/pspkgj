//! Native PSP on-screen keyboard wrapper for the search query.
//!
//! Uses `sceUtilityOsk*` so text entry gets the firmware keyboard, language
//! switching, full-width/Japanese input and native button glyphs.

use alloc::string::String;
use core::mem::size_of;

use psp::sys;

const MAX_SEARCH_CHARS: usize = 32;
const OUT_BUF_LEN: usize = 64;
const DESC_BUF_LEN: usize = 64;

pub enum OskOutcome {
    Accepted(String),
    Cancelled,
    Failed,
}

fn write_utf16(text: &str, dst: &mut [u16], max_chars: usize) {
    let mut written = 0usize;
    for unit in text.encode_utf16() {
        if written >= max_chars || written + 1 >= dst.len() {
            break;
        }
        dst[written] = unit;
        written += 1;
    }
    if written < dst.len() {
        dst[written] = 0;
    }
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

fn decode_utf16(text: &[u16]) -> String {
    let end = text
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(text.len());
    let mut out = String::new();
    for ch in char::decode_utf16(text[..end].iter().copied()) {
        if let Ok(ch) = ch {
            out.push(ch);
        }
    }
    out.trim().into()
}

/// Opens the firmware search keyboard prefilled with `initial`.
pub fn prompt(initial: &str, displayed: *const u8) -> OskOutcome {
    let mut desc = [0u16; DESC_BUF_LEN];
    write_utf16("Search games by name or title ID", &mut desc, 40);

    let mut intext = [0u16; MAX_SEARCH_CHARS + 2];
    write_utf16(initial, &mut intext, MAX_SEARCH_CHARS);

    let mut outtext = [0u16; OUT_BUF_LEN];
    let mut data = sys::SceUtilityOskData {
        unk_00: 0,
        unk_04: 0,
        language: sys::SceUtilityOskInputLanguage::Default,
        unk_12: 0,
        inputtype: sys::SceUtilityOskInputType::All,
        lines: 1,
        unk_24: 0,
        desc: desc.as_mut_ptr(),
        intext: intext.as_mut_ptr(),
        outtextlength: outtext.len() as i32,
        outtext: outtext.as_mut_ptr(),
        result: sys::SceUtilityOskResult::Unchanged,
        outtextlimit: MAX_SEARCH_CHARS as i32,
    };

    let mut params = sys::SceUtilityOskParams {
        base: sys::UtilityDialogCommon {
            size: size_of::<sys::SceUtilityOskParams>() as u32,
            language: system_language(),
            button_accept: sys::UtilityDialogButtonAccept::Cross,
            graphics_thread: 17,
            access_thread: 19,
            font_thread: 18,
            sound_thread: 16,
            result: 0,
            reserved: [0; 4],
        },
        datacount: 1,
        data: &mut data as *mut sys::SceUtilityOskData,
        state: sys::PspUtilityDialogState::None,
        unk_60: 0,
    };

    let init = unsafe { sys::sceUtilityOskInitStart(&mut params as *mut sys::SceUtilityOskParams) };
    if init < 0 {
        return OskOutcome::Failed;
    }

    let mut shutdown_sent = false;
    loop {
        let status = unsafe { sys::sceUtilityOskGetStatus() };
        if status < 0 {
            return OskOutcome::Failed;
        }
        if status == sys::PspUtilityDialogState::Visible as i32 {
            let code = unsafe { sys::sceUtilityOskUpdate(1) };
            if code < 0 {
                unsafe {
                    sys::sceUtilityOskShutdownStart();
                }
                return OskOutcome::Failed;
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
                let code = unsafe { sys::sceUtilityOskShutdownStart() };
                shutdown_sent = true;
                if code < 0 {
                    return OskOutcome::Failed;
                }
            }
            unsafe {
                sys::sceDisplayWaitVblankStart();
            }
        } else if status == sys::PspUtilityDialogState::None as i32 {
            break;
        } else {
            // Init and Finished states advance on the utility timer.
            unsafe {
                sys::sceDisplayWaitVblankStart();
            }
        }
    }

    if matches!(data.result, sys::SceUtilityOskResult::Cancelled) {
        return OskOutcome::Cancelled;
    }
    OskOutcome::Accepted(decode_utf16(&outtext))
}
