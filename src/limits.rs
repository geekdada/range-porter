use std::io;

/// Raises the soft file descriptor limit as far as an unprivileged process
/// may, and returns the limit in effect. Service managers often start processes
/// with a soft limit of 1024, which a few hundred connections use up.
pub fn raise_fd_limit() -> io::Result<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }

    let ceiling = soft_limit_ceiling(limit.rlim_max);
    if limit.rlim_cur < ceiling {
        limit.rlim_cur = ceiling;
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(limit.rlim_cur)
}

/// `OPEN_MAX` from macOS <sys/syslimits.h>, which libc does not export.
#[cfg(target_vendor = "apple")]
const OPEN_MAX: libc::rlim_t = 10_240;

/// macOS usually reports an unlimited hard limit, which is not a valid soft
/// limit. `OPEN_MAX` is always accepted.
#[cfg(target_vendor = "apple")]
fn soft_limit_ceiling(hard_limit: libc::rlim_t) -> libc::rlim_t {
    hard_limit.min(OPEN_MAX)
}

#[cfg(not(target_vendor = "apple"))]
fn soft_limit_ceiling(hard_limit: libc::rlim_t) -> libc::rlim_t {
    hard_limit
}
