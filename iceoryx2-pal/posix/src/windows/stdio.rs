// Copyright (c) 2023 Contributors to the Eclipse Foundation
//
// See the NOTICE file(s) distributed with this work for additional
// information regarding copyright ownership.
//
// This program and the accompanying materials are made available under the
// terms of the Apache Software License 2.0 which is available at
// https://www.apache.org/licenses/LICENSE-2.0, or the MIT license
// which is available at https://opensource.org/licenses/MIT.
//
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![allow(non_camel_case_types)]
#![allow(clippy::missing_safety_doc)]
#![allow(unused_variables)]

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION, ERROR_SUCCESS, FALSE,
    HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_A, GRANT_ACCESS, GetSecurityInfo, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT,
    SetEntriesInAclA, SetSecurityInfo, TRUSTEE_A, TRUSTEE_IS_NAME, TRUSTEE_IS_UNKNOWN,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PSECURITY_DESCRIPTOR, SetKernelObjectSecurity,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileA, DELETE, DeleteFileA, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, OPEN_EXISTING,
    READ_CONTROL, ReOpenFile, SetFileInformationByHandle, WRITE_DAC,
};
use windows_sys::Win32::System::Memory::LocalFree;

use crate::posix::Errno;
use crate::posix::types::*;

use crate::win32call;

use super::win32_call::system_error_code_to_errno;
use super::win32_handle_translator::HandleTranslator;

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub unsafe fn remove(pathname: *const c_char) -> int {
    let (has_deleted, error) = unsafe {
        win32call! { DeleteFileA(pathname.cast()), ignore ERROR_FILE_NOT_FOUND, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION }
    };
    if has_deleted != FALSE || HandleTranslator::get_instance().remove_uds(pathname) {
        return 0;
    }

    if error == ERROR_ACCESS_DENIED && unsafe { remove_with_adjusted_dacl(pathname) } {
        return 0;
    }

    -1
}

unsafe fn remove_with_adjusted_dacl(pathname: *const c_char) -> bool {
    let (handle, _) = unsafe {
        win32call! {
            CreateFileA(
                pathname.cast(),
                READ_CONTROL | WRITE_DAC,
                SHARE_ALL,
                core::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                0,
            ),
            ignore ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION
        }
    };
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let file = unsafe { OwnedHandle::from_raw_handle(handle as _) };
    let handle = file.as_raw_handle() as HANDLE;
    let Some(delete_file) = (unsafe { with_delete_access(handle, || reopen_for_deletion(handle)) })
    else {
        return false;
    };
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    let (removed, _) = unsafe {
        win32call! {
            SetFileInformationByHandle(
                delete_file.as_raw_handle() as _,
                FileDispositionInfo,
                core::ptr::from_ref(&disposition).cast(),
                core::mem::size_of::<FILE_DISPOSITION_INFO>() as _,
            ),
            ignore ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION
        }
    };
    removed != FALSE
}

unsafe fn reopen_for_deletion(handle: HANDLE) -> Option<OwnedHandle> {
    let (delete_handle, _) = unsafe {
        win32call! { ReOpenFile(handle, DELETE, SHARE_ALL, 0), ignore ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION }
    };
    if delete_handle == INVALID_HANDLE_VALUE {
        return None;
    }
    Some(unsafe { OwnedHandle::from_raw_handle(delete_handle as _) })
}

struct FileDacl {
    acl: *mut ACL,
    descriptor: PSECURITY_DESCRIPTOR,
}

impl FileDacl {
    unsafe fn read(handle: HANDLE) -> Option<Self> {
        let mut dacl = Self {
            acl: core::ptr::null_mut(),
            descriptor: core::ptr::null_mut(),
        };
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                &mut dacl.acl,
                core::ptr::null_mut(),
                &mut dacl.descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            unsafe { system_error_code_to_errno(status) };
            return None;
        }
        Some(dacl)
    }
}

impl Drop for FileDacl {
    fn drop(&mut self) {
        unsafe { LocalFree(self.descriptor as _) };
    }
}

unsafe fn with_delete_access(
    handle: HANDLE,
    reopen: impl FnOnce() -> Option<OwnedHandle>,
) -> Option<OwnedHandle> {
    let original = unsafe { FileDacl::read(handle) }?;
    if original.acl.is_null() {
        return None;
    }

    // Extend the ACL by one right for the current account. Keep existing ACEs.
    let mut name = *b"CURRENT_USER\0";
    let entry = EXPLICIT_ACCESS_A {
        grfAccessPermissions: DELETE,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_A {
            pMultipleTrustee: core::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_NAME,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: name.as_mut_ptr(),
        },
    };
    let mut updated_acl = core::ptr::null_mut();
    let status = unsafe { SetEntriesInAclA(1, &entry, original.acl, &mut updated_acl) };
    if status != ERROR_SUCCESS {
        unsafe { system_error_code_to_errno(status) };
        return None;
    }
    let status = unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            updated_acl,
            core::ptr::null_mut(),
        )
    };
    unsafe { LocalFree(updated_acl as _) };
    if status != ERROR_SUCCESS {
        unsafe { system_error_code_to_errno(status) };
        return None;
    }

    let delete_file = reopen();
    let reopen_error = Errno::get();
    // Restore the DACL before marking the file for deletion. Other names for
    // the same object, such as hard links, retain their original permissions.
    let (restored, _) = unsafe {
        win32call! { SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, original.descriptor) }
    };
    if restored == FALSE {
        return None;
    }
    Errno::set(reopen_error);
    delete_file
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;
    use crate::posix::win32_security_attributes::from_mode_to_security_attributes;

    fn dacl_bytes(handle: HANDLE) -> Vec<u8> {
        let dacl = unsafe { FileDacl::read(handle) }.expect("read file DACL");
        assert!(!dacl.acl.is_null());
        unsafe {
            let size = (*dacl.acl).AclSize as usize;
            core::slice::from_raw_parts(dacl.acl.cast::<u8>(), size).to_vec()
        }
    }

    #[test]
    fn delete_access_fallback_restores_dacl_when_deletion_is_blocked() {
        let path = std::env::temp_dir().join(format!("iox-dacl-{}", std::process::id()));
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        let file = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL | WRITE_DAC)
            .share_mode(SHARE_ALL)
            .open(&path)
            .unwrap();
        let handle = file.as_raw_handle() as HANDLE;
        let read_only = from_mode_to_security_attributes(0o400);
        let (configured, _) = unsafe {
            win32call! { SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, read_only.lpSecurityDescriptor) }
        };
        unsafe { LocalFree(read_only.lpSecurityDescriptor as _) };
        assert_ne!(configured, FALSE);

        let blocker = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        let original = dacl_bytes(handle);
        let mut during = None;
        let blocked = unsafe {
            with_delete_access(handle, || {
                during = Some(dacl_bytes(handle));
                reopen_for_deletion(handle)
            })
        };
        let restored = dacl_bytes(handle);
        drop(blocker);

        let opened = unsafe { with_delete_access(handle, || reopen_for_deletion(handle)) };
        let restored_after_open = dacl_bytes(handle);
        let has_delete_handle = opened.is_some();
        drop(opened);
        drop(file);
        std::fs::remove_file(path).unwrap();

        assert!(blocked.is_none());
        assert!(has_delete_handle);
        assert_ne!(
            during.expect("the fallback attempted to open the file"),
            original
        );
        assert_eq!(restored, original);
        assert_eq!(restored_after_open, original);
    }
}
