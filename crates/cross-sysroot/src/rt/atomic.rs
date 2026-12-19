//! Generic and sized `__atomic_*` compiler-rt helpers that clang-built C and
//! C++ code calls when an operation cannot be lowered to a native lock-free
//! instruction (for example 64-bit atomics on 32-bit x86 where
//! `alignof(uint64_t)` is 4, 64-bit atomics on ARMv5, and 16-byte atomics).
//! Based on LLVM's compiler-rt `atomic.c` (Apache-2.0 WITH LLVM-exception);
//! rustc's `compiler_builtins` lacks these helpers.
#![no_std]

#[cfg(target_has_atomic = "64")]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, Ordering};

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "illumos",
    target_os = "solaris",
))]
core::arch::global_asm!(
    ".hidden __atomic_is_lock_free",
    ".hidden __atomic_load",
    ".hidden __atomic_store",
    ".hidden __atomic_exchange",
    ".hidden __atomic_compare_exchange",
    ".hidden __atomic_load_1",
    ".hidden __atomic_load_2",
    ".hidden __atomic_load_4",
    ".hidden __atomic_load_8",
    ".hidden __atomic_store_1",
    ".hidden __atomic_store_2",
    ".hidden __atomic_store_4",
    ".hidden __atomic_store_8",
    ".hidden __atomic_exchange_1",
    ".hidden __atomic_exchange_2",
    ".hidden __atomic_exchange_4",
    ".hidden __atomic_exchange_8",
    ".hidden __atomic_compare_exchange_1",
    ".hidden __atomic_compare_exchange_2",
    ".hidden __atomic_compare_exchange_4",
    ".hidden __atomic_compare_exchange_8",
    ".hidden __atomic_fetch_add_1",
    ".hidden __atomic_fetch_add_2",
    ".hidden __atomic_fetch_add_4",
    ".hidden __atomic_fetch_add_8",
    ".hidden __atomic_fetch_sub_1",
    ".hidden __atomic_fetch_sub_2",
    ".hidden __atomic_fetch_sub_4",
    ".hidden __atomic_fetch_sub_8",
    ".hidden __atomic_fetch_and_1",
    ".hidden __atomic_fetch_and_2",
    ".hidden __atomic_fetch_and_4",
    ".hidden __atomic_fetch_and_8",
    ".hidden __atomic_fetch_or_1",
    ".hidden __atomic_fetch_or_2",
    ".hidden __atomic_fetch_or_4",
    ".hidden __atomic_fetch_or_8",
    ".hidden __atomic_fetch_xor_1",
    ".hidden __atomic_fetch_xor_2",
    ".hidden __atomic_fetch_xor_4",
    ".hidden __atomic_fetch_xor_8",
    ".hidden __atomic_fetch_nand_1",
    ".hidden __atomic_fetch_nand_2",
    ".hidden __atomic_fetch_nand_4",
    ".hidden __atomic_fetch_nand_8",
    ".hidden __atomic_load_16",
    ".hidden __atomic_store_16",
    ".hidden __atomic_exchange_16",
    ".hidden __atomic_compare_exchange_16",
    ".hidden __atomic_fetch_add_16",
    ".hidden __atomic_fetch_sub_16",
    ".hidden __atomic_fetch_and_16",
    ".hidden __atomic_fetch_or_16",
    ".hidden __atomic_fetch_xor_16",
    ".hidden __atomic_fetch_nand_16",
);

const LOCK_COUNT: usize = 64;

#[repr(align(64))]
struct Lock(AtomicU32);

static LOCKS: [Lock; LOCK_COUNT] = [const { Lock(AtomicU32::new(0)) }; LOCK_COUNT];

struct LockGuard(&'static AtomicU32);

impl LockGuard {
    #[inline]
    fn acquire(ptr: usize) -> Self {
        let idx = ((ptr >> 3) ^ (ptr >> 9)) & (LOCK_COUNT - 1);
        let lock = &LOCKS[idx].0;
        while lock
            .compare_exchange_weak(0, 1, Ordering::SeqCst, Ordering::Relaxed)
            .is_err()
        {
            while lock.load(Ordering::Relaxed) != 0 {
                core::hint::spin_loop();
            }
        }
        Self(lock)
    }
}

impl Drop for LockGuard {
    #[inline]
    fn drop(&mut self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

// The native matches below cover exactly these sizes. Use unreachable_unchecked
// for the excluded cases: unreachable! can leave a libcore panic dependency.
#[inline]
fn is_lock_free(size: usize, ptr: *const u8) -> bool {
    let supported = match size {
        1 | 2 | 4 => true,
        #[cfg(target_has_atomic = "64")]
        8 => true,
        _ => false,
    };
    supported && ((ptr as usize) & (size - 1) == 0)
}

#[inline]
unsafe fn copy_bytes(dst: *mut u8, src: *const u8, size: usize) {
    let mut i = 0;
    while i < size {
        unsafe { dst.add(i).write_volatile(src.add(i).read_volatile()) };
        i += 1;
    }
}

#[inline]
unsafe fn eq_bytes(a: *const u8, b: *const u8, size: usize) -> bool {
    let mut i = 0;
    while i < size {
        if unsafe { a.add(i).read_volatile() != b.add(i).read_volatile() } {
            return false;
        }
        i += 1;
    }
    true
}

#[inline]
unsafe fn swap_bytes(ptr: *mut u8, val: *const u8, ret: *mut u8, size: usize) {
    let mut i = 0;
    while i < size {
        unsafe {
            let old = ptr.add(i).read_volatile();
            let new = val.add(i).read_volatile();
            ptr.add(i).write_volatile(new);
            ret.add(i).write_volatile(old);
        }
        i += 1;
    }
}

#[inline]
unsafe fn read_bytes<const N: usize>(src: *const u8) -> [u8; N] {
    let mut buf = [0u8; N];
    let mut i = 0;
    while i < N {
        buf[i] = unsafe { src.add(i).read_volatile() };
        i += 1;
    }
    buf
}

#[inline]
unsafe fn write_bytes<const N: usize>(dst: *mut u8, buf: [u8; N]) {
    let mut i = 0;
    while i < N {
        unsafe { dst.add(i).write_volatile(buf[i]) };
        i += 1;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_is_lock_free(size: usize, ptr: *const u8) -> bool {
    is_lock_free(size, ptr)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_load(size: usize, src: *const u8, dest: *mut u8, _model: i32) {
    if is_lock_free(size, src) {
        unsafe {
            match size {
                1 => dest.write((&*src.cast::<AtomicU8>()).load(Ordering::SeqCst)),
                2 => dest
                    .cast::<u16>()
                    .write_unaligned((&*src.cast::<AtomicU16>()).load(Ordering::SeqCst)),
                4 => dest
                    .cast::<u32>()
                    .write_unaligned((&*src.cast::<AtomicU32>()).load(Ordering::SeqCst)),
                #[cfg(target_has_atomic = "64")]
                8 => dest
                    .cast::<u64>()
                    .write_unaligned((&*src.cast::<AtomicU64>()).load(Ordering::SeqCst)),
                _ => core::hint::unreachable_unchecked(),
            }
        }
        return;
    }
    let _guard = LockGuard::acquire(src as usize);
    unsafe { copy_bytes(dest, src, size) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_store(size: usize, dest: *mut u8, src: *const u8, _model: i32) {
    if is_lock_free(size, dest) {
        unsafe {
            match size {
                1 => (&*dest.cast::<AtomicU8>()).store(src.read(), Ordering::SeqCst),
                2 => (&*dest.cast::<AtomicU16>())
                    .store(src.cast::<u16>().read_unaligned(), Ordering::SeqCst),
                4 => (&*dest.cast::<AtomicU32>())
                    .store(src.cast::<u32>().read_unaligned(), Ordering::SeqCst),
                #[cfg(target_has_atomic = "64")]
                8 => (&*dest.cast::<AtomicU64>())
                    .store(src.cast::<u64>().read_unaligned(), Ordering::SeqCst),
                _ => core::hint::unreachable_unchecked(),
            }
        }
        return;
    }
    let _guard = LockGuard::acquire(dest as usize);
    unsafe { copy_bytes(dest, src, size) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_exchange(
    size: usize,
    ptr: *mut u8,
    val: *const u8,
    ret: *mut u8,
    _model: i32,
) {
    if is_lock_free(size, ptr) {
        unsafe {
            match size {
                1 => {
                    let old = (&*ptr.cast::<AtomicU8>()).swap(val.read(), Ordering::SeqCst);
                    ret.write(old);
                }
                2 => {
                    let old = (&*ptr.cast::<AtomicU16>())
                        .swap(val.cast::<u16>().read_unaligned(), Ordering::SeqCst);
                    ret.cast::<u16>().write_unaligned(old);
                }
                4 => {
                    let old = (&*ptr.cast::<AtomicU32>())
                        .swap(val.cast::<u32>().read_unaligned(), Ordering::SeqCst);
                    ret.cast::<u32>().write_unaligned(old);
                }
                #[cfg(target_has_atomic = "64")]
                8 => {
                    let old = (&*ptr.cast::<AtomicU64>())
                        .swap(val.cast::<u64>().read_unaligned(), Ordering::SeqCst);
                    ret.cast::<u64>().write_unaligned(old);
                }
                _ => core::hint::unreachable_unchecked(),
            }
        }
        return;
    }
    let _guard = LockGuard::acquire(ptr as usize);
    unsafe { swap_bytes(ptr, val, ret, size) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __atomic_compare_exchange(
    size: usize,
    ptr: *mut u8,
    expected: *mut u8,
    desired: *const u8,
    _success: i32,
    _failure: i32,
) -> bool {
    macro_rules! cas_native {
        ($ty:ty, $atomic:ty) => {{
            let exp = expected.cast::<$ty>().read_unaligned();
            let des = desired.cast::<$ty>().read_unaligned();
            match (&*ptr.cast::<$atomic>()).compare_exchange(
                exp,
                des,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => true,
                Err(cur) => {
                    expected.cast::<$ty>().write_unaligned(cur);
                    false
                }
            }
        }};
    }

    if is_lock_free(size, ptr) {
        return unsafe {
            match size {
                1 => cas_native!(u8, AtomicU8),
                2 => cas_native!(u16, AtomicU16),
                4 => cas_native!(u32, AtomicU32),
                #[cfg(target_has_atomic = "64")]
                8 => cas_native!(u64, AtomicU64),
                _ => core::hint::unreachable_unchecked(),
            }
        };
    }
    let _guard = LockGuard::acquire(ptr as usize);
    unsafe {
        if eq_bytes(ptr, expected, size) {
            copy_bytes(ptr, desired, size);
            true
        } else {
            copy_bytes(expected, ptr, size);
            false
        }
    }
}

macro_rules! impl_sized_native {
    (
        $size:literal, $ty:ty, $atomic:ty,
        $load:ident, $store:ident, $xchg:ident, $cas:ident,
        $add:ident, $sub:ident, $and:ident, $or:ident, $xor:ident, $nand:ident
    ) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $load(src: *const $ty, _model: i32) -> $ty {
            if is_lock_free($size, src.cast()) {
                return unsafe { (&*src.cast::<$atomic>()).load(Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(src as usize);
            <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(src.cast()) })
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $store(dest: *mut $ty, val: $ty, _model: i32) {
            if is_lock_free($size, dest.cast()) {
                unsafe { (&*dest.cast::<$atomic>()).store(val, Ordering::SeqCst) };
                return;
            }
            let _guard = LockGuard::acquire(dest as usize);
            unsafe { write_bytes::<$size>(dest.cast(), val.to_ne_bytes()) };
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $xchg(dest: *mut $ty, val: $ty, _model: i32) -> $ty {
            if is_lock_free($size, dest.cast()) {
                return unsafe { (&*dest.cast::<$atomic>()).swap(val, Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(dest as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(dest.cast()) });
            unsafe { write_bytes::<$size>(dest.cast(), val.to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $cas(
            ptr: *mut $ty,
            expected: *mut $ty,
            desired: $ty,
            _success: i32,
            _failure: i32,
        ) -> bool {
            if is_lock_free($size, ptr.cast()) {
                let exp = unsafe { expected.read_unaligned() };
                return match unsafe { &*ptr.cast::<$atomic>() }.compare_exchange(
                    exp,
                    desired,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => true,
                    Err(cur) => {
                        unsafe { expected.write_unaligned(cur) };
                        false
                    }
                };
            }
            let _guard = LockGuard::acquire(ptr as usize);
            let cur = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            let exp = unsafe { expected.read_unaligned() };
            if cur == exp {
                unsafe { write_bytes::<$size>(ptr.cast(), desired.to_ne_bytes()) };
                true
            } else {
                unsafe { expected.write_unaligned(cur) };
                false
            }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $add(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            if is_lock_free($size, ptr.cast()) {
                return unsafe { (&*ptr.cast::<$atomic>()).fetch_add(val, Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), old.wrapping_add(val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $sub(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            if is_lock_free($size, ptr.cast()) {
                return unsafe { (&*ptr.cast::<$atomic>()).fetch_sub(val, Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), old.wrapping_sub(val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $and(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            if is_lock_free($size, ptr.cast()) {
                return unsafe { (&*ptr.cast::<$atomic>()).fetch_and(val, Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (old & val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $or(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            if is_lock_free($size, ptr.cast()) {
                return unsafe { (&*ptr.cast::<$atomic>()).fetch_or(val, Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (old | val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $xor(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            if is_lock_free($size, ptr.cast()) {
                return unsafe { (&*ptr.cast::<$atomic>()).fetch_xor(val, Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (old ^ val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $nand(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            if is_lock_free($size, ptr.cast()) {
                return unsafe { (&*ptr.cast::<$atomic>()).fetch_nand(val, Ordering::SeqCst) };
            }
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (!(old & val)).to_ne_bytes()) };
            old
        }
    };
}

macro_rules! impl_sized_locked {
    (
        $size:literal, $ty:ty,
        $load:ident, $store:ident, $xchg:ident, $cas:ident,
        $add:ident, $sub:ident, $and:ident, $or:ident, $xor:ident, $nand:ident
    ) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $load(src: *const $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(src as usize);
            <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(src.cast()) })
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $store(dest: *mut $ty, val: $ty, _model: i32) {
            let _guard = LockGuard::acquire(dest as usize);
            unsafe { write_bytes::<$size>(dest.cast(), val.to_ne_bytes()) };
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $xchg(dest: *mut $ty, val: $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(dest as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(dest.cast()) });
            unsafe { write_bytes::<$size>(dest.cast(), val.to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $cas(
            ptr: *mut $ty,
            expected: *mut $ty,
            desired: $ty,
            _success: i32,
            _failure: i32,
        ) -> bool {
            let _guard = LockGuard::acquire(ptr as usize);
            let cur = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            let exp = unsafe { expected.read_unaligned() };
            if cur == exp {
                unsafe { write_bytes::<$size>(ptr.cast(), desired.to_ne_bytes()) };
                true
            } else {
                unsafe { expected.write_unaligned(cur) };
                false
            }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $add(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), old.wrapping_add(val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $sub(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), old.wrapping_sub(val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $and(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (old & val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $or(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (old | val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $xor(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (old ^ val).to_ne_bytes()) };
            old
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $nand(ptr: *mut $ty, val: $ty, _model: i32) -> $ty {
            let _guard = LockGuard::acquire(ptr as usize);
            let old = <$ty>::from_ne_bytes(unsafe { read_bytes::<$size>(ptr.cast()) });
            unsafe { write_bytes::<$size>(ptr.cast(), (!(old & val)).to_ne_bytes()) };
            old
        }
    };
}

impl_sized_native!(
    1,
    u8,
    AtomicU8,
    __atomic_load_1,
    __atomic_store_1,
    __atomic_exchange_1,
    __atomic_compare_exchange_1,
    __atomic_fetch_add_1,
    __atomic_fetch_sub_1,
    __atomic_fetch_and_1,
    __atomic_fetch_or_1,
    __atomic_fetch_xor_1,
    __atomic_fetch_nand_1
);

impl_sized_native!(
    2,
    u16,
    AtomicU16,
    __atomic_load_2,
    __atomic_store_2,
    __atomic_exchange_2,
    __atomic_compare_exchange_2,
    __atomic_fetch_add_2,
    __atomic_fetch_sub_2,
    __atomic_fetch_and_2,
    __atomic_fetch_or_2,
    __atomic_fetch_xor_2,
    __atomic_fetch_nand_2
);

impl_sized_native!(
    4,
    u32,
    AtomicU32,
    __atomic_load_4,
    __atomic_store_4,
    __atomic_exchange_4,
    __atomic_compare_exchange_4,
    __atomic_fetch_add_4,
    __atomic_fetch_sub_4,
    __atomic_fetch_and_4,
    __atomic_fetch_or_4,
    __atomic_fetch_xor_4,
    __atomic_fetch_nand_4
);

#[cfg(target_has_atomic = "64")]
impl_sized_native!(
    8,
    u64,
    AtomicU64,
    __atomic_load_8,
    __atomic_store_8,
    __atomic_exchange_8,
    __atomic_compare_exchange_8,
    __atomic_fetch_add_8,
    __atomic_fetch_sub_8,
    __atomic_fetch_and_8,
    __atomic_fetch_or_8,
    __atomic_fetch_xor_8,
    __atomic_fetch_nand_8
);

#[cfg(not(target_has_atomic = "64"))]
impl_sized_locked!(
    8,
    u64,
    __atomic_load_8,
    __atomic_store_8,
    __atomic_exchange_8,
    __atomic_compare_exchange_8,
    __atomic_fetch_add_8,
    __atomic_fetch_sub_8,
    __atomic_fetch_and_8,
    __atomic_fetch_or_8,
    __atomic_fetch_xor_8,
    __atomic_fetch_nand_8
);

// On ARMv5 clang can lower even C11 fetch-add to the older two-argument
// libcall. Share the lock with __atomic_*; a native fetch_add would recurse.
#[cfg(all(
    target_os = "linux",
    target_arch = "arm",
    not(target_has_atomic = "64")
))]
core::arch::global_asm!(".hidden __sync_fetch_and_add_8");
#[cfg(all(
    target_os = "linux",
    target_arch = "arm",
    not(target_has_atomic = "64")
))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __sync_fetch_and_add_8(ptr: *mut u64, val: u64) -> u64 {
    unsafe { __atomic_fetch_add_8(ptr, val, 5) }
}

// Use the same lock as the generic operations, even on aligned objects.
#[cfg(not(all(windows, target_arch = "x86_64")))]
impl_sized_locked!(
    16,
    u128,
    __atomic_load_16,
    __atomic_store_16,
    __atomic_exchange_16,
    __atomic_compare_exchange_16,
    __atomic_fetch_add_16,
    __atomic_fetch_sub_16,
    __atomic_fetch_and_16,
    __atomic_fetch_or_16,
    __atomic_fetch_xor_16,
    __atomic_fetch_nand_16
);

// LLVM's Win64 libcalls pass i128 in two integer registers and return
// RDX:RAX. The C ABI instead takes a pointer and returns XMM0. Marshal the
// value just above the 32-byte shadow space; the ordering arguments are
// ignored (all operations are SeqCst).
#[cfg(all(windows, target_arch = "x86_64"))]
mod win64 {
    use super::*;

    impl_sized_locked!(
        16,
        u128,
        portable_load,
        portable_store,
        portable_exchange,
        portable_cas,
        portable_add,
        portable_sub,
        portable_and,
        portable_or,
        portable_xor,
        portable_nand
    );

    core::arch::global_asm!(
        r#"
        .text
        .macro atomic16 name, func, arg=1, result=1
        .globl __atomic_\name\()_16
        .seh_proc __atomic_\name\()_16
        __atomic_\name\()_16:
            sub rsp, 56
            .seh_stackalloc 56
            .seh_endprologue
            .if \arg == 1
                mov [rsp+32], rdx
                mov [rsp+40], r8
                lea rdx, [rsp+32]
            .elseif \arg == 2
                mov [rsp+32], r8
                mov [rsp+40], r9
                lea r8, [rsp+32]
            .endif
            call \func
            .if \result
                movq rax, xmm0
                psrldq xmm0, 8
                movq rdx, xmm0
            .endif
            add rsp, 56
            ret
        .seh_endproc
        .endm
        atomic16 load, portable_load, 0
        atomic16 store, portable_store, 1, 0
        atomic16 compare_exchange, portable_cas, 2, 0
        atomic16 exchange, portable_exchange
        atomic16 fetch_add, portable_add
        atomic16 fetch_sub, portable_sub
        atomic16 fetch_and, portable_and
        atomic16 fetch_or, portable_or
        atomic16 fetch_xor, portable_xor
        atomic16 fetch_nand, portable_nand
    "#
    );
}
