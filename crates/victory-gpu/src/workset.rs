//! `VICTORY_WORKING_SET` (a `crate::flip::Pair`, safe to change while the
//! title runs: a working-set minimum is a quota, nothing is mapped or
//! moved when it changes; a thread follows the switch every 100 ms): the
//! process's minimum working set, so that Windows stops trimming it.
//!
//! The process holds ~46 GB on a 64 GB host with ~2 GB available, and Windows
//! trims it: ~1,650 transition faults a frame (soft faults: a trimmed page
//! taken back from the standby or modified list), `VICTORY_NATIVE_COUNTS=1`'s
//! faults line, 11-26. Pages under the minimum are not trimmed.
//! - `0` (or unset): the minimum the process had at start.
//! - `<GB>`: that minimum (a soft one: Windows may still go under it when
//!   short of memory), the maximum not enforced.
//! - `<GB>h`: a hard minimum (`QUOTA_LIMITS_HARDWS_MIN_ENABLE`): never trimmed
//!   under it.
//!
//! `SeIncreaseWorkingSetPrivilege` is enabled first (the user's token has it);
//! a refused change is said once per value, with the error (a minimum the
//! system cannot hold resident is refused).

use std::sync::OnceLock;

static SET: crate::flip::Pair = crate::flip::Pair::new("VICTORY_WORKING_SET");

/// A minimum in bytes and whether it is hard.
fn parse(v: Option<&str>) -> Option<(usize, bool)> {
    let v = v?.trim();
    let (gb, hard) = match v.strip_suffix('h') {
        Some(gb) => (gb, true),
        None => (v, false),
    };
    let gb: f64 = gb.trim().parse().ok()?;
    (gb > 0.0).then(|| ((gb * f64::from(1u32 << 30)) as usize, hard))
}

/// Starts the follower once, if the switch is set at all.
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if std::env::var_os("VICTORY_WORKING_SET").is_none() {
        return;
    }
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-working-set".into())
            .spawn(follow);
    });
}

/// The process's working-set limits: minimum, maximum, flags.
fn limits() -> (usize, usize, u32) {
    use windows_sys::Win32::System::Memory::GetProcessWorkingSetSizeEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let (mut min, mut max, mut flags) = (0usize, 0usize, 0u32);
    // SAFETY: our own process, places for the three.
    unsafe { GetProcessWorkingSetSizeEx(GetCurrentProcess(), &mut min, &mut max, &mut flags) };
    (min, max, flags)
}

/// The minimum now, MB (for `crate::native`'s line).
pub(crate) fn minimum_mb() -> usize {
    limits().0 >> 20
}

fn enable_privilege() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, GetLastError, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_INC_WORKING_SET_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: our own process's token, closed after; plain data.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return false;
        }
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        let found =
            LookupPrivilegeValueW(std::ptr::null(), SE_INC_WORKING_SET_NAME, &mut luid) != 0;
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        // (Succeeds without the privilege too: then the last error says so.)
        let enabled = found
            && AdjustTokenPrivileges(
                token,
                0,
                &privileges,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ) != 0
            && GetLastError() == ERROR_SUCCESS;
        CloseHandle(token);
        enabled
    }
}

fn follow() {
    use windows_sys::Win32::System::Memory::{
        QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MIN_DISABLE,
        QUOTA_LIMITS_HARDWS_MIN_ENABLE, SetProcessWorkingSetSizeEx,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    static AT_START: OnceLock<(usize, usize, u32)> = OnceLock::new();
    let start = *AT_START.get_or_init(limits);
    let privilege = enable_privilege();
    tracing::info!(
        min_mb = start.0 >> 20,
        max_mb = start.1 >> 20,
        flags = start.2,
        privilege,
        "the process's working set at start (VICTORY_WORKING_SET)"
    );
    let mut was: Option<Option<(usize, bool)>> = None;
    loop {
        let is = parse(SET.get());
        if was != Some(is) {
            was = Some(is);
            let (min, max, flags) = match is {
                Some((min, hard)) => (
                    min,
                    start.1.max(min + (1 << 30)),
                    if hard {
                        QUOTA_LIMITS_HARDWS_MIN_ENABLE
                    } else {
                        QUOTA_LIMITS_HARDWS_MIN_DISABLE
                    } | QUOTA_LIMITS_HARDWS_MAX_DISABLE,
                ),
                None => (
                    start.0,
                    start.1,
                    if start.2 & QUOTA_LIMITS_HARDWS_MIN_ENABLE != 0 {
                        QUOTA_LIMITS_HARDWS_MIN_ENABLE
                    } else {
                        QUOTA_LIMITS_HARDWS_MIN_DISABLE
                    } | QUOTA_LIMITS_HARDWS_MAX_DISABLE,
                ),
            };
            // SAFETY: our own process; limits only.
            let done =
                unsafe { SetProcessWorkingSetSizeEx(GetCurrentProcess(), min, max, flags) } != 0;
            let error = (!done).then(std::io::Error::last_os_error);
            let now = limits();
            tracing::info!(
                asked_mb = min >> 20,
                hard = is.is_some_and(|i| i.1),
                done,
                error = ?error,
                min_mb = now.0 >> 20,
                max_mb = now.1 >> 20,
                "the process's minimum working set (VICTORY_WORKING_SET)"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_gigabytes_soft_or_hard() {
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some("0")), None);
        assert_eq!(parse(Some("40")), Some((40 << 30, false)));
        assert_eq!(parse(Some("40h")), Some((40 << 30, true)));
        assert_eq!(parse(Some("0.5")), Some((1 << 29, false)));
        assert_eq!(parse(Some("x")), None);
    }

    #[test]
    fn limits_are_read() {
        let (min, max, _) = limits();
        assert!(min > 0 && max >= min);
    }
}
