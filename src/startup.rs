//! Optional, per-user launch at sign-in. The registry is the source of truth
//! so moving a portable copy doesn't silently turn on startup for another EXE.
use anyhow::{Context, Result};
use std::{io, os::windows::ffi::OsStrExt, ptr::null_mut};
use windows_sys::{
    core::w,
    Win32::{Foundation::ERROR_FILE_NOT_FOUND, System::Registry::*},
};

const RUN: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: *const u16 = w!("xivReplay");

pub fn background() -> bool {
    std::env::args_os().any(|a| a == "--startup")
}

fn command() -> Result<Vec<u16>> {
    let exe = std::env::current_exe()?;
    let mut value = vec![b'"' as u16];
    value.extend(exe.as_os_str().encode_wide());
    value.extend("\" --startup\0".encode_utf16());
    Ok(value)
}
fn matches(key: *const u16, value: &[u16]) -> Result<bool> {
    let mut data = [0u16; 32768];
    let mut bytes = std::mem::size_of_val(&data) as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            NAME,
            RRF_RT_REG_SZ,
            null_mut(),
            data.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    match err {
        ERROR_FILE_NOT_FOUND => Ok(false),
        0 => Ok(data.get(..bytes as usize / 2) == Some(value)),
        _ => Err(io::Error::from_raw_os_error(err as i32).into()),
    }
}
fn change(key: *const u16, enable: bool, value: &[u16]) -> Result<()> {
    if matches(key, value)? == enable {
        return Ok(());
    }
    let err = unsafe {
        if enable {
            anyhow::ensure!(
                value.len() <= 260,
                "Слишком длинный путь для автозапуска Windows"
            );
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                NAME,
                REG_SZ,
                value.as_ptr().cast(),
                std::mem::size_of_val(value) as u32,
            )
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key, NAME)
        }
    };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err as i32).into());
    }
    anyhow::ensure!(
        matches(key, value)? == enable,
        "Windows не сохранила настройку"
    );
    Ok(())
}
pub fn enabled() -> Result<bool> {
    matches(RUN, &command()?)
}
pub fn set(enable: bool) -> Result<()> {
    change(RUN, enable, &command()?).context("Не удалось изменить автозапуск")
}

#[test]
#[ignore = "uses a temporary non-startup HKCU key"]
fn startup_registry_smoke() -> Result<()> {
    use std::ptr::null;
    let sub: Vec<_> = format!("Software\\xivReplayTest-{}\0", crate::config::unique())
        .encode_utf16()
        .collect();
    let key = sub.as_ptr();
    let mut handle = null_mut();
    unsafe {
        assert_eq!(
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key,
                0,
                null(),
                REG_OPTION_VOLATILE,
                KEY_WRITE,
                null(),
                &mut handle,
                null_mut()
            ),
            0
        );
        RegCloseKey(handle);
    }
    let val = command()?;
    assert!(!matches(key, &val)?);
    change(key, true, &val)?;
    assert!(matches(key, &val)?);
    change(key, false, &[1, 0])?;
    assert!(matches(key, &val)?);
    change(key, false, &val)?;
    assert!(!matches(key, &val)?);
    assert_eq!(unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, key) }, 0);
    Ok(())
}
