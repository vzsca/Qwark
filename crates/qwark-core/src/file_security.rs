use std::{
    fs::{File, OpenOptions},
    io,
};

/// Configure a file open so a path swapped to a symlink/reparse point cannot
/// redirect the operation between metadata validation and opening.
pub(crate) fn configure_no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open the reparse point itself so it can
        // be rejected after obtaining metadata from the opened handle.
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

/// Validate the opened handle rather than relying only on a pre-open path check.
pub(crate) fn validate_regular_file(file: &File) -> io::Result<std::fs::Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "opened path is not a regular file",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "opened path is a Windows reparse point",
            ));
        }
    }
    Ok(metadata)
}

/// Restrict a directory to its owner and the Windows recovery principals.
/// Child files and directories inherit the same protected DACL.
#[cfg(windows)]
pub(crate) fn restrict_directory_permissions(path: &std::path::Path) -> io::Result<()> {
    apply_windows_private_acl(path, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)")
}

/// Restrict a file to its owner and the Windows recovery principals.
#[cfg(windows)]
pub(crate) fn restrict_file_permissions(path: &std::path::Path) -> io::Result<()> {
    apply_windows_private_acl(path, "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)")
}

#[cfg(unix)]
pub(crate) fn restrict_directory_permissions(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(unix)]
pub(crate) fn restrict_file_permissions(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn restrict_directory_permissions(_path: &std::path::Path) -> io::Result<()> {
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn restrict_file_permissions(_path: &std::path::Path) -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
fn apply_windows_private_acl(path: &std::path::Path, sddl: &str) -> io::Result<()> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};

    const SDDL_REVISION_1: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            security_descriptor: *mut c_void,
            dacl_present: *mut i32,
            dacl: *mut *mut c_void,
            dacl_defaulted: *mut i32,
        ) -> i32;
        fn SetNamedSecurityInfoW(
            object_name: *mut u16,
            object_type: u32,
            security_information: u32,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut descriptor = ptr::null_mut();
    let mut descriptor_size = 0_u32;

    // SAFETY: both UTF-16 inputs are NUL-terminated and the output pointer is valid.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            &mut descriptor_size,
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut dacl_present = 0_i32;
    let mut dacl_defaulted = 0_i32;
    let mut dacl = ptr::null_mut();
    // SAFETY: descriptor is valid and all output pointers refer to initialized locals.
    let extracted = unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )
    };
    if extracted == 0 || dacl_present == 0 || dacl.is_null() {
        let error = if extracted == 0 {
            io::Error::last_os_error()
        } else {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "security descriptor has no DACL",
            )
        };
        // SAFETY: descriptor was allocated by the conversion API.
        unsafe {
            LocalFree(descriptor);
        }
        return Err(error);
    }

    // SetNamedSecurityInfoW explicitly supports PROTECTED_DACL_SECURITY_INFORMATION.
    // SAFETY: the path is NUL-terminated and the DACL remains alive with descriptor.
    let applied = unsafe {
        SetNamedSecurityInfoW(
            path_wide.as_ptr() as *mut u16,
            1, // SE_FILE_OBJECT
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    let result = if applied == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(applied as i32))
    };

    // SAFETY: LocalFree releases the descriptor returned by the conversion API.
    unsafe {
        LocalFree(descriptor);
    }
    result
}

#[cfg(all(test, windows))]
mod windows_acl_tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn test_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "qwark-private-acl-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn applies_protected_private_acls_to_files_and_directories() {
        let root = test_path();
        fs::create_dir(&root).unwrap();
        let file = root.join("private.json");
        fs::write(&file, b"private").unwrap();

        restrict_directory_permissions(&root).unwrap();
        restrict_file_permissions(&file).unwrap();

        assert_protected_dacl(&root);
        assert_protected_dacl(&file);
        assert_eq!(fs::read(&file).unwrap(), b"private");
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("inherited.txt"), b"inherited").unwrap();
        assert_eq!(fs::read(child.join("inherited.txt")).unwrap(), b"inherited");

        fs::remove_dir_all(root).unwrap();
    }

    fn assert_protected_dacl(path: &std::path::Path) {
        use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};

        const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
        const SE_DACL_PROTECTED: u16 = 0x1000;

        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn GetFileSecurityW(
                file_name: *const u16,
                requested_information: u32,
                security_descriptor: *mut c_void,
                descriptor_size: u32,
                size_needed: *mut u32,
            ) -> i32;
            fn GetSecurityDescriptorControl(
                security_descriptor: *mut c_void,
                control: *mut u16,
                revision: *mut u32,
            ) -> i32;
        }

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut required = 0_u32;
        // SAFETY: a null buffer with zero length is the documented size query.
        unsafe {
            GetFileSecurityW(
                wide.as_ptr(),
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                0,
                &mut required,
            );
        }
        assert!(
            required > 0,
            "Windows must report a security descriptor size"
        );
        let mut descriptor = vec![0_u64; required.div_ceil(8) as usize];
        // SAFETY: the allocated, suitably aligned buffer is at least the reported size.
        let read = unsafe {
            GetFileSecurityW(
                wide.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor.as_mut_ptr().cast(),
                required,
                &mut required,
            )
        };
        assert_ne!(read, 0, "security descriptor must be readable");
        let mut control = 0_u16;
        let mut revision = 0_u32;
        // SAFETY: descriptor contains the security descriptor returned above.
        let parsed = unsafe {
            GetSecurityDescriptorControl(
                descriptor.as_mut_ptr().cast(),
                &mut control,
                &mut revision,
            )
        };
        assert_ne!(parsed, 0, "security descriptor control must be readable");
        assert_ne!(
            control & SE_DACL_PROTECTED,
            0,
            "DACL must not inherit broader parent access"
        );
    }
}
