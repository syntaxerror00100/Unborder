//! Asks a server on the internet, with what the system provides for that. It also knows the proxy.

use super::wide;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
};
use windows_sys::Win32::Networking::WinHttp::*;

struct Handle(*mut c_void);

impl Handle {
    fn new(handle: *mut c_void) -> Result<Self> {
        check(!handle.is_null())?;
        Ok(Self(handle))
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn check(worked: bool) -> Result<()> {
    ensure!(worked, "{}", std::io::Error::last_os_error());
    Ok(())
}

/// Where an address leads to, without going there. Tells the server nothing but the name of this
/// program.
pub fn redirect(url: &str) -> Result<String> {
    let address = url.strip_prefix("https://").context("not encrypted")?;
    let (host, path) = address.split_once('/').context("no path")?;
    let (host, path) = (wide(host), wide(&format!("/{path}")));
    unsafe {
        let session = Handle::new(WinHttpOpen(
            wide("Unborder").as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ))?;
        let port = INTERNET_DEFAULT_HTTPS_PORT;
        let connection = Handle::new(WinHttpConnect(session.0, host.as_ptr(), port, 0))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            wide("HEAD").as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let (option, value) = (WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_DISABLE_REDIRECTS);
        let size = size_of_val(&value) as u32;
        check(WinHttpSetOption(request.0, option, (&raw const value).cast(), size) != 0)?;
        check(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) != 0)?;
        check(WinHttpReceiveResponse(request.0, null_mut()) != 0)?;

        let mut text = [0u16; 1024];
        let mut size = size_of_val(&text) as u32;
        let (what, out) = (WINHTTP_QUERY_LOCATION, text.as_mut_ptr().cast());
        check(WinHttpQueryHeaders(request.0, what, null(), out, &mut size, null_mut()) != 0)?;
        Ok(String::from_utf16_lossy(&text[..size as usize / 2]))
    }
}
