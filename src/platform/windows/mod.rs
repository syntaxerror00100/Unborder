pub mod clipboard;
pub mod drag;
mod guard;
pub mod input;
pub mod lock;
pub mod power;
mod rights;
pub mod screen;
mod sessions;
mod shell;
pub mod web;

pub use guard::guard;
pub use lock::run_lock_program;
pub use rights::*;
pub use shell::*;

use std::{
    ffi::OsString,
    fs,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::null_mut,
    slice,
};
use windows_sys::{
    Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
        System::{
            Com::CoTaskMemFree, Diagnostics::Debug::IMAGE_LOAD_CONFIG_DIRECTORY64,
            LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
            SystemInformation::GetSystemWindowsDirectoryW,
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Shell::{FOLDERID_Downloads, FOLDERID_LocalAppData, SHGetKnownFolderPath},
        },
    },
    core::GUID,
};

/// Must run before anything asks about screens or the pointer, so that every coordinate is
/// in real pixels.
fn use_real_pixels() {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Tells the system where the libraries have to come from that a program starts with. It would look
/// next to the program first, where somebody could have put one with the same name, for example in
/// the folder for downloads, and Unborder may run as administrator.
///
/// A manifest can say that, too, but only with a variable, and the user's programs decide about
/// those.
#[cfg(target_env = "gnu")] // For the other linker, this is in build.rs.
#[used]
#[unsafe(no_mangle)]
static _load_config_used: Aligned<IMAGE_LOAD_CONFIG_DIRECTORY64> = {
    let mut config: IMAGE_LOAD_CONFIG_DIRECTORY64 = unsafe { std::mem::zeroed() };
    config.Size = size_of::<IMAGE_LOAD_CONFIG_DIRECTORY64>() as u32;
    config.DependentLoadFlags = LOAD_LIBRARY_SEARCH_SYSTEM32 as u16;
    Aligned(config)
};

#[cfg(target_env = "gnu")]
#[repr(C, align(16))]
struct Aligned<T>(T);

/// Libraries that are loaded later can be registered with a variable in their path, and the
/// user's programs decide about those. This one has to be right before that.
fn use_real_system_folder() {
    let mut folder = [0; 260];
    let len = unsafe { GetSystemWindowsDirectoryW(folder.as_mut_ptr(), folder.len() as u32) };
    if let Some(folder @ [_, ..]) = folder.get(..len as usize) {
        let folder = OsString::from_wide(folder);
        for name in ["SystemRoot", "windir"] {
            // Nothing else runs yet that could read them meanwhile.
            unsafe { std::env::set_var(name, &folder) };
        }
    }
}

/// Must run first.
pub fn init() {
    use_real_system_folder();
    use_real_pixels();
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

/// Files that only show something when they are opened. Everything else is marked, because nobody
/// knows all kinds of files that can do more than that.
///
/// These are left alone because Office and others do not let the user edit marked documents at
/// first, and most files come from the user's own computers.
const HARMLESS: &str = "
    txt md log csv tsv json yaml yml toml
    png jpg jpeg jfif gif bmp webp avif heic heif tif tiff ico psd
    mp3 m4a aac wav flac ogg opus wma mp4 m4v mov mkv avi webm wmv srt vtt
    pdf docx xlsx pptx odt ods odp rtf epub
    ttf otf woff woff2
";

/// Has the system ask before it opens this file, as for one from the internet, unless it is
/// harmless. `name` is what it will be called. Not every drive can remember that.
pub fn mark_as_received(file: &Path, name: &Path) {
    let extension = name.extension().unwrap_or_default().to_string_lossy();
    let extension = extension.to_lowercase();
    if !HARMLESS.split_whitespace().any(|known| known == extension) {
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
    fn files_are_marked_unless_they_are_harmless() {
        let dir = std::env::temp_dir().join(format!("unborder-test-{:x}", crate::id::random_u64()));
        fs::create_dir_all(&dir).unwrap();
        for (name, is_marked) in [
            ("Setup.EXE", true),
            ("macros.docm", true),
            ("unknown.kind", true),
            ("program", true),
            ("letter.DOCX", false),
            ("photo.jpg", false),
        ] {
            let (part, path) = (dir.join("part"), dir.join(name));
            fs::write(&part, "content").unwrap();
            mark_as_received(&part, &path);
            fs::rename(&part, &path).unwrap();
            let mark = fs::read_to_string(dir.join(format!("{name}:Zone.Identifier")));
            assert_eq!(mark.is_ok_and(|m| m.contains("ZoneId=3")), is_marked);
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
