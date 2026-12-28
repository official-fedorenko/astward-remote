//! Общие мелочи Windows API.

use crate::invalid;
use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
};
use windows_sys::{
    core::PWSTR,
    Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, PSID,
            TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

pub fn check_bool(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Память, которую освобождает `LocalFree`.
pub struct Local(pub *mut std::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: указатель получен от API, которое велит звать LocalFree.
        unsafe { LocalFree(self.0) };
    }
}

/// # Safety
/// `sid` указывает на верный SID.
pub unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text: PWSTR = std::ptr::null_mut();
    check_bool(ConvertSidToStringSidW(sid, &mut text))?;
    let _free = Local(text.cast());
    let len = (0..200).take_while(|&i| *text.add(i) != 0).count();
    Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
        text, len,
    )))
}

pub fn own_token(access: u32) -> io::Result<OwnedHandle> {
    let mut token = std::ptr::null_mut();
    // SAFETY: при успехе токен наш.
    unsafe {
        check_bool(OpenProcessToken(GetCurrentProcess(), access, &mut token))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

pub fn my_sid() -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    let token = own_token(TOKEN_QUERY)?;
    let mut buf = [0u64; 32];
    let mut got = 0;
    // SAFETY: буфер выровнен и больше наибольшего TOKEN_USER; SID лежит в нём же.
    unsafe {
        check_bool(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut got,
        ))?;
        if (got as usize) < size_of::<TOKEN_USER>() {
            return Err(invalid("TokenUser"));
        }
        sid_text((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}
