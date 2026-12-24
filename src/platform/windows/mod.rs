pub mod clipboard;
pub mod drag;
pub mod input;
pub mod power;
pub mod screen;
mod shell;
pub mod web;

pub use shell::*;

use anyhow::{Result, ensure};
use std::{
    cell::Cell,
    ffi::OsString,
    fs,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    slice,
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, LocalFree},
        Security::{
            Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
            },
            GetTokenInformation, ImpersonateLoggedOnUser, TOKEN_DUPLICATE, TOKEN_ELEVATION,
            TOKEN_QUERY, TokenElevation,
        },
        System::{
            Com::CoTaskMemFree,
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Shell::{FOLDERID_Downloads, FOLDERID_LocalAppData, SHGetKnownFolderPath},
            WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId},
        },
    },
    core::GUID,
};

/// Makes this thread handle files with the user's normal rights, even if the program runs as
/// administrator. Other programs and devices decide which files those are, and must not reach
/// any through us that they could not reach themselves. It also makes the user's network
/// drives visible, which administrator programs do not see.
pub fn use_normal_rights() -> Result<()> {
    thread_local!(static DONE: Cell<bool> = const { Cell::new(false) });
    if DONE.get() || !is_elevated() {
        return Ok(());
    }
    // The desktop always runs with the user's normal rights.
    unsafe {
        let mut id = 0;
        GetWindowThreadProcessId(GetShellWindow(), &mut id);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
        let mut token = null_mut();
        let done = OpenProcessToken(process, TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) != 0
            && ImpersonateLoggedOnUser(token) != 0;
        let error = std::io::Error::last_os_error();
        CloseHandle(token);
        CloseHandle(process);
        ensure!(done, "the user's normal rights are not available: {error}");
    }
    DONE.set(true);
    Ok(())
}

/// Must run before anything asks about screens or the pointer, so that every coordinate is
/// in real pixels.
pub fn init() {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    // The system answers a moment later, so it is asked before anybody needs to know.
    power::is_screen_on();
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

pub fn data_dir() -> PathBuf {
    known_folder(&FOLDERID_LocalAppData).join("Unborder")
}

pub fn received_dir() -> PathBuf {
    known_folder(&FOLDERID_Downloads).join("Unborder")
}

fn known_folder(id: &GUID) -> PathBuf {
    unsafe {
        let mut path = null_mut();
        let found = SHGetKnownFolderPath(id, 0, null_mut(), &mut path) == 0;
        let folder = if found {
            from_wide(path)
        } else {
            std::env::temp_dir()
        };
        CoTaskMemFree(path.cast());
        folder
    }
}

/// Files that can do something when they are opened, or that such files can be in. Others are left
/// alone: Office does not let the user edit marked documents at first, and most files come from
/// the user's own computers.
///
/// These are programs and installers, scripts, links and settings, documents with macros, and
/// archives and disk images.
const RISKY: &str = "
    exe com scr pif cpl dll ocx sys drv gadget
    msi msp mst msix msixbundle appx appxbundle appinstaller application appref-ms
    bat cmd ps1 psm1 psd1 ps1xml vb vbs vbe js jse ws wsf wsh wsc sct hta jar py pyw reg inf
    lnk url website scf msc chm hlp library-ms search-ms searchconnector-ms settingcontent-ms
    theme themepack deskthemepack rdp diagcab
    doc dot docm dotm xls xlt xla xlsm xltm xlam xlsb xll ppt pot pptm potm ppam ppsm sldm
    accdb accde mdb mde iqy slk one
    zip 7z rar cab tar gz tgz bz2 xz zst iso img vhd vhdx
";

/// Has the system ask before it runs this file, as for one from the internet. `name` is what it
/// will be called. Not every drive can remember that.
pub fn mark_as_received(file: &Path, name: &Path) {
    let extension = name.extension().unwrap_or_default().to_string_lossy();
    let extension = extension.to_lowercase();
    if RISKY.split_whitespace().any(|risky| risky == extension) {
        let mut mark = file.to_owned().into_os_string();
        mark.push(":Zone.Identifier");
        let _ = fs::write(mark, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
}

/// Encrypts data so that only this user on this computer can read it.
pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
    crypt(data, |input, output| unsafe {
        CryptProtectData(
            input,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            output,
        )
    })
}

pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    crypt(data, |input, output| unsafe {
        CryptUnprotectData(
            input,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            output,
        )
    })
}

fn crypt(
    data: &[u8],
    call: impl Fn(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> i32,
) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    if call(&input, &mut output) == 0 {
        return None;
    }
    unsafe {
        let bytes = slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Some(bytes)
    }
}

/// Whether this process runs as administrator.
fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let size = size_of::<TOKEN_ELEVATION>() as u32;
        let mut written = 0;
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            size,
            &mut written,
        );
        CloseHandle(token);
        elevation.TokenIsElevated != 0
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Copies text into a fixed-size, zero-terminated field.
fn copy_wide(field: &mut [u16], text: &str) {
    let mut len = 0;
    for c in text.chars() {
        let mut units = [0; 2];
        let units = c.encode_utf16(&mut units);
        if len + units.len() >= field.len() {
            break;
        }
        field[len..len + units.len()].copy_from_slice(units);
        len += units.len();
    }
    field[len] = 0;
}

unsafe fn from_wide(text: *const u16) -> PathBuf {
    unsafe {
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        OsString::from_wide(slice::from_raw_parts(text, len)).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_data_round_trips() {
        let sealed = protect(b"secret").unwrap();
        assert_ne!(sealed, b"secret");
        assert_eq!(unprotect(&sealed).unwrap(), b"secret");
        assert_eq!(unprotect(b"junk"), None);
    }

    #[test]
    fn programs_are_marked_and_documents_are_not() {
        let dir = std::env::temp_dir().join(format!("unborder-test-{:x}", crate::id::random_u64()));
        fs::create_dir_all(&dir).unwrap();
        for (name, is_risky) in [("Setup.EXE", true), ("letter.docx", false), ("x", false)] {
            let (part, path) = (dir.join("part"), dir.join(name));
            fs::write(&part, "content").unwrap();
            mark_as_received(&part, &path);
            fs::rename(&part, &path).unwrap();
            let mark = fs::read_to_string(dir.join(format!("{name}:Zone.Identifier")));
            assert_eq!(mark.is_ok_and(|m| m.contains("ZoneId=3")), is_risky);
            assert_eq!(fs::read_to_string(path).unwrap(), "content");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn text_is_cut_to_fit() {
        let mut field = [9u16; 4];
        copy_wide(&mut field, "ab😀");
        assert_eq!(field[..3], [97, 98, 0], "a surrogate pair is never split");
    }
}
