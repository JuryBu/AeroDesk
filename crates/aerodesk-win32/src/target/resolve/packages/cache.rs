use super::{failed, Duration, Instant, PackagedApp, ResolveError};
use std::ptr::null_mut;
use std::sync::Mutex;

const TTL: Duration = Duration::from_secs(30);
static CATALOG: Mutex<Option<Cached>> = Mutex::new(None);

struct Cached {
    stamp: u64,
    fetched: Instant,
    apps: Vec<PackagedApp>,
}

impl Cached {
    fn current(&self, stamp: Option<u64>, now: Instant) -> bool {
        Some(self.stamp) == stamp && now.duration_since(self.fetched) < TTL
    }
}

fn registration_stamp() -> Option<u64> {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            root: isize,
            path: *const u16,
            flags: u32,
            access: u32,
            key: *mut isize,
        ) -> u32;
        fn RegQueryInfoKeyW(
            key: isize,
            class: *mut u16,
            class_len: *mut u32,
            reserved: *mut u32,
            subkeys: *mut u32,
            max_key: *mut u32,
            max_class: *mut u32,
            values: *mut u32,
            max_name: *mut u32,
            max_data: *mut u32,
            security: *mut u32,
            last_write: *mut u64,
        ) -> u32;
        fn RegCloseKey(key: isize) -> u32;
    }
    const HKCU: isize = -2147483647;
    const KEY_QUERY_VALUE: u32 = 1;
    let key = windows::core::w!(
        r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages"
    );
    let mut handle = 0;
    if unsafe { RegOpenKeyExW(HKCU, key.as_ptr(), 0, KEY_QUERY_VALUE, &mut handle) } != 0 {
        return None;
    }
    let mut stamp = 0;
    let status = unsafe {
        let status = RegQueryInfoKeyW(
            handle,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut stamp,
        );
        RegCloseKey(handle);
        status
    };
    (status == 0 && stamp != 0).then_some(stamp)
}

pub(super) fn catalog(
    allowed: &impl Fn() -> bool,
    scan: impl FnOnce() -> Result<Vec<PackagedApp>, ResolveError>,
) -> Result<Vec<PackagedApp>, ResolveError> {
    super::Budget {
        allowed,
        deadline: Instant::now() + super::TIME_LIMIT,
    }
    .check()?;
    let stamp = registration_stamp();
    if let Ok(guard) = CATALOG.try_lock() {
        if let Some(cached) = guard
            .as_ref()
            .filter(|entry| entry.current(stamp, Instant::now()))
        {
            return Ok(cached.apps.clone());
        }
    }
    let apps = scan()?;
    if let Some(version) = stamp {
        if registration_stamp() != Some(version) {
            return Err(failed("查询期间应用目录发生变化，请重新核实应用名称"));
        }
        if allowed() && !apps.is_empty() {
            if let Ok(mut guard) = CATALOG.try_lock() {
                *guard = Some(Cached {
                    stamp: version,
                    fetched: Instant::now(),
                    apps: apps.clone(),
                });
            }
        }
    }
    Ok(apps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_requires_a_current_registration_stamp_and_an_unexpired_scan() {
        let now = Instant::now();
        let cached = Cached {
            stamp: 1,
            fetched: now,
            apps: vec![],
        };
        assert!(cached.current(Some(1), now));
        assert!(!cached.current(None, now));
        assert!(!cached.current(Some(2), now));
        assert!(!cached.current(Some(1), now + TTL));
    }
}
