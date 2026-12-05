//! Windows Credential Manager access for secrets the hub keeps.

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Secrets live in the Windows Credential Manager, not in the registry.
pub fn load(target: &str) -> Option<String> {
    use windows_sys::Win32::Security::Credentials::{CREDENTIALW, CRED_TYPE_GENERIC, CredFree, CredReadW};
    let target = wide(target);
    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: target is NUL-terminated; on success CredReadW hands out a buffer that
    // stays valid until CredFree.
    unsafe {
        if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) == 0 {
            return None;
        }
        let c = &*cred;
        let secret = String::from_utf8(std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()).ok();
        CredFree(cred as *const _);
        secret.filter(|k| !k.is_empty())
    }
}

pub fn store(target: &str, secret: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Credentials::{CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CredWriteW};
    let (mut target, mut user) = (wide(target), wide("AUBLst"));
    let mut blob = secret.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: user.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: every pointer in `cred` points into a buffer that lives until the call returns.
    if unsafe { CredWriteW(&cred, 0) } == 0 {
        return Err(format!("Schlüssel nicht gespeichert: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

pub fn forget(target: &str) {
    use windows_sys::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
    // SAFETY: NUL-terminated target, nothing handed back.
    unsafe { CredDeleteW(wide(target).as_ptr(), CRED_TYPE_GENERIC, 0) };
}
