//! musl sysroot. Static links use rustup's self-contained musl as is; this
//! adds what they lack: a `libc_nonshared.a` with the `__atomic_*` helpers,
//! and a stub `libc.so` for dynamic
//! links (cdylibs, and Rust built with `-C target-feature=-crt-static`). The
//! stub exports what rustup's `libc.a` defines, so it matches the musl that
//! rustup ships.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use object::{Object as _, ObjectSymbol as _, SymbolFlags, SymbolKind};

use crate::target::Target;
use crate::toolchain::{Toolchain, run};
use crate::{ARM_SYNC_RT, ATOMIC_RT, ar, glibc};

const STACK_CHK_FAIL_LOCAL: &str = r#"#![no_std]
unsafe extern "C" {
    fn __stack_chk_fail() -> !;
}
core::arch::global_asm!(".hidden __stack_chk_fail_local");
#[unsafe(no_mangle)]
pub extern "C" fn __stack_chk_fail_local() -> ! {
    unsafe { __stack_chk_fail() }
}
"#;

/// musl's name for the architecture in its dynamic loader's path, and
/// Alpine's in the libc soname (`libc.musl-<arch>.so.1`), which auditwheel's
/// musllinux policy requires in place of musl's own unversioned `libc.so`.
fn arch_names(target: &Target) -> Result<(&'static str, &'static str)> {
    let a = target.arch();
    let hf = target.triple.ends_with("hf");
    Ok(match a {
        "x86_64" => ("x86_64", "x86_64"),
        "aarch64" => ("aarch64", "aarch64"),
        "aarch64_be" => ("aarch64_be", "aarch64_be"),
        "mips" => ("mips-sf", "mips-sf"),
        "mipsel" => ("mipsel-sf", "mipsel-sf"),
        "mips64" if target.triple == "mips64-openwrt-linux-musl" => ("mips64-sf", "mips64-sf"),
        "mips64" => ("mips64", "mips64"),
        "mips64el" => ("mips64el", "mips64el"),
        "riscv32gc" => ("riscv32", "riscv32"),
        "i686" | "i586" => ("i386", "x86"),
        "powerpc64le" => ("powerpc64le", "ppc64le"),
        // No big-endian Alpine port. Use the musllinux spelling; upstream
        // musl resolves any libc.* dependency to the loader itself.
        "powerpc64" => ("powerpc64", "ppc64"),
        "riscv64gc" => ("riscv64", "riscv64"),
        "loongarch64" => ("loongarch64", "loongarch64"),
        "s390x" => ("s390x", "s390x"),
        _ if (a.starts_with("armv7") || a.starts_with("thumbv7")) && hf => ("armhf", "armv7"),
        _ if a.starts_with("arm") && hf => ("armhf", "armhf"),
        // Alpine has no soft-float ARM port; musl's loader accepts any
        // `libc.*` name as itself.
        _ if a.starts_with("arm") => ("arm", "arm"),
        _ => bail!("dynamic linking is not supported for `{}`", target.triple),
    })
}

/// The dynamic loader dynamically linked musl executables name, such as
/// `/lib/ld-musl-x86_64.so.1`.
pub fn ldso(target: &Target) -> Result<String> {
    Ok(format!("/lib/ld-musl-{}.so.1", arch_names(target)?.0))
}

/// The stub `libc.so`'s soname, such as `libc.musl-x86_64.so.1`.
fn soname(target: &Target) -> Result<String> {
    Ok(format!("libc.musl-{}.so.1", arch_names(target)?.1))
}

/// Build the musl sysroot for `target` into `out`.
pub fn build(tc: &Toolchain, target: &Target, out: &Path) -> Result<()> {
    let work_dir = out.join("work");
    let work = work_dir.as_path();
    fs::create_dir_all(work)?;
    build_nonshared(tc, target, work, out)?;
    build_libc(tc, target, work, out)?;
    fs::remove_dir_all(work)?;
    Ok(())
}

/// Even 64-bit targets need helpers for wide or misaligned atomics.
fn build_nonshared(tc: &Toolchain, target: &Target, work: &Path, out: &Path) -> Result<()> {
    let arm = target.arch().starts_with("arm") || target.arch().starts_with("thumb");
    let x86 = matches!(target.arch(), "i686" | "i586");
    let mut members = Vec::new();
    let mut add = |name: &str, src: &str| -> Result<()> {
        let obj = tc.compile_obj(&target.triple, src, work, name)?;
        members.push((format!("{name}.o"), fs::read(&obj)?));
        Ok(())
    };
    add("atomic", ATOMIC_RT)?;
    if x86 || matches!(target.arch(), "x86_64" | "aarch64") {
        add("long_double", include_str!("rt/long_double.rs"))?;
    }
    if arm {
        add("eh_personality", glibc::ARM_EH_PERSONALITY)?;
        add("arm_sync", ARM_SYNC_RT)?;
    }
    // i386's libunwind.a calls the hidden __stack_chk_fail_local, which
    // libc.a has but a shared libc cannot export. Static links still take
    // libc.a's, which comes first.
    if x86 {
        add("stack_chk_fail_local", STACK_CHK_FAIL_LOCAL)?;
    }
    ar::write(&out.join("libc_nonshared.a"), &members, ar::Kind::Gnu)
}

// build-std supplies Rust libraries but none of rustup's self-contained
// native objects. Build musl's archive and startup files with the same ABI
// as native dependencies, then generate the usual libc stub from the archive.
fn source_runtime(target: &Target, out: &Path) -> Result<()> {
    let runtime = crate::cache::entry(&format!("musl-runtime/1.2.5-{}", target.triple), |dir| {
        let source = crate::cache::entry("sources/musl-1.2.5", |dir| {
            let (_, bytes) = crate::download::fetch_any_verified(
                &[
                    "https://musl.libc.org/releases/musl-1.2.5.tar.gz".into(),
                    "https://sources.buildroot.net/musl/musl-1.2.5.tar.gz".into(),
                ],
                Some("a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4"),
            )?;
            fs::write(dir.join("musl.tar.gz"), bytes)?;
            Ok(())
        })?;
        let archive = fs::File::open(source.join("musl.tar.gz"))?;
        tar::Archive::new(flate2::read::GzDecoder::new(archive)).unpack(dir)?;
        let src = dir.join("musl-1.2.5");
        let clang = crate::clang::find(target)?;
        let cc = format!(
            "{} --target={} {}",
            clang.exe.display(),
            target.clang_triple(),
            crate::clang::linux_abi_flags(target).join(" ")
        );
        run(Command::new("sh")
            .current_dir(&src)
            .args(["./configure", "--disable-shared"])
            .arg(format!("--target={}", target.clang_triple()))
            .env("CC", cc)
            .env("AR", "ar")
            .env("RANLIB", "ranlib"))?;
        run(Command::new("make").current_dir(&src).args([
            "-s",
            "-j4",
            "lib/libc.a",
            "lib/crt1.o",
            "lib/Scrt1.o",
            "lib/rcrt1.o",
            "lib/crti.o",
            "lib/crtn.o",
        ]))?;
        fs::rename(src.join("lib"), dir.join("lib"))?;
        fs::remove_dir_all(src)?;
        Ok(())
    })?;
    for file in fs::read_dir(runtime.join("lib"))? {
        let file = file?;
        fs::copy(file.path(), out.join(file.file_name()))?;
    }
    Ok(())
}

/// A stub `libc.so` exporting every function and object rustup's `libc.a`
/// defines with default visibility (musl hides its internals).
fn build_libc(tc: &Toolchain, target: &Target, work: &Path, out: &Path) -> Result<()> {
    let mut libc_a = tc
        .target_libdir(&target.triple)
        .join("self-contained/libc.a");
    if tc.target_root.is_some() {
        source_runtime(target, out)?;
        libc_a = out.join("libc.a");
        glibc::gcc_stub(tc, target, work, out, crate::target::GCC_S)?;
        let ptr64 = !matches!(target.arch(), "mips" | "mipsel" | "riscv32gc");
        glibc::crtbegin(tc, target, work, out, ptr64)?;
    }
    // name -> (is a function, size, weak); a strong definition wins.
    let mut syms: BTreeMap<String, (bool, u64, bool)> = BTreeMap::new();
    for (member, data) in
        ar::read(&libc_a).with_context(|| format!("reading {}", libc_a.display()))?
    {
        let obj = object::File::parse(data.as_slice())
            .with_context(|| format!("{}: member {member}", libc_a.display()))?;
        for s in obj.symbols() {
            let SymbolFlags::Elf { st_other, .. } = s.flags() else {
                continue;
            };
            let visibility = st_other & 3;
            if s.is_undefined()
                || s.is_local()
                || !matches!(
                    visibility,
                    object::elf::STV_DEFAULT | object::elf::STV_PROTECTED
                )
            {
                continue;
            }
            let def = (s.kind() == SymbolKind::Text, s.size(), s.is_weak());
            syms.entry(s.name()?.to_string())
                .and_modify(|e| {
                    if e.2 && !def.2 {
                        *e = def;
                    }
                })
                .or_insert(def);
        }
    }
    if !syms.contains_key("malloc") {
        bail!(
            "{} defines no malloc; is it musl's libc.a?",
            libc_a.display()
        );
    }
    let mut s = String::from(".text\n");
    for name in syms.iter().filter(|(_, d)| d.0).map(|(n, _)| n) {
        let _ = writeln!(s, ".globl {name}\n.type {name}, %function\n{name}: .long 0");
    }
    s.push_str(".data\n");
    for (name, &(_, size, _)) in syms.iter().filter(|(_, d)| !d.0) {
        let _ = writeln!(
            s,
            ".balign 8\n.globl {name}\n.type {name}, %object\n.size {name}, {size}\n{name}: .fill {size}, 1, 0"
        );
    }
    let soname = soname(target)?;
    let obj = tc.assemble(&target.triple, &s, work, "stub_c")?;
    run(tc
        .lld("gnu")
        .args(["-shared", "-z", "noexecstack", "-soname", &soname, "-o"])
        .arg(out.join(&soname))
        .arg(obj))?;
    // `-lc` looks for libc.so.
    fs::write(out.join("libc.so"), format!("INPUT ( {soname} )\n"))?;
    Ok(())
}
