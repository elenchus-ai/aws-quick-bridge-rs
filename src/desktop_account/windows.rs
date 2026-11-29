use super::{DesktopSession, read_session};
#[cfg(feature = "gui")]
use super::{TARGET_PREFIX, is_session_target};
use anyhow::{Context, Result, ensure};
use std::io;
use std::ptr::null_mut;
use std::slice;
use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
};
#[cfg(feature = "gui")]
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_GENERIC_TARGET_NAME_LENGTH, CredEnumerateW,
};

struct CredentialBuffer<T>(*mut T);

impl<T> Drop for CredentialBuffer<T> {
    fn drop(&mut self) {
        // SAFETY: This allocation was returned by a successful credential API call.
        unsafe { CredFree(self.0.cast()) };
    }
}

fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain([0]).collect()
}

fn read_units(target: &str) -> Result<Vec<u16>> {
    let target = wide(target);
    let mut ptr: *mut CREDENTIALW = null_mut();
    // SAFETY: The name is NUL-terminated and ptr is a valid out parameter.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            anyhow::bail!("本机 Quick 凭据不可用，请打开 Quick Desktop 确认登录状态后再试");
        }
        return Err(error).context("无法读取 Windows 凭据管理器中的 Quick 会话");
    }
    let buffer = CredentialBuffer(ptr);
    // SAFETY: CredReadW succeeded. Both the credential and its blob live until CredFree.
    let credential = unsafe { &*buffer.0 };
    let length = credential.CredentialBlobSize;
    ensure!(
        length > 0
            && length <= CRED_MAX_CREDENTIAL_BLOB_SIZE
            && length.is_multiple_of(2)
            && !credential.CredentialBlob.is_null(),
        "Quick Desktop 凭据格式无效"
    );
    // SAFETY: Win32 reports the length in bytes and owns the readable blob.
    let bytes = unsafe { slice::from_raw_parts(credential.CredentialBlob, length as usize) };
    let (units, _) = bytes.as_chunks::<2>();
    Ok(units.iter().copied().map(u16::from_le_bytes).collect())
}

pub(super) fn read_local_session(target: &str) -> Result<DesktopSession> {
    read_session(target, read_units)
}

#[cfg(feature = "gui")]
fn enumerate_targets(filter: Option<&[u16]>) -> io::Result<Vec<String>> {
    let mut ptr = null_mut();
    let mut count = 0;
    let filter = filter.map_or(std::ptr::null(), |name| name.as_ptr());
    // SAFETY: filter is either null or a NUL-terminated string. Both outputs are valid pointers.
    if unsafe { CredEnumerateW(filter, 0, &mut count, &mut ptr) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            return Ok(Vec::new());
        }
        return Err(error);
    }
    let buffer = CredentialBuffer(ptr);
    if count == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: The array and entries were allocated by a successful CredEnumerateW call.
    let entries = unsafe { slice::from_raw_parts(buffer.0, count as usize) };
    let mut targets = Vec::new();
    for &entry in entries {
        let credential: &CREDENTIALW = unsafe { &*entry };
        if credential.Type != CRED_TYPE_GENERIC || credential.TargetName.is_null() {
            continue;
        }
        let mut length = 0;
        // SAFETY: Win32 guarantees TargetName is a NUL-terminated Unicode string.
        while length <= CRED_MAX_GENERIC_TARGET_NAME_LENGTH as usize
            && unsafe { *credential.TargetName.add(length) } != 0
        {
            length += 1;
        }
        if length > CRED_MAX_GENERIC_TARGET_NAME_LENGTH as usize {
            continue;
        }
        let name = unsafe { slice::from_raw_parts(credential.TargetName, length) };
        if let Ok(name) = String::from_utf16(name)
            && is_session_target(&name)
        {
            targets.push(name);
        }
    }
    Ok(targets)
}

#[cfg(feature = "gui")]
pub(super) fn list_local_sessions() -> Result<Vec<Result<(String, DesktopSession)>>> {
    let mut targets = enumerate_targets(Some(&wide(&format!("{TARGET_PREFIX}*"))))
        .context("无法查询 Windows 凭据管理器")?;
    // Some Credential Manager configurations only return these targets without a filter.
    // The fallback inspects target names only and never reads another application's blob.
    if targets.is_empty() {
        targets = enumerate_targets(None).context("无法查询 Windows 凭据管理器")?;
    }
    targets.sort_unstable();
    targets.dedup();
    Ok(targets
        .into_iter()
        .map(|target| {
            let session = read_local_session(&target)?;
            Ok((target, session))
        })
        .collect())
}
