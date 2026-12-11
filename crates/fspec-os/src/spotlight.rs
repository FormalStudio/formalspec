//! Spotlight's Search Privacy list, through the private CoreServices functions System Settings
//! calls. A change takes effect at once and needs neither root nor Full Disk Access, where an
//! edit of `.Spotlight-V100/VolumeConfiguration.plist` needs both and a restart of mds.

use anyhow::Result;

/// The excluded folders, as absolute paths.
pub fn list() -> Result<Vec<String>> {
    sys::list()
}

/// Adds `path` to the list or takes it out. Spotlight refuses a folder that does not exist.
pub fn set(path: &str, excluded: bool) -> Result<()> {
    sys::set(path, excluded)
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::thread::sleep;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};

    type Ref = *const c_void;
    const UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: Ref, s: *const c_char, encoding: u32) -> Ref;
        fn CFStringGetCString(s: Ref, buf: *mut c_char, len: isize, encoding: u32) -> u8;
        fn CFStringGetTypeID() -> usize;
        fn CFArrayGetTypeID() -> usize;
        fn CFGetTypeID(v: Ref) -> usize;
        fn CFArrayGetCount(a: Ref) -> isize;
        fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
        fn CFRelease(v: Ref);
    }

    /// Apple documents neither function and the SDK does not export them, so they are looked up
    /// at run time.
    fn function(name: &CStr) -> Result<*mut c_void> {
        let framework = c"/System/Library/Frameworks/CoreServices.framework/CoreServices";
        let f = unsafe { libc::dlsym(libc::dlopen(framework.as_ptr(), libc::RTLD_NOW), name.as_ptr()) };
        if f.is_null() {
            bail!("this macOS has no {} in CoreServices", name.to_string_lossy());
        }
        Ok(f)
    }

    pub fn list() -> Result<Vec<String>> {
        let copy: extern "C" fn() -> Ref = unsafe { std::mem::transmute(function(c"_MDCopyExclusionList")?) };
        // The first call after mds starts can come back empty-handed.
        let list = (0..3).find_map(|attempt| {
            sleep(Duration::from_millis(100 * attempt));
            Some(copy()).filter(|l| !l.is_null())
        });
        let Some(list) = list else { bail!("Spotlight returned no exclusion list") };
        let paths = unsafe { strings(list) };
        unsafe { CFRelease(list) };
        paths.context("Spotlight's exclusion list is not a list of paths")
    }

    unsafe fn strings(list: Ref) -> Option<Vec<String>> {
        unsafe {
            if CFGetTypeID(list) != CFArrayGetTypeID() {
                return None;
            }
            (0..CFArrayGetCount(list))
                .map(|i| {
                    let item = CFArrayGetValueAtIndex(list, i);
                    let mut buf = [0 as c_char; 4096];
                    let ok = CFGetTypeID(item) == CFStringGetTypeID()
                        && CFStringGetCString(item, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
                    ok.then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
                })
                .collect()
        }
    }

    pub fn set(path: &str, excluded: bool) -> Result<()> {
        let set: extern "C" fn(Ref, u8) -> i32 = unsafe { std::mem::transmute(function(c"_MDSetExclusion")?) };
        let c = CString::new(path)?;
        let cf = unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) };
        if cf.is_null() {
            bail!("{path} is not a path Spotlight can take");
        }
        let status = set(cf, u8::from(excluded));
        unsafe { CFRelease(cf) };
        if status != 0 {
            bail!("Spotlight refused {path} (status {status}): it takes a folder that exists");
        }
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    use anyhow::{Result, bail};

    pub fn list() -> Result<Vec<String>> {
        bail!("Spotlight is a macOS feature")
    }

    pub fn set(_path: &str, _excluded: bool) -> Result<()> {
        bail!("Spotlight is a macOS feature")
    }
}
