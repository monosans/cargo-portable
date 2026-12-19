use std::io::Write;

#[cfg(target_os = "freebsd")]
fn freebsd_system_libs() {
    use std::ffi::c_void;

    #[link(name = "geom")]
    #[link(name = "kvm")]
    #[link(name = "memstat")]
    #[link(name = "devstat")]
    #[link(name = "procstat")]
    unsafe extern "C" {
        fn geom_stats_open() -> i32;
        fn kvm_close(kd: *mut c_void) -> i32;
        fn memstat_mtl_alloc() -> *mut c_void;
        fn memstat_mtl_free(list: *mut c_void);
        fn devstat_getversion(kd: *mut c_void) -> i32;
        fn procstat_open_sysctl() -> *mut c_void;
        fn procstat_close(ps: *mut c_void);
    }

    // Force runtime resolution without requiring access to disks or kernel memory.
    std::hint::black_box((geom_stats_open as *const (), kvm_close as *const ()));
    unsafe {
        assert!(devstat_getversion(std::ptr::null_mut()) > 0);
        let list = memstat_mtl_alloc();
        assert!(!list.is_null());
        memstat_mtl_free(list);
        let ps = procstat_open_sysctl();
        assert!(!ps.is_null());
        procstat_close(ps);
    }
}

// GCCs built without --enable-initfini-array, like the one behind rustup's
// s390x profiler runtime, register constructors in .ctors.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
static CTOR_RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[used]
#[unsafe(link_section = ".ctors")]
static CTOR: extern "C" fn() = {
    extern "C" fn ctor() {
        CTOR_RAN.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    ctor
};

fn main() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    assert!(CTOR_RAN.load(std::sync::atomic::Ordering::Relaxed), ".ctors did not run");
    // JITs such as Wasmtime register DWARF unwind tables with libgcc_s.
    #[cfg(all(target_os = "linux", target_env = "gnu", not(target_arch = "arm")))]
    {
        unsafe extern "C" {
            fn __register_frame(begin: *const u8);
            fn __deregister_frame(begin: *const u8);
        }
        std::hint::black_box((__register_frame as *const (), __deregister_frame as *const ()));
        // Only the audit fixture needs GLIBC_2.30; not every Rust std imports gettid.
        #[cfg(audit_gettid)]
        {
            unsafe extern "C" {
                fn gettid() -> i32;
            }
            std::hint::black_box(gettid as *const ());
        }
    }
    #[cfg(target_os = "macos")]
    macos_frameworks();
    // The libc crate links these XPG7 names only on Solaris.
    #[cfg(target_os = "solaris")]
    {
        unsafe extern "C" {
            fn __confstr_xpg7(name: i32, buf: *mut u8, len: usize) -> usize;
            fn __pthread_kill_xpg7(thread: u32, sig: i32) -> i32;
            fn __strftime_xpg7(buf: *mut u8, len: usize, fmt: *const u8, tm: *const std::ffi::c_void) -> usize;
        }
        std::hint::black_box((__confstr_xpg7 as *const (), __pthread_kill_xpg7 as *const (), __strftime_xpg7 as *const ()));
    }
    let h = std::thread::spawn(hello_args::count);
    let n = h.join().unwrap();
    #[cfg(target_os = "freebsd")]
    freebsd_system_libs();
    let m: std::collections::HashMap<u32, String> = (0..3).map(|i| (i, i.to_string())).collect();
    std::fs::write(std::env::temp_dir().join("zl-test"), b"ok").unwrap();
    let t = std::time::SystemTime::now();
    let r = std::panic::catch_unwind(|| panic!("caught"));
    writeln!(std::io::stdout(), "hello args={n} map={} unwind_ok={} t={:?}", m.len(), r.is_err(), t.elapsed().is_ok()).unwrap();
}

#[cfg(target_os = "macos")]
fn macos_frameworks() {
    use std::ffi::c_void;

    #[link(name = "AppKit", kind = "framework")]
    #[link(name = "AudioToolbox", kind = "framework")]
    #[link(name = "CoreAudio", kind = "framework")]
    #[link(name = "CoreGraphics", kind = "framework")]
    #[link(name = "CoreFoundation", kind = "framework")]
    #[link(name = "CoreServices", kind = "framework")]
    #[link(name = "CoreText", kind = "framework")]
    #[link(name = "Foundation", kind = "framework")]
    #[link(name = "IOKit", kind = "framework")]
    #[link(name = "OpenDirectory", kind = "framework")]
    #[link(name = "Security", kind = "framework")]
    #[link(name = "SystemConfiguration", kind = "framework")]
    #[cfg_attr(any(target_arch = "aarch64", macos_12), link(name = "UniformTypeIdentifiers", kind = "framework"))]
    #[link(name = "objc")]
    unsafe extern "C" {
        static NSAppKitVersionNumber: f64;
        static CGPointZero: [f64; 2];
        static kCFBooleanTrue: *const c_void;
        fn CFBooleanGetValue(value: *const c_void) -> u8;
        fn CFTimeZoneCopySystem() -> *const c_void;
        fn CFRelease(value: *const c_void);
        fn FSEventsGetCurrentEventId() -> u64;
        #[link_name = "OBJC_CLASS_$_NSString"]
        static string_class: u8;
        fn objc_getClass(name: *const std::ffi::c_char) -> *const c_void;
        #[cfg(macos_12)]
        static kIOMainPortDefault: u32;
        static kIOMasterPortDefault: u32;
        static kODRecordTypeUsers: *const c_void;
        fn SecCertificateGetTypeID() -> usize;
        fn SCDynamicStoreGetTypeID() -> usize;
        fn CTFontGetTypeID() -> usize;
        fn CGShieldingWindowLevel() -> i32;
        #[cfg(any(target_arch = "aarch64", macos_12))]
        static UTTypeData: *const c_void;
        fn AudioObjectGetPropertyData();
        fn AudioComponentFindNext();
    }

    unsafe {
        assert!(NSAppKitVersionNumber > 0.0);
        assert_eq!(CGPointZero, [0.0, 0.0]);
        assert_ne!(CFBooleanGetValue(kCFBooleanTrue), 0);
        let zone = CFTimeZoneCopySystem();
        assert!(!zone.is_null());
        CFRelease(zone);
        FSEventsGetCurrentEventId();
        assert_eq!(objc_getClass(c"NSString".as_ptr()), (&raw const string_class).cast());
        #[cfg(macos_12)]
        assert_eq!(kIOMainPortDefault, 0);
        assert_eq!(kIOMasterPortDefault, 0);
        assert!(!kODRecordTypeUsers.is_null());
        assert_ne!(SecCertificateGetTypeID(), SCDynamicStoreGetTypeID());
        assert_ne!(CTFontGetTypeID(), 0);
        assert!(CGShieldingWindowLevel() > 0);
        #[cfg(any(target_arch = "aarch64", macos_12))]
        assert!(!UTTypeData.is_null());
        // Calling these needs audio hardware; linking them is the test.
        std::hint::black_box((
            AudioObjectGetPropertyData as *const (),
            AudioComponentFindNext as *const (),
        ));
    }
}
