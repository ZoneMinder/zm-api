//! The Windows stand-ins for the Unix modes and ownership checks zm-api relies
//! on: a file or directory only this process's account may use (mode 0700 or
//! 0600), whether this account owns a path (`st_uid == geteuid()`), and whether
//! other accounts may read a file (`mode & 0o044`).

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_SUCCESS, GENERIC_ALL, GENERIC_READ, HANDLE,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW,
    EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SET_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID,
    TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    EqualSid, GetAce, GetLengthSid, GetTokenInformation, IsWellKnownSid, TokenOwner, TokenUser,
    WinBuiltinAdministratorsSid, WinCreatorOwnerSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACL,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_INFORMATION_CLASS,
    TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_READ_DATA};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn win32(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

/// One SID from this process's token, as owned bytes (`PSID` points into
/// them). `class` is TokenUser or TokenOwner.
fn token_sid(class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u8>> {
    // SAFETY: plain Win32 calls; the token handle is closed before returning
    // and the buffer outlives every read of it.
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0u32;
        GetTokenInformation(token, class, null_mut(), 0, &mut len);
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut len);
        let err = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(err);
        }
        let sid = if class == TokenUser {
            (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid
        } else {
            (*(buf.as_ptr() as *const TOKEN_OWNER)).Owner
        };
        let n = GetLengthSid(sid) as usize;
        Ok(std::slice::from_raw_parts(sid as *const u8, n).to_vec())
    }
}

/// This process's account SID.
fn current_user_sid() -> io::Result<Vec<u8>> {
    token_sid(TokenUser)
}

/// The SIDs that own what this process creates: its account and, when they
/// differ, the token's default owner. An elevated administrator's files are
/// owned by the Administrators group, not the account.
fn own_sids() -> io::Result<Vec<Vec<u8>>> {
    let user = current_user_sid()?;
    let owner = token_sid(TokenOwner)?;
    Ok(if owner == user {
        vec![user]
    } else {
        vec![user, owner]
    })
}

fn is_one_of(sid: PSID, sids: &[Vec<u8>]) -> bool {
    // SAFETY: `sid` is a valid SID and every entry holds a whole SID.
    sids.iter()
        .any(|s| unsafe { EqualSid(sid, s.as_ptr() as PSID) } != 0)
}

/// This process's account SID in string form (`S-1-5-...`), for zm-core's
/// `--control-sid`.
pub fn current_user_sid_string() -> io::Result<String> {
    let sid = current_user_sid()?;
    let mut text: *mut u16 = null_mut();
    // SAFETY: `sid` is a valid SID; `text` is freed once with LocalFree.
    unsafe {
        if ConvertSidToStringSidW(sid.as_ptr() as PSID, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text as _);
        Ok(s)
    }
}

/// A security descriptor from `GetNamedSecurityInfoW`, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by GetNamedSecurityInfoW, freed once.
        unsafe { LocalFree(self.0 as _) };
    }
}

/// Whether `path` is owned by this process's account (or, when elevated, by
/// the token's default owner, which is what owns the files it creates).
pub fn owned_by_current_user(path: &Path) -> io::Result<bool> {
    let me = own_sids()?;
    let name = wide(path);
    let mut owner: PSID = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: out-pointers are valid; `owner` points into `sd`, which lives
    // until `_sd` drops at the end of this function.
    unsafe {
        win32(GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        ))?;
        let _sd = Descriptor(sd);
        Ok(is_one_of(owner, &me))
    }
}

/// Give `path` a DACL that lets only this process's account in, inherited by
/// anything created inside it, and no longer inherit entries from its parent:
/// the equivalent of mode 0700 (0600 for a file).
pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
    let mut me = current_user_sid()?;
    let name = wide(path);
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: SET_ACCESS,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: me.as_mut_ptr().cast(),
        },
    };
    let mut acl: *mut ACL = null_mut();
    // SAFETY: `entry` and `me` outlive both calls; `acl` is freed once.
    unsafe {
        win32(SetEntriesInAclW(1, &entry, null(), &mut acl))?;
        let result = win32(SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl,
            null(),
        ));
        LocalFree(acl as _);
        result
    }
}

/// Whether `path`'s DACL lets an account other than its owner, this process's
/// account, SYSTEM or the Administrators group read it. A missing (NULL) DACL
/// lets everyone in.
pub fn others_can_read(path: &Path) -> io::Result<bool> {
    let me = own_sids()?;
    let name = wide(path);
    let mut owner: PSID = null_mut();
    let mut dacl: *mut ACL = null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `owner` and `dacl` point into `sd`, which lives until `_sd`
    // drops; each ACE is read within the ACL's bounds via GetAce.
    unsafe {
        win32(GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        ))?;
        let _sd = Descriptor(sd);
        if dacl.is_null() {
            return Ok(true);
        }
        let read = FILE_READ_DATA | GENERIC_READ | GENERIC_ALL;
        for i in 0..u32::from((*dacl).AceCount) {
            let mut ace: *mut c_void = null_mut();
            if GetAce(dacl, i, &mut ace) == 0 {
                continue;
            }
            let allowed = &*(ace as *const ACCESS_ALLOWED_ACE);
            if allowed.Header.AceType != ACCESS_ALLOWED_ACE_TYPE || allowed.Mask & read == 0 {
                continue;
            }
            let sid = &allowed.SidStart as *const u32 as PSID;
            let trusted = EqualSid(sid, owner) != 0
                || is_one_of(sid, &me)
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                || IsWellKnownSid(sid, WinCreatorOwnerSid) != 0;
            if !trusted {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_is_ours_and_restricting_it_hides_it_from_others() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key.pem");
        std::fs::write(&file, "secret").unwrap();
        assert!(owned_by_current_user(&file).unwrap());
        assert!(current_user_sid_string().unwrap().starts_with("S-1-5-"));
        restrict_to_owner(&file).unwrap();
        assert!(!others_can_read(&file).unwrap());
        // Still readable by us.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "secret");
    }

    #[test]
    fn a_file_everyone_can_read_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("open.pem");
        std::fs::write(&file, "x").unwrap();
        // Grant Users read, as a default Program Files install would.
        let status = std::process::Command::new("icacls")
            .arg(&file)
            .args(["/grant", "*S-1-5-32-545:R"])
            .output()
            .unwrap()
            .status;
        assert!(status.success());
        assert!(others_can_read(&file).unwrap());
        restrict_to_owner(&file).unwrap();
        assert!(!others_can_read(&file).unwrap());
    }
}
