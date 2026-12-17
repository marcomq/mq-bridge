//! Raises the process's open-file limit at startup, as the Go runtime does since 1.19.

/// Raises the soft `RLIMIT_NOFILE` to the hard limit, so connection-heavy routes are not
/// held to the shell's default (256 on macOS). Failure leaves the limit as it was.
#[cfg(unix)]
pub fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable `rlimit` for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    let target = per_process_cap().map_or(limit.rlim_max, |cap| cap.min(limit.rlim_max));
    if target <= limit.rlim_cur {
        return;
    }
    limit.rlim_cur = target;
    // SAFETY: `limit` is a valid `rlimit`, read for the duration of the call.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
}

#[cfg(not(unix))]
pub fn raise_open_file_limit() {}

/// macOS rejects a soft limit above `kern.maxfilesperproc`, even when the hard limit is
/// unlimited.
#[cfg(target_vendor = "apple")]
fn per_process_cap() -> Option<libc::rlim_t> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated, `value` and `size` are valid and writable, and
    // `size` holds the byte length of `value`.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && value > 0).then_some(value as libc::rlim_t)
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn per_process_cap() -> Option<libc::rlim_t> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn the_soft_limit_ends_at_or_above_where_it_started() {
        let read = || {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: `limit` is a valid, writable `rlimit` for the duration of the call.
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            limit
        };
        let before = read();
        super::raise_open_file_limit();
        let after = read();
        assert!(after.rlim_cur >= before.rlim_cur);
        assert!(after.rlim_cur <= after.rlim_max);
    }
}
