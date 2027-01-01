//! The background process may run as administrator, and the user's other programs do not. They must
//! not get anything done through it that they could not do themselves.

use anyhow::{Context, Result, ensure};
use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        CreateRestrictedToken, CreateWellKnownSid, DuplicateTokenEx, GetTokenInformation,
        ImpersonateLoggedOnUser, LUA_TOKEN, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
        SID_AND_ATTRIBUTES, SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
        TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_IMPERSONATE,
        TOKEN_MANDATORY_LABEL, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenElevation,
        TokenImpersonation, TokenIntegrityLevel, TokenOwner, TokenUser, WinMediumLabelSid,
    },
    Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL},
    System::{
        SystemServices::SE_GROUP_INTEGRITY,
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
            SetThreadToken,
        },
    },
    UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId},
};
use windows_sys::core::BOOL;

use super::wide;

thread_local! {
    /// Whether this thread has the user's normal rights, although the program has more.
    static IS_NORMAL: Cell<bool> = const { Cell::new(false) };
}

/// Makes this thread handle files with the user's normal rights, even if the program runs as
/// administrator. Other programs and devices decide which files those are, and must not reach
/// any through us that they could not reach themselves. It also makes the user's network
/// drives visible, which administrator programs do not see.
pub fn use_normal_rights() -> Result<()> {
    if IS_NORMAL.get() || !is_elevated() {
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
        let error = io::Error::last_os_error();
        CloseHandle(token);
        CloseHandle(process);
        ensure!(done, "the user's normal rights are not available: {error}");
    }
    IS_NORMAL.set(true);
    Ok(())
}

/// Does this with the user's normal rights, and nothing else on this thread.
///
/// Everything in the user's profile has to be read and written like this. Programs of the user can
/// replace a folder there with a link to one that only administrators may change.
///
/// Only for files. A program that is started meanwhile has all rights again, but would be looked
/// for where the user's other programs want it to be.
pub fn with_normal_rights<T>(what: impl FnOnce() -> Result<T>) -> Result<T> {
    if is_elevated() {
        as_normal_user(what)
    } else {
        what()
    }
}

fn as_normal_user<T>(what: impl FnOnce() -> Result<T>) -> Result<T> {
    struct Back;
    impl Drop for Back {
        fn drop(&mut self) {
            // If this does not work, the thread has too few rights and not too many.
            unsafe { SetThreadToken(null(), null_mut()) };
            IS_NORMAL.set(false);
        }
    }
    if IS_NORMAL.get() {
        return what();
    }
    let token = normal_token().context("the user's normal rights are not available")?;
    check(unsafe { SetThreadToken(null(), token.as_raw_handle()) })?;
    IS_NORMAL.set(true);
    let _back = Back;
    what()
}

/// Writes a file that no other account can read, except for administrators. In the user's folders,
/// some can: programs make accounts for themselves, and give them rights there.
pub fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    // One that exists would keep its rights, and whoever has opened it could read on. Virus scanners
    // and backup programs can keep it to themselves for a moment.
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Err(e) = fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        if Instant::now() >= deadline {
            return Err(e);
        }
        thread::sleep(Duration::from_millis(100));
    }
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let file = with_access(
        "D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)",
        |security| unsafe {
            let (access, share, flags) = (GENERIC_WRITE, 0, FILE_ATTRIBUTE_NORMAL);
            let path = path.as_ptr();
            let file = CreateFileW(path, access, share, security, CREATE_NEW, flags, null_mut());
            if file == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(File::from_raw_handle(file))
        },
    )?;
    (&file).write_all(content)
}

/// For something new that only some may use. `access` is in the notation of the system.
pub(super) fn with_access<T>(
    access: &str,
    create: impl FnOnce(*const SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let (access, mut descriptor) = (wide(access), null_mut());
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    })?;
    let created = create(&SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    });
    unsafe { LocalFree(descriptor) };
    created
}

/// The rights of this program without those of an administrator. The desktop has the same ones, as
/// `use_normal_rights` knows, but it may not be there yet when the user has just signed in.
fn normal_token() -> io::Result<OwnedHandle> {
    unsafe {
        let mut token = null_mut();
        let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT;
        check(OpenProcessToken(GetCurrentProcess(), access, &mut token))?;
        let all = OwnedHandle::from_raw_handle(token);
        let (all, none) = (all.as_raw_handle(), null());
        check(CreateRestrictedToken(
            all,
            LUA_TOKEN,
            0,
            none,
            0,
            null(),
            0,
            none,
            &mut token,
        ))?;
        let limited = OwnedHandle::from_raw_handle(token);
        let limited = limited.as_raw_handle();

        // Being no administrator is not enough. The system also keeps apart how much it trusts them.
        let mut sid = [0_u32; SECURITY_MAX_SID_SIZE as usize / 4];
        let (sid, mut size) = (sid.as_mut_ptr().cast(), size_of_val(&sid) as u32);
        check(CreateWellKnownSid(
            WinMediumLabelSid,
            null_mut(),
            sid,
            &mut size,
        ))?;
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_INTEGRITY as u32,
            },
        };
        let size = size_of_val(&label) as u32 + size;
        let label = (&raw const label).cast();
        check(SetTokenInformation(
            limited,
            TokenIntegrityLevel,
            label,
            size,
        ))?;

        // New files belong to the user, and not to the administrators.
        let user = user_of(limited)?;
        let owner = TOKEN_OWNER {
            Owner: user.as_ptr().cast::<TOKEN_USER>().read().User.Sid,
        };
        let (owner, size) = ((&raw const owner).cast(), size_of_val(&owner) as u32);
        check(SetTokenInformation(limited, TokenOwner, owner, size))?;

        let access = TOKEN_QUERY | TOKEN_IMPERSONATE;
        let (level, kind) = (SecurityImpersonation, TokenImpersonation);
        check(DuplicateTokenEx(
            limited,
            access,
            null(),
            level,
            kind,
            &mut token,
        ))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

/// Starts with a `TOKEN_USER`, which points to the rest.
fn user_of(token: HANDLE) -> io::Result<Box<[u64; 16]>> {
    let (mut user, mut size) = (Box::new([0; 16]), 0);
    let (into, room) = (user.as_mut_ptr().cast(), size_of_val(&*user) as u32);
    check(unsafe { GetTokenInformation(token, TokenUser, into, room, &mut size) })?;
    Ok(user)
}

pub(super) fn user_of_program() -> io::Result<Box<[u64; 16]>> {
    let mut token = null_mut();
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    user_of(token.as_raw_handle())
}

pub(super) fn check(done: BOOL) -> io::Result<()> {
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether this process runs as administrator.
pub fn is_elevated() -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::random_u64;
    use std::{env, fs};
    use windows_sys::Win32::{
        Security::{CheckTokenMembership, GetSidSubAuthority, WinBuiltinAdministratorsSid},
        System::{
            SystemServices::SECURITY_MANDATORY_MEDIUM_RID,
            Threading::{GetCurrentThread, OpenThreadToken},
        },
    };

    /// The rights that this thread has instead of those of the program, if any: how much it is
    /// trusted, and whether it is an administrator.
    fn rights_of_thread() -> Option<(u32, bool)> {
        unsafe {
            let mut token = null_mut();
            if OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) == 0 {
                return None;
            }
            let (mut label, mut size) = ([0_u64; 16], 0);
            let (into, room) = (label.as_mut_ptr().cast(), size_of_val(&label) as u32);
            assert!(GetTokenInformation(token, TokenIntegrityLevel, into, room, &mut size) != 0);
            let label = label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>().read();
            let level = *GetSidSubAuthority(label.Label.Sid, 0);

            let mut administrators = [0_u32; SECURITY_MAX_SID_SIZE as usize / 4];
            let (sid, mut size) = (administrators.as_mut_ptr().cast(), SECURITY_MAX_SID_SIZE);
            let kind = WinBuiltinAdministratorsSid;
            assert!(CreateWellKnownSid(kind, null_mut(), sid, &mut size) != 0);
            let mut is_member = 0;
            assert!(CheckTokenMembership(token, sid, &mut is_member) != 0);
            CloseHandle(token);
            Some((level, is_member != 0))
        }
    }

    /// Run this as administrator, too. Only then is there anything to give up.
    #[test]
    fn normal_rights_are_those_of_other_programs_and_only_for_a_moment() {
        let name = format!("unborder-test-{:x}", random_u64());
        let own = env::temp_dir().join(&name);
        // Only administrators can write here.
        let system = std::path::Path::new(&env::var("SystemRoot").unwrap()).join(&name);
        let expected = Some((SECURITY_MANDATORY_MEDIUM_RID as u32, false));
        assert_eq!(rights_of_thread(), None);
        as_normal_user(|| {
            assert_eq!(rights_of_thread(), expected);
            fs::write(&own, "mine")?;
            let refused = fs::write(&system, "not mine").unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
            // Whatever is inside does not give the rights back too early.
            let inside = as_normal_user(|| Ok(rights_of_thread()))?;
            assert_eq!(inside, expected);
            assert_eq!(rights_of_thread(), expected);
            Ok(())
        })
        .unwrap();
        assert_eq!(rights_of_thread(), None);
        // It belongs to the user like any other file, and not to the administrators.
        assert_eq!(fs::read_to_string(&own).unwrap(), "mine");
        fs::remove_file(own).unwrap();
        if is_elevated() {
            fs::write(&system, "has them back").unwrap();
            fs::remove_file(system).unwrap();
        }
    }

    #[test]
    fn rights_are_back_after_an_error() {
        let result: Result<()> = as_normal_user(|| {
            assert!(rights_of_thread().is_some());
            anyhow::bail!("on purpose")
        });
        assert_eq!(result.unwrap_err().to_string(), "on purpose");
        assert_eq!(rights_of_thread(), None);
    }
}
