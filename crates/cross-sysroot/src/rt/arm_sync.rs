//! The `__sync_*` helpers that libgcc provides on 32-bit ARM Linux. LLVM
//! calls them for atomics on cores without `ldrex`/`strex`, which is what
//! clang targets by default for `arm-*-linux-gnueabi` and
//! `arm-*-linux-musleabi`; rustc's compiler_builtins has them only on
//! ARMv4T and ARMv5TE. Like libgcc and compiler_builtins' `arm_linux.rs`,
//! they go through the kernel's `__kuser_cmpxchg` and
//! `__kuser_memory_barrier` helpers, and cover the same symbols as
//! compiler_builtins.
#![no_std]

use core::arch::asm;
use core::mem::{size_of, transmute};

/// Store `new` at `ptr` if it still holds `old`, with full barriers.
fn kuser_cmpxchg(old: u32, new: u32, ptr: *mut u32) -> bool {
    let f: extern "C" fn(u32, u32, *mut u32) -> u32 =
        unsafe { transmute(0xffff_0fc0_usize as *const ()) };
    f(old, new, ptr) == 0
}

/// Replace the value at `ptr` with `f(old)` unless `f` returns `None`, and
/// return `(old, new)`. The kernel helper swaps whole words, so 1- and
/// 2-byte values update their bits of the aligned word around them.
unsafe fn update<T>(ptr: *mut T, f: impl Fn(u32) -> Option<u32>) -> (u32, u32) {
    let size = size_of::<T>() as u32;
    let mask = u32::MAX >> (32 - size * 8);
    let word = (ptr as usize & !3) as *mut u32;
    let offset = ptr as u32 & 3;
    let shift = if cfg!(target_endian = "big") {
        (4 - size - offset) * 8
    } else {
        offset * 8
    };
    loop {
        // A plain load of the whole aligned word: it may cover bytes outside
        // the value, but never another page.
        let cur: u32;
        unsafe {
            asm!("ldr {}, [{}]", out(reg) cur, in(reg) word, options(nostack, readonly, preserves_flags));
        }
        let old = cur >> shift & mask;
        let Some(new) = f(old) else {
            return (old, old);
        };
        let new = new & mask;
        if kuser_cmpxchg(cur, cur & !(mask << shift) | new << shift, word) {
            return (old, new);
        }
    }
}

// The value arguments here and in `cmpxchg!` take whole registers: LLVM
// passes 1- and 2-byte values without extending them.

/// `__sync_fetch_and_<op>` (`.0`, the old value) and `__sync_<op>_and_fetch`
/// (`.1`, the new value).
macro_rules! rmw {
    ($($name:ident: $ty:ty, $ret:tt, |$a:ident, $b:ident| $op:expr;)*) => {$(
        core::arch::global_asm!(concat!(".hidden ", stringify!($name)));
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(ptr: *mut $ty, val: u32) -> $ty {
            let op = |$a: $ty, $b: $ty| -> $ty { $op };
            unsafe { update(ptr, |old| Some(op(old as $ty, val as $ty) as u32)) }.$ret as $ty
        }
    )*};
}

rmw! {
    __sync_fetch_and_add_1: u8, 0, |a, b| a.wrapping_add(b);
    __sync_fetch_and_add_2: u16, 0, |a, b| a.wrapping_add(b);
    __sync_fetch_and_add_4: u32, 0, |a, b| a.wrapping_add(b);
    __sync_add_and_fetch_1: u8, 1, |a, b| a.wrapping_add(b);
    __sync_add_and_fetch_2: u16, 1, |a, b| a.wrapping_add(b);
    __sync_add_and_fetch_4: u32, 1, |a, b| a.wrapping_add(b);
    __sync_fetch_and_sub_1: u8, 0, |a, b| a.wrapping_sub(b);
    __sync_fetch_and_sub_2: u16, 0, |a, b| a.wrapping_sub(b);
    __sync_fetch_and_sub_4: u32, 0, |a, b| a.wrapping_sub(b);
    __sync_sub_and_fetch_1: u8, 1, |a, b| a.wrapping_sub(b);
    __sync_sub_and_fetch_2: u16, 1, |a, b| a.wrapping_sub(b);
    __sync_sub_and_fetch_4: u32, 1, |a, b| a.wrapping_sub(b);
    __sync_fetch_and_and_1: u8, 0, |a, b| a & b;
    __sync_fetch_and_and_2: u16, 0, |a, b| a & b;
    __sync_fetch_and_and_4: u32, 0, |a, b| a & b;
    __sync_and_and_fetch_1: u8, 1, |a, b| a & b;
    __sync_and_and_fetch_2: u16, 1, |a, b| a & b;
    __sync_and_and_fetch_4: u32, 1, |a, b| a & b;
    __sync_fetch_and_or_1: u8, 0, |a, b| a | b;
    __sync_fetch_and_or_2: u16, 0, |a, b| a | b;
    __sync_fetch_and_or_4: u32, 0, |a, b| a | b;
    __sync_or_and_fetch_1: u8, 1, |a, b| a | b;
    __sync_or_and_fetch_2: u16, 1, |a, b| a | b;
    __sync_or_and_fetch_4: u32, 1, |a, b| a | b;
    __sync_fetch_and_xor_1: u8, 0, |a, b| a ^ b;
    __sync_fetch_and_xor_2: u16, 0, |a, b| a ^ b;
    __sync_fetch_and_xor_4: u32, 0, |a, b| a ^ b;
    __sync_xor_and_fetch_1: u8, 1, |a, b| a ^ b;
    __sync_xor_and_fetch_2: u16, 1, |a, b| a ^ b;
    __sync_xor_and_fetch_4: u32, 1, |a, b| a ^ b;
    __sync_fetch_and_nand_1: u8, 0, |a, b| !(a & b);
    __sync_fetch_and_nand_2: u16, 0, |a, b| !(a & b);
    __sync_fetch_and_nand_4: u32, 0, |a, b| !(a & b);
    __sync_nand_and_fetch_1: u8, 1, |a, b| !(a & b);
    __sync_nand_and_fetch_2: u16, 1, |a, b| !(a & b);
    __sync_nand_and_fetch_4: u32, 1, |a, b| !(a & b);
    __sync_fetch_and_max_1: i8, 0, |a, b| a.max(b);
    __sync_fetch_and_max_2: i16, 0, |a, b| a.max(b);
    __sync_fetch_and_max_4: i32, 0, |a, b| a.max(b);
    __sync_fetch_and_umax_1: u8, 0, |a, b| a.max(b);
    __sync_fetch_and_umax_2: u16, 0, |a, b| a.max(b);
    __sync_fetch_and_umax_4: u32, 0, |a, b| a.max(b);
    __sync_fetch_and_min_1: i8, 0, |a, b| a.min(b);
    __sync_fetch_and_min_2: i16, 0, |a, b| a.min(b);
    __sync_fetch_and_min_4: i32, 0, |a, b| a.min(b);
    __sync_fetch_and_umin_1: u8, 0, |a, b| a.min(b);
    __sync_fetch_and_umin_2: u16, 0, |a, b| a.min(b);
    __sync_fetch_and_umin_4: u32, 0, |a, b| a.min(b);
    __sync_lock_test_and_set_1: u8, 0, |_a, b| b;
    __sync_lock_test_and_set_2: u16, 0, |_a, b| b;
    __sync_lock_test_and_set_4: u32, 0, |_a, b| b;
}

macro_rules! cmpxchg {
    ($($name:ident: $ty:ty;)*) => {$(
        core::arch::global_asm!(concat!(".hidden ", stringify!($name)));
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(ptr: *mut $ty, old: u32, new: u32) -> $ty {
            unsafe { update(ptr, |cur| (cur == old as $ty as u32).then_some(new)) }.0 as $ty
        }
    )*};
}

cmpxchg! {
    __sync_val_compare_and_swap_1: u8;
    __sync_val_compare_and_swap_2: u16;
    __sync_val_compare_and_swap_4: u32;
}

core::arch::global_asm!(".hidden __sync_synchronize");
#[unsafe(no_mangle)]
pub extern "C" fn __sync_synchronize() {
    let f: extern "C" fn() = unsafe { transmute(0xffff_0fa0_usize as *const ()) };
    f();
}
