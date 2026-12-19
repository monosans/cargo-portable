//! Translate the gcc-style link line rustc (or a build script) passes to `cc`
//! into a `rust-lld` command for ELF, Mach-O or MinGW COFF.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cross_sysroot::{Bsd, GlibcVersion, Libc, Target};

/// What the link driver knows beyond the command line.
pub struct LinkEnv<'a> {
    pub target: &'a Target,
    pub sysroot: Option<&'a Path>,
    /// A macOS SDK the user chose with `SDKROOT`, which wins over the
    /// generated one (and over the `-isysroot` rustc passes on macOS).
    pub sdkroot: Option<&'a Path>,
    /// rustup's library directory for the target: `compiler_builtins` and
    /// the `self-contained` crt objects.
    pub rust_libdir: &'a Path,
    /// Extra `-L` directories, such as the cached libc++.
    pub extra_lib_dirs: Vec<PathBuf>,
    /// `-L` directories searched last: MinGW import libraries generated for
    /// libraries the link names but rust-mingw lacks.
    pub late_lib_dirs: Vec<PathBuf>,
    /// Invoked as `c++`, so include the selected C++ runtime by default.
    pub cxx: bool,
    pub libstdcxx: Option<&'a Path>,
}

/// Whether to add the startup files and the default libraries, as gcc does
/// unless told otherwise. rustc always passes `-nodefaultlibs`, and
/// `-nostartfiles` when it adds crt objects itself.
fn defaults(args: &[String]) -> (bool, bool) {
    let has = |f: &str| args.iter().any(|a| a == f);
    let nostdlib = has("-nostdlib");
    (
        !nostdlib && !has("-nostartfiles"),
        !nostdlib && !has("-nodefaultlibs"),
    )
}

/// Rust's `compiler_builtins`, which stands in for libgcc: the helpers
/// clang-built code calls, such as `__udivti3`.
fn compiler_builtins(env: &LinkEnv) -> Vec<String> {
    let mut libs = Vec::new();
    let Ok(entries) = std::fs::read_dir(env.rust_libdir) else {
        return libs;
    };
    if let Some(archive) = entries.flatten().map(|e| e.path()).find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("libcompiler_builtins-") && n.ends_with(".rlib"))
    }) {
        libs.push(path(archive));
        // Only default-library C links reach here (not -nodefaultlibs or -nolibc).
        // Search after user libraries so an actual Rust personality wins.
        if let Some(sr) = env.sysroot
            && !matches!(env.target.libc, Libc::Wasi | Libc::Android(_))
        {
            libs.push(path(sr.join("libportable_personality.a")));
        }
    }
    libs
}

fn path(p: PathBuf) -> String {
    p.display().to_string()
}

/// Expand `@file` response files (gcc quoting: whitespace separates
/// arguments, backslash escapes, single and double quotes group).
pub fn expand_response_files(args: Vec<OsString>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for a in args {
        let a = a
            .into_string()
            .map_err(|a| anyhow::anyhow!("non-UTF-8 argument {a:?}"))?;
        if let Some(file) = a.strip_prefix('@') {
            let text = std::fs::read_to_string(file)
                .with_context(|| format!("failed to read response file {file}"))?;
            out.extend(split_gcc(&text));
        } else {
            out.push(a);
        }
    }
    Ok(out)
}

fn split_gcc(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut has) = (Vec::new(), String::new(), false);
    let mut quote: Option<char> = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', _) => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    has = true;
                }
            }
            (q @ ('"' | '\''), None) => {
                quote = Some(q);
                has = true;
            }
            (q, Some(open)) if q == open => quote = None,
            (c, None) if c.is_whitespace() => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            (c, _) => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

/// A response file holding `args`, quoted for lld's GNU tokenizer or, with
/// `windows`, its Windows one (the MSVC C runtime's rules).
pub fn response_file(args: &[String], windows: bool) -> String {
    let mut out = String::new();
    for a in args {
        if windows {
            out.push('"');
            let mut backslashes = 0;
            for c in a.chars() {
                match c {
                    '\\' => backslashes += 1,
                    '"' => {
                        out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                        out.push('"');
                        backslashes = 0;
                    }
                    c => {
                        out.extend(std::iter::repeat_n('\\', backslashes));
                        out.push(c);
                        backslashes = 0;
                    }
                }
            }
            out.extend(std::iter::repeat_n('\\', backslashes * 2));
            out.push('"');
        } else if a.is_empty() {
            out.push_str("\"\"");
        } else {
            for c in a.chars() {
                if c.is_whitespace() || matches!(c, '\\' | '"' | '\'') {
                    out.push('\\');
                }
                out.push(c);
            }
        }
        out.push('\n');
    }
    out
}

/// Flags a compiler driver accepts that mean nothing to the linker.
fn is_driver_only(a: &str) -> bool {
    matches!(
        a,
        "-nodefaultlibs"
            | "-nostartfiles"
            | "-nostdlib"
            | "-pthread"
            | "-pipe"
            | "-w"
            | "-pedantic"
            | "-nolibc"
            | "-static-libgcc"
            | "-static-libstdc++"
            | "-fno-use-linker-plugin"
    ) || a.starts_with("-fuse-ld=")
        || a.starts_with("--ld-path=")
        || a.starts_with("--unwindlib=")
        || a.starts_with("--rtlib=")
        || a.starts_with("-B")
        // Code generation and debug info (-m64, -march=, -g3, ...), which
        // build systems pass to links too. MinGW's -mwindows and -mconsole
        // pick the subsystem, so gnu_common translates them first.
        || a.starts_with("-m")
        || a.starts_with("-g")
        || a.starts_with("--target=")
        || a.starts_with("-O")
        || (a.starts_with("-f") && a != "-flavor" && a != "-framework")
        || a.starts_with("-W") && !a.starts_with("-Wl,")
        || a.starts_with("-std=")
        || a.starts_with("-stdlib=")
        || a.starts_with("-D")
        || a.starts_with("-U")
        || a.starts_with("-I")
}

/// The program that performs a link.
#[derive(Debug, PartialEq)]
pub enum Linker<'a> {
    RustLld,
    /// mold, run as this name on `PATH` or path.
    Mold(&'a str),
    /// wild, run as this name on `PATH` or path, with its GNU ld emulation.
    Wild(&'a str, &'static str),
}

/// The linker a link uses, and a note when the link asked for one it cannot
/// use. As with gcc and clang, the last `-fuse-ld=` wins, so a user's
/// `-Clink-arg=-fuse-ld=mold` overrides the `-fuse-ld=lld` rustc passes.
/// As with clang, the last `--ld-path=` takes precedence over any
/// `-fuse-ld=`. mold and wild run only for Linux targets, and wild only on
/// the architectures it links correctly (on powerpc64le it writes binaries
/// that crash); everything else links with rust-lld.
pub fn select_linker<'a>(target: &Target, args: &'a [String]) -> (Linker<'a>, Option<String>) {
    let last = |prefix: &str| args.iter().rev().find_map(|a| a.strip_prefix(prefix));
    let Some((flag, requested)) = last("--ld-path=")
        .map(|r| ("--ld-path", r))
        .or_else(|| last("-fuse-ld=").map(|r| ("-fuse-ld", r)))
    else {
        return (Linker::RustLld, None);
    };
    let name = Path::new(requested)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(requested);
    let name = name.strip_prefix("ld.").unwrap_or(name);
    let linux = matches!(target.libc, Libc::Glibc(_) | Libc::Musl);
    let fallback = |why: String| {
        (
            Linker::RustLld,
            Some(format!("{why}; linking with rust-lld")),
        )
    };
    match name {
        "lld" | "rust-lld" | "lld-link" => (Linker::RustLld, None),
        "mold" | "wild" if !linux => fallback(format!("{name} is used only for Linux targets")),
        "mold" => (Linker::Mold(requested), None),
        "wild" => {
            let emulation = match target.arch() {
                "x86_64" if !target.triple.ends_with("gnux32") => "elf_x86_64",
                "aarch64" => "aarch64linux",
                "riscv64gc" => "elf64lriscv",
                "loongarch64" => "elf64loongarch",
                arch => return fallback(format!("wild does not support {arch}")),
            };
            (Linker::Wild(requested, emulation), None)
        }
        _ => fallback(format!(
            "{flag}={requested} is not supported (use mold, wild, or lld)"
        )),
    }
}

/// Build the `rust-lld` command line for this link.
pub fn lld_args(env: &LinkEnv, args: &[String]) -> Result<Vec<String>> {
    match env.target.libc {
        Libc::Android(api) => android(env, args, api),
        Libc::Glibc(_) | Libc::Musl | Libc::Bsd(..) | Libc::Solarish(_) => elf(env, args),
        Libc::Mingw => mingw(env, args),
        Libc::Darwin => darwin(env, args),
        Libc::Wasi => wasi(env, args),
        Libc::Msvc => msvc(env, args),
    }
}

/// Whether MSVC code links the static runtime (`libcmt`) rather than the
/// DLL one (`msvcrt`): asked for on the command line as clang does, or by
/// `-C target-feature=+crt-static`, which Cargo tells build scripts in
/// `CARGO_CFG_TARGET_FEATURE`.
pub fn msvc_static_crt(args: &[String]) -> bool {
    if let Some(a) = args
        .iter()
        .rev()
        .find_map(|a| a.strip_prefix("-fms-runtime-lib="))
    {
        return a.starts_with("static");
    }
    std::env::var("CARGO_CFG_TARGET_FEATURE").is_ok_and(|f| f.split(',').any(|f| f == "crt-static"))
}

/// The SDK's library directories, as `lld-link` options.
pub fn msvc_libpaths(env: &LinkEnv) -> Result<Vec<String>> {
    let root = env.sysroot.context("no MSVC SDK")?;
    let mut dirs = cross_sysroot::msvc_sdk::lib_dirs(root, env.target)?;
    let mut args: Vec<_> = dirs
        .iter()
        .map(|d| format!("/libpath:{}", d.display()))
        .collect();
    if !cfg!(windows) {
        dirs.retain(|d| d.is_dir());
        if !dirs.is_empty() {
            let overlay = cross_sysroot::clang::msvc_vfs_overlay(&dirs)?;
            args.push(format!("/vfsoverlay:{}", overlay.display()));
        }
    }
    Ok(args)
}

/// A gcc-style link line, as CMake and one-step `cc x.c -o x.exe` builds
/// give clang for MSVC targets, as `lld-link` options. As with clang, the
/// default libraries are the C runtime and `oldnames`.
fn msvc(env: &LinkEnv, args: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = ["-flavor", "link", "/nologo", "/Brepro", "/ignore:4099"]
        .map(String::from)
        .into();
    let lib = |l: &str| {
        if l.to_ascii_lowercase().ends_with(".lib") {
            l.to_string()
        } else {
            format!("{l}.lib")
        }
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.as_str();
        if let Some(rest) = a.strip_prefix("-Wl,") {
            out.extend(rest.split(',').filter(|x| !x.is_empty()).map(String::from));
        } else if a == "-Xlinker" {
            out.extend(it.next().cloned());
        } else if a == "-o" {
            out.push(format!("/out:{}", it.next().context("-o needs a value")?));
        } else if a == "-L" {
            out.push(format!(
                "/libpath:{}",
                it.next().context("-L needs a value")?
            ));
        } else if a == "-l" {
            out.push(lib(it.next().context("-l needs a value")?));
        } else if a == "-target" || a == "--target" {
            it.next();
        } else if a == "-shared" {
            out.push("/dll".into());
        } else if a == "-mwindows" || a == "-mconsole" {
            out.push(format!("/subsystem:{}", &a[2..]));
        } else if let Some(o) = a.strip_prefix("-o") {
            out.push(format!("/out:{o}"));
        } else if let Some(d) = a.strip_prefix("-L") {
            out.push(format!("/libpath:{d}"));
        } else if let Some(l) = a.strip_prefix("-l") {
            out.push(lib(l));
        } else if !a.starts_with('-') {
            // Objects, archives, and import libraries such as kernel32.lib.
            out.push(a.to_string());
        }
        // Other driver options (-O2, -g, -fuse-ld=lld-link, ...) do not
        // reach the linker.
    }
    out.extend(msvc_libpaths(env)?);
    if defaults(args).1 {
        let crt = if msvc_static_crt(args) {
            "libcmt"
        } else {
            "msvcrt"
        };
        out.extend([format!("/defaultlib:{crt}"), "/defaultlib:oldnames".into()]);
    }
    Ok(out)
}

/// Generic gcc → GNU ld translation shared by ELF and MinGW.
fn gnu_common(args: &[String], out: &mut Vec<String>) -> (bool, bool) {
    let (mut shared, mut is_static) = (false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.as_str();
        if let Some(rest) = a.strip_prefix("-Wl,") {
            out.extend(rest.split(',').filter(|x| !x.is_empty()).map(String::from));
        } else if a == "-Xlinker" {
            out.extend(it.next().cloned());
        } else if a == "-target" {
            it.next();
        } else if a == "-mwindows" || a == "-mconsole" {
            out.extend(["--subsystem".into(), a[2..].to_string()]);
        } else if is_driver_only(a) {
        } else if a == "-shared" {
            shared = true;
            out.push("-shared".into());
        } else if a == "-static-pie" {
            is_static = true;
            out.extend(["-static", "-pie", "--no-dynamic-linker", "-z", "text"].map(String::from));
        } else if a == "-static" {
            is_static = true;
            out.push(a.into());
        } else if a == "-no-pie" {
            out.push("--no-pie".into());
        } else if a == "-rdynamic" {
            out.push("--export-dynamic".into());
        } else {
            out.push(a.into());
        }
    }
    (shared, is_static)
}

pub(crate) fn is_relocatable(user: &[String]) -> bool {
    user.iter().any(|a| a == "-r" || a == "--relocatable")
}

fn has_dynamic_linker(user: &[String]) -> bool {
    user.iter().any(|a| {
        matches!(
            a.as_str(),
            "--dynamic-linker" | "-dynamic-linker" | "--no-dynamic-linker"
        ) || a.starts_with("--dynamic-linker=")
            || a.starts_with("-dynamic-linker=")
            || a.starts_with("-I")
    })
}

/// Replace `-l<from>` (or `-l <from>`) with one argument, or drop it.
fn rename_lib(user: &mut Vec<String>, from: &str, to: Option<&str>) {
    let joined = format!("-l{from}");
    let mut i = 0;
    while i < user.len() {
        let len = if user[i] == joined {
            1
        } else if user[i] == "-l" && user.get(i + 1).is_some_and(|l| l == from) {
            2
        } else {
            i += 1;
            continue;
        };
        match to {
            Some(to) => {
                user.splice(i..i + len, [to.to_owned()]);
                i += 1;
            }
            None => {
                user.drain(i..i + len);
            }
        }
    }
}

/// Keep an explicitly supplied libatomic (including native prefixes). With
/// no such library, let the sysroot's compiler-rt helpers satisfy the calls.
fn filter_atomic(env: &LinkEnv, user: &mut Vec<String>) {
    if !user.iter().any(|a| a == "-latomic" || a == "atomic") {
        return;
    }
    let names: &[&str] = if env.target.libc == Libc::Mingw {
        &[
            "libatomic.a",
            "libatomic.dll.a",
            "atomic.dll.a",
            "atomic.lib",
            "libatomic.dll",
            "atomic.dll",
        ]
    } else {
        &["libatomic.a", "libatomic.so"]
    };
    let dirs = user.iter().enumerate().filter_map(|(i, arg)| {
        let dir = arg.strip_prefix("-L")?;
        Some(if dir.is_empty() {
            Path::new(user.get(i + 1)?)
        } else {
            Path::new(dir)
        })
    });
    if !dirs
        .chain(env.extra_lib_dirs.iter().map(PathBuf::as_path))
        .any(|d| names.iter().any(|n| d.join(n).is_file()))
    {
        rename_lib(user, "atomic", None);
    }
}

fn android(env: &LinkEnv, args: &[String], api: u32) -> Result<Vec<String>> {
    let root = env.sysroot.context("missing portable Android sysroot")?;
    let lib = cross_sysroot::android::lib_dir(root, env.target);
    let platform = lib.join(api.to_string());
    let (start, libs) = defaults(args);
    let mut user = Vec::new();
    let (shared, is_static) = gnu_common(args, &mut user);
    anyhow::ensure!(
        shared && !is_static,
        "portable Android only links shared libraries; use crate-type = [\"cdylib\"] or -shared"
    );
    let page = match env.target.arch() {
        "aarch64" | "x86_64" => 16384,
        _ => 4096,
    };
    let mut out = vec![
        "-flavor".into(),
        "gnu".into(),
        format!("-L{}", platform.display()),
        format!("-L{}", lib.display()),
    ];
    if start {
        out.push(platform.join("crtbegin_so.o").display().to_string());
    }
    out.extend(user);
    if libs {
        out.extend(compiler_builtins(env));
        out.extend(["-lunwind", "-ldl", "-lc", "-lm"].map(String::from));
    }
    if start {
        out.push(platform.join("crtend_so.o").display().to_string());
    }
    out.extend(
        [
            "--exclude-libs=libunwind.a",
            "--hash-style=both",
            "-z",
            "defs",
            "-z",
            "relro",
            "-z",
            "now",
            "-z",
        ]
        .map(String::from),
    );
    out.push(format!("max-page-size={page}"));
    Ok(out)
}

/// rustc passes Solaris ld's `-z ignore` and `-z record`, which are GNU
/// ld's `--as-needed` and `--no-as-needed`.
fn solaris_as_needed(user: &mut Vec<String>) {
    let mut i = 0;
    while i + 1 < user.len() {
        let flag = match (user[i].as_str(), user[i + 1].as_str()) {
            ("-z", "ignore") => "--as-needed",
            ("-z", "record") => "--no-as-needed",
            _ => {
                i += 1;
                continue;
            }
        };
        user.splice(i..i + 2, [flag.to_owned()]);
        i += 1;
    }
}

fn elf(env: &LinkEnv, args: &[String]) -> Result<Vec<String>> {
    let (start, libs) = defaults(args);
    let pie = args.iter().any(|a| a == "-pie" || a == "-static-pie");
    let mut user = Vec::new();
    let (shared, is_static) = gnu_common(args, &mut user);
    // Use the exact archive rather than adding GCC's directory to -L, where
    // it could shadow the pinned sysroot's other libraries.
    let runtime = env
        .libstdcxx
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "-lc++".into());
    rename_lib(&mut user, "stdc++", Some(&runtime));
    filter_atomic(env, &mut user);
    let relocatable = is_relocatable(&user);
    let mut out = vec!["-flavor".to_string(), "gnu".to_string()];
    let mut tail = Vec::new();
    match env.target.libc {
        Libc::Glibc(_) => {
            if let Some(sr) = env.sysroot {
                if !shared {
                    if start {
                        out.push(path(sr.join("Scrt1.o")));
                    }
                    if !is_static {
                        if !has_dynamic_linker(&user) {
                            let ldso = cross_sysroot::glibc::ldso(env.target)?;
                            out.push(format!("--dynamic-linker={ldso}"));
                        }
                        // Like clang and gcc today, link PIE unless told
                        // otherwise; rustc always says.
                        if !args.iter().any(|a| a == "-pie" || a == "-no-pie") {
                            out.push("-pie".into());
                        }
                    }
                }
                // __dso_handle, needed by atexit and Rust's thread-local destructors.
                if start {
                    out.push(path(sr.join("crtbeginS.o")));
                }
                out.push(format!("-L{}", sr.display()));
            }
            if libs {
                tail.push("--as-needed".into());
                if env.cxx {
                    tail.extend([runtime, "-lm".into()]);
                }
                if env.cxx || args.iter().any(|a| a == "-pthread") {
                    tail.push("-lpthread".into());
                }
                tail.extend(["-lgcc_s", "--no-as-needed", "-lc"].map(String::from));
                tail.extend(compiler_builtins(env));
            }
        }
        Libc::Musl => {
            // musl's libc.a holds libm, libpthread and the rest, and rustup
            // ships no empty archives for them, as musl installs do.
            user.retain(|a| {
                !matches!(
                    a.as_str(),
                    "-lm"
                        | "-lpthread"
                        | "-ldl"
                        | "-lrt"
                        | "-lutil"
                        | "-lcrypt"
                        | "-lresolv"
                        | "-lxnet"
                )
            });
            // Source-built musl has its own crt and links the system libgcc_s
            // dynamically. Only rustup ships a static LLVM unwinder.
            let source = env.sysroot.filter(|sr| sr.join("libc.a").is_file());
            let sc = source
                .map(Path::to_owned)
                .unwrap_or_else(|| env.rust_libdir.join("self-contained"));
            // Link against the sysroot's stub libc.so for a shared object,
            // which must not carry its own libc.a, or when the shared unwinder
            // is asked for, as rustc does with `-C target-feature=-crt-static`.
            // Other links stay static.
            let dynamic = !is_static
                && !relocatable
                && (shared || source.is_some() || user.iter().any(|a| a == "-lgcc_s"));
            let mut pie = pie;
            if dynamic {
                let sr = env
                    .sysroot
                    .context("dynamic musl links need the musl sysroot")?;
                // Ahead of the self-contained directory, whose libc.a would win.
                out.push(format!("-L{}", sr.display()));
                if !shared {
                    if !has_dynamic_linker(&user) {
                        let ldso = cross_sysroot::musl::ldso(env.target)?;
                        out.push(format!("--dynamic-linker={ldso}"));
                    }
                    if !args.iter().any(|a| a == "-pie" || a == "-no-pie") {
                        out.push("-pie".into());
                        pie = true;
                    }
                }
            }
            // Both rustc's dynamic links and native crates such as snmalloc-sys
            // on static musl ask for GCC's unwinder. rustup ships LLVM's
            // static libunwind instead, so dynamic outputs need only libc.
            if source.is_none() {
                for a in user.iter_mut().filter(|a| *a == "-lgcc_s") {
                    *a = path(sc.join("libunwind.a"));
                }
            }
            // A native -L directory can shadow rustc's -lunwind with an
            // archive that lacks the _Unwind_* ABI. Keep the requested
            // library first and resolve any remaining symbols from rustup.
            if source.is_none() && is_static && user.iter().any(|a| a == "-lunwind") {
                tail.push(path(sc.join("libunwind.a")));
            }
            if start || libs {
                out.push(format!("-L{}", sc.display()));
            }
            if libs {
                if env.cxx {
                    tail.extend(["-lc++", "-lunwind"].map(String::from));
                }
                tail.push("-lc".into());
            }
            // Append libc_nonshared.a even with -nodefaultlibs or -shared so rustc links
            // resolve __atomic_* while std's personality still wins.
            if !relocatable
                && let Some(nonshared) = env.sysroot.map(|sr| sr.join("libc_nonshared.a"))
            {
                tail.push(path(nonshared));
            }
            if libs {
                tail.extend(compiler_builtins(env));
            }
            if start {
                let s = if shared || pie { "S" } else { "" };
                if !shared {
                    out.push(path(sc.join(match (pie, dynamic) {
                        (true, true) => "Scrt1.o",
                        (true, false) => "rcrt1.o",
                        (false, _) => "crt1.o",
                    })));
                }
                out.push(path(sc.join("crti.o")));
                if source.is_some() {
                    out.push(path(sc.join("crtbeginS.o")));
                } else {
                    out.push(path(sc.join(format!("crtbegin{s}.o"))));
                    tail.push(path(sc.join(format!("crtend{s}.o"))));
                }
                tail.push(path(sc.join("crtn.o")));
            }
        }
        Libc::Bsd(os, ..) => {
            if let Some(sr) = env.sysroot {
                if !shared {
                    if start {
                        out.push(path(sr.join("Scrt1.o")));
                    }
                    if !is_static {
                        if !has_dynamic_linker(&user) {
                            let ldso = cross_sysroot::bsd::ldso(os);
                            out.push(format!("--dynamic-linker={ldso}"));
                        }
                        if !args.iter().any(|a| a == "-pie" || a == "-no-pie") {
                            out.push("-pie".into());
                        }
                    }
                }
                if start {
                    out.push(path(sr.join("crtbeginS.o")));
                }
                out.push(format!("-L{}", sr.display()));
            }
            if libs {
                tail.push("--as-needed".into());
                if env.cxx {
                    tail.extend(["-lc++", "-lm"].map(String::from));
                }
                if env.cxx || args.iter().any(|a| a == "-pthread") {
                    tail.push("-lpthread".into());
                }
                if os != Bsd::OpenBsd {
                    tail.push("-lgcc_s".into());
                }
                tail.extend(["--no-as-needed", "-lc"].map(String::from));
                tail.extend(compiler_builtins(env));
            }
            // NetBSD's crtendS.o ends the .eh_frame crtbeginS.o registers.
            if let Some(end) = env
                .sysroot
                .map(|sr| sr.join("crtendS.o"))
                .filter(|p| p.is_file())
                && start
            {
                tail.push(path(end));
            }
        }
        Libc::Solarish(_) => {
            solaris_as_needed(&mut user);
            if let Some(sr) = env.sysroot {
                if !shared {
                    if start {
                        out.push(path(sr.join("crt1.o")));
                    }
                    if !is_static && !has_dynamic_linker(&user) {
                        out.push(format!(
                            "--dynamic-linker={}",
                            cross_sysroot::solarish::LDSO
                        ));
                    }
                }
                if start {
                    out.push(path(sr.join("crtbegin.o")));
                }
                out.push(format!("-L{}", sr.display()));
            }
            // ld.so.1 reads only the SysV hash table.
            if !user.iter().any(|a| a.starts_with("--hash-style")) {
                out.push("--hash-style=sysv".into());
            }
            if libs {
                tail.push("--as-needed".into());
                if env.cxx {
                    tail.extend([runtime, "-lm".into()]);
                }
                tail.extend(["-lgcc_s", "--no-as-needed", "-lc"].map(String::from));
                tail.extend(compiler_builtins(env));
            }
        }
        _ => unreachable!(),
    }
    if matches!(env.target.libc, Libc::Glibc(_) | Libc::Musl)
        && !relocatable
        && !user
            .iter()
            .any(|a| a == "--build-id" || a.starts_with("--build-id="))
    {
        out.push("--build-id=sha1".into());
    }
    // gcc and clang always pass this for ELF; without PT_GNU_EH_FRAME the
    // unwinder cannot find .eh_frame and C++ throws terminate. rustc passes
    // it on its own links.
    if env.target.is_elf() && !relocatable && !user.iter().any(|a| a == "--eh-frame-hdr") {
        out.push("--eh-frame-hdr".into());
    }
    if matches!(env.target.arch(), "riscv32gc" | "riscv64gc" | "riscv64a23")
        && !relocatable
        && !user.iter().any(|a| a.contains("target-abi"))
    {
        let abi = if env.target.arch() == "riscv32gc" {
            "ilp32d"
        } else {
            "lp64d"
        };
        out.push(format!("--plugin-opt=-target-abi={abi}"));
    }
    out.extend(
        env.extra_lib_dirs
            .iter()
            .map(|d| format!("-L{}", d.display())),
    );
    out.extend(user);
    out.extend(tail);
    // rust-lld puts .ARM.exidx between .rel.dyn and .rel.plt. With BIND_NOW,
    // ld.so before glibc 2.23 (bug 14341) reads them as one table and treats
    // unwind entries as relocations, so fall back to lazy binding there.
    if let Libc::Glibc(v) = env.target.libc {
        let arch = env.target.arch();
        if !is_static
            && v < GlibcVersion::new(2, 23, 0)
            && (arch.starts_with("arm") || arch.starts_with("thumb"))
        {
            out.extend(["-z".to_string(), "lazy".to_string()]);
        }
    }
    Ok(out)
}

fn mingw(env: &LinkEnv, args: &[String]) -> Result<Vec<String>> {
    let emulation = match env.target.arch() {
        "x86_64" => "i386pep",
        "i686" | "i586" => "i386pe",
        "aarch64" => "arm64pe",
        "thumbv7a" => "thumb2pe",
        a => anyhow::bail!("unsupported windows-gnu architecture {a}"),
    };
    let (start, libs) = defaults(args);
    // rustc passes gnullvm links `-nolibc` (no C runtime libraries, but
    // the unwinder it names with --unwindlib) instead of `-nodefaultlibs`.
    let nolibc = env.target.is_gnullvm() && args.iter().any(|a| a == "-nolibc");
    // rustc names its rsbegin.o and rsend.o by path; the sysroot has fixed
    // copies of them where rustup's are unusable (i686-pc-windows-gnu).
    let args: Vec<String> = args
        .iter()
        .map(|a| {
            let p = Path::new(a);
            let own = matches!(
                p.file_name().and_then(|n| n.to_str()),
                Some("rsbegin.o" | "rsend.o")
            )
            .then(|| env.sysroot.map(|sr| sr.join(p.file_name().unwrap())))
            .flatten()
            .filter(|o| o.is_file());
            own.map_or_else(|| a.clone(), path)
        })
        .collect();
    let args = &args[..];
    let mut user = Vec::new();
    let (shared, _) = gnu_common(args, &mut user);
    // Cargo's cfg(target_env = "gnu") also matches MinGW. GNU ld warns
    // about ELF-only options there, but LLD rejects -z outright.
    let mut i = 0;
    while i + 1 < user.len() {
        if user[i] == "-z"
            && matches!(
                user[i + 1].as_str(),
                "nodelete" | "now" | "relro" | "noexecstack"
            )
        {
            eprintln!(
                "cargo-portable: warning: ignoring ELF-only `-z {}` on {}",
                user[i + 1],
                env.target.triple
            );
            user.drain(i..i + 2);
        } else {
            i += 1;
        }
    }
    // MSYS2 names winpthreads libwinpthread; rust-mingw ships it as
    // libpthread.
    if !env.target.is_gnullvm() {
        rename_lib(&mut user, "winpthread", Some("-lpthread"));
    }
    filter_atomic(env, &mut user);
    let relocatable = is_relocatable(&user);
    let mut out = vec![
        "-flavor".to_string(),
        "gnu".to_string(),
        "-m".to_string(),
        emulation.to_string(),
    ];
    if !relocatable
        && !user
            .iter()
            .any(|a| a == "--insert-timestamp" || a == "--no-insert-timestamp")
    {
        out.push("--no-insert-timestamp".into());
    }
    if let Some(sr) = env.sysroot {
        out.push(format!("-L{}", sr.display()));
    }
    out.extend(
        env.extra_lib_dirs
            .iter()
            .map(|d| format!("-L{}", d.display())),
    );
    if start {
        let crt = if shared { "dllcrt2.o" } else { "crt2.o" };
        // The sysroot has its own crt objects where rustup's are unusable.
        let own = env.sysroot.map(|sr| sr.join(crt)).filter(|p| p.is_file());
        out.push(path(own.unwrap_or_else(|| {
            env.rust_libdir.join("self-contained").join(crt)
        })));
    }
    out.extend(user);
    // Import libraries generated for this link, searched after every other
    // directory so the user's own libraries win.
    out.extend(
        env.late_lib_dirs
            .iter()
            .map(|d| format!("-L{}", d.display())),
    );
    if !relocatable && let Some(sr) = env.sysroot {
        out.push(path(sr.join("libportable_atomic.a")));
    }
    if nolibc {
        out.push("-lunwind".into());
    } else if libs && env.target.is_gnullvm() {
        // llvm-mingw's defaults: libunwind instead of libgcc, and the UCRT
        // that rust-mingw's libmsvcrt.a imports from.
        if env.cxx {
            out.push("-lc++".into());
        }
        out.extend(
            [
                "-lmingw32",
                "-lunwind",
                "-lmingwex",
                "-lmsvcrt",
                "-lkernel32",
                "-ladvapi32",
                "-lshell32",
                "-luser32",
            ]
            .map(String::from),
        );
        out.extend(compiler_builtins(env));
    } else if libs {
        if env.cxx {
            out.push("-lc++".into());
        }
        out.extend(
            [
                "-lmingw32",
                "-lgcc",
                "-lgcc_eh",
                // i686's libgcc unwinds with DWARF and locks with winpthreads.
                "-lpthread",
                "-lmoldname",
                "-lmingwex",
                "-lmsvcrt",
                "-lkernel32",
                "-ladvapi32",
                "-lshell32",
                "-luser32",
            ]
            .map(String::from),
        );
    }
    Ok(out)
}

/// The `-l` libraries of a MinGW `rust-lld` command that none of its `-L`
/// directories holds, under any name lld's MinGW driver searches.
pub fn missing_libs(lld_args: &[String]) -> Vec<String> {
    let (mut dirs, mut libs): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    let mut it = lld_args.iter().map(String::as_str);
    while let Some(a) = it.next() {
        if a == "-L" {
            dirs.extend(it.next());
        } else if a == "-l" {
            libs.extend(it.next());
        } else if let Some(d) = a.strip_prefix("-L") {
            dirs.push(d);
        } else if let Some(l) = a.strip_prefix("-l").filter(|l| !l.starts_with(':')) {
            libs.push(l);
        }
    }
    let mut missing: Vec<String> = Vec::new();
    for lib in libs {
        let names = [
            format!("lib{lib}.dll.a"),
            format!("{lib}.dll.a"),
            format!("lib{lib}.a"),
            format!("{lib}.lib"),
            format!("lib{lib}.dll"),
            format!("{lib}.dll"),
        ];
        let found = dirs
            .iter()
            .any(|d| names.iter().any(|n| Path::new(d).join(n).is_file()));
        if !found && !missing.iter().any(|m| m == lib) {
            missing.push(lib.to_string());
        }
    }
    missing
}

/// A build system's own link line (`cc x.o -o x.wasm`), with rustup's
/// self-contained wasi-libc as the C library. rustc links WASI through our
/// `wasm-ld` wrapper instead.
fn wasi(env: &LinkEnv, args: &[String]) -> Result<Vec<String>> {
    let (start, libs) = defaults(args);
    let sc = env.rust_libdir.join("self-contained");
    let mut user = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.as_str();
        if let Some(rest) = a.strip_prefix("-Wl,") {
            user.extend(rest.split(',').filter(|x| !x.is_empty()).map(String::from));
        } else if a == "-Xlinker" {
            user.extend(it.next().cloned());
        } else if a == "-target" {
            it.next();
        } else if a == "-l" {
            if let Some(lib) = it.next()
                && !matches!(lib.as_str(), "m" | "pthread")
            {
                user.push("-l".into());
                user.push(lib.clone());
            }
        } else if matches!(a, "-lm" | "-lpthread") {
            // wasi-libc folds libm and libpthread into libc.a.
        } else if !matches!(a, "-shared" | "-pie" | "-no-pie" | "-rdynamic") && !is_driver_only(a) {
            user.push(a.into());
        }
    }
    let relocatable = is_relocatable(&user);
    let mut out = vec!["-flavor".to_string(), "wasm".to_string()];
    if env.target.is_wasi_threads() && !relocatable {
        for flag in ["--import-memory", "--export-memory", "--shared-memory"] {
            if !user.iter().any(|a| a == flag) {
                out.push(flag.into());
            }
        }
        if !user
            .iter()
            .any(|a| a == "--max-memory" || a.starts_with("--max-memory="))
        {
            out.push("--max-memory=1073741824".into());
        }
    }
    if start {
        out.push(path(sc.join("crt1-command.o")));
    }
    out.push(format!("-L{}", sc.display()));
    out.extend(
        env.extra_lib_dirs
            .iter()
            .map(|d| format!("-L{}", d.display())),
    );
    out.extend(user);
    if libs {
        if env.cxx {
            out.push("-lc++".into());
        }
        out.push("-lc".into());
        out.extend(compiler_builtins(env));
    }
    Ok(out)
}

/// Translate a linker flag for `rust-lld -flavor darwin`.
///
/// `rustc -C linker-plugin-lto` emits GNU gold-style `-plugin-opt=...` flags
/// even on macOS; `ld64.lld` rejects `-plugin-opt=` and expects its own LTO
/// option spellings (`--lto-O<n>`, `-mcpu <cpu>`, `-mllvm <opt>`, etc.).
fn push_darwin_arg(out: &mut Vec<String>, arg: String) {
    let plugin_opt = arg
        .strip_prefix("-plugin-opt=")
        .or_else(|| arg.strip_prefix("--plugin-opt="));
    if let Some(opt) = plugin_opt {
        if matches!(opt, "O0" | "O1" | "O2" | "O3") {
            out.push(format!("--lto-{opt}"));
        } else if let Some(cpu) = opt.strip_prefix("mcpu=") {
            out.push("-mcpu".into());
            out.push(cpu.into());
        } else if opt == "emit-llvm" {
            out.push("--lto-emit-llvm".into());
        } else if let Some(jobs) = opt.strip_prefix("jobs=") {
            out.push(format!("--thinlto-jobs={jobs}"));
        } else if let Some(dir) = opt.strip_prefix("cache-dir=") {
            out.push("-cache_path_lto".into());
            out.push(dir.into());
        } else if let Some(policy) = opt.strip_prefix("cache-policy=") {
            out.push(format!("--thinlto-cache-policy={policy}"));
        } else if opt.starts_with('-') {
            out.push("-mllvm".into());
            out.push(opt.into());
        } else {
            out.push(arg);
        }
        return;
    }
    out.push(arg);
}

fn darwin(env: &LinkEnv, args: &[String]) -> Result<Vec<String>> {
    let (_, libs) = defaults(args);
    let mut user = Vec::new();
    let mut min = env.target.macos_deployment_target();
    let mut arch = if env.target.arch() == "aarch64" {
        "arm64".to_string()
    } else {
        env.target.arch().to_string()
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.as_str();
        if let Some(rest) = a.strip_prefix("-Wl,") {
            for item in rest.split(',').filter(|x| !x.is_empty()) {
                push_darwin_arg(&mut user, item.to_string());
            }
        } else if a == "-Xlinker" {
            if let Some(next) = it.next() {
                push_darwin_arg(&mut user, next.clone());
            }
        } else if a == "-isysroot" || a == "--sysroot" || a == "-iframework" {
            // rustc's -isysroot names Xcode's SDK on macOS, whose .tbd files
            // rust-lld may not read; the SDK comes from LinkEnv instead.
            // -iframework only adds a header search path.
            it.next();
        } else if a.starts_with("--sysroot=") {
        } else if let Some(v) = a.strip_prefix("-mmacosx-version-min=") {
            min = v.to_string();
        } else if a == "-arch" {
            arch = it.next().cloned().unwrap_or(arch);
        } else if a == "-target" {
            it.next();
        } else if a == "-l" {
            // ld64 (rust-lld -flavor darwin) only accepts joined `-l<name>`.
            if let Some(lib) = it.next() {
                user.push(format!("-l{lib}"));
            }
        } else if a == "-dynamiclib" || a == "-shared" {
            user.push("-dylib".into());
        } else if a == "-pie" || a == "-no-pie" || is_driver_only(a) {
        } else {
            push_darwin_arg(&mut user, a.into());
        }
    }
    if env.target.macos_version.is_some() {
        // ld64 uses the last platform version. Drop overrides after unpacking
        // -Wl and -Xlinker so only the pinned -platform_version reaches lld.
        let mut skip = 0;
        user.retain(|arg| {
            if skip > 0 {
                skip -= 1;
                return false;
            }
            skip = match arg.as_str() {
                "-platform_version" => 3,
                "-macos_version_min" | "-macosx_version_min" => 1,
                _ => return true,
            };
            false
        });
    }
    let relocatable = user.iter().any(|a| a == "-r");
    let sdk = env
        .sdkroot
        .or(env.sysroot)
        .context("no macOS SDK: set SDKROOT")?;
    let sdk_version = cross_sysroot::darwin_sdk_version(sdk).unwrap_or_else(|_| min.clone());
    let mut out: Vec<String> = [
        "-flavor",
        "darwin",
        "-arch",
        &arch,
        "-platform_version",
        "macos",
        &min,
        &sdk_version,
    ]
    .map(String::from)
    .into();
    out.push("-syslibroot".into());
    out.push(sdk.display().to_string());
    if !relocatable {
        if !user
            .iter()
            .any(|a| a == "-headerpad_max_install_names" || a == "-headerpad")
        {
            out.push("-headerpad_max_install_names".into());
        }
        out.push("-no_warn_duplicate_libraries".into());
    }
    out.extend(
        env.extra_lib_dirs
            .iter()
            .map(|d| format!("-L{}", d.display())),
    );
    out.extend(user);
    if libs {
        if env.cxx {
            out.push("-lc++".into());
        }
        out.push("-lSystem".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn writes_response_files_lld_reads_back() {
        let args = s(&["a b", "C:\\dir\\", "say \"hi\"", "", "plain"]);
        // GNU quoting reads back with the same tokenizer as rustc's files.
        assert_eq!(split_gcc(&response_file(&args, false)), args);
        assert_eq!(
            response_file(&args, true),
            "\"a b\"\n\"C:\\dir\\\\\"\n\"say \\\"hi\\\"\"\n\"\"\n\"plain\"\n"
        );
    }

    #[test]
    fn msvc_gnu_link_lines_become_lld_link_options() {
        let target = Target::parse("aarch64-pc-windows-msvc").unwrap();
        let env = LinkEnv {
            target: &target,
            sysroot: Some(Path::new("/sdk")),
            sdkroot: None,
            rust_libdir: Path::new("/rust/lib"),
            extra_lib_dirs: vec![],
            late_lib_dirs: vec![],
            cxx: false,
            libstdcxx: None,
        };
        // CMake's link line for Windows clang.
        let cmake = s(&[
            "-fuse-ld=lld-link",
            "-nostartfiles",
            "-nostdlib",
            "-O2",
            "main.obj",
            "-o",
            "app.exe",
            "-Xlinker",
            "/MANIFEST:EMBED",
            "-Wl,/subsystem:console,/version:0.0",
            "-L",
            "dep",
            "-lkernel32",
            "-l",
            "util.lib",
            "libz.a",
        ]);
        assert_eq!(
            lld_args(&env, &cmake).unwrap()[5..],
            s(&[
                "main.obj",
                "/out:app.exe",
                "/MANIFEST:EMBED",
                "/subsystem:console",
                "/version:0.0",
                "/libpath:dep",
                "kernel32.lib",
                "util.lib",
                "libz.a",
                "/libpath:/sdk/crt/lib/aarch64",
                "/libpath:/sdk/sdk/lib/um/aarch64",
                "/libpath:/sdk/sdk/lib/ucrt/aarch64",
            ])
        );
        // `cc x.o -o x.exe` gets clang's default libraries, for the runtime
        // the compile chose.
        let onestep = lld_args(&env, &s(&["x.o", "-shared", "-o", "x.dll"])).unwrap();
        assert!(onestep.ends_with(&s(&["/defaultlib:msvcrt", "/defaultlib:oldnames"])));
        assert!(onestep.contains(&"/dll".into()));
        let static_crt = lld_args(&env, &s(&["x.o", "-fms-runtime-lib=static", "-o", "x.exe"]));
        assert!(static_crt.unwrap().contains(&"/defaultlib:libcmt".into()));
    }

    #[test]
    fn fuse_ld_picks_mold_or_wild_only_where_they_work() {
        let pick = |spec: &str, args: &[&str]| {
            let t = Target::parse(spec).unwrap();
            let args = s(args);
            let (linker, note) = select_linker(&t, &args);
            (format!("{linker:?}"), note.is_some())
        };
        let lld = ("RustLld".to_string(), false);
        let x86 = "x86_64-unknown-linux-gnu.2.17";
        assert_eq!(pick(x86, &["x.o"]), lld);
        // rustc passes -fuse-ld=lld first; the user's link-arg comes later.
        assert_eq!(
            pick(x86, &["-fuse-ld=lld", "x.o", "-fuse-ld=mold"]),
            (r#"Mold("mold")"#.into(), false)
        );
        assert_eq!(pick(x86, &["-fuse-ld=mold", "-fuse-ld=lld"]), lld);
        assert_eq!(
            pick("aarch64-unknown-linux-musl", &["-fuse-ld=/opt/bin/ld.mold"]),
            (r#"Mold("/opt/bin/ld.mold")"#.into(), false)
        );
        assert_eq!(
            pick("riscv64gc-unknown-linux-gnu", &["-fuse-ld=wild"]),
            (r#"Wild("wild", "elf64lriscv")"#.into(), false)
        );
        // wild links powerpc64le binaries that crash, and rejects armv7.
        let unsupported = ("RustLld".to_string(), true);
        assert_eq!(
            pick("powerpc64le-unknown-linux-gnu", &["-fuse-ld=wild"]),
            unsupported
        );
        assert_eq!(
            pick("armv7-unknown-linux-gnueabihf", &["-fuse-ld=wild"]),
            unsupported
        );
        assert_eq!(
            pick("x86_64-unknown-freebsd", &["-fuse-ld=mold"]),
            unsupported
        );
        assert_eq!(
            pick("aarch64-apple-darwin", &["-fuse-ld=mold"]),
            unsupported
        );
        assert_eq!(pick(x86, &["-fuse-ld=gold"]), unsupported);
        // clang's --ld-path= wins over -fuse-ld= wherever it appears.
        assert_eq!(
            pick(x86, &["--ld-path=/usr/bin/mold", "-fuse-ld=lld"]),
            (r#"Mold("/usr/bin/mold")"#.into(), false)
        );
        assert_eq!(
            pick(x86, &["-fuse-ld=mold", "--ld-path=/usr/bin/ld.lld"]),
            lld
        );
    }

    #[test]
    fn response_file_quoting() {
        assert_eq!(
            split_gcc("a\\ b \"c d\"\n'e\\'f' g\\\\h"),
            s(&["a b", "c d", "e'f", "g\\h"])
        );
    }

    #[test]
    fn glibc_executable_gets_startup_files() {
        let t = Target::parse("aarch64-unknown-linux-gnu.2.17").unwrap();
        let env = LinkEnv {
            target: &t,
            sysroot: Some(Path::new("/sr")),
            sdkroot: None,
            rust_libdir: Path::new("/rust/lib"),
            extra_lib_dirs: vec![],
            late_lib_dirs: vec![],
            cxx: false,
            libstdcxx: None,
        };
        let out = lld_args(
            &env,
            &s(&[
                "-m64",
                "-pipe",
                "-g3",
                "-w",
                "x.o",
                "-Wl,--as-needed,-z,noexecstack",
                "-lc",
                "-pie",
                "-o",
                "out",
                "-nodefaultlibs",
            ]),
        )
        .unwrap();
        assert_eq!(
            out,
            s(&[
                "-flavor",
                "gnu",
                "/sr/Scrt1.o",
                "--dynamic-linker=/lib/ld-linux-aarch64.so.1",
                "/sr/crtbeginS.o",
                "-L/sr",
                "--build-id=sha1",
                "--eh-frame-hdr",
                "x.o",
                "--as-needed",
                "-z",
                "noexecstack",
                "-lc",
                "-pie",
                "-o",
                "out"
            ])
        );
        let out = lld_args(&env, &s(&["-shared", "x.o", "-nodefaultlibs"])).unwrap();
        assert!(
            !out.iter()
                .any(|a| a.contains("Scrt1") || a.contains("dynamic-linker"))
        );
        // Without rustc behind it, a link gets gcc's defaults, as CMake's
        // compiler check expects; -nostartfiles drops only the crt objects.
        let out = lld_args(&env, &s(&["x.o", "-o", "out"])).unwrap();
        assert!(out.contains(&"/sr/Scrt1.o".into()) && out.contains(&"-lc".into()));
        assert!(out.iter().position(|a| a == "x.o") < out.iter().position(|a| a == "-lc"));
        let out = lld_args(&env, &s(&["-nostartfiles", "-latomic", "x.o"])).unwrap();
        assert!(!out.iter().any(|a| a.contains("crt")) && out.contains(&"-lc".into()));
        assert!(!out.contains(&"-latomic".into()));
        // musl's libc.a holds libm, and rustup ships no libm.a.
        let musl = Target::parse("aarch64-unknown-linux-musl").unwrap();
        let env = LinkEnv {
            target: &musl,
            sysroot: None,
            ..env
        };
        let out = lld_args(&env, &s(&["x.o", "-lm", "-latomic", "-lz"])).unwrap();
        assert!(
            !out.contains(&"-lm".into())
                && !out.contains(&"-latomic".into())
                && out.contains(&"-lz".into())
        );
    }

    fn env_for(t: &Target) -> LinkEnv<'_> {
        LinkEnv {
            target: t,
            sysroot: Some(Path::new("/sr")),
            sdkroot: None,
            rust_libdir: Path::new("/rust/lib"),
            extra_lib_dirs: vec![],
            late_lib_dirs: vec![PathBuf::from("/gen")],
            cxx: false,
            libstdcxx: None,
        }
    }

    #[test]
    fn darwin_keeps_framework_pairs() {
        let t = Target::parse("aarch64-apple-darwin").unwrap();
        let args = s(&[
            "x.o",
            "-framework",
            "Security",
            "-l",
            "System",
            "-fstack-protector",
            "-o",
            "out",
        ]);
        let out = lld_args(&env_for(&t), &args).unwrap();
        let i = out.iter().position(|a| a == "-framework").unwrap();
        assert_eq!(out[i + 1], "Security");
        assert!(out.contains(&"-lSystem".into()));
        assert!(!out.contains(&"-l".into()));
        assert!(!out.contains(&"-fstack-protector".into()));
    }

    #[test]
    fn only_mingw_ignores_known_elf_z_options() {
        let args = s(&[
            "-Wl,-z,nodelete,-z,now,--gc-sections",
            "-Xlinker",
            "-z",
            "-Xlinker",
            "relro",
            "-Wl,-z,unknown",
            "x.o",
            "-Wl,-z",
        ]);
        for triple in [
            "x86_64-pc-windows-gnu",
            "aarch64-pc-windows-gnullvm",
            "x86_64-unknown-linux-gnu",
        ] {
            let t = Target::parse(triple).unwrap();
            let out = lld_args(&env_for(&t), &args).unwrap();
            for opt in ["nodelete", "now", "relro"] {
                assert_eq!(out.iter().any(|a| a == opt), t.libc != Libc::Mingw);
            }
            assert!(out.windows(4).any(|w| w == ["-z", "unknown", "x.o", "-z"]));
            assert!(out.iter().any(|a| a == "--gc-sections"));
        }
    }

    #[test]
    fn gnullvm_links_like_llvm_mingw() {
        let t = Target::parse("x86_64-pc-windows-gnullvm").unwrap();
        // rustc's line: its own libraries, then -nolibc and the unwinder.
        let rustc = s(&[
            "x.o",
            "-lkernel32",
            "-static-libgcc",
            "--unwindlib=libunwind",
            "-nolibc",
            "-w",
            "-o",
            "x.exe",
        ]);
        let out = lld_args(&env_for(&t), &rustc).unwrap();
        for dropped in ["-static-libgcc", "--unwindlib=libunwind", "-nolibc", "-w"] {
            assert!(!out.contains(&dropped.into()), "{dropped} reached lld");
        }
        assert_eq!(out.last().unwrap(), "-lunwind");
        assert!(!out.iter().any(|a| a == "-lgcc" || a == "-lmingw32"));
        // Generated import libraries are searched after everything else.
        let late = out.iter().position(|a| a == "-L/gen").unwrap();
        assert!(out.iter().position(|a| a == "-L/sr").unwrap() < late);
        // A plain `cc x.c -o x.exe` gets llvm-mingw's defaults, not libgcc.
        let out = lld_args(&env_for(&t), &s(&["x.o", "-o", "x.exe"])).unwrap();
        assert!(out.contains(&"-lunwind".into()) && out.contains(&"-lmsvcrt".into()));
        assert!(!out.contains(&"-lgcc".into()));
        // windows-gnu keeps its libgcc-based defaults.
        let gnu = Target::parse("x86_64-pc-windows-gnu").unwrap();
        let out = lld_args(&env_for(&gnu), &s(&["x.o", "-w", "-o", "x.exe"])).unwrap();
        assert!(out.contains(&"-lgcc".into()) && !out.contains(&"-w".into()));
    }

    #[test]
    fn mingw_crt_objects_from_sysroot_or_self_contained() {
        // rust-std's self-contained layout: no sysroot copies, so both come
        // from <rust libdir>/self-contained, as for x86_64 and gnullvm.
        let crt = |env: &LinkEnv, args: &[&str]| {
            let out = lld_args(env, &s(args)).unwrap();
            let crts: Vec<String> = out
                .iter()
                .filter(|a| a.ends_with("crt2.o"))
                .cloned()
                .collect();
            if let Some(c) = crts.first() {
                // Startup code comes before the user's objects.
                assert!(out.iter().position(|a| a == c) < out.iter().position(|a| a == "x.o"));
            }
            crts
        };
        for triple in [
            "x86_64-pc-windows-gnu",
            "x86_64-pc-windows-gnullvm",
            "aarch64-pc-windows-gnullvm",
        ] {
            let t = Target::parse(triple).unwrap();
            let env = env_for(&t);
            assert_eq!(
                crt(&env, &["x.o", "-o", "x.exe"]),
                ["/rust/lib/self-contained/crt2.o"],
                "{triple}"
            );
            assert_eq!(
                crt(&env, &["-shared", "x.o", "-o", "x.dll"]),
                ["/rust/lib/self-contained/dllcrt2.o"],
                "{triple}"
            );
            assert!(crt(&env, &["-nostartfiles", "x.o", "-o", "x.exe"]).is_empty());
        }

        // The prepared sysroot's copies win (i686-pc-windows-gnu, whose
        // rust-std crt objects are x86_64), each one independently.
        let sr = std::env::temp_dir().join(format!("cp-mingw-crt-{}", std::process::id()));
        std::fs::create_dir_all(&sr).unwrap();
        std::fs::write(sr.join("crt2.o"), "").unwrap();
        let t = Target::parse("i686-pc-windows-gnu").unwrap();
        let mut env = env_for(&t);
        env.sysroot = Some(&sr);
        assert_eq!(
            crt(&env, &["x.o", "-o", "x.exe"]),
            [path(sr.join("crt2.o"))]
        );
        assert_eq!(
            crt(&env, &["-shared", "x.o", "-o", "x.dll"]),
            ["/rust/lib/self-contained/dllcrt2.o"]
        );
        std::fs::write(sr.join("dllcrt2.o"), "").unwrap();
        assert_eq!(
            crt(&env, &["-shared", "x.o", "-o", "x.dll"]),
            [path(sr.join("dllcrt2.o"))]
        );
        assert!(crt(&env, &["-nostdlib", "-shared", "x.o"]).is_empty());
        std::fs::remove_dir_all(&sr).unwrap();
    }

    #[test]
    fn finds_libraries_no_search_dir_has() {
        let dir = std::env::temp_dir().join(format!("cp-missing-libs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["libkernel32.a", "libfoo.dll.a", "bar.lib"] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        let d = dir.display().to_string();
        let args = s(&[
            "-L",
            &d,
            "-lkernel32",
            "-lfoo",
            "-l",
            "bar",
            "-ladvapi32",
            "-l:x.a",
            "-ladvapi32",
        ]);
        assert_eq!(missing_libs(&args), ["advapi32"]);
        assert_eq!(missing_libs(&s(&["-lbar"])), ["bar"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn illumos_link_lines() {
        let t = Target::parse("x86_64-unknown-illumos").unwrap();
        let sr = Path::new("/sr");
        // rustc's executable and cdylib links, abridged.
        let args = s(&[
            "-m64",
            "-std=c99",
            "x.o",
            "-Wl,-z,ignore",
            "-lsocket",
            "-latomic",
            "-lgcc_s",
            "-lc",
            "-lssp",
            "-o",
            "out",
            "-nodefaultlibs",
        ]);
        let out = lld_args(&env_for(&t), &args).unwrap();
        let pos = |a: &str| out.iter().position(|x| x == a).unwrap();
        assert!(pos("--as-needed") < pos("-lsocket") && pos("-lsocket") < pos("-lssp"));
        assert!(
            !out.iter()
                .any(|a| a == "ignore" || a == "-latomic" || a == "-std=c99")
        );
        assert!(out.contains(&"--dynamic-linker=/usr/lib/amd64/ld.so.1".into()));
        assert!(
            out.contains(&"--hash-style=sysv".into()) && out.contains(&"--eh-frame-hdr".into())
        );
        assert!(
            !out.iter()
                .any(|a| a == "-pie" || a.starts_with("--build-id"))
        );
        assert_eq!(out[2], path(sr.join("crt1.o")));
        assert!(pos(&path(sr.join("crtbegin.o"))) < pos("x.o"));

        let shared = [&args[..], &s(&["-shared"])].concat();
        let out = lld_args(&env_for(&t), &shared).unwrap();
        assert!(!out.contains(&path(sr.join("crt1.o"))));
        assert!(!out.iter().any(|a| a.starts_with("--dynamic-linker")));
        assert!(out.contains(&path(sr.join("crtbegin.o"))));

        let out = lld_args(&env_for(&t), &s(&["x.o", "-o", "out"])).unwrap();
        assert!(out.ends_with(&s(&["--as-needed", "-lgcc_s", "--no-as-needed", "-lc"])));
    }

    #[test]
    fn bsd_and_wasi_link_lines() {
        let fbsd = Target::parse("x86_64-unknown-freebsd.14").unwrap();
        let out = lld_args(&env_for(&fbsd), &s(&["x.o", "-lkvm", "-o", "out"])).unwrap();
        assert!(out.contains(&"--dynamic-linker=/libexec/ld-elf.so.1".into()));
        assert!(out.contains(&"/sr/Scrt1.o".into()) && out.contains(&"-lc".into()));
        assert!(out.contains(&"-lkvm".into()));

        let nbsd = Target::parse("x86_64-unknown-netbsd.10.1").unwrap();
        let sr = std::env::temp_dir().join(format!("cp-nbsd-link-{}", std::process::id()));
        std::fs::create_dir_all(&sr).unwrap();
        std::fs::write(sr.join("crtendS.o"), "").unwrap();
        let mut nbsd_env = env_for(&nbsd);
        nbsd_env.sysroot = Some(&sr);
        let out = lld_args(&nbsd_env, &s(&["x.o", "-o", "out"])).unwrap();
        assert!(out.contains(&"--dynamic-linker=/usr/libexec/ld.elf_so".into()));
        assert_eq!(out.last().unwrap(), &path(sr.join("crtendS.o")));
        std::fs::remove_dir_all(&sr).unwrap();

        let wasi = Target::parse("wasm32-wasip1").unwrap();
        let out = lld_args(&env_for(&wasi), &s(&["x.o", "-o", "out.wasm"])).unwrap();
        assert_eq!(&out[..2], &s(&["-flavor", "wasm"]));
        assert!(out.contains(&"/rust/lib/self-contained/crt1-command.o".into()));
        assert!(out.contains(&"-lc".into()));
        let out = lld_args(
            &env_for(&wasi),
            &s(&["-nostartfiles", "-nodefaultlibs", "x.o", "-o", "out.wasm"]),
        )
        .unwrap();
        assert!(!out.iter().any(|a| a.contains("crt1-command.o")));
        assert!(!out.contains(&"-lc".into()));

        // C++ on WASI links -lc++ before -lc and drops -lm/-lpthread.
        let mut wasi_cxx = env_for(&wasi);
        wasi_cxx.cxx = true;
        wasi_cxx.extra_lib_dirs = vec![PathBuf::from("/libcxx")];
        let out = lld_args(
            &wasi_cxx,
            &s(&["x.o", "-lm", "-lpthread", "-l", "m", "-o", "out.wasm"]),
        )
        .unwrap();
        let cxx_pos = out.iter().position(|a| a == "-lc++").unwrap();
        let c_pos = out.iter().position(|a| a == "-lc").unwrap();
        assert!(cxx_pos < c_pos, "{out:?}");
        assert!(out.contains(&"-L/libcxx".into()));
        assert!(!out.contains(&"-lm".into()));
        assert!(!out.contains(&"-lpthread".into()));
        assert!(!out.contains(&"-l".into()));

        // wasm32-wasip1-threads gets shared-memory flags unless relocatable or overridden.
        let threads = Target::parse("wasm32-wasip1-threads").unwrap();
        let out = lld_args(&env_for(&threads), &s(&["x.o", "-o", "out.wasm"])).unwrap();
        for flag in [
            "--import-memory",
            "--export-memory",
            "--shared-memory",
            "--max-memory=1073741824",
        ] {
            assert!(out.contains(&flag.into()), "missing {flag}: {out:?}");
        }
        let custom_max = lld_args(
            &env_for(&threads),
            &s(&["-Wl,--max-memory=67108864", "x.o", "-o", "out.wasm"]),
        )
        .unwrap();
        assert!(!custom_max.contains(&"--max-memory=1073741824".into()));
        assert!(custom_max.contains(&"--max-memory=67108864".into()));
        let reloc = lld_args(&env_for(&threads), &s(&["-r", "x.o", "-o", "out.o"])).unwrap();
        assert!(!reloc.contains(&"--shared-memory".into()));
    }

    #[test]
    fn musl_32bit_includes_libc_nonshared_even_with_nodefaultlibs_and_shared() {
        for spec in ["i686-unknown-linux-musl", "armv7-unknown-linux-musleabihf"] {
            let t = Target::parse(spec).unwrap();
            let env = env_for(&t);
            for args in [
                s(&["-nodefaultlibs", "-nostartfiles", "x.o", "-o", "out"]),
                s(&["-nodefaultlibs", "-shared", "x.o", "-o", "libx.so"]),
                s(&["x.o", "-o", "out"]),
            ] {
                let out = lld_args(&env, &args).unwrap();
                let x_pos = out.iter().position(|a| a == "x.o").unwrap();
                let ns_pos = out
                    .iter()
                    .position(|a| a == "/sr/libc_nonshared.a")
                    .unwrap();
                assert!(x_pos < ns_pos, "{spec}: {out:?}");
            }
            // Relocatable links (-r / --relocatable) do not pull libc_nonshared.a.
            let reloc = lld_args(&env, &s(&["-r", "-nostdlib", "x.o", "-o", "out.o"])).unwrap();
            assert!(!reloc.contains(&"/sr/libc_nonshared.a".into()));
        }
    }

    #[test]
    fn musl_links_dynamically_for_shared_objects_and_libgcc_s() {
        let t = Target::parse("aarch64-unknown-linux-musl").unwrap();
        let env = env_for(&t);
        let sc = "/rust/lib/self-contained";
        let dynamic_linker = |out: &[String]| out.iter().any(|a| a.starts_with("--dynamic-linker"));
        // rustc's links with -C target-feature=-crt-static.
        let so = s(&[
            "-shared",
            "-nodefaultlibs",
            "x.o",
            "-lgcc_s",
            "-lc",
            "-o",
            "libx.so",
        ]);
        let so = lld_args(&env, &so).unwrap();
        let exe = s(&["-pie", "-nodefaultlibs", "x.o", "-lgcc_s", "-lc", "-o", "x"]);
        let exe = lld_args(&env, &exe).unwrap();
        for out in [&so, &exe] {
            // The stub libc.so must come before self-contained's libc.a.
            let stub = out.iter().position(|a| a == "-L/sr").unwrap();
            let static_libc = out.iter().position(|a| *a == format!("-L{sc}")).unwrap();
            assert!(stub < static_libc, "{out:?}");
            // The unwinder links statically, so only libc is needed.
            assert!(!out.contains(&"-lgcc_s".into()), "{out:?}");
            assert!(out.contains(&format!("{sc}/libunwind.a")), "{out:?}");
        }
        assert!(
            exe.contains(&"--dynamic-linker=/lib/ld-musl-aarch64.so.1".into()),
            "{exe:?}"
        );
        assert!(exe.contains(&format!("{sc}/Scrt1.o")), "{exe:?}");
        assert!(
            !dynamic_linker(&so) && !so.iter().any(|a| a.ends_with("crt1.o")),
            "{so:?}"
        );
        // Links with crt-static, and C executables, stay static.
        let native = lld_args(&env, &s(&["-static", "x.o", "-lgcc_s"])).unwrap();
        assert!(!dynamic_linker(&native) && !native.contains(&"-lgcc_s".into()));
        assert!(native.contains(&format!("{sc}/libunwind.a")));
        let shadowed = lld_args(&env, &s(&["-static-pie", "-L/native", "-lunwind"])).unwrap();
        let unwind = shadowed.iter().position(|a| a == "-lunwind").unwrap();
        assert!(shadowed[unwind + 1..].contains(&format!("{sc}/libunwind.a")));
        for args in [
            s(&["-static-pie", "-nostartfiles", "x.o", "-lc", "-o", "x"]),
            s(&["x.o", "-o", "x"]),
        ] {
            let out = lld_args(&env, &args).unwrap();
            assert!(
                !out.contains(&"-L/sr".into()) && !dynamic_linker(&out),
                "{out:?}"
            );
        }
    }

    #[test]
    fn personality_fallback_is_only_for_default_library_links() {
        let dir = std::env::temp_dir().join(format!("cp-personality-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("libcompiler_builtins-test.rlib"), []).unwrap();
        for (spec, rustc_flag) in [
            ("x86_64-unknown-linux-gnu", "-nodefaultlibs"),
            ("x86_64-unknown-linux-musl", "-nodefaultlibs"),
            ("x86_64-unknown-freebsd", "-nodefaultlibs"),
            ("x86_64-unknown-illumos", "-nodefaultlibs"),
            ("aarch64-pc-windows-gnullvm", "-nolibc"),
        ] {
            let t = Target::parse(spec).unwrap();
            let mut env = env_for(&t);
            env.rust_libdir = &dir;
            let has_fallback = |args: &[&str]| {
                lld_args(&env, &s(args))
                    .unwrap()
                    .iter()
                    .any(|a| a.ends_with("libportable_personality.a"))
            };
            assert!(has_fallback(&["x.o"]), "{spec}");
            assert!(!has_fallback(&["x.o", rustc_flag]), "{spec}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keeps_supplied_latomic() {
        let dir = std::env::temp_dir().join(format!("cp-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("libatomic.a"), []).unwrap();
        for spec in [
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "x86_64-unknown-freebsd",
            "i686-pc-windows-gnu",
        ] {
            let t = Target::parse(spec).unwrap();
            let mut env = env_for(&t);
            let out =
                lld_args(&env, &s(&["x.o", "-L", dir.to_str().unwrap(), "-latomic"])).unwrap();
            assert!(out.contains(&"-latomic".into()), "{spec}: {out:?}");
            env.extra_lib_dirs.push(dir.clone());
            let out = lld_args(&env, &s(&["x.o", "-l", "atomic"])).unwrap();
            assert!(out.contains(&"atomic".into()), "{spec}: {out:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bsd_strips_latomic() {
        for spec in ["x86_64-unknown-freebsd.14", "x86_64-unknown-netbsd.10.1"] {
            let t = Target::parse(spec).unwrap();
            let out = lld_args(&env_for(&t), &s(&["x.o", "-latomic", "-o", "out"])).unwrap();
            assert!(!out.contains(&"-latomic".into()), "{spec}: {out:?}");
            // BSD does not receive Linux's --build-id=sha1.
            assert!(!out.iter().any(|a| a.starts_with("--build-id")));
        }
    }

    #[test]
    fn gcc_library_names_map_to_shipped_ones() {
        // snmalloc-sys and others name gcc's libstdc++; ELF links get libc++
        // in the same place, joined or split.
        let t = Target::parse("aarch64-unknown-linux-gnu").unwrap();
        let out = lld_args(
            &env_for(&t),
            &s(&["x.o", "-lstdc++", "y.o", "-l", "stdc++", "-lz", "-o", "out"]),
        )
        .unwrap();
        let user: Vec<&str> = out
            .iter()
            .map(String::as_str)
            .skip_while(|a| *a != "x.o")
            .take(4)
            .collect();
        assert_eq!(user, ["x.o", "-lc++", "y.o", "-lc++"]);
        assert!(!out.iter().any(|a| a.contains("stdc++")));

        // windows-gnu: MSYS2's libwinpthread is rust-mingw's libpthread, and
        // there is no libatomic.
        let t = Target::parse("x86_64-pc-windows-gnu").unwrap();
        let args = s(&["x.o", "-lwinpthread", "-latomic", "-lbcrypt", "-o", "x.exe"]);
        let out = lld_args(&env_for(&t), &args).unwrap();
        let pthread = out.iter().position(|a| a == "-lpthread").unwrap();
        assert!(pthread < out.iter().position(|a| a == "-lbcrypt").unwrap());
        assert!(!out.contains(&"-lwinpthread".into()) && !out.contains(&"-latomic".into()));
        // llvm-mingw has a real libwinpthread, so gnullvm keeps the name.
        let t = Target::parse("x86_64-pc-windows-gnullvm").unwrap();
        let out = lld_args(&env_for(&t), &args).unwrap();
        assert!(out.contains(&"-lwinpthread".into()));
    }

    #[test]
    fn explicit_dynamic_linker_overrides_default() {
        let targets = [
            (
                Target::parse("aarch64-unknown-linux-gnu.2.28").unwrap(),
                "--dynamic-linker=/lib/ld-linux-aarch64.so.1",
            ),
            (
                Target::parse("x86_64-unknown-freebsd.14").unwrap(),
                "--dynamic-linker=/libexec/ld-elf.so.1",
            ),
        ];
        let overrides: &[&[&str]] = &[
            &["-Wl,--dynamic-linker=/custom/ld.so", "x.o"],
            &["-Wl,--dynamic-linker,/custom/ld.so", "x.o"],
            &["-Wl,-dynamic-linker=/custom/ld.so", "x.o"],
            &["-Wl,-dynamic-linker,/custom/ld.so", "x.o"],
            &[
                "-Xlinker",
                "--dynamic-linker",
                "-Xlinker",
                "/custom/ld.so",
                "x.o",
            ],
            &["-Wl,--no-dynamic-linker", "x.o"],
            &["-Wl,-I/custom/ld.so", "x.o"],
            &["-Wl,-I,/custom/ld.so", "x.o"],
        ];
        for (t, default_flag) in &targets {
            let env = env_for(t);
            // Compile-only -I is stripped by is_driver_only and does NOT suppress the default.
            let with_inc = lld_args(&env, &s(&["-I/some/include", "x.o"])).unwrap();
            assert!(with_inc.contains(&(*default_flag).into()));
            for ov in overrides {
                let out = lld_args(&env, &s(ov)).unwrap();
                assert!(
                    !out.contains(&(*default_flag).into()),
                    "{t} with {ov:?} kept default dynamic linker: {out:?}"
                );
            }
        }
    }

    #[test]
    fn riscv64gc_lto_target_abi_flag() {
        let rv = Target::parse("riscv64gc-unknown-linux-gnu.2.29").unwrap();
        let env = env_for(&rv);
        let out = lld_args(&env, &s(&["x.o", "-o", "out"])).unwrap();
        assert!(out.contains(&"--plugin-opt=-target-abi=lp64d".into()));

        // User-specified target-abi suppresses the default.
        let custom = lld_args(
            &env,
            &s(&["-Wl,--plugin-opt=-target-abi=lp64", "x.o", "-o", "out"]),
        )
        .unwrap();
        assert!(!custom.contains(&"--plugin-opt=-target-abi=lp64d".into()));
        assert!(custom.contains(&"--plugin-opt=-target-abi=lp64".into()));

        // Relocatable links suppress it.
        for flag in ["-r", "--relocatable"] {
            let reloc = lld_args(&env, &s(&[flag, "x.o", "-o", "out.o"])).unwrap();
            assert!(!reloc.contains(&"--plugin-opt=-target-abi=lp64d".into()));
        }

        // Non-RISC-V targets do not get it.
        let arm = Target::parse("aarch64-unknown-linux-gnu.2.28").unwrap();
        let out = lld_args(&env_for(&arm), &s(&["x.o", "-o", "out"])).unwrap();
        assert!(!out.iter().any(|a| a.contains("target-abi")));
    }

    #[test]
    fn deterministic_link_flags_and_overrides() {
        // Linux ELF (glibc + musl): --build-id=sha1 unless overridden or -r.
        for spec in ["x86_64-unknown-linux-gnu.2.28", "x86_64-unknown-linux-musl"] {
            let t = Target::parse(spec).unwrap();
            let env = env_for(&t);
            let out = lld_args(&env, &s(&["x.o", "-o", "out"])).unwrap();
            assert!(out.contains(&"--build-id=sha1".into()), "{spec}: {out:?}");
            for suppress in [
                s(&["-Wl,--build-id=none", "x.o"]),
                s(&["-Wl,--build-id", "x.o"]),
                s(&["-r", "x.o"]),
                s(&["--relocatable", "x.o"]),
            ] {
                let out = lld_args(&env, &suppress).unwrap();
                assert!(
                    !out.contains(&"--build-id=sha1".into()),
                    "{spec} with {suppress:?}: {out:?}"
                );
            }
        }

        // ELF executables get --eh-frame-hdr once, as gcc adds it; -r does not.
        for spec in [
            "x86_64-unknown-linux-gnu.2.28",
            "x86_64-unknown-linux-musl",
            "x86_64-unknown-freebsd",
        ] {
            let t = Target::parse(spec).unwrap();
            let env = env_for(&t);
            for args in [s(&["x.o", "-o", "out"]), s(&["-Wl,--eh-frame-hdr", "x.o"])] {
                let out = lld_args(&env, &args).unwrap();
                let n = out.iter().filter(|a| *a == "--eh-frame-hdr").count();
                assert_eq!(n, 1, "{spec} {args:?}: {out:?}");
            }
            let reloc = lld_args(&env, &s(&["-r", "x.o"])).unwrap();
            assert!(
                !reloc.contains(&"--eh-frame-hdr".into()),
                "{spec}: {reloc:?}"
            );
        }
        let mingw = lld_args(
            &env_for(&Target::parse("x86_64-pc-windows-gnullvm").unwrap()),
            &s(&["x.o"]),
        )
        .unwrap();
        assert!(!mingw.contains(&"--eh-frame-hdr".into()));

        // MinGW: --no-insert-timestamp unless overridden or -r.
        let mingw = Target::parse("x86_64-pc-windows-gnullvm").unwrap();
        let env = env_for(&mingw);
        let out = lld_args(&env, &s(&["x.o", "-o", "x.exe"])).unwrap();
        assert!(out.contains(&"--no-insert-timestamp".into()));
        assert_eq!(&out[..4], &s(&["-flavor", "gnu", "-m", "i386pep"]));
        let with_ts = lld_args(&env, &s(&["-Wl,--insert-timestamp", "x.o"])).unwrap();
        assert!(!with_ts.contains(&"--no-insert-timestamp".into()));
        assert!(with_ts.contains(&"--insert-timestamp".into()));
        let explicit_no_ts = lld_args(&env, &s(&["-Wl,--no-insert-timestamp", "x.o"])).unwrap();
        assert_eq!(
            explicit_no_ts
                .iter()
                .filter(|a| *a == "--no-insert-timestamp")
                .count(),
            1
        );
        for flag in ["-r", "--relocatable"] {
            let reloc = lld_args(&env, &s(&[flag, "x.o"])).unwrap();
            assert!(!reloc.contains(&"--no-insert-timestamp".into()));
        }

        // macOS: -headerpad_max_install_names and -no_warn_duplicate_libraries.
        let darwin = Target::parse("aarch64-apple-darwin").unwrap();
        let env = env_for(&darwin);
        let out = lld_args(&env, &s(&["x.o", "-o", "out"])).unwrap();
        assert!(out.contains(&"-headerpad_max_install_names".into()));
        assert!(out.contains(&"-no_warn_duplicate_libraries".into()));
        let custom_pad = lld_args(&env, &s(&["-Wl,-headerpad,0x100", "x.o"])).unwrap();
        assert!(!custom_pad.contains(&"-headerpad_max_install_names".into()));
        assert!(custom_pad.contains(&"-no_warn_duplicate_libraries".into()));
        let explicit_max =
            lld_args(&env, &s(&["-Wl,-headerpad_max_install_names", "x.o"])).unwrap();
        assert_eq!(
            explicit_max
                .iter()
                .filter(|a| *a == "-headerpad_max_install_names")
                .count(),
            1
        );
        let reloc = lld_args(&env, &s(&["-r", "x.o"])).unwrap();
        assert!(!reloc.contains(&"-headerpad_max_install_names".into()));
        assert!(!reloc.contains(&"-no_warn_duplicate_libraries".into()));
    }

    #[test]
    fn lto_flags_preserved_and_driver_flto_stripped() {
        // GNU ELF and MinGW preserve -plugin-opt= / --thinlto-* / --lto-* and strip -flto*.
        for spec in [
            "aarch64-unknown-linux-gnu.2.28",
            "x86_64-pc-windows-gnullvm",
        ] {
            let t = Target::parse(spec).unwrap();
            let out = lld_args(
                &env_for(&t),
                &s(&[
                    "-flto",
                    "-flto=thin",
                    "-flto=full",
                    "-fno-lto",
                    "-Wl,-plugin-opt=O2,-plugin-opt=mcpu=generic",
                    "--plugin-opt=O3",
                    "-Wl,--thinlto-jobs=4,--thinlto-cache-dir=/tmp/lto",
                    "--lto-O2",
                    "-Wl,--lto-partitions=2",
                    "x.o",
                    "-o",
                    "out",
                ]),
            )
            .unwrap();
            for stripped in ["-flto", "-flto=thin", "-flto=full", "-fno-lto"] {
                assert!(!out.contains(&stripped.into()), "{spec} kept {stripped}");
            }
            for kept in [
                "-plugin-opt=O2",
                "-plugin-opt=mcpu=generic",
                "--plugin-opt=O3",
                "--thinlto-jobs=4",
                "--thinlto-cache-dir=/tmp/lto",
                "--lto-O2",
                "--lto-partitions=2",
            ] {
                assert!(out.contains(&kept.into()), "{spec} dropped {kept}: {out:?}");
            }
        }

        // Darwin strips -flto*, preserves native ld64.lld LTO flags, and translates
        // rustc's GNU-style -plugin-opt= flags into ld64.lld equivalents.
        let darwin = Target::parse("aarch64-apple-darwin").unwrap();
        let out = lld_args(
            &env_for(&darwin),
            &s(&[
                "-flto=thin",
                "-flto=full",
                "-Wl,-plugin-opt=O3,-plugin-opt=mcpu=apple-m1",
                "-Wl,-plugin-opt=jobs=4,-plugin-opt=cache-dir=/tmp/c,-plugin-opt=cache-policy=prune_after=1h",
                "-Wl,-plugin-opt=emit-llvm,-plugin-opt=-inline-threshold=100",
                "--plugin-opt=O1",
                "-Wl,--thinlto-jobs=2,--lto-CGO2",
                "x.o",
                "-o",
                "out",
            ]),
        )
        .unwrap();
        assert!(!out.iter().any(|a| a.starts_with("-flto")));
        assert!(!out.iter().any(|a| a.contains("plugin-opt")));
        for kept in [
            "--lto-O3",
            "--lto-O1",
            "--lto-emit-llvm",
            "--thinlto-jobs=4",
            "--thinlto-cache-policy=prune_after=1h",
            "--thinlto-jobs=2",
            "--lto-CGO2",
        ] {
            assert!(out.contains(&kept.into()), "darwin missing {kept}: {out:?}");
        }
        assert!(out.windows(2).any(|w| w == ["-mcpu", "apple-m1"]));
        assert!(out.windows(2).any(|w| w == ["-cache_path_lto", "/tmp/c"]));
        assert!(
            out.windows(2)
                .any(|w| w == ["-mllvm", "-inline-threshold=100"])
        );
    }
}
