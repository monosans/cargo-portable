//! glibc sysroot generator: versioned stub shared libraries built from zig's
//! `abilists`, plus `Scrt1.o`, `libc_nonshared.a` and a `libgcc_s.so.1` stub.
//! The stub generation is a port of zig's `src/libs/glibc.zig`
//! (`buildSharedObjects`). Everything is assembled by `rustc` and linked by
//! `rust-lld`; no C compiler is involved.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::ar;
use crate::target::{GlibcVersion, GnuArch, Target};
use crate::toolchain::{Toolchain, run};

/// zig's `lib/libc/glibc/abilists` (zig 0.17.1), vendored.
pub static ABILISTS: &[u8] = include_bytes!("../data/abilists");
/// The 32-bit PowerPC part of zig 0.16.0's `abilists`, which zig 0.17
/// dropped (see `scripts/update-powerpc-abilists.py`).
static POWERPC_ABILISTS: &[u8] = include_bytes!("../data/powerpc.abilists");

/// The ABI data that lists `target`'s glibc symbols.
pub(crate) fn abilists(target: &Target) -> Result<&'static [u8]> {
    Ok(match target.gnu_arch()?.abilists {
        "powerpc-linux-gnueabihf" => POWERPC_ABILISTS,
        _ => ABILISTS,
    })
}

/// The libraries in `abilists`, in its order: (name, soname major, removed in).
const LIBS: &[(&str, u8, Option<GlibcVersion>)] = &[
    ("m", 6, None),
    ("c", 6, None),
    ("ld", 2, None),
    ("resolv", 2, None),
    ("pthread", 0, Some(GlibcVersion::new(2, 34, 0))),
    ("dl", 2, Some(GlibcVersion::new(2, 34, 0))),
    ("rt", 1, Some(GlibcVersion::new(2, 34, 0))),
    ("util", 1, Some(GlibcVersion::new(2, 34, 0))),
];

/// The parsed header of an `abilists` file.
pub struct Abilists<'a> {
    pub versions: Vec<GlibcVersion>,
    pub targets: Vec<&'a str>,
    inclusions: &'a [u8],
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8> {
        let v = *self
            .b
            .get(self.i)
            .context("abilists: unexpected end of data")?;
        self.i += 1;
        Ok(v)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes([self.u8()?, self.u8()?]))
    }
    fn cstr(&mut self) -> Result<&'a str> {
        let rest = &self.b[self.i..];
        let end = rest
            .iter()
            .position(|&c| c == 0)
            .context("abilists: unterminated string")?;
        self.i += end + 1;
        Ok(std::str::from_utf8(&rest[..end])?)
    }
    fn leb(&mut self) -> Result<u64> {
        let (mut r, mut shift) = (0u64, 0);
        loop {
            let b = self.u8()?;
            r |= u64::from(b & 0x7f) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                return Ok(r);
            }
        }
    }
}

impl<'a> Abilists<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let mut r = Reader { b, i: 0 };
        let nlibs = r.u8()?;
        for i in 0..nlibs as usize {
            let name = r.cstr()?;
            if LIBS.get(i).map(|l| l.0) != Some(name) {
                bail!("abilists: unexpected library `{name}` at index {i}");
            }
        }
        let versions = (0..r.u8()?)
            .map(|_| Ok(GlibcVersion::new(r.u8()?, r.u8()?, r.u8()?)))
            .collect::<Result<_>>()?;
        let targets = (0..r.u8()?).map(|_| r.cstr()).collect::<Result<_>>()?;
        Ok(Self {
            versions,
            targets,
            inclusions: &b[r.i..],
        })
    }

    /// For one library, target and glibc version: every function and object
    /// symbol with its versions (newest is the default) and object sizes.
    fn symbols(&self, lib: usize, target: usize, max_ver: usize) -> Result<LibSymbols> {
        let mut r = Reader {
            b: self.inclusions,
            i: 0,
        };
        let mut out = LibSymbols::default();
        for is_obj in [false, true] {
            let n = r.u16()?;
            let mut name: Option<&str> = None;
            // (version index, size) in file order, deduplicated by version.
            let mut picked: Vec<(usize, u64)> = vec![];
            for _ in 0..n {
                let sym = match name {
                    Some(s) => s,
                    None => {
                        picked.clear();
                        let s = r.cstr()?;
                        name = Some(s);
                        s
                    }
                };
                let targets = r.leb()?;
                let size = if is_obj { r.leb()? } else { 0 };
                let lib_byte = r.u8()?;
                let terminal = lib_byte & 0x80 != 0;
                let ok = usize::from(lib_byte & 0x7f) == lib && targets & (1 << target) != 0;
                loop {
                    let b = r.u8()?;
                    let vi = usize::from(b & 0x7f);
                    if ok && vi <= max_ver {
                        // Like zig, a later inclusion's size wins for a version.
                        match picked.iter_mut().find(|p| p.0 == vi) {
                            Some(p) => p.1 = size,
                            None => picked.push((vi, size)),
                        }
                    }
                    if b & 0x80 != 0 {
                        break;
                    }
                }
                if !terminal {
                    continue;
                }
                name = None;
                if picked.is_empty() {
                    continue;
                }
                let list = if is_obj {
                    &mut out.objects
                } else {
                    &mut out.functions
                };
                list.push((sym.to_string(), picked.clone()));
            }
        }
        Ok(out)
    }
}

#[derive(Default)]
struct LibSymbols {
    functions: Vec<(String, Vec<(usize, u64)>)>,
    objects: Vec<(String, Vec<(usize, u64)>)>,
}

fn ver_name(v: GlibcVersion) -> String {
    format!("GLIBC_{v}")
}

/// Generate the stub assembly for one library.
fn stub_asm(abi: &Abilists, syms: &LibSymbols, ptr64: bool) -> String {
    let word = if ptr64 { ".quad" } else { ".long" };
    let align = if ptr64 { 8 } else { 4 };
    let mut s = String::from(".text\n");
    let emit = |s: &mut String, sym: &str, picked: &[(usize, u64)], obj: bool| {
        let def = picked.iter().map(|p| p.0).max().unwrap();
        for &(vi, size) in picked {
            let v = abi.versions[vi];
            let alias = format!("{sym}_{}_{}_{}", v.major, v.minor, v.patch);
            let at = if vi == def { "@@" } else { "@" };
            let kind = if obj { "%object" } else { "%function" };
            let _ = writeln!(s, ".balign {align}\n.globl {alias}\n.type {alias}, {kind}");
            if obj {
                let _ = writeln!(s, ".size {alias}, {size}");
            }
            let _ = writeln!(s, ".symver {alias}, {sym}{at}{}, remove", ver_name(v));
            if obj {
                let _ = writeln!(s, "{alias}: .fill {size}, 1, 0");
            } else {
                let _ = writeln!(s, "{alias}: {word} 0");
            }
        }
    };
    for (sym, picked) in &syms.functions {
        emit(&mut s, sym, picked, false);
    }
    s.push_str(".data\n");
    // A reference (not a definition): it puts the executable's
    // `_IO_stdin_used` (from Scrt1.o) in its dynamic symbol table, so glibc
    // does not assume the pre-2.1 `FILE` ABI on targets that still have it.
    if syms.objects.iter().any(|(name, _)| name == "_IO_stdin_") {
        // In .data: in .rodata it would need a text relocation.
        let _ = writeln!(
            s,
            ".balign {align}\n.globl _IO_stdin_used\n{word} _IO_stdin_used"
        );
    }
    for (sym, picked) in &syms.objects {
        emit(&mut s, sym, picked, true);
    }
    s
}

/// Check the requested glibc against the embedded ABI and Rust's minimum.
pub fn check_version(target: &Target) -> Result<()> {
    version_index(&Abilists::parse(abilists(target)?)?, target).map(|_| ())
}

fn version_index(abi: &Abilists<'_>, target: &Target) -> Result<usize> {
    let arch = target.gnu_arch()?;
    let want = target.glibc().context("not a glibc target")?;
    let Some(tv) = abi.versions.iter().position(|v| *v == want) else {
        let list: Vec<_> = abi.versions.iter().map(|v| v.to_string()).collect();
        bail!(
            "unknown glibc version {want}; known versions: {}",
            list.join(", ")
        );
    };
    if want < arch.min_glibc {
        bail!(
            "glibc {want} is older than {}, the oldest the Rust standard library supports on {}",
            arch.min_glibc,
            target.triple
        );
    }
    Ok(tv)
}

/// Build a complete glibc sysroot for `target` into `out`.
pub fn build(tc: &Toolchain, target: &Target, out: &Path) -> Result<()> {
    let arch = target.gnu_arch()?;
    let want = target.glibc().context("not a glibc target")?;
    let abi = Abilists::parse(abilists(target)?)?;
    let ti = abi
        .targets
        .iter()
        .position(|t| *t == arch.abilists)
        .with_context(|| format!("`{}` is not in abilists", arch.abilists))?;
    let tv = version_index(&abi, target)?;

    let work_dir = out.join("work");
    let work = work_dir.as_path();
    fs::create_dir_all(work)?;
    let map: String = abi.versions[..=tv]
        .iter()
        .map(|v| format!("{} {{ }};\n", ver_name(*v)))
        .collect();
    fs::write(work.join("all.map"), map)?;
    let ldso_name = Path::new(arch.ldso).file_name().unwrap().to_str().unwrap();

    // Everything below is independent; run the rustc/rust-lld jobs in parallel.
    let mut libc_symbols = BTreeSet::new();
    let mut jobs: Vec<Box<dyn FnOnce() -> Result<()> + Send + '_>> = vec![];
    for (li, &(name, sover, removed)) in LIBS.iter().enumerate() {
        if removed.is_some_and(|r| want >= r) {
            // Merged into libc since 2.34, but rustc still passes -lpthread etc.
            ar::write(&out.join(format!("lib{name}.a")), &[], ar::Kind::Gnu)?;
            continue;
        }
        let syms = abi.symbols(li, ti, tv)?;
        if name == "c" {
            libc_symbols.extend(syms.functions.iter().map(|f| f.0.clone()));
        }
        let asm = stub_asm(&abi, &syms, arch.ptr64);
        let soname = if name == "ld" {
            ldso_name.to_string()
        } else {
            format!("lib{name}.so.{sover}")
        };
        if name != "c" && name != "ld" {
            // `-l<name>` looks for lib<name>.so.
            fs::write(
                out.join(format!("lib{name}.so")),
                format!("INPUT ( {soname} )\n"),
            )?;
        }
        jobs.push(Box::new(move || {
            let obj = tc.assemble(&target.triple, &asm, work, &format!("stub_{name}"))?;
            run(tc
                .lld("gnu")
                .args(["-shared", "-z", "noexecstack", "--version-script"])
                .arg(work.join("all.map"))
                .args(["-soname", &soname, "-o"])
                .arg(out.join(&soname))
                .arg(obj))
        }));
    }
    fs::write(
        out.join("libc.so"),
        format!("GROUP ( libc.so.6 libc_nonshared.a AS_NEEDED ( {ldso_name} ) )\n"),
    )?;

    jobs.push(Box::new(|| build_gcc_s(tc, target, arch, work, out)));
    jobs.push(Box::new(|| build_crt(tc, target, arch, want, work, out)));
    let libc_symbols = &libc_symbols;
    jobs.push(Box::new(move || {
        build_nonshared(tc, target, arch, want, libc_symbols, work, out)
    }));

    std::thread::scope(|s| {
        let handles: Vec<_> = jobs.into_iter().map(|j| s.spawn(j)).collect();
        handles.into_iter().try_for_each(|h| h.join().unwrap())
    })?;
    fs::remove_dir_all(work)?;
    Ok(())
}

/// `libgcc_s.so.1` stub exporting the GCC unwinder ABI with GCC's symbol
/// versions. The real one is on every glibc system.
fn build_gcc_s(
    tc: &Toolchain,
    target: &Target,
    arch: &GnuArch,
    work: &Path,
    out: &Path,
) -> Result<()> {
    // GCC kept the historical glibc versions of the DWARF registration API
    // on most Linux targets. ARM EHABI has no DWARF frame registry.
    let mut symbols = arch.gcc_s.to_vec();
    // Long double uses the x87 extended ABI on x86 and TFmode on these
    // other targets. s390x introduced its TFmode helpers one release later.
    match arch.abilists {
        "x86_64-linux-gnu" | "x86_64-linux-gnux32" | "x86-linux-gnu" => symbols.extend([
            ("__mulxc3", "GCC_4.0.0"),
            ("__divxc3", "GCC_4.0.0"),
            ("__powixf2", "GCC_4.0.0"),
        ]),
        "aarch64-linux-gnu"
        | "aarch64_be-linux-gnu"
        | "loongarch64-linux-gnu"
        | "powerpc64le-linux-gnu"
        | "riscv64-linux-gnu"
        | "riscv32-linux-gnu"
        | "s390x-linux-gnu" => {
            let version = if arch.abilists == "s390x-linux-gnu" {
                "GCC_4.1.0"
            } else {
                "GCC_4.0.0"
            };
            symbols.extend([
                ("__multc3", version),
                ("__divtc3", version),
                ("__powitf2", version),
            ]);
        }
        _ => {}
    }
    // Clang lowers IBM double-double arithmetic and integer conversions to libgcc calls.
    if arch.abilists == "powerpc64le-linux-gnu" {
        symbols.extend([
            ("__gcc_qadd", "GCC_3.4.4"),
            ("__gcc_qsub", "GCC_3.4.4"),
            ("__gcc_qmul", "GCC_3.4.4"),
            ("__gcc_qdiv", "GCC_3.4.4"),
            ("__floatditf", "GCC_3.0"),
            ("__floatunditf", "GCC_4.2.0"),
            ("__fixtfdi", "GCC_3.0"),
            ("__fixunstfdi", "GCC_3.0"),
            ("__floattitf", "GCC_3.0"),
            ("__floatuntitf", "GCC_4.2.0"),
            ("__fixtfti", "GCC_3.0"),
            ("__fixunstfti", "GCC_3.0"),
        ]);
    }
    let frame_version = match arch.abilists {
        "arm-linux-gnueabi" | "arm-linux-gnueabihf" => None,
        "x86_64-linux-gnu" => Some("GCC_3.0"),
        "s390x-linux-gnu" => Some("GLIBC_2.2"),
        _ => Some("GLIBC_2.0"),
    };
    if let Some(v) = frame_version {
        symbols.extend([
            ("__register_frame", v),
            ("__register_frame_info", v),
            ("__register_frame_info_bases", "GCC_3.0"),
            ("__register_frame_info_table", v),
            ("__register_frame_info_table_bases", "GCC_3.0"),
            ("__register_frame_table", v),
            ("__deregister_frame", v),
            ("__deregister_frame_info", v),
            ("__deregister_frame_info_bases", "GCC_3.0"),
        ]);
    }
    gcc_stub(tc, target, work, out, &symbols)
}

pub(crate) fn gcc_stub(
    tc: &Toolchain,
    target: &Target,
    work: &Path,
    out: &Path,
    symbols: &[(&str, &str)],
) -> Result<()> {
    let mut s = String::from(".text\n");
    let mut versions = BTreeSet::new();
    for (n, v) in symbols {
        versions.insert(v);
        let _ = writeln!(
            s,
            ".globl {n}_s\n.type {n}_s, %function\n.symver {n}_s, {n}@@{v}, remove\n{n}_s: .long 0"
        );
    }
    let map: String = versions.iter().map(|v| format!("{v} {{ }};\n")).collect();
    fs::write(work.join("gcc_s.map"), map)?;
    let obj = tc.assemble(&target.triple, &s, work, "gcc_s")?;
    run(tc
        .lld("gnu")
        .args(["-shared", "-z", "noexecstack", "--version-script"])
        .arg(work.join("gcc_s.map"))
        .args(["-soname", "libgcc_s.so.1", "-o"])
        .arg(out.join("libgcc_s.so.1"))
        .arg(obj))?;
    fs::write(out.join("libgcc_s.so"), "INPUT ( libgcc_s.so.1 )\n")?;
    Ok(())
}

/// `Scrt1.o` (`_start`, `_IO_stdin_used`, the ABI note and, before 2.34,
/// `__libc_csu_init`) and `crtbeginS.o` (a hidden `__dso_handle`, which
/// executables and shared libraries both need).
fn build_crt(
    tc: &Toolchain,
    target: &Target,
    arch: &GnuArch,
    want: GlibcVersion,
    work: &Path,
    out: &Path,
) -> Result<()> {
    let old_init = want < GlibcVersion::new(2, 34, 0);
    let pick = |p: (&'static str, &'static str)| if old_init { p.0 } else { p.1 };
    let start = arch
        .start
        .replace("INIT_LOAD", pick(arch.init_load))
        .replace("INIT_LIT", pick(arch.init_lit));
    let extra = "
.section .rodata.cst4,\"aM\",%progbits,4
.balign 4
.globl _IO_stdin_used
.type _IO_stdin_used, %object
.size _IO_stdin_used, 4
_IO_stdin_used: .long 0x20001
.section .note.ABI-tag,\"a\",%note
.balign 4
.long 4, 16, 1
.asciz \"GNU\"
.long 0, 3, 2, 0
.section .note.GNU-stack,\"\",%progbits
";
    let mut src = format!(
        "#![no_std]\ncore::arch::global_asm!({:?}, options(raw));\n",
        format!("{start}{extra}")
    );
    if old_init {
        // __libc_start_main before 2.34 expects the executable to run its own
        // init arrays through this callback (glibc's csu/elf-init.c).
        src.push_str(
            r#"
type F = unsafe extern "C" fn(i32, *const *const u8, *const *const u8);
unsafe extern "C" {
    static __preinit_array_start: F; static __preinit_array_end: F;
    static __init_array_start: F; static __init_array_end: F;
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __libc_csu_init(c: i32, v: *const *const u8, e: *const *const u8) {
    unsafe {
        let mut p = &raw const __preinit_array_start;
        while p < &raw const __preinit_array_end { (*p)(c, v, e); p = p.add(1); }
        let mut p = &raw const __init_array_start;
        while p < &raw const __init_array_end { (*p)(c, v, e); p = p.add(1); }
    }
}
"#,
        );
    }
    let obj = tc.compile_obj(&target.triple, &src, work, "Scrt1")?;
    fs::copy(obj, out.join("Scrt1.o"))?;

    crtbegin(tc, target, work, out, arch.ptr64)
}

pub(crate) fn crtbegin(
    tc: &Toolchain,
    target: &Target,
    work: &Path,
    out: &Path,
    ptr64: bool,
) -> Result<()> {
    let word = if ptr64 { ".quad" } else { ".long" };
    let size = if ptr64 { 8 } else { 4 };
    let dso = format!(
        ".data\n.balign {size}\n.globl __dso_handle\n.hidden __dso_handle\n.type __dso_handle, %object\n.size __dso_handle, {size}\n__dso_handle: {word} __dso_handle\n.section .note.GNU-stack,\"\",%progbits\n"
    );
    let obj = tc.assemble(&target.triple, &dso, work, "crtbeginS")?;
    fs::copy(obj, out.join("crtbeginS.o"))?;
    Ok(())
}

/// `libc_nonshared.a`: the statically linked part of glibc, one archive member
/// per function so the linker only pulls in what is used. All of it is
/// hidden, like in glibc, so each shared object gets its own copy.
fn build_nonshared(
    tc: &Toolchain,
    target: &Target,
    arch: &GnuArch,
    want: GlibcVersion,
    libc: &BTreeSet<String>,
    work: &Path,
    out: &Path,
) -> Result<()> {
    let (sv, mv) = (arch.stat_ver, arch.mknod_ver);
    // (symbol, required libc function, Rust signature and body)
    let mut funcs: Vec<(&str, &str, String)> = vec![
        ("atexit", "__cxa_atexit", "atexit(f: extern \"C\" fn()) -> i32 { unsafe { __cxa_atexit(f, core::ptr::null_mut(), &raw const __dso_handle) } }".into()),
        ("at_quick_exit", "__cxa_at_quick_exit", "at_quick_exit(f: extern \"C\" fn()) -> i32 { unsafe { __cxa_at_quick_exit(f, &raw const __dso_handle) } }".into()),
        ("pthread_atfork", "__register_atfork", "pthread_atfork(p: Option<extern \"C\" fn()>, a: Option<extern \"C\" fn()>, c: Option<extern \"C\" fn()>) -> i32 { unsafe { __register_atfork(p, a, c, &raw const __dso_handle) } }".into()),
        ("__stack_chk_fail_local", "__stack_chk_fail", "__stack_chk_fail_local() -> ! { unsafe { __stack_chk_fail() } }".into()),
    ];
    // Until 2.33, stat and friends were static wrappers around versioned
    // __xstat-style functions.
    if want <= GlibcVersion::new(2, 32, 0) {
        for (n, call, params, args) in [
            ("stat", "__xstat", "p: *const u8, b: *mut V", "p, b"),
            ("lstat", "__lxstat", "p: *const u8, b: *mut V", "p, b"),
            ("fstat", "__fxstat", "f: i32, b: *mut V", "f, b"),
            (
                "fstatat",
                "__fxstatat",
                "d: i32, p: *const u8, b: *mut V, fl: i32",
                "d, p, b, fl",
            ),
            ("stat64", "__xstat64", "p: *const u8, b: *mut V", "p, b"),
            ("lstat64", "__lxstat64", "p: *const u8, b: *mut V", "p, b"),
            ("fstat64", "__fxstat64", "f: i32, b: *mut V", "f, b"),
            (
                "fstatat64",
                "__fxstatat64",
                "d: i32, p: *const u8, b: *mut V, fl: i32",
                "d, p, b, fl",
            ),
        ] {
            funcs.push((
                n,
                call,
                format!("{n}({params}) -> i32 {{ unsafe {{ {call}({sv}, {args}) }} }}"),
            ));
        }
        funcs.push(("mknod", "__xmknod", format!("mknod(p: *const u8, m: u32, d: u64) -> i32 {{ let mut d = d; unsafe {{ __xmknod({mv}, p, m, &mut d) }} }}")));
        funcs.push(("mknodat", "__xmknodat", format!("mknodat(f: i32, p: *const u8, m: u32, d: u64) -> i32 {{ let mut d = d; unsafe {{ __xmknodat({mv}, f, p, m, &mut d) }} }}")));
    }
    let decls = r#"#![no_std]
#![allow(improper_ctypes, clashing_extern_declarations)]
use core::ffi::c_void as V;
unsafe extern "C" {
    static __dso_handle: u8;
    fn __cxa_atexit(f: extern "C" fn(), a: *mut V, d: *const u8) -> i32;
    fn __cxa_at_quick_exit(f: extern "C" fn(), d: *const u8) -> i32;
    fn __register_atfork(p: Option<extern "C" fn()>, a: Option<extern "C" fn()>, c: Option<extern "C" fn()>, d: *const u8) -> i32;
    fn __stack_chk_fail() -> !;
    fn __xstat(v: i32, p: *const u8, b: *mut V) -> i32; fn __lxstat(v: i32, p: *const u8, b: *mut V) -> i32;
    fn __fxstat(v: i32, f: i32, b: *mut V) -> i32; fn __fxstatat(v: i32, d: i32, p: *const u8, b: *mut V, fl: i32) -> i32;
    fn __xstat64(v: i32, p: *const u8, b: *mut V) -> i32; fn __lxstat64(v: i32, p: *const u8, b: *mut V) -> i32;
    fn __fxstat64(v: i32, f: i32, b: *mut V) -> i32; fn __fxstatat64(v: i32, d: i32, p: *const u8, b: *mut V, fl: i32) -> i32;
    fn __xmknod(v: i32, p: *const u8, m: u32, d: *mut u64) -> i32;
    fn __xmknodat(v: i32, f: i32, p: *const u8, m: u32, d: *mut u64) -> i32;
}
"#;
    let mut sources: BTreeMap<String, String> = BTreeMap::new();
    for (name, needs, body) in funcs {
        if !libc.contains(needs) {
            continue;
        }
        sources.insert(
            name.to_string(),
            format!(
                "{decls}core::arch::global_asm!(\".hidden {name}\");\n#[unsafe(no_mangle)]\npub extern \"C\" fn {body}\n"
            ),
        );
    }
    // compiler-rt helpers that clang-built C calls and rustc's
    // compiler_builtins lacks.
    sources.insert("atomic".into(), crate::ATOMIC_RT.into());
    let a = target.arch();
    if matches!(a, "x86_64" | "i686" | "i586") {
        sources.insert("cpu_model".into(), include_str!("rt/cpu_model.rs").into());
    } else if a.starts_with("aarch64") || a.starts_with("arm") || a.starts_with("thumb") {
        sources.insert(
            "clear_cache".into(),
            include_str!("rt/clear_cache.rs").into(),
        );
    }
    // On 32-bit ARM, compiler_builtins' unwind tables name Rust's personality
    // routine, which C programs linked without std lack. Nothing unwinds
    // through those helpers, so a weak one that fails (_URC_FAILURE) is
    // enough; std's own definition wins in Rust programs.
    if a.starts_with("arm") || a.starts_with("thumb") {
        sources.insert("eh_personality".into(), ARM_EH_PERSONALITY.into());
        sources.insert("arm_sync".into(), crate::ARM_SYNC_RT.into());
    }
    for (name, asm) in arch.nonshared_asm {
        sources.insert(
            name.to_string(),
            format!("#![no_std]\ncore::arch::global_asm!({asm:?}, options(raw));\n"),
        );
    }
    let objs = std::thread::scope(|s| {
        let handles: Vec<_> = sources
            .iter()
            .map(|(name, src)| {
                s.spawn(move || tc.compile_obj(&target.triple, src, work, &format!("ns_{name}")))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Result<Vec<_>>>()
    })?;
    let members = objs
        .iter()
        .map(|o| {
            Ok((
                o.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read(o)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    ar::write(&out.join("libc_nonshared.a"), &members, ar::Kind::Gnu)
}

/// A weak `rust_eh_personality` that fails (`_URC_FAILURE`), for 32-bit ARM
/// C programs linked without std, whose compiler_builtins unwind tables
/// name it. ARM code even on Thumb targets, like `__aeabi_read_tp`.
pub(crate) const ARM_EH_PERSONALITY: &str = "#![no_std]\ncore::arch::global_asm!(\".syntax unified\\n.arm\\n.weak rust_eh_personality\\n.hidden rust_eh_personality\\n.type rust_eh_personality,%function\\nrust_eh_personality:\\n  mov r0, #9\\n  bx lr\\n\", options(raw));\n";

/// The dynamic linker path executables for `target` request.
pub fn ldso(target: &Target) -> Result<&'static str> {
    Ok(target.gnu_arch()?.ldso)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn libc_asm(arch: &str, v: GlibcVersion) -> String {
        let abi = Abilists::parse(ABILISTS).unwrap();
        let ti = abi.targets.iter().position(|t| *t == arch).unwrap();
        let tv = abi.versions.iter().position(|x| *x == v).unwrap();
        stub_asm(&abi, &abi.symbols(1, ti, tv).unwrap(), true)
    }

    #[test]
    fn only_legacy_stdio_needs_an_export_from_the_executable() {
        let version = GlibcVersion::new(2, 17, 0);
        assert!(libc_asm("x86-linux-gnu", version).contains(".globl _IO_stdin_used"));
        assert!(!libc_asm("x86_64-linux-gnu", version).contains(".globl _IO_stdin_used"));
    }

    #[test]
    fn riscv64_glibc_floors() {
        for (triple, floor, older) in [
            ("riscv64gc-unknown-linux-gnu", "2.29", "2.28"),
            ("riscv64a23-unknown-linux-gnu", "2.39", "2.38"),
        ] {
            let target = Target::parse(&format!("{triple}.{floor}")).unwrap();
            check_version(&target).unwrap();
            let old = Target::parse(&format!("{triple}.{older}")).unwrap();
            let err = check_version(&old).unwrap_err();
            assert!(err.to_string().contains(&format!("older than {floor}")));
        }
    }

    #[test]
    fn powerpc_reads_zig_0_16_data() {
        let target = Target::parse("powerpc-unknown-linux-gnu").unwrap();
        assert_eq!(target.glibc(), Some(GlibcVersion::new(2, 17, 0)));
        check_version(&target).unwrap();
        check_version(&Target::parse("powerpc-unknown-linux-gnu.2.43").unwrap()).unwrap();
        assert!(check_version(&Target::parse("powerpc-unknown-linux-gnu.2.44").unwrap()).is_err());
        let abi = Abilists::parse(abilists(&target).unwrap()).unwrap();
        assert_eq!(abi.targets, ["powerpc-linux-gnueabihf"]);
        let tv = abi
            .versions
            .iter()
            .position(|x| *x == GlibcVersion::new(2, 17, 0));
        let asm = stub_asm(&abi, &abi.symbols(1, 0, tv.unwrap()).unwrap(), false);
        assert!(asm.contains("__libc_start_main@@GLIBC_2.0"));
        assert!(asm.contains("clock_gettime@@GLIBC_2.17"));
    }

    #[test]
    fn picks_newest_version_up_to_the_target_as_default() {
        // memcpy got a new version in 2.14; the 2.2.5 one stays as a compat symbol.
        let old = libc_asm("x86_64-linux-gnu", GlibcVersion::new(2, 13, 0));
        assert!(old.contains("memcpy@@GLIBC_2.2.5"));
        assert!(!old.contains("GLIBC_2.14"));
        let new = libc_asm("x86_64-linux-gnu", GlibcVersion::new(2, 17, 0));
        assert!(new.contains("memcpy@@GLIBC_2.14"));
        assert!(new.contains("memcpy@GLIBC_2.2.5,"));
        // Functions added after the target version are absent.
        assert!(!new.contains("getrandom"));
        assert!(
            libc_asm("x86_64-linux-gnu", GlibcVersion::new(2, 25, 0))
                .contains("getrandom@@GLIBC_2.25")
        );
        // aarch64 starts at 2.17.
        assert!(
            libc_asm("aarch64-linux-gnu", GlibcVersion::new(2, 17, 0))
                .contains("memcpy@@GLIBC_2.17")
        );
    }
}
