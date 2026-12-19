//! illumos and Solaris sysroots: stub shared libraries generated from the
//! dynamic symbols of the illumos sysroot's libraries, plus `crt1.o` and
//! `crtbegin.o`. Solaris 11.4 runs binaries linked against them, as it does
//! older Solaris builds: both descend from OpenSolaris. As for the other
//! ELF targets, everything is assembled by `rustc` and linked by `rust-lld`.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::target::{Libc, Solarish, Target};
use crate::toolchain::{Toolchain, run};

/// Each library's exported functions and objects, from
/// `scripts/update-illumos-stubs.py`.
pub static SYMBOLS: &str = include_str!("../data/illumos.symbols");

/// Solaris 11.4 functions illumos lacks that Rust's libc crate links on
/// Solaris (`sysconf` and `socket` under XPG7).
const SOLARIS_LIBC: &[&str] = &["__sysconf_xpg7", "__xnet7_socket"];

/// Objects `crt1.o` defines, as `values-Xa.o` and `values-xpg6.o` do. libc
/// and libm read them to choose between historical and C99 behavior.
const CRT_OBJECTS: &[&str] = &["_lib_version", "__xpg4", "__xpg6"];

/// The dynamic linker path executables request.
pub const LDSO: &str = "/usr/lib/amd64/ld.so.1";

/// A library's `(name, object size)` pairs, with no size for functions.
type Symbols = Vec<(&'static str, Option<u64>)>;

/// The libraries in [`SYMBOLS`], by soname.
fn libraries() -> Result<Vec<(&'static str, Symbols)>> {
    let mut libs: Vec<(&str, Symbols)> = Vec::new();
    for line in SYMBOLS.lines().filter(|l| !l.starts_with('#')) {
        if let Some(soname) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            libs.push((soname, Vec::new()));
            continue;
        }
        let (_, syms) = libs.last_mut().context("illumos.symbols: no library")?;
        syms.push(match line.split_once(' ') {
            Some((name, size)) => (name, Some(size.parse()?)),
            None => (line, None),
        });
    }
    Ok(libs)
}

/// The stub assembly for one library.
fn stub_asm(syms: &[(&str, Option<u64>)], is_libc: bool, solaris: bool) -> String {
    let mut s = String::from(".text\n");
    let extra = if is_libc && solaris {
        SOLARIS_LIBC
    } else {
        &[]
    };
    for name in syms
        .iter()
        .filter(|s| s.1.is_none())
        .map(|s| s.0)
        .chain(extra.iter().copied())
    {
        let _ = writeln!(s, ".globl {name}\n.type {name}, %function\n{name}: .long 0");
    }
    s.push_str(".data\n");
    if is_libc {
        // Referring to them puts crt1.o's definitions in the executable's
        // dynamic symbol table, so libc and libm see them.
        for name in CRT_OBJECTS {
            let _ = writeln!(s, ".balign 8\n.globl {name}\n.quad {name}");
        }
    }
    for &(name, size) in syms {
        let Some(size) = size else { continue };
        if CRT_OBJECTS.contains(&name) {
            continue;
        }
        let _ = writeln!(
            s,
            ".balign 8\n.globl {name}\n.type {name}, %object\n.size {name}, {size}\n{name}: .fill {}, 1, 0",
            size.max(1)
        );
    }
    s.push_str(".section .note.GNU-stack,\"\",%progbits\n");
    s
}

/// Build a complete sysroot for an illumos or Solaris `target` into `out`.
pub fn build(tc: &Toolchain, target: &Target, out: &Path) -> Result<()> {
    let solaris = target.libc == Libc::Solarish(Solarish::Solaris);
    let work_dir = out.join("work");
    let work = work_dir.as_path();
    fs::create_dir_all(work)?;

    let mut jobs: Vec<Box<dyn FnOnce() -> Result<()> + Send + '_>> = vec![];
    for (soname, syms) in libraries()? {
        let name = soname
            .split_once(".so")
            .context("illumos.symbols: bad soname")?
            .0;
        let script = if name == "libc" {
            format!("GROUP ( {soname} libc_nonshared.a )\n")
        } else {
            format!("INPUT ( {soname} )\n")
        };
        fs::write(out.join(format!("{name}.so")), script)?;
        let asm = stub_asm(&syms, name == "libc", solaris);
        jobs.push(Box::new(move || {
            let obj = tc.assemble(&target.triple, &asm, work, &format!("stub_{name}"))?;
            run(tc
                .lld("gnu")
                .args(["-shared", "-z", "noexecstack", "-soname", soname, "-o"])
                .arg(out.join(soname))
                .arg(obj))
        }));
    }
    jobs.push(Box::new(|| {
        let obj = tc.compile_obj(&target.triple, crate::ATOMIC_RT, work, "atomic")?;
        crate::ar::write(
            &out.join("libc_nonshared.a"),
            &[("atomic.o".into(), fs::read(obj)?)],
            crate::ar::Kind::Gnu,
        )
    }));
    jobs.push(Box::new(|| {
        crate::glibc::gcc_stub(tc, target, work, out, crate::target::GCC_S)
    }));
    jobs.push(Box::new(|| {
        let obj = tc.compile_obj(&target.triple, CRT1, work, "crt1")?;
        fs::copy(obj, out.join("crt1.o"))?;
        let obj = tc.assemble(&target.triple, CRTBEGIN, work, "crtbegin")?;
        fs::copy(obj, out.join("crtbegin.o"))?;
        Ok(())
    }));
    std::thread::scope(|s| {
        let handles: Vec<_> = jobs.into_iter().map(|j| s.spawn(j)).collect();
        handles.into_iter().try_for_each(|h| h.join().unwrap())
    })?;
    fs::remove_dir_all(work)?;
    Ok(())
}

/// illumos' `crt1.o` (usr/src/lib/crt): `_start` passes argc, argv and
/// ld.so.1's exit handler to `_start_crt`, which registers the handler,
/// sets `_environ` and `___Argv` and runs main. ld.so.1 runs the executable's init and
/// fini arrays; there is no `_init` to call, as no object here has an
/// `.init` section. It also defines the objects of `values-Xa.o` and
/// `values-xpg6.o`, which GCC and Clang link by default.
const CRT1: &str = r#"#![no_std]
core::arch::global_asm!(
    ".text",
    ".globl _start",
    ".type _start, @function",
    "_start:",
    "pushq $0",
    "pushq $0",
    "movq %rsp, %rbp",
    "andq $-16, %rsp",
    "movq 16(%rbp), %rdi",
    "leaq 24(%rbp), %rsi",
    // ld.so.1's exit handler is already in %rdx.
    "call _start_crt",
    "hlt",
    ".size _start, . - _start",
    ".hidden _start_crt",
    ".section .note.GNU-stack,\"\",%progbits",
    options(att_syntax, raw)
);
type F = unsafe extern "C" fn();
unsafe extern "C" {
    fn main(argc: i32, argv: *mut *mut u8, envp: *mut *mut u8) -> i32;
    fn exit(code: i32) -> !;
    fn atexit(f: F) -> i32;
    fn __fpstart();
    static mut _environ: *mut *mut u8;
    static mut ___Argv: *mut *mut u8;
}
/// `ansi_1`: math errors set errno without calling matherr.
#[unsafe(no_mangle)]
pub static _lib_version: i32 = 1;
#[unsafe(no_mangle)]
pub static mut __xpg4: i32 = 1;
/// `_C99SUSv3_mode_ON`.
#[unsafe(no_mangle)]
pub static mut __xpg6: u32 = 0xffff;
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start_crt(argc: i32, argv: *mut *mut u8, exit_handler: Option<F>) -> ! {
    unsafe {
        if let Some(f) = exit_handler {
            atexit(f);
        }
        _environ = argv.add(argc as usize + 1);
        ___Argv = argv;
        __fpstart();
        exit(main(argc, argv, _environ))
    }
}
"#;

/// GCC's `crtbegin.o` part that C++ code needs: a hidden `__dso_handle`.
const CRTBEGIN: &str = ".data\n.balign 8\n.globl __dso_handle\n.hidden __dso_handle\n.type __dso_handle, %object\n.size __dso_handle, 8\n__dso_handle: .quad __dso_handle\n.section .note.GNU-stack,\"\",%progbits\n";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_lists() {
        let libs = libraries().unwrap();
        let find = |soname: &str, name: &str| {
            libs.iter()
                .find(|l| l.0 == soname)
                .and_then(|l| l.1.iter().find(|s| s.0 == name))
                .map(|s| s.1)
        };
        assert_eq!(find("libc.so.1", "pthread_create"), Some(None));
        assert_eq!(find("libc.so.1", "_iob"), Some(Some(2560)));
        assert_eq!(find("libsocket.so.1", "accept4"), Some(None));
        // SUNWprivate, but <assert.h> calls it.
        assert_eq!(find("libc.so.1", "__assert_c99"), Some(None));
    }

    #[test]
    fn libc_stub_leaves_crt_objects_to_the_executable() {
        let libs = libraries().unwrap();
        let libc = &libs.iter().find(|l| l.0 == "libc.so.1").unwrap().1;
        let asm = stub_asm(libc, true, false);
        assert!(asm.contains(".globl __xpg4\n.quad __xpg4\n"));
        assert!(!asm.contains("__xpg4:"));
        assert!(!asm.contains("__sysconf_xpg7"));
        assert!(stub_asm(libc, true, true).contains("__sysconf_xpg7:"));
    }
}
