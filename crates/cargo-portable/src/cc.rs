//! The `cc`/`c++` driver. Link lines go to `rust-lld`; anything that
//! compiles goes to clang with the header pack's include directories.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result};
use cross_sysroot::clang::Clang;
use cross_sysroot::toolchain::Probe;
use cross_sysroot::{Libc, Target, Toolchain};

use crate::link::{self, LinkEnv};
use crate::wrapper::Config;

const SOURCE_EXTS: &[&str] = &[
    "c", "cc", "cpp", "cxx", "c++", "C", "m", "mm", "s", "S", "asm", "i", "ii",
];

/// Whether this invocation only compiles, preprocesses or queries, so clang
/// handles all of it.
fn is_compile_only(args: &[String]) -> bool {
    // Let the compiler diagnose a missing input without preparing a linker.
    if args.is_empty() {
        return true;
    }
    // `-v` with inputs, as in CMake's ABI check, still links.
    let inputs = args.iter().any(|a| a == "-" || !a.starts_with('-'));
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-c" | "-E"
                | "-S"
                | "-M"
                | "-MM"
                | "-fsyntax-only"
                | "--version"
                | "-dumpmachine"
                | "-dumpversion"
        ) || (!inputs && matches!(a.as_str(), "-v" | "-###"))
            || a.starts_with("-print-")
            || a.starts_with("--print-")
    })
}

/// Compile options whose value is the next argument.
fn takes_compile_value(a: &str) -> bool {
    matches!(
        a,
        "-x" | "-I"
            | "-Xclang"
            | "-D"
            | "-U"
            | "-F"
            | "-include"
            | "-imacros"
            | "-isystem"
            | "-iquote"
            | "-idirafter"
            | "-iframework"
            | "-isysroot"
            | "-MF"
            | "-MT"
            | "-MQ"
            | "-arch"
    )
}

/// Link options whose value is the next argument.
fn takes_link_value(a: &str) -> bool {
    matches!(
        a,
        "-o" | "-Xlinker"
            | "-u"
            | "-L"
            | "-l"
            | "-framework"
            | "-weak_framework"
            | "-reexport_framework"
            | "-rpath"
            | "-install_name"
            | "-e"
            | "-T"
            | "-z"
            | "-soname"
            | "-exported_symbols_list"
    )
}

/// Options whose value is the next argument.
fn takes_value(a: &str) -> bool {
    a == "-target" || a == "--target" || takes_compile_value(a) || takes_link_value(a)
}

/// `args` without any `--target`: ours names the target, and cc-rs's can
/// differ (it passes `arm-unknown-linux-gnueabihf` for armv7).
fn without_target(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-target" || a == "--target" {
            it.next();
        } else if !a.starts_with("--target=") {
            out.push(a.clone());
        }
    }
    out
}

/// Whether an argument only matters when linking.
fn is_link_only(a: &str) -> bool {
    a.starts_with("-l")
        || a.starts_with("-L")
        || a.starts_with("-o")
        || a.starts_with("-Wl,")
        || a.starts_with("--plugin-opt=")
        || a.starts_with("-plugin-opt=")
        || a.starts_with("--thinlto-")
        || a.starts_with("--lto-")
        || matches!(
            a,
            "-shared"
                | "-static"
                | "-static-pie"
                | "-pie"
                | "-no-pie"
                | "-rdynamic"
                | "-dynamiclib"
                | "-nostdlib"
                | "-nodefaultlibs"
                | "-nostartfiles"
        )
        || (!a.starts_with('-')
            && [".o", ".obj", ".a", ".lib", ".so", ".dylib", ".tbd"]
                .iter()
                .any(|e| a.ends_with(e) || a.contains(".so.")))
}

#[derive(Default)]
struct OneStep<'a> {
    // Argument index and the language in force at that position.
    sources: Vec<(usize, Option<&'a str>)>,
    compile: Vec<&'a str>,
    deps: Dependencies<'a>,
}

#[derive(Default)]
struct Dependencies<'a> {
    enabled: bool,
    explicit_file: bool,
    explicit_target: bool,
    output: Option<&'a str>,
}

impl Dependencies<'_> {
    // Clang normally derives both defaults from -o. Our -c command instead
    // names a temporary object, so restore the original driver's defaults.
    fn add_defaults(&self, cmd: &mut Command, source: &str) {
        if !self.enabled {
            return;
        }
        let target = match self.output {
            Some(output) => Path::new(output).to_owned(),
            None => {
                Path::new(Path::new(source).file_name().unwrap_or_default()).with_extension("o")
            }
        };
        if !self.explicit_file {
            cmd.arg("-MF").arg(target.with_extension("d"));
        }
        if !self.explicit_target {
            cmd.arg("-MQ").arg(target);
        }
    }
}

/// Split `cc x.c ... -o x` into inputs and their common compile flags.
/// Unlike other flags, `-x` applies only to subsequent inputs until reset.
fn one_step(args: &[String]) -> OneStep<'_> {
    let mut out = OneStep::default();
    let mut language = None;
    let mut it = args.iter().map(String::as_str).enumerate();
    while let Some((i, a)) = it.next() {
        out.deps.enabled |= matches!(a, "-MD" | "-MMD");
        out.deps.explicit_file |= a.starts_with("-MF");
        out.deps.explicit_target |= a.starts_with("-MT") || a.starts_with("-MQ");
        if let Some(output) = a.strip_prefix("-o") {
            out.deps.output = if output.is_empty() {
                it.next().map(|(_, v)| v)
            } else {
                Some(output)
            };
        } else if let Some(lang) = a.strip_prefix("-x") {
            language = if lang.is_empty() {
                it.next().map(|(_, v)| v)
            } else {
                Some(lang)
            }
            .filter(|&v| v != "none");
        } else if a == "-target" || a == "--target" || takes_link_value(a) {
            it.next();
        } else if takes_compile_value(a) {
            out.compile.push(a);
            out.compile.extend(it.next().map(|(_, v)| v));
        } else if a == "-"
            || (!a.starts_with('-')
                && (language.is_some()
                    || Path::new(a)
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| SOURCE_EXTS.contains(&e))))
        {
            out.sources.push((i, language));
        } else if !a.starts_with("--target=") && !is_link_only(a) {
            out.compile.push(a);
        }
    }
    out
}

/// CMake can add the host's /usr/include as a system directory. Search it
/// after the target headers so features.h cannot override the glibc pin.
fn defer_host_headers(args: &mut [String]) {
    let mut it = args.iter_mut();
    while let Some(a) = it.next() {
        if a == "-isystem" {
            if it
                .next()
                .is_some_and(|p| Path::new(p) == Path::new("/usr/include"))
            {
                *a = "-idirafter".into();
            }
        } else if takes_value(a) {
            it.next();
        } else if a
            .strip_prefix("-isystem")
            .is_some_and(|p| Path::new(p) == Path::new("/usr/include"))
        {
            *a = "-idirafter/usr/include".into();
        }
    }
}

/// CMake repeats CFLAGS even on commands that only link objects.
fn link_args(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            _ if takes_link_value(&a) => {
                out.push(a);
                out.extend(it.next());
            }
            "-x" | "-I" | "-D" | "-U" | "-include" | "-imacros" | "-isystem" | "-iquote"
            | "-idirafter" | "-iframework" | "-MF" | "-MT" | "-MQ" | "-Xclang" => {
                it.next();
            }
            "-MD" | "-MMD" | "-MP" => {}
            _ if a.starts_with("-x")
                || a.starts_with("-MF")
                || a.starts_with("-MQ")
                || a.starts_with("-MT")
                || a.starts_with("-idirafter")
                || a.starts_with("-isystem") => {}
            _ => out.push(a),
        }
    }
    out
}

/// Use Clang's native CL frontend for cc-rs and CMake. Pass our GNU-only
/// SDK flags through /clang: without reinterpreting the caller's CL flags.
pub fn run_clang_cl(config: &Config, args: Vec<OsString>) -> Result<ExitCode> {
    let clang = config.clang()?;
    let mut cmd = clang.command();
    cmd.arg("--driver-mode=cl");
    if let Some(prefix) = &config.native_prefix {
        cmd.arg("/external:I").arg(prefix.join("include"));
    }
    for flag in clang.target_flags(&config.target, None)? {
        if flag.starts_with("--") {
            cmd.arg(flag);
        } else {
            cmd.arg(format!("/clang:{flag}"));
        }
    }
    // Keep the GNU driver's default C++ exception support. Explicit CL
    // options from the build script take precedence over these defaults.
    cmd.arg("/EHsc");
    cmd.arg(if link::msvc_static_crt(&[]) {
        "/MT"
    } else {
        "/MD"
    });
    for arg in args {
        if let Some(flag) = arg.to_str()
            && (flag.starts_with("-std=") || flag.starts_with("-march="))
        {
            cmd.arg(format!("/clang:{flag}"));
        } else {
            cmd.arg(arg);
        }
    }
    crate::run_child(&mut cmd, false)
}

// Clang would warn about an unused -stdlib with our explicit include paths.
fn take_stdlib(args: &mut Vec<String>) -> Option<String> {
    let mut stdlib = None;
    let mut value = false;
    args.retain(|a| {
        if value {
            value = false;
            return true;
        }
        value = takes_value(a);
        if let Some(name) = a.strip_prefix("-stdlib=") {
            stdlib = Some(name.to_owned());
            return false;
        }
        true
    });
    stdlib
}

struct CompileSettings<'a> {
    target: &'a Target,
    android_root: Option<&'a Path>,
    sdkroot: Option<&'a Path>,
    native_prefix: Option<&'a Path>,
    libstdcxx: Option<&'a crate::Libstdcxx>,
}

impl Config {
    fn compile_settings(&self) -> CompileSettings<'_> {
        CompileSettings {
            target: &self.target,
            android_root: self.sysroot.as_deref().filter(|_| self.portable_android),
            sdkroot: self.sdkroot.as_deref(),
            native_prefix: self.native_prefix.as_deref(),
            libstdcxx: self.libstdcxx.as_ref(),
        }
    }
}

pub fn standalone(
    tc: Option<&Toolchain>,
    target: &Target,
    args: Vec<OsString>,
    cxx: bool,
    prefix: Option<&Path>,
    replace_process: bool,
) -> Result<ExitCode> {
    let mut args = link::expand_response_files(args)?;
    let mut libstdcxx = crate::Libstdcxx::from_env(target)?;
    let native_prefix = prefix.map(crate::resolve_native_prefix).transpose()?;
    normalize(target, &mut args, cxx, &mut libstdcxx)?;
    let rust = tc.map(Probe::from);
    if is_compile_only(&args) {
        match target.libc {
            Libc::Glibc(_) => cross_sysroot::glibc::check_version(target)?,
            Libc::Bsd(..) => cross_sysroot::bsd::check_target(target)?,
            _ => {}
        }
        let sdkroot = crate::wrapper::sdkroot(target);
        let android_root = match target.libc {
            Libc::Android(api) if cross_sysroot::android::portable()? => {
                Some(cross_sysroot::android::portable_root(target, api)?)
            }
            _ => None,
        };
        let settings = CompileSettings {
            target,
            android_root: android_root.as_deref(),
            sdkroot: sdkroot.as_deref(),
            native_prefix: native_prefix.as_deref(),
            libstdcxx: libstdcxx.as_ref(),
        };
        let clang = cross_sysroot::clang::for_driver(target, rust.as_ref(), crate::warn_fallback)?;
        return compile(&settings, &clang, &args, cxx, replace_process);
    }
    let rust = match rust {
        Some(rust) => rust,
        None => Toolchain::detect_with_llvm()?,
    };
    let tc = rust.toolchain();
    let mut config = Config::new(tc, &cross_sysroot::prepare(tc, target)?, None);
    config.libstdcxx = libstdcxx;
    config.native_prefix = native_prefix;
    drive_link(&config, args, cxx, || {
        cross_sysroot::clang::for_driver(target, Some(&rust), crate::warn_fallback)
    })
}

pub fn run(
    mut config: Config,
    args: Vec<OsString>,
    cxx: bool,
    replace_process: bool,
) -> Result<ExitCode> {
    let mut args = link::expand_response_files(args)?;
    normalize(&config.target, &mut args, cxx, &mut config.libstdcxx)?;
    if is_compile_only(&args) {
        return compile(
            &config.compile_settings(),
            &config.clang()?,
            &args,
            cxx,
            replace_process,
        );
    }
    drive_link(&config, args, cxx, || config.clang())
}

fn normalize(
    target: &Target,
    args: &mut Vec<String>,
    cxx: bool,
    libstdcxx: &mut Option<crate::Libstdcxx>,
) -> Result<()> {
    if matches!(target.libc, Libc::Android(_)) {
        anyhow::ensure!(!cxx, "Android support is limited to Rust and C");
        return Ok(());
    }
    match take_stdlib(args).as_deref() {
        Some("libstdc++") if libstdcxx.is_none() => {
            *libstdcxx = Some(crate::Libstdcxx::automatic(target)?);
        }
        Some("libc++") if libstdcxx.is_some() => {
            anyhow::bail!("-stdlib=libc++ conflicts with CARGO_PORTABLE_GXX");
        }
        None | Some("libc++" | "libstdc++" | "platform") => {}
        Some(name) => anyhow::bail!("unsupported C++ standard library: {name}"),
    }
    if target.libc == Libc::Darwin {
        // The target triple already includes the pin, environment or arch default.
        // cc-rs can also pass its own, conflicting default (10.7 on Intel).
        args.retain(|a| {
            !a.starts_with("-mmacosx-version-min=") && !a.starts_with("-mmacos-version-min=")
        });
    }
    if matches!(target.libc, Libc::Glibc(_) | Libc::Musl) {
        defer_host_headers(args);
    }
    Ok(())
}

fn compile(
    settings: &CompileSettings<'_>,
    clang: &Clang,
    args: &[String],
    cxx: bool,
    replace_process: bool,
) -> Result<ExitCode> {
    let mut cmd = compile_command(settings, clang, cxx)?;
    cmd.args(msvc_runtime(settings.target, args));
    cmd.args(without_target(args));
    exec_compile(cmd, settings, replace_process)
}

fn drive_link(
    config: &Config,
    mut args: Vec<String>,
    cxx: bool,
    resolve: impl Fn() -> Result<Clang>,
) -> Result<ExitCode> {
    // Object-only links may need neither libc++ nor MinGW's dxguid.
    let resolved = std::cell::OnceCell::new();
    let compiler = || -> Result<&Clang> {
        if let Some(clang) = resolved.get() {
            return Ok(clang);
        }
        let clang = resolve()?;
        Ok(resolved.get_or_init(|| clang))
    };
    let settings = config.compile_settings();
    if matches!(config.target.libc, Libc::Android(_)) && !config.portable_android {
        // Keep the NDK driver in charge of CRT objects, unwind and page alignment.
        let mut cmd = compile_command(&settings, compiler()?, cxx)?;
        cmd.args(without_target(&args));
        for dir in config.native_lib_dirs() {
            cmd.arg("-L").arg(dir);
        }
        cmd.arg("-Wl,-z,defs");
        return crate::run_child(&mut cmd, false);
    }
    // Keep explicit -L options ahead of the prefix on every driver link.
    args.extend(
        config
            .native_lib_dirs()
            .map(|p| format!("-L{}", p.display())),
    );
    let OneStep {
        sources: srcs,
        compile,
        deps,
    } = one_step(&args);
    if srcs.is_empty() {
        return link(config, &link_args(args), cxx, compiler);
    }
    // `cc x.c -o x`, as autoconf and CMake's compiler checks run it: compile
    // each source to a temporary object, then link those with our linker.
    let clang = compiler()?;
    let tmp = std::env::temp_dir().join(format!(
        "cargo-portable-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp)?;
    let result = (|| {
        let mut objects = args.clone();
        for (n, &(i, _)) in srcs.iter().enumerate() {
            objects[i] = tmp.join(format!("{n}.o")).display().to_string();
        }
        // Preserve linker order regardless of which translation unit finishes first.
        let queue = std::sync::Mutex::new(srcs.iter());
        let failure = std::sync::OnceLock::new();
        let worker = || {
            while failure.get().is_none() {
                let Some(&(i, language)) = queue.lock().unwrap().next() else {
                    break;
                };
                let result = compile_command(&settings, clang, cxx).and_then(|mut cmd| {
                    cmd.args(msvc_runtime(settings.target, &args));
                    cmd.args(&compile);
                    deps.add_defaults(&mut cmd, &args[i]);
                    if let Some(lang) = language {
                        cmd.args(["-x", lang]);
                    }
                    cmd.args(["-c", &args[i], "-o", &objects[i]]);
                    exec_compile(cmd, &settings, false)
                });
                if !matches!(result, Ok(code) if code == ExitCode::SUCCESS) {
                    let _ = failure.set(result);
                }
            }
        };
        // A parent jobserver already schedules its own compiler invocations.
        // Multiple inputs may write the same depfile. Match Clang's input order.
        if srcs.len() == 1
            || deps.enabled
            || std::env::var_os("CARGO_MAKEFLAGS").is_some()
            || std::env::var_os("MAKEFLAGS").is_some()
            || args.iter().any(|a| {
                a == "-"
                    || a.starts_with("-MF")
                    || a.starts_with("-MJ")
                    || a.starts_with("-save-temps")
            })
        {
            worker();
        } else {
            let jobs = std::thread::available_parallelism().map_or(1, usize::from);
            std::thread::scope(|scope| {
                for _ in 1..jobs.min(srcs.len()) {
                    scope.spawn(worker);
                }
                worker();
            });
        }
        if let Some(result) = failure.into_inner() {
            return result;
        }
        link(config, &link_args(objects), cxx, compiler)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

/// Clang compiles for MSVC's static runtime (`/MT`) unless told otherwise,
/// but Rust links the DLL one (`/MD`) unless `+crt-static` is set, as
/// cc-rs does for MSVC's `cl.exe`. Callers that choose one themselves,
/// such as CMake with `--dependent-lib=`, keep theirs.
fn msvc_runtime(target: &Target, args: &[String]) -> Option<&'static str> {
    let chosen = args
        .iter()
        .any(|a| a.starts_with("-fms-runtime-lib") || a.starts_with("--dependent-lib="));
    (target.libc == Libc::Msvc && !chosen).then(|| {
        if link::msvc_static_crt(args) {
            "-fms-runtime-lib=static"
        } else {
            "-fms-runtime-lib=dll"
        }
    })
}

/// The `lld-link` wrapper for MSVC targets (`CARGO_TARGET_<T>_LINKER`):
/// rustc's link.exe-style arguments go to `rust-lld -flavor link`, with the
/// SDK's library directories after its own. Response files pass through, as
/// lld-link reads rustc's UTF-16 ones itself.
pub fn run_lld_link(config: &Config, args: Vec<OsString>) -> Result<ExitCode> {
    let rust_libdir = config.target_libdir();
    let env = LinkEnv {
        target: &config.target,
        sysroot: config.sysroot.as_deref(),
        sdkroot: None,
        rust_libdir: &rust_libdir,
        extra_lib_dirs: Vec::new(),
        late_lib_dirs: Vec::new(),
        cxx: false,
        libstdcxx: None,
    };
    // rustc passes `-flavor link` itself, taking `lld-link` for rust-lld.
    let rest = match args.as_slice() {
        [f, l, rest @ ..] if f == "-flavor" && l == "link" => rest,
        _ => &args[..],
    };
    let mut cmd = cross_sysroot::toolchain::lld_command(&config.rust_lld);
    cmd.args(["-flavor", "link"])
        .args(rest)
        .args(
            config
                .native_lib_dirs()
                .map(|p| format!("/libpath:{}", p.display())),
        )
        // LNK4099: Microsoft's static runtime names PDBs it does not ship.
        .args(["/Brepro", "/ignore:4099"])
        .args(link::msvc_libpaths(&env)?);
    if std::env::var_os("CARGO_PORTABLE_VERBOSE").is_some_and(|v| !v.is_empty()) {
        let rendered: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        eprintln!(
            "cargo-portable: {} {}",
            Path::new(cmd.get_program()).display(),
            rendered.join(" ")
        );
    }
    exec_lld(cmd, config)
}

/// A clang command for the target. With a macOS SDK from `SDKROOT`, the
/// SDK's frameworks and its own headers (such as `libDER`, which
/// `Security.h` includes) come after the header pack's.
fn compile_command(config: &CompileSettings<'_>, clang: &Clang, cxx: bool) -> Result<Command> {
    if let Some(sdk) = config.sdkroot
        && !sdk.is_dir()
    {
        anyhow::bail!(
            "SDKROOT={} is not a directory. {MACOS_SDK_HINT}",
            sdk.display()
        );
    }
    let mut cmd = if matches!(config.target.libc, Libc::Android(_)) {
        let mut cmd = clang.command();
        if let Some(root) = config.android_root {
            cmd.args(cross_sysroot::android::portable_flags(config.target, root));
        } else {
            cmd.arg(format!("--target={}", config.target.clang_triple()));
        }
        cmd
    } else {
        clang.compile_command(config.target, cxx && config.libstdcxx.is_none())?
    };
    if cxx && let Some(lib) = config.libstdcxx {
        cmd.arg("-nostdinc++");
        for dir in &lib.includes {
            cmd.arg("-isystem").arg(dir);
        }
    }
    if let Some(prefix) = config.native_prefix {
        cmd.arg("-isystem").arg(prefix.join("include"));
    }
    if let Some(sdk) = config.sdkroot {
        cmd.arg("-iframework")
            .arg(sdk.join("System/Library/Frameworks"))
            .arg("-idirafter")
            .arg(sdk.join("usr/include"));
    }
    Ok(cmd)
}

/// Whether a linker argument list references `libc++` or `libc++abi`.
fn requests_libcxx(args: &[String]) -> bool {
    let mut it = args.iter().map(String::as_str);
    while let Some(a) = it.next() {
        if matches!(a, "-lc++" | "-lc++abi") {
            return true;
        }
        if a == "-l" && matches!(it.next(), Some("c++" | "c++abi")) {
            return true;
        }
    }
    false
}

/// WASIp2 commands need a component, not a core module with unresolved WASI imports.
fn component_linker(config: &Config) -> Option<Command> {
    let wcld_name = if cfg!(windows) {
        "wasm-component-ld.exe"
    } else {
        "wasm-component-ld"
    };
    let wcld = config.rust_lld.with_file_name(wcld_name);
    (config.target.triple == "wasm32-wasip2" && wcld.is_file()).then(|| {
        let mut c = cross_sysroot::toolchain::lld_command(&wcld);
        if let Some(gcc_ld) = config
            .rust_lld
            .parent()
            .map(|d| d.join("gcc-ld"))
            .filter(|d| d.is_dir())
        {
            let mut paths = vec![gcc_ld];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                c.env("PATH", joined);
            }
        }
        c
    })
}

/// Insert `-L <libcxx_dir>` when C++ is linked while keeping `@rsp` files intact.
fn build_wasm_ld_command(config: &Config, args: &[OsString], libcxx_dir: Option<&Path>) -> Command {
    let has_flavor = args.len() >= 2 && args[0] == "-flavor" && args[1] == "wasm";
    let rest = if has_flavor { &args[2..] } else { args };
    let mut cmd = if let Some(mut c) = component_linker(config) {
        if has_flavor {
            c.args(["-flavor", "wasm"]);
        }
        c
    } else {
        let mut c = cross_sysroot::toolchain::lld_command(&config.rust_lld);
        c.args(["-flavor", "wasm"]);
        c
    };

    if let Some(dir) = libcxx_dir {
        cmd.arg("-L").arg(dir);
    }
    cmd.args(rest);
    for dir in config.native_lib_dirs() {
        cmd.arg("-L").arg(dir);
    }
    cmd
}

/// The `wasm-ld` wrapper for WASI targets (`CARGO_TARGET_WASM32_WASIP*_LINKER`).
/// Pure Rust and C-only links pass straight through to `rust-lld` (or
/// `wasm-component-ld` on `wasm32-wasip2`) without touching clang; links that
/// reference `-lc++` or `-lc++abi` lazily build and prepend `-L <libcxx_dir>`.
pub fn run_wasm_ld(config: &Config, args: Vec<OsString>) -> Result<ExitCode> {
    let expanded = link::expand_response_files(args.clone())?;
    let libcxx_dir = if requests_libcxx(&expanded) {
        let clang = config.clang()?;
        Some(cross_sysroot::libcxx::prepare(&clang, &config.target)?)
    } else {
        None
    };
    let mut cmd = build_wasm_ld_command(config, &args, libcxx_dir.as_deref());
    if std::env::var_os("CARGO_PORTABLE_VERBOSE").is_some_and(|v| !v.is_empty()) {
        let rendered: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        eprintln!(
            "cargo-portable: {} {}",
            Path::new(cmd.get_program()).display(),
            rendered.join(" ")
        );
    }
    crate::run_child(&mut cmd, false)
}

fn link<'a>(
    config: &Config,
    args: &[String],
    cxx: bool,
    compiler: impl Fn() -> Result<&'a Clang>,
) -> Result<ExitCode> {
    let mut extra_lib_dirs = Vec::new();
    // ELF links default to libc++ even when build scripts request -lstdc++.
    let elf = config.target.is_elf();
    let stdcxx = args.iter().any(|a| a == "-lstdc++")
        || args.windows(2).any(|w| w[0] == "-l" && w[1] == "stdc++");
    // MSVC targets link Microsoft's C++ library, which the objects name.
    let msvc = config.target.libc == Libc::Msvc;
    let libcxx = requests_libcxx(args);
    anyhow::ensure!(
        !config.portable_android || !(libcxx || stdcxx),
        "Android support is limited to Rust and C"
    );
    if config.libstdcxx.is_some() && libcxx {
        anyhow::bail!("cannot mix libc++ and libstdc++ in one link");
    }
    if !msvc && config.libstdcxx.is_none() && (libcxx || cxx || (elf && stdcxx)) {
        extra_lib_dirs.push(cross_sysroot::libcxx::prepare(compiler()?, &config.target)?);
    }
    let rust_libdir = config.target_libdir();
    let mut env = LinkEnv {
        target: &config.target,
        sysroot: config.sysroot.as_deref(),
        sdkroot: config.sdkroot.as_deref(),
        rust_libdir: &rust_libdir,
        extra_lib_dirs,
        late_lib_dirs: Vec::new(),
        cxx,
        libstdcxx: config.libstdcxx.as_ref().map(|lib| lib.archive.as_path()),
    };
    let mut lld_args = link::lld_args(&env, args)?;
    // rust-mingw ships only the import libraries Rust's standard library
    // needs; generate the others the link names from mingw-w64's definitions.
    if config.target.libc == Libc::Mingw {
        for name in link::missing_libs(&lld_args) {
            if name == "dxguid" {
                env.late_lib_dirs
                    .push(cross_sysroot::mingw_dxguid(compiler()?, &config.target)?);
            } else if let Some(dir) =
                cross_sysroot::mingw_import_lib(&config.rust_lld, &config.target, &name)?
            {
                env.late_lib_dirs.push(dir);
            }
        }
        if !env.late_lib_dirs.is_empty() {
            lld_args = link::lld_args(&env, args)?;
        }
    }
    let mingw = config.target.libc == Libc::Mingw;
    let (linker, note) = link::select_linker(&config.target, args);
    if let Some(note) = note {
        eprintln!("cargo-portable: note: {note}");
    }
    // mold and wild take the GNU ld arguments rust-lld gets after
    // `-flavor gnu`; wild also needs the emulation, or it assumes the host's.
    // `head` counts the arguments that must stay on the command line.
    let (mut cmd, lld_args, head) = match linker {
        link::Linker::RustLld => {
            // `-flavor` and MinGW's `-m` must stay on the command line,
            // where lld looks for them.
            let head = if mingw { 4 } else { 2 };
            let cmd = if config.target.libc == Libc::Wasi && !link::is_relocatable(&lld_args) {
                component_linker(config)
            } else {
                None
            }
            .unwrap_or_else(|| cross_sysroot::toolchain::lld_command(&config.rust_lld));
            (cmd, lld_args, head)
        }
        link::Linker::Mold(program) => (Command::new(program), lld_args[2..].to_vec(), 0),
        link::Linker::Wild(program, emulation) => {
            let mut args = vec!["-m".to_string(), emulation.to_string()];
            args.extend_from_slice(&lld_args[2..]);
            (Command::new(program), args, 2)
        }
    };
    if std::env::var_os("CARGO_PORTABLE_VERBOSE").is_some_and(|v| !v.is_empty()) {
        eprintln!(
            "cargo-portable: {} {}",
            Path::new(cmd.get_program()).display(),
            lld_args.join(" ")
        );
    }
    if lld_args.iter().map(|a| a.len() + 1).sum::<usize>() < 4096 {
        cmd.args(lld_args);
        return exec_lld(cmd, config);
    }
    // Windows limits a command line to 32K characters, which a link line
    // easily exceeds, so pass long ones in a response file.
    let (head, rest) = lld_args.split_at(head);
    cmd.args(head);
    // lld reads response files with Windows quoting on Windows hosts; ELF
    // can be told otherwise, and Mach-O always uses GNU quoting. mold and
    // wild always use GNU quoting.
    // lld-link always reads them with Windows quoting.
    let windows_quoting = msvc || (cfg!(windows) && mingw);
    if config.target.is_elf() && linker == link::Linker::RustLld {
        cmd.arg("--rsp-quoting=posix");
    }
    let rsp = std::env::temp_dir().join(format!(
        "cargo-portable-{}-{}.rsp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::write(&rsp, link::response_file(rest, windows_quoting))
        .with_context(|| format!("failed to write {}", rsp.display()))?;
    cmd.arg(format!("@{}", rsp.display()));
    let code = exec_lld(cmd, config);
    let _ = std::fs::remove_file(&rsp);
    code
}

/// Whether `rust-lld` stderr indicates an LLVM bitcode/LTO incompatibility
/// between clang and rustc's bundled LLVM.
fn is_lto_bitcode_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("bitcode")
        || stderr.contains("LLVM ERROR:")
        || stderr.contains("Invalid record")
        || stderr.contains("Unknown attribute kind")
        || stderr.contains("Malformed block")
}

fn is_macos_sdk_error(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        if let Some((_, symbol)) = line.split_once("undefined symbol: _") {
            // A framework stub can resolve even if it lacks a particular API.
            return [
                "CF", "kCF", "Sec", "kSec", "SC", "kSC", "IO", "kIO", "FSEvent", "NS", "OBJC_",
                "objc_", "OD", "kOD", "iconv", "CG", "kCG", "CT", "kCT", "Audio", "kAudio", "UT",
            ]
            .iter()
            .any(|prefix| symbol.starts_with(prefix));
        }
        line.contains("framework not found for -framework ")
            || line.ends_with("library not found for -lobjc")
    })
}

/// A static link for a glibc target, which fails first on `-lc`: the
/// sysroot has glibc's shared libraries only.
fn is_static_glibc_error(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let line = line.trim_end();
        line.ends_with("unable to find library -lc")
            || line.ends_with("unable to find library -lgcc_eh")
    })
}

/// Recognize framework headers and known gaps in the bundled system headers.
/// Missing project headers like config.h do not call for a different SDK.
fn missing_sdk_header(stderr: &str) -> Option<&str> {
    stderr.lines().find_map(|line| {
        // Clang inserts color resets between the severity and the quote.
        let message = line.split_once("fatal error: ")?.1;
        let header = message.split_once('\'')?.1;
        let (header, _) = header.split_once("' file not found")?;
        let (dir, _) = header.split_once('/')?;
        (matches!(header, "sys/syscall.h" | "mach/mach_vm.h")
            || dir.starts_with(|c: char| c.is_ascii_uppercase()))
        .then_some(header)
    })
}

/// Run `cmd`, passing its stderr through once it exits, and return its
/// status with that stderr.
fn run_capturing_stderr(mut cmd: Command) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    let mut child = cmd
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run {:?}", cmd.get_program()))?;
    let mut stderr = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        err.read_to_end(&mut stderr)?;
    }
    let status = child
        .wait()
        .with_context(|| format!("failed to wait on {:?}", cmd.get_program()))?;
    if !stderr.is_empty() {
        let _ = std::io::stderr().write_all(&stderr);
    }
    Ok((status, stderr))
}

const MACOS_SDK_HINT: &str = "Set SDKROOT to a full macOS SDK and retry. \
     To download one, run `cargo portable fetch-macos-sdk` and use the path it prints.";

/// With the generated macOS SDK, explain how to get missing SDK headers.
fn exec_compile(
    mut cmd: Command,
    config: &CompileSettings<'_>,
    replace_process: bool,
) -> Result<ExitCode> {
    if config.target.libc != Libc::Darwin || config.sdkroot.is_some() {
        return crate::run_child(&mut cmd, replace_process);
    }
    // Clang colors only diagnostics written to a terminal.
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        cmd.arg("-fcolor-diagnostics");
    }
    let (status, stderr) = run_capturing_stderr(cmd)?;
    if !status.success()
        && let Some(header) = missing_sdk_header(&String::from_utf8_lossy(&stderr))
    {
        eprintln!(
            "cargo-portable: note: the default macOS SDK does not include {header}. \
             {MACOS_SDK_HINT}"
        );
    }
    Ok(crate::child_exit_code(status.code()))
}

fn exec_lld(cmd: Command, config: &Config) -> Result<ExitCode> {
    let (status, stderr) = run_capturing_stderr(cmd)?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        if config.libstdcxx.is_some()
            && stderr.contains("undefined symbol")
            && stderr.contains("libstdc++.a")
        {
            eprintln!(
                "cargo-portable: note: the selected libstdc++.a may require newer glibc symbols. Set CARGO_PORTABLE_GXX to a toolchain built for {} or earlier.",
                config.target
            );
        }
        if is_lto_bitcode_error(&stderr) {
            eprintln!(
                "cargo-portable: note: LTO link failed while reading LLVM bitcode; \
                 ensure clang and rustc use compatible LLVM versions (or disable C/C++ -flto)"
            );
        }
        if config.target.libc == Libc::Darwin
            && config.sdkroot.is_none()
            && is_macos_sdk_error(&stderr)
        {
            eprintln!(
                "cargo-portable: note: the default macOS SDK provides libSystem and a subset of common framework APIs. \
                 {MACOS_SDK_HINT}"
            );
        }
        if matches!(config.target.libc, Libc::Glibc(_)) && is_static_glibc_error(&stderr) {
            eprintln!(
                "cargo-portable: note: glibc targets link glibc dynamically, and the generated glibc sysroot has no static libc. \
                 For a static binary, build for a musl target such as `{}`, which links statically by default.",
                config.target.triple.replacen("-gnu", "-musl", 1)
            );
        }
    }
    Ok(crate::child_exit_code(status.code()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn stdin_uses_the_target_linker_unless_compile_only() {
        let args = s(&["-x", "c", "-", "-lz", "-o", "app"]);
        assert!(!is_compile_only(&args));
        let step = one_step(&args);
        assert_eq!(step.sources, [(2, Some("c"))]);
        assert!(step.compile.is_empty());
        assert!(!is_compile_only(&s(&["-xc", "-", "-v"])));
        assert!(is_compile_only(&s(&["-x", "c", "-", "-E"])));
        assert!(is_compile_only(&s(&["-x", "c", "-", "-c"])));
        assert!(one_step(&s(&["main.o", "-o", "-"])).sources.is_empty());
    }

    #[test]
    fn onestep_separates_two_token_compile_and_link_flags() {
        let args = s(&[
            "main.c",
            "-I",
            "inc",
            "-D",
            "FOO=1",
            "-F",
            "/Frameworks",
            "-L",
            "/lib/dir",
            "-l",
            "m",
            "-framework",
            "Security",
            "-target",
            "wrong-triple",
            "--target=also-wrong",
            "-O2",
            "-o",
            "app",
        ]);
        let OneStep {
            sources, compile, ..
        } = one_step(&args);
        assert_eq!(sources, [(0, None)]);
        assert_eq!(
            compile,
            s(&["-I", "inc", "-D", "FOO=1", "-F", "/Frameworks", "-O2"])
        );

        let mut linked = args.clone();
        linked[0] = "0.o".into();
        let link = link_args(linked);
        assert!(!link.contains(&"-I".into()) && !link.contains(&"inc".into()));
        assert!(!link.contains(&"-D".into()) && !link.contains(&"FOO=1".into()));
        assert!(link.contains(&"-L".into()) && link.contains(&"/lib/dir".into()));
        assert!(link.contains(&"-l".into()) && link.contains(&"m".into()));
        assert!(link.contains(&"-framework".into()) && link.contains(&"Security".into()));
        assert!(link.contains(&"-F".into()) && link.contains(&"/Frameworks".into()));
    }

    #[test]
    fn cmake_object_link_drops_include_paths_but_keeps_linker_values() {
        let args = s(&[
            "-Xclang",
            "-fno-pch-timestamp",
            "-idirafter",
            "khronos",
            "src.c.o",
            "-Xlinker",
            "-x",
            "-o",
            "app",
        ]);
        assert!(one_step(&args).sources.is_empty());
        assert_eq!(
            link_args(args),
            s(&["src.c.o", "-Xlinker", "-x", "-o", "app"])
        );
    }

    #[test]
    fn gcc_queries_go_to_clang() {
        // libbpf's Makefile reads $(CC) -dumpmachine.
        for q in ["-dumpmachine", "-dumpversion", "-print-file-name=libc.so"] {
            assert!(is_compile_only(&s(&[q])), "{q}");
        }
        assert!(!is_compile_only(&s(&["x.o", "-o", "x"])));
    }

    #[test]
    fn requests_libcxx_handles_joined_and_split_flags() {
        assert!(requests_libcxx(&s(&["foo.o", "-lc++", "-lc"])));
        assert!(requests_libcxx(&s(&["foo.o", "-lc++abi"])));
        assert!(requests_libcxx(&s(&["foo.o", "-l", "c++", "-l", "c"])));
        assert!(requests_libcxx(&s(&["foo.o", "-l", "c++abi"])));
        assert!(!requests_libcxx(&s(&["foo.o", "-lc", "-l", "c", "-lm"])));
        assert!(!requests_libcxx(&s(&["foo.o", "-l"])));
    }

    #[test]
    fn build_wasm_ld_command_handles_flavor_libcxx_and_wasip2() {
        let dir = std::env::temp_dir().join(format!("cp-wasm-ld-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        let gcc_ld = bin.join("gcc-ld");
        std::fs::create_dir_all(&gcc_ld).unwrap();
        let rust_lld = bin.join("rust-lld");
        std::fs::write(&rust_lld, "").unwrap();

        let make_cfg = |spec: &str| Config {
            target: cross_sysroot::Target::parse(spec).unwrap(),
            portable_android: false,
            sysroot: None,
            native_prefix: None,
            libstdcxx: None,
            sdkroot: None,
            rust_sysroot: dir.clone(),
            rust_lld: rust_lld.clone(),
            clang: None,
            #[cfg(feature = "embedded-clang")]
            embedded: None,
        };
        let os = |v: &[&str]| -> Vec<OsString> { v.iter().map(OsString::from).collect() };
        let args_of = |cmd: &Command| -> Vec<String> {
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };

        // rustc-style invocation (leading -flavor wasm) without C++.
        let cfg1 = make_cfg("wasm32-wasip1");
        let cmd = build_wasm_ld_command(&cfg1, &os(&["-flavor", "wasm", "a.o", "-l", "c"]), None);
        assert_eq!(Path::new(cmd.get_program()), rust_lld);
        assert_eq!(args_of(&cmd), s(&["-flavor", "wasm", "a.o", "-l", "c"]));

        // rustc-style invocation with C++ inserts -L right after -flavor wasm.
        let libcxx = Path::new("/cache/libcxx");
        let cmd = build_wasm_ld_command(
            &cfg1,
            &os(&["-flavor", "wasm", "a.o", "-l", "c++"]),
            Some(libcxx),
        );
        assert_eq!(
            args_of(&cmd),
            s(&["-flavor", "wasm", "-L", "/cache/libcxx", "a.o", "-l", "c++"])
        );

        // Direct invocation without leading -flavor wasm prepends it.
        let cmd = build_wasm_ld_command(&cfg1, &os(&["a.o", "-lc++"]), Some(libcxx));
        assert_eq!(
            args_of(&cmd),
            s(&["-flavor", "wasm", "-L", "/cache/libcxx", "a.o", "-lc++"])
        );

        // wasm32-wasip2 delegates to sibling wasm-component-ld when present.
        let wcld = bin.join(if cfg!(windows) {
            "wasm-component-ld.exe"
        } else {
            "wasm-component-ld"
        });
        std::fs::write(&wcld, "").unwrap();
        let cfg2 = make_cfg("wasm32-wasip2");
        let cmd = build_wasm_ld_command(
            &cfg2,
            &os(&["-flavor", "wasm", "a.o", "-l", "c++"]),
            Some(libcxx),
        );
        assert_eq!(Path::new(cmd.get_program()), wcld);
        assert_eq!(
            args_of(&cmd),
            s(&["-flavor", "wasm", "-L", "/cache/libcxx", "a.o", "-l", "c++"])
        );
        let path_env = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "PATH").then_some(v?))
            .expect("PATH should be set with gcc-ld");
        let first = std::env::split_paths(path_env).next().unwrap();
        assert_eq!(first, gcc_ld);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn onestep_keeps_flto_for_compile_and_strips_it_for_link() {
        let args = s(&[
            "-flto=thin",
            "-O2",
            "foo.c",
            "-Wl,-plugin-opt=O2,-plugin-opt=mcpu=generic",
            "--thinlto-jobs=4",
            "--lto-O2",
            "-o",
            "foo",
        ]);
        let OneStep {
            sources, compile, ..
        } = one_step(&args);
        assert_eq!(sources, [(2, None)]);
        assert_eq!(compile, s(&["-flto=thin", "-O2"]));

        let mut linked = args.clone();
        linked[2] = "0.o".into();
        let link_in = link_args(linked);
        assert!(link_in.contains(&"-flto=thin".into()));

        let target = cross_sysroot::Target::parse("aarch64-unknown-linux-gnu.2.28").unwrap();
        let env = LinkEnv {
            target: &target,
            sysroot: Some(Path::new("/sr")),
            sdkroot: None,
            rust_libdir: Path::new("/rust/lib"),
            extra_lib_dirs: vec![],
            late_lib_dirs: vec![],
            cxx: false,
            libstdcxx: None,
        };
        let lld = link::lld_args(&env, &link_in).unwrap();
        assert!(!lld.iter().any(|a| a.starts_with("-flto")));
        assert!(lld.contains(&"-plugin-opt=O2".into()));
        assert!(lld.contains(&"-plugin-opt=mcpu=generic".into()));
        assert!(lld.contains(&"--thinlto-jobs=4".into()));
        assert!(lld.contains(&"--lto-O2".into()));
    }

    #[test]
    fn detects_static_glibc_links() {
        assert!(is_static_glibc_error(
            "rust-lld: error: unable to find library -lutil\nrust-lld: error: unable to find library -lc\n"
        ));
        assert!(is_static_glibc_error(
            "rust-lld: error: unable to find library -lgcc_eh"
        ));
        assert!(!is_static_glibc_error(
            "rust-lld: error: unable to find library -lcrypto"
        ));
        assert!(!is_static_glibc_error(
            "rust-lld: error: undefined symbol: foo"
        ));
    }

    #[test]
    fn finds_missing_sdk_headers() {
        assert_eq!(
            missing_sdk_header(
                "\x1b[0;1;31mfatal error: \x1b[0m\x1b[1m'Cocoa/Cocoa.h' file not found\x1b[0m"
            ),
            Some("Cocoa/Cocoa.h")
        );
        assert_eq!(
            missing_sdk_header(
                "src/notify.m:1:9: fatal error: 'Cocoa/Cocoa.h' file not found\n    1 | #import <Cocoa/Cocoa.h>"
            ),
            Some("Cocoa/Cocoa.h")
        );
        assert_eq!(
            missing_sdk_header("x.c:2:10: fatal error: 'CoreText/CoreText.h' file not found"),
            Some("CoreText/CoreText.h")
        );
        assert_eq!(
            missing_sdk_header("x.c:2:10: fatal error: 'sys/syscall.h' file not found"),
            Some("sys/syscall.h")
        );
        assert_eq!(
            missing_sdk_header("x.c:2:10: fatal error: 'mach/mach_vm.h' file not found"),
            Some("mach/mach_vm.h")
        );
        assert_eq!(
            missing_sdk_header("x.c:2:10: fatal error: 'config.h' file not found"),
            None
        );
    }

    #[test]
    fn detects_lto_bitcode_errors_without_false_positives() {
        assert!(is_lto_bitcode_error(
            "rust-lld: error: foo.o: Failed to parse bitcode: Invalid record"
        ));
        assert!(is_lto_bitcode_error(
            "LLVM ERROR: Unsupported stack probing method"
        ));
        assert!(is_lto_bitcode_error(
            "rust-lld: error: Unknown attribute kind (99)"
        ));
        assert!(is_lto_bitcode_error("rust-lld: error: Malformed block"));
        assert!(!is_lto_bitcode_error(
            "rust-lld: error: undefined symbol: foo"
        ));
        assert!(!is_lto_bitcode_error(
            "rust-lld: error: unable to find library -lbar"
        ));
    }

    #[test]
    fn thinlto_bitcode_links_with_rust_lld() {
        let Ok(tc) = cross_sysroot::Toolchain::detect() else {
            return;
        };
        let rust_lld = tc.rust_lld();
        if !rust_lld.is_file() {
            return;
        }
        // Prefer `zig clang` when available because it emits standard upstream
        // LLVM bitcode without Apple-specific attributes.
        let has_zig = Command::new("zig")
            .arg("version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_zig {
            return;
        }

        // Pick an installed musl target so linking needs no network downloads.
        let candidate = [
            ("aarch64-unknown-linux-musl", "aarch64-linux-musl"),
            ("x86_64-unknown-linux-musl", "x86_64-linux-musl"),
        ]
        .into_iter()
        .find(|(triple, _)| {
            tc.target_libdir(triple)
                .join("self-contained/crt1.o")
                .is_file()
        });
        let Some((triple, zig_target)) = candidate else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("cp-thinlto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("main.c");
        let obj = dir.join("main.o");
        let bin = dir.join("main");
        std::fs::write(
            &src,
            "int add_one(int x) { return x + 1; }\nint main(void) { return add_one(0) - 1; }\n",
        )
        .unwrap();

        let cc_out = Command::new("zig")
            .args([
                "clang",
                &format!("--target={zig_target}"),
                "-flto=thin",
                "-O2",
                "-c",
            ])
            .arg(&src)
            .arg("-o")
            .arg(&obj)
            .output()
            .unwrap();
        assert!(
            cc_out.status.success(),
            "zig clang -flto=thin failed: {}",
            String::from_utf8_lossy(&cc_out.stderr)
        );

        // Confirm the object is genuine LLVM IR bitcode (raw or Darwin/ELF wrapper).
        let magic = std::fs::read(&obj).unwrap();
        assert!(
            magic.starts_with(b"BC\xc0\xde") || magic.starts_with(b"\xde\xc0\x17\x0b"),
            "expected LLVM bitcode object, got magic {:02x?}",
            &magic[..magic.len().min(4)]
        );

        let target = cross_sysroot::Target::parse(triple).unwrap();
        let rust_libdir = tc.target_libdir(triple);
        let env = LinkEnv {
            target: &target,
            sysroot: None,
            sdkroot: None,
            rust_libdir: &rust_libdir,
            extra_lib_dirs: vec![],
            late_lib_dirs: vec![],
            cxx: false,
            libstdcxx: None,
        };
        let lld_args = link::lld_args(
            &env,
            &s(&[
                "-flto=thin",
                "-Wl,-plugin-opt=O2,-plugin-opt=mcpu=generic",
                &obj.display().to_string(),
                "-o",
                &bin.display().to_string(),
            ]),
        )
        .unwrap();
        let link_out = cross_sysroot::toolchain::lld_command(&rust_lld)
            .args(&lld_args)
            .output()
            .unwrap();
        assert!(
            link_out.status.success(),
            "rust-lld ThinLTO link failed:\nargs: {lld_args:?}\nstderr: {}",
            String::from_utf8_lossy(&link_out.stderr)
        );
        let elf = std::fs::read(&bin).unwrap();
        assert!(elf.starts_with(b"\x7fELF"), "expected linked ELF binary");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
