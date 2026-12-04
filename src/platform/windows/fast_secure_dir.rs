//! FastRustDesk 1.8 (D07): directories and files the SYSTEM updater writes to and
//! runs from. Every check works on a handle opened without following reparse
//! points, so what is checked is what gets used.

use super::ResultType;
use hbb_common::{anyhow::anyhow, bail, log};
use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::{
    core::{BOOL, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, LocalFree, GENERIC_READ, HANDLE, HLOCAL},
        Security::{
            AclSizeInformation,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            GetAce, GetAclInformation, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
            IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE,
            ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateDirectoryW, CreateFileW, GetFileInformationByHandle, MoveFileExW,
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_MODE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, MOVEFILE_WRITE_THROUGH, OPEN_EXISTING, READ_CONTROL,
            WRITE_DAC, WRITE_OWNER,
        },
    },
};

/// Owner SYSTEM, inheritance off, full control for SYSTEM and Administrators only.
const PROTECTED_SDDL: &str = "O:SYG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
/// Rights that let a principal plant, replace or re-permission something here.
const WRITE_MASK: u32 = 0x0000_0002 // FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x0000_0004 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x0000_0010 // FILE_WRITE_EA
    | 0x0000_0040 // FILE_DELETE_CHILD
    | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000; // GENERIC_WRITE

pub struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct LocalMem(*mut std::ffi::c_void);

impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn open_no_follow(path: &Path, access: u32, share: FILE_SHARE_MODE) -> ResultType<OwnedHandle> {
    let w = wide(path);
    let h = unsafe {
        CreateFileW(
            PCWSTR::from_raw(w.as_ptr()),
            access,
            share,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|e| anyhow!("open '{}': {}", path.display(), e))?;
    Ok(OwnedHandle(h))
}

fn attributes(h: &OwnedHandle) -> ResultType<u32> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(h.0, &mut info) }
        .map_err(|e| anyhow!("GetFileInformationByHandle: {}", e))?;
    Ok(info.dwFileAttributes)
}

fn is_trusted_sid(sid: PSID) -> bool {
    unsafe {
        IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
    }
}

/// Owner is SYSTEM or Administrators and no allow-ACE grants anyone else a
/// write-type right. Read from the handle, not the path.
fn is_trusted(h: &OwnedHandle, check_dacl: bool) -> ResultType<bool> {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let r = unsafe {
        GetSecurityInfo(
            h.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut sd),
        )
    };
    if r.0 != 0 {
        bail!("GetSecurityInfo: win32_error={}", r.0);
    }
    let _sd = LocalMem(sd.0);
    if owner.0.is_null() || !is_trusted_sid(owner) {
        return Ok(false);
    }
    if !check_dacl {
        return Ok(true);
    }
    if dacl.is_null() {
        // A NULL DACL grants everyone everything.
        return Ok(false);
    }
    let mut size = ACL_SIZE_INFORMATION::default();
    unsafe {
        GetAclInformation(
            dacl,
            &mut size as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .map_err(|e| anyhow!("GetAclInformation: {}", e))?;
    for i in 0..size.AceCount {
        let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
        unsafe { GetAce(dacl, i, &mut ace) }.map_err(|e| anyhow!("GetAce: {}", e))?;
        // SAFETY: GetAce returned a pointer into the DACL, which `_sd` keeps alive.
        let header = unsafe { &*(ace as *const ACE_HEADER) };
        match header.AceType {
            ACCESS_ALLOWED_ACE_TYPE => {
                let allowed = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
                let sid = PSID(&allowed.SidStart as *const u32 as *mut std::ffi::c_void);
                if allowed.Mask & WRITE_MASK != 0 && !is_trusted_sid(sid) {
                    return Ok(false);
                }
            }
            ACCESS_DENIED_ACE_TYPE => {}
            // Object / callback ACEs have no business here.
            _ => return Ok(false),
        }
    }
    Ok(true)
}

struct ProtectedSd(LocalMem);

impl ProtectedSd {
    fn new() -> ResultType<Self> {
        let sddl: Vec<u16> = PROTECTED_SDDL.encode_utf16().chain(Some(0)).collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR::from_raw(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|e| {
            anyhow!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW: {}",
                e
            )
        })?;
        Ok(Self(LocalMem(sd.0)))
    }

    fn sd(&self) -> PSECURITY_DESCRIPTOR {
        PSECURITY_DESCRIPTOR(self.0 .0)
    }
}

/// Owner SYSTEM, protected DACL for SYSTEM + Administrators, then read back.
fn protect(h: &OwnedHandle) -> ResultType<()> {
    let psd = ProtectedSd::new()?;
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let (mut present, mut defaulted) = (BOOL::default(), BOOL::default());
    unsafe {
        GetSecurityDescriptorOwner(psd.sd(), &mut owner, &mut defaulted)
            .map_err(|e| anyhow!("GetSecurityDescriptorOwner: {}", e))?;
        GetSecurityDescriptorDacl(psd.sd(), &mut present, &mut dacl, &mut defaulted)
            .map_err(|e| anyhow!("GetSecurityDescriptorDacl: {}", e))?;
    }
    let r = unsafe {
        SetSecurityInfo(
            h.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            Some(owner),
            None,
            Some(dacl as *const ACL),
            None,
        )
    };
    if r.0 != 0 {
        bail!("SetSecurityInfo: win32_error={}", r.0);
    }
    if !is_trusted(h, true)? {
        bail!("permissions did not stick");
    }
    Ok(())
}

fn create_protected_dir(path: &Path) -> ResultType<()> {
    let psd = ProtectedSd::new()?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: psd.sd().0,
        bInheritHandle: BOOL::from(false),
    };
    let w = wide(path);
    unsafe { CreateDirectoryW(PCWSTR::from_raw(w.as_ptr()), Some(&sa)) }
        .map_err(|e| anyhow!("create '{}': {}", path.display(), e))
}

fn quarantine(path: &Path) -> ResultType<PathBuf> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let to = path.with_file_name(format!("{name}.untrusted-{ts}"));
    let (wf, wt) = (wide(path), wide(&to));
    unsafe {
        MoveFileExW(
            PCWSTR::from_raw(wf.as_ptr()),
            PCWSTR::from_raw(wt.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| anyhow!("rename '{}' aside: {}", path.display(), e))?;
    Ok(to)
}

/// `parent\name` as a directory only SYSTEM and Administrators can change,
/// creating it if missing. A reparse point is refused; a directory with a foreign
/// owner or write grant is renamed to `<name>.untrusted-<ts>` and recreated.
pub fn secure_child_dir(parent: &Path, name: &str) -> ResultType<PathBuf> {
    let path = parent.join(name);
    for _ in 0..3 {
        match open_no_follow(
            &path,
            READ_CONTROL.0 | WRITE_DAC.0 | WRITE_OWNER.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        ) {
            Ok(h) => {
                let attrs = attributes(&h)?;
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    bail!(
                        "'{}' is a reparse point, refusing to use it",
                        path.display()
                    );
                }
                if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 && is_trusted(&h, true).unwrap_or(false)
                {
                    protect(&h)?;
                    return Ok(path);
                }
            }
            Err(e) => match std::fs::symlink_metadata(&path) {
                Err(_) => {
                    // Missing; losing a creation race just means another round.
                    let _ = create_protected_dir(&path);
                    continue;
                }
                Ok(md) if is_reparse_md(&md) => {
                    bail!(
                        "'{}' is a reparse point, refusing to use it",
                        path.display()
                    )
                }
                // Exists but SYSTEM may not open it (a DACL denying us): untrusted.
                // Renaming needs only DELETE_CHILD on the parent, which we hold.
                Ok(_) => log::warn!("fast_update: cannot open '{}': {e}", path.display()),
            },
        }
        let moved = quarantine(&path)?;
        log::warn!(
            "fast_update: '{}' was not trustworthy, moved to '{}'",
            path.display(),
            moved.display()
        );
        // Someone else recreating it first is caught by the next round.
        let _ = create_protected_dir(&path);
    }
    bail!("could not secure '{}'", path.display())
}

fn is_reparse_md(md: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

/// A real directory, not a reparse point (checked without following links).
pub fn is_plain_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|md| md.is_dir() && !is_reparse_md(&md))
        .unwrap_or(false)
}

/// A file that is not a reparse point and is owned by SYSTEM or Administrators.
pub fn file_owner_trusted(path: &Path) -> bool {
    let Ok(h) = open_no_follow(path, READ_CONTROL.0, FILE_SHARE_READ | FILE_SHARE_WRITE) else {
        return false;
    };
    matches!(attributes(&h), Ok(a) if a & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) == 0)
        && is_trusted(&h, false).unwrap_or(false)
}

/// Read handle that lets others read but not write, rename or delete the file
/// while it is held (the installer between its hash check and its launch).
pub fn lock_for_execution(path: &Path) -> ResultType<OwnedHandle> {
    let h = open_no_follow(path, GENERIC_READ.0, FILE_SHARE_READ)?;
    let attrs = attributes(&h)?;
    if attrs & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        bail!("'{}' is not a regular file", path.display());
    }
    Ok(h)
}

/// `run-<16 hex>` under `parent`, fresh for every install.
pub fn new_run_dir(parent: &Path) -> ResultType<PathBuf> {
    let suffix: String = (0..8)
        .map(|_| format!("{:02x}", hbb_common::rand::random::<u8>()))
        .collect();
    let dir = parent.join(format!("run-{suffix}"));
    create_protected_dir(&dir)?;
    Ok(dir)
}
