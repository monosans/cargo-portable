//! Library API for `cargo-portable`: prepare cross-compilation sysroots and
//! wrapper executables (`cc`, `c++`, `ar`, `ranlib`, `nm`), run them when invoked
//! under those names, and merge universal2 macOS artifacts.

mod archive;
pub mod audit;
mod cc;
mod dlltool;
mod libstdcxx;
#[cfg(target_os = "linux")]
mod libtool;
mod link;
pub mod macho;
mod native_prefix;
pub mod nm;
pub mod pe;
mod pkg_config;
pub mod wrapper;

pub use libstdcxx::Libstdcxx;
pub use pkg_config::{find_real as find_pkg_config, libdir as pkg_config_libdir};

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result};
use cross_sysroot::{clang::Clang, toolchain::Probe};

pub use cross_sysroot::{self, GlibcVersion, Libc, Sysroot, Target, Toolchain};

/// Builds for both macOS architectures, then merges them with `fat-macho`.
pub const UNIVERSAL2: &str = "universal2-apple-darwin";

/// Preserve ordinary child exit codes without turning Windows exceptions
/// (negative as i32) or Unix signals into success.
pub fn child_exit_code(code: Option<i32>) -> ExitCode {
    match code {
        Some(0) => ExitCode::SUCCESS,
        Some(code) => ExitCode::from(code.clamp(1, 255) as u8),
        None => ExitCode::FAILURE,
    }
}

/// One of the toolchain wrapper executables provided by `cargo-portable`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Cc,
    Cxx,
    ClangCl,
    Ar,
    Ranlib,
    Nm,
    WasmLd,
    /// `lld-link`, the linker rustc runs for `*-pc-windows-msvc`. rustc
    /// passes it link.exe-style arguments, as the name tells it to.
    LldLink,
    /// `pkg-config`, which `PKG_CONFIG_<target>` names where host libraries
    /// are kept out; it explains a library it cannot find.
    PkgConfig,
    /// `<arch>-w64-mingw32-dlltool`, which rustc looks up on `PATH`; it needs
    /// no target config, so it is not in [`Tool::ALL`].
    Dlltool,
}

impl Tool {
    /// The tools in each target's wrapper directory.
    pub const ALL: [Tool; 9] = [
        Tool::Cc,
        Tool::Cxx,
        Tool::ClangCl,
        Tool::Ar,
        Tool::Ranlib,
        Tool::Nm,
        Tool::WasmLd,
        Tool::LldLink,
        Tool::PkgConfig,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cc => "cc",
            Self::Cxx => "c++",
            Self::ClangCl => "clang-cl",
            Self::Ar => "ar",
            Self::Ranlib => "ranlib",
            Self::Nm => "nm",
            Self::WasmLd => "wasm-ld",
            Self::LldLink => "lld-link",
            Self::PkgConfig => "pkg-config",
            Self::Dlltool => "dlltool",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "cc" => Some(Self::Cc),
            "c++" => Some(Self::Cxx),
            "clang-cl" => Some(Self::ClangCl),
            "ar" => Some(Self::Ar),
            "ranlib" => Some(Self::Ranlib),
            "nm" => Some(Self::Nm),
            "wasm-ld" => Some(Self::WasmLd),
            "lld-link" => Some(Self::LldLink),
            "pkg-config" => Some(Self::PkgConfig),
            n if n == "dlltool" || n.ends_with("-dlltool") => Some(Self::Dlltool),
            _ => None,
        }
    }

    pub fn exe_name(self) -> String {
        if cfg!(windows) {
            format!("{}.exe", self.as_str())
        } else {
            self.as_str().to_string()
        }
    }

    fn compilers(target: &Target) -> (Self, Self) {
        if target.libc == Libc::Msvc {
            (Self::ClangCl, Self::ClangCl)
        } else {
            (Self::Cc, Self::Cxx)
        }
    }
}

/// Run a wrapper tool using the config written in `config_dir`.
pub fn run_tool(tool: Tool, config_dir: &Path, args: Vec<OsString>) -> Result<ExitCode> {
    dispatch(tool, config_dir, args, false)
}

fn dispatch(
    tool: Tool,
    config_dir: &Path,
    args: Vec<OsString>,
    replace_process: bool,
) -> Result<ExitCode> {
    if tool == Tool::Dlltool {
        return dlltool::run(args);
    }
    let config = wrapper::Config::read(config_dir)?;
    if matches!(config.target.libc, Libc::Android(_))
        && !config.portable_android
        && matches!(tool, Tool::Ar | Tool::Ranlib)
    {
        let root = config.sysroot.as_deref().context("missing NDK sysroot")?;
        let name = if tool == Tool::Ar {
            "llvm-ar"
        } else {
            "llvm-ranlib"
        };
        let status = Command::new(cross_sysroot::android::tool(root, name))
            .args(args)
            .status()?;
        return Ok(child_exit_code(status.code()));
    }
    match tool {
        Tool::Cc | Tool::Cxx => cc::run(config, args, tool == Tool::Cxx, replace_process),
        Tool::ClangCl => cc::run_clang_cl(&config, args),
        Tool::Ar => archive::ar(&config, args),
        Tool::Ranlib => archive::ranlib(&config, args),
        Tool::Nm => nm::run(args),
        Tool::WasmLd => cc::run_wasm_ld(&config, args),
        Tool::LldLink => cc::run_lld_link(&config, args),
        Tool::PkgConfig => pkg_config::run(&config, args),
        Tool::Dlltool => unreachable!(),
    }
}

/// Run the `cc` (or, with `cxx`, `c++`) driver for `target` without a
/// wrapper directory. It prepares the same sysroot and resolves the same
/// clang as [`Setup::prepare`], so it builds what the wrapper would.
pub fn run_cc(tc: &Toolchain, target: &Target, args: Vec<OsString>, cxx: bool) -> Result<ExitCode> {
    run_cc_with_native_prefix(tc, target, args, cxx, None)
}

fn warn_fallback(err: &anyhow::Error, path: &Path) {
    eprintln!(
        "warning: embedded clang unavailable: {err:#}; falling back to {}",
        path.display()
    );
}

/// Like [`run_cc`], with an optional target dependency installation.
pub fn run_cc_with_native_prefix(
    tc: &Toolchain,
    target: &Target,
    args: Vec<OsString>,
    cxx: bool,
    prefix: Option<&Path>,
) -> Result<ExitCode> {
    cc::standalone(Some(tc), target, args, cxx, prefix, false)
}

/// CLI entry point. Unlike the library API this may replace the process.
pub fn run_cc_cli(
    target: &Target,
    args: Vec<OsString>,
    cxx: bool,
    prefix: Option<&Path>,
) -> Result<ExitCode> {
    cc::standalone(None, target, args, cxx, prefix, true)
}

/// Validate and absolutize a prefix as the build wrappers do.
pub fn resolve_native_prefix(p: &Path) -> Result<PathBuf> {
    anyhow::ensure!(
        p.is_dir(),
        "--native-prefix is not a directory: {}",
        p.display()
    );
    let p = std::path::absolute(p)?;
    let path = p.to_str().context("--native-prefix must be UTF-8")?;
    // Paths are serialized into both a line-based config and CMake lists.
    anyhow::ensure!(
        !path.contains(['\r', '\n', ';', '"']),
        "unsupported character in --native-prefix: {path:?}"
    );
    Ok(p)
}

/// If the current process was invoked via one of the wrapper links (`cc`,
/// `c++`, `ar`, `ranlib`, `nm`), run that tool and return `Ok(Some(code))`.
pub fn try_run_from_argv0() -> Result<Option<ExitCode>> {
    dispatch_argv0(false)
}

/// CLI entry point for wrapper links. May replace the process on Unix.
pub fn run_wrapper_cli() -> Result<Option<ExitCode>> {
    dispatch_argv0(true)
}

fn dispatch_argv0(replace_process: bool) -> Result<Option<ExitCode>> {
    let mut args = std::env::args_os();
    let Some(argv0) = args.next() else {
        return Ok(None);
    };
    let argv0 = PathBuf::from(argv0);
    let Some(name) = argv0.file_stem().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    if let Some(tool) = Tool::from_name(name) {
        return dispatch(
            tool,
            argv0.parent().unwrap(),
            args.collect(),
            replace_process,
        )
        .map(Some);
    }
    // Tools in <target>/bin may be invoked by bare name through PATH.
    // Resolve the link itself, not its target (the cargo-portable binary).
    let cross_dir = || -> Result<PathBuf> {
        let link = if argv0.components().count() == 1 {
            cross_sysroot::toolchain::which(name).context("cannot locate cross tool on PATH")?
        } else {
            argv0.clone()
        };
        Ok(link
            .parent()
            .and_then(Path::parent)
            .context("missing cross tool directory")?
            .to_owned())
    };
    #[cfg(target_os = "linux")]
    if matches!(name, "xcrun" | "libtool") {
        let mut args = args.peekable();
        if name == "xcrun" && args.next_if_eq("libtool").is_none() {
            let args: Vec<_> = args.collect();
            let query = match args.as_slice() {
                [query] => query,
                [flag, sdk, query] | [query, flag, sdk] if flag == "--sdk" && sdk == "macosx" => {
                    query
                }
                _ => anyhow::bail!("expected a macOS SDK query or `xcrun libtool -static`"),
            };
            let sdk = std::env::var("SDKROOT").context("macOS SDK query requires SDKROOT")?;
            match query.to_str() {
                Some("--show-sdk-path") => println!("{sdk}"),
                Some("--show-sdk-version") => {
                    println!("{}", cross_sysroot::darwin_sdk_version(Path::new(&sdk))?)
                }
                _ => anyhow::bail!("unsupported xcrun query: {query:?}"),
            }
            return Ok(Some(ExitCode::SUCCESS));
        }
        if let Some(tool) = cross_sysroot::toolchain::which_versioned("llvm-libtool-darwin") {
            return run_child(Command::new(tool).args(args), replace_process).map(Some);
        }
        return libtool::run(args.collect()).map(Some);
    }
    #[cfg(target_os = "linux")]
    if name == "install_name_tool" {
        // CMake requires this even for static Darwin libraries. LLVM's
        // objcopy selects its Mach-O editor by argv[0] and needs libLLVM.
        use std::os::unix::process::CommandExt;
        let config = wrapper::Config::read(&cross_dir()?)?;
        let mut paths = vec![config.rust_sysroot.join("lib")];
        if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        let mut cmd = Command::new(config.rust_lld.with_file_name("rust-objcopy"));
        cmd.arg0(name)
            .env("LD_LIBRARY_PATH", std::env::join_paths(paths)?)
            .args(args);
        return run_child(&mut cmd, replace_process).map(Some);
    }
    if let Some((_, suffix)) = name.rsplit_once('-')
        && let Some(&(_, tool)) = wrapper::PREFIXED_TOOLS.iter().find(|(n, _)| *n == suffix)
    {
        return dispatch(tool, &cross_dir()?, args.collect(), replace_process).map(Some);
    }
    Ok(None)
}

fn run_child(cmd: &mut Command, replace_process: bool) -> Result<ExitCode> {
    if replace_process {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(cmd.exec())
                .with_context(|| format!("failed to run {:?}", cmd.get_program()));
        }
    }
    let status = cmd
        .status()
        .with_context(|| format!("failed to run {:?}", cmd.get_program()))?;
    Ok(child_exit_code(status.code()))
}

/// Parse target specs, expanding `universal2-apple-darwin` into both macOS
/// targets and deduplicating by triple while preserving order.
pub fn expand_targets<S: AsRef<str>>(specs: &[S]) -> Result<(Vec<Target>, bool)> {
    let mut universal = false;
    let mut targets: Vec<Target> = Vec::new();
    for spec in specs {
        let target = Target::parse(spec.as_ref())?;
        if matches!(target.libc, Libc::Android(_))
            && let Some(other) = targets
                .iter()
                .find(|t| t.triple == target.triple && **t != target)
        {
            anyhow::bail!(
                "conflicting Android API levels `{other}` and `{target}`; run separately"
            );
        }
        if target.triple == UNIVERSAL2 {
            universal = true;
            for triple in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
                targets.push(Target {
                    triple: triple.into(),
                    ..target.clone()
                });
            }
        } else {
            targets.push(target);
        }
    }
    check_macos_versions(&targets)?;
    let mut seen = std::collections::HashSet::new();
    targets.retain(|t| seen.insert(t.triple.clone()));
    Ok((targets, universal))
}

// rustc reads one MACOSX_DEPLOYMENT_TARGET for the entire Cargo invocation.
fn check_macos_versions(targets: &[Target]) -> Result<()> {
    let mut darwin = targets.iter().filter(|t| t.libc == Libc::Darwin);
    if let Some(first) = darwin.next()
        && let Some(other) = darwin.find(|t| t.macos_version != first.macos_version)
    {
        anyhow::bail!(
            "conflicting macOS deployment targets `{first}` and `{other}`; use the same suffix or run separately"
        );
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct BindgenTarget {
    target: Target,
    sdkroot: Option<PathBuf>,
    native_prefix: Option<PathBuf>,
    cxx_includes: Vec<PathBuf>,
}

/// Everything plain cargo needs to build for a set of targets: environment
/// variables scoped to each target, and `SDKROOT` off macOS.
#[derive(Clone, Debug)]
pub struct Setup {
    pub env: Vec<(String, String)>,
    /// `CMAKE_TOOLCHAIN_FILE_<triple>` for each target, naming a CMake
    /// toolchain file next to its wrappers, for `cmake` crates to use.
    pub cmake_env: Vec<(String, String)>,
    /// Wrapper `bin/` directories prepended to `PATH` for target-prefixed cross tools.
    pub path_prepend: Vec<PathBuf>,
    /// Wrapper `bin/` directories appended to `PATH` (for example `*-windows-gnu` `dlltool`).
    pub path_append: Vec<PathBuf>,
    bindgen_targets: Vec<BindgenTarget>,
    clang: Option<(PathBuf, Option<PathBuf>, Option<String>)>,
}

impl Setup {
    /// Select the same compiler for the wrapper cache key and its config.
    pub fn detect(targets: &[Target]) -> Result<(Toolchain, Option<Clang>)> {
        let rust = Toolchain::detect_with_llvm()?;
        let clang = Self::compiler(&rust, targets)?;
        Ok((rust.into_toolchain(), clang))
    }

    fn compiler(rust: &Probe<'_>, targets: &[Target]) -> Result<Option<Clang>> {
        // NDK targets have their own compiler even in a mixed invocation.
        let portable = targets.iter().any(|t| matches!(t.libc, Libc::Android(_)))
            && cross_sysroot::android::portable()?;
        targets
            .iter()
            .find(|t| portable || !matches!(t.libc, Libc::Android(_)))
            .map_or(Ok(None), |t| {
                cross_sysroot::clang::for_toolchain(t, rust, warn_fallback)
            })
    }

    /// Prepare sysroots and wrappers under `wrapper_root`, linking to the
    /// current executable. Wrapper paths containing whitespace use the
    /// portable cache instead when it has a whitespace-free path.
    pub fn prepare(tc: &Toolchain, targets: &[Target], wrapper_root: &Path) -> Result<Self> {
        Self::prepare_with_native_prefix(tc, targets, wrapper_root, None)
    }

    /// Overlay a dependency installation on a single target's sysroot.
    pub fn prepare_with_native_prefix(
        tc: &Toolchain,
        targets: &[Target],
        wrapper_root: &Path,
        prefix: Option<&Path>,
    ) -> Result<Self> {
        let clang = Self::compiler(&tc.into(), targets)?;
        Self::prepare_resolved(tc, targets, wrapper_root, prefix, clang)
    }

    /// Prepare wrappers with the compiler selected by [`Self::detect`].
    pub fn prepare_resolved(
        tc: &Toolchain,
        targets: &[Target],
        wrapper_root: &Path,
        prefix: Option<&Path>,
        clang: Option<Clang>,
    ) -> Result<Self> {
        let exe = std::env::current_exe().context("cannot locate the cargo-portable executable")?;
        Self::prepare_tools(tc, targets, wrapper_root, &exe, prefix, clang)
    }

    /// Prepare sysroots and wrappers under `wrapper_root`, linking to `exe`.
    pub fn prepare_with_exe(
        tc: &Toolchain,
        targets: &[Target],
        wrapper_root: &Path,
        exe: &Path,
    ) -> Result<Self> {
        let clang = Self::compiler(&tc.into(), targets)?;
        Self::prepare_tools(tc, targets, wrapper_root, exe, None, clang)
    }

    fn prepare_tools(
        tc: &Toolchain,
        targets: &[Target],
        wrapper_root: &Path,
        exe: &Path,
        prefix: Option<&Path>,
        clang: Option<Clang>,
    ) -> Result<Self> {
        anyhow::ensure!(
            prefix.is_none() || targets.len() == 1,
            "--native-prefix requires exactly one target"
        );
        let native_prefix = prefix.map(resolve_native_prefix).transpose()?;
        // Makefiles such as vendored OpenSSL's expand $(CC) and $(AR)
        // unquoted. Move only our wrappers, never Cargo's build output.
        let cache_root;
        let wrapper_root = if wrapper_root.to_string_lossy().contains(char::is_whitespace)
            && let Ok(cache) = cross_sysroot::cache::root()
            && !cache.to_string_lossy().contains(char::is_whitespace)
        {
            cache_root = cache.join("wrappers");
            &cache_root
        } else {
            wrapper_root
        };
        let (mut env, mut cmake_env, mut bindgen_targets) = (Vec::new(), Vec::new(), Vec::new());
        check_macos_versions(targets)?;
        // Both universal2 slices share one minimum; ARM64 requires macOS 11.
        if let Some(target) = targets
            .iter()
            .filter(|t| t.libc == Libc::Darwin)
            .max_by_key(|t| t.arch() == "aarch64")
        {
            env.push((
                "MACOSX_DEPLOYMENT_TARGET".into(),
                target.macos_deployment_target(),
            ));
        }
        let (mut path_prepend, mut path_append) = (Vec::new(), Vec::new());
        // Development builds can share a package version. Identify the driver
        // without reading the entire executable on every Cargo invocation.
        let meta = exe.metadata()?;
        let mut driver = format!(
            "{}:{exe:?}:{}:{:?}",
            env!("CARGO_PKG_VERSION"),
            meta.len(),
            meta.modified().ok()
        );
        if let Some(prefix) = &native_prefix {
            driver.push_str("\nnative-prefix:");
            driver.push_str(&native_prefix::fingerprint(prefix)?);
        }
        for t in targets {
            let sysroot = cross_sysroot::prepare(tc, t)?;
            let android = matches!(t.libc, Libc::Android(_));
            let ndk = if android && !sysroot.portable_android {
                let root = sysroot.dir.as_deref().context("missing NDK sysroot")?;
                let compiler =
                    cross_sysroot::clang::Clang::new(cross_sysroot::android::tool(root, "clang"))?;
                compiler.version().context("cannot run Android NDK Clang")?;
                Some(compiler)
            } else {
                None
            };
            let mut config = wrapper::Config::new(tc, &sysroot, ndk.as_ref().or(clang.as_ref()));
            config.libstdcxx = Libstdcxx::from_env(t)?;
            config.native_prefix = native_prefix.clone();
            let overridden = |key| {
                target_env_keys(key, t, t.triple == tc.host)
                    .iter()
                    .any(|k| std::env::var_os(k).is_some())
            };
            let cross = t.triple != tc.host && !matches!(t.libc, Libc::Msvc | Libc::Wasi);
            let strip = if cross && !overridden("STRIP") {
                wrapper::llvm_tool("llvm-strip")?
            } else {
                None
            };
            let mt = if t.libc == Libc::Msvc {
                wrapper::llvm_tool("llvm-mt")?
            } else {
                None
            };
            // Cargo and cc-rs track the linker and compiler paths, not the
            // adjacent config. Keep previously exported wrappers usable too.
            let key = cross_sysroot::cache::hash(
                format!("{driver}\n{strip:?}\n{mt:?}\n{}", config.serialize()).as_bytes(),
            );
            let dir = wrapper_root.join(t.spec()).join(key);
            wrapper::create_for_exe(&dir, &config, exe)?;
            if cross {
                let bin = dir.join("bin");
                wrapper::create_cross_tools(&bin, t, exe)?;
                if !path_prepend.contains(&bin) {
                    path_prepend.push(bin);
                }
            }
            // rust-lld needs mt.exe for /manifestinput, even without CMake.
            // Append only this alias so an installed mt.exe still wins.
            if let Some(mt) = &mt {
                let bin = dir.join("bin");
                std::fs::create_dir_all(&bin)?;
                wrapper::link_exe(mt, &bin.join("mt.exe"))?;
                path_append.push(bin);
            }
            let tool_path = |tool: Tool| dir.join(tool.exe_name()).display().to_string();
            let upper = t.triple.to_uppercase().replace(['-', '.'], "_");
            if sysroot.rust_sysroot != tc.sysroot {
                env.push((
                    format!("CARGO_TARGET_{upper}_RUSTFLAGS"),
                    format!("--sysroot={}", sysroot.rust_sysroot.display()),
                ));
            }
            let lower = t.triple.replace('-', "_");
            // luajit-src looks next to CC before trying the host's strip.
            // Never expose unprefixed strip on PATH or set a global TARGET_STRIP.
            if let Some(strip) = strip {
                let link = dir.join(format!("strip{}", std::env::consts::EXE_SUFFIX));
                wrapper::link_exe(&strip, &link)?;
                env.push((format!("STRIP_{lower}"), link.display().to_string()));
            }
            let sysroot_root = config.sdkroot.as_deref().or(sysroot.dir.as_deref());
            let cmake = dir.join("toolchain.cmake");
            write_cmake_toolchain(
                &cmake,
                t,
                t.triple == tc.host,
                &dir,
                sysroot_root,
                native_prefix.as_deref(),
                mt.as_deref(),
            )?;
            let cmake_var = (
                format!("CMAKE_TOOLCHAIN_FILE_{lower}"),
                cmake.display().to_string(),
            );
            // CMake cannot configure for Windows clang without the resource
            // compiler and runtime the file names. A prefix also needs
            // the toolchain file to confine discovery to target roots.
            if !android && (native_prefix.is_none() || !overridden("CMAKE_TOOLCHAIN_FILE")) {
                if t.libc == Libc::Msvc || native_prefix.is_some() {
                    env.push(cmake_var);
                } else {
                    cmake_env.push(cmake_var);
                }
            }
            let libdir = native_prefix
                .as_deref()
                .map(pkg_config::libdir)
                .transpose()?;
            let pkg_config_env =
                pkg_config_env_for_target(&tc.host, t, sysroot_root, &dir, libdir, |k| {
                    std::env::var_os(k).is_some()
                });
            if native_prefix.is_none() || !overridden("BINDGEN_EXTRA_CLANG_ARGS") {
                bindgen_targets.push(BindgenTarget {
                    target: t.clone(),
                    sdkroot: config.sdkroot,
                    native_prefix: config.native_prefix,
                    cxx_includes: config
                        .libstdcxx
                        .as_ref()
                        .map(|lib| lib.includes.clone())
                        .unwrap_or_default(),
                });
            }
            let linker = match t.libc {
                Libc::Wasi => Tool::WasmLd,
                Libc::Msvc => Tool::LldLink,
                _ => Tool::Cc,
            };
            env.push((format!("CARGO_TARGET_{upper}_LINKER"), tool_path(linker)));
            let (cc, cxx) = Tool::compilers(t);
            env.push((format!("CC_{lower}"), tool_path(cc)));
            env.push((format!("CXX_{lower}"), tool_path(cxx)));
            env.push((format!("AR_{lower}"), tool_path(Tool::Ar)));
            env.push((format!("RANLIB_{lower}"), tool_path(Tool::Ranlib)));
            if t.libc != Libc::Wasi && !overridden("NM") {
                env.push((format!("NM_{lower}"), tool_path(Tool::Nm)));
            }
            // MSVC objects name Microsoft's C++ library themselves.
            if t.libc != Libc::Msvc && !android {
                let lib = if config.libstdcxx.is_some() {
                    "stdc++"
                } else {
                    "c++"
                };
                env.push((format!("CXXSTDLIB_{lower}"), lib.into()));
            }
            env.extend(pkg_config_env);
            // For MSVC targets, cmake-rs looks for Visual Studio unless told
            // to use Ninja (or NMake), the one generator left elsewhere.
            let generator = format!("CMAKE_GENERATOR_{lower}");
            if t.libc == Libc::Msvc
                && std::env::var_os("CMAKE_GENERATOR").is_none()
                && std::env::var_os(&generator).is_none()
            {
                env.push((generator, "Ninja".into()));
            }
            // Leave a full xcrun on PATH ahead of our fallback.
            #[cfg(target_os = "linux")]
            if t.libc == Libc::Darwin && !path_append.contains(&wrapper_root.join("darwin-bin")) {
                let bin = wrapper_root.join("darwin-bin");
                std::fs::create_dir_all(&bin)?;
                wrapper::link_exe(exe, &bin.join("xcrun"))?;
                path_append.push(bin);
            }
            // windows-sys 0.60+ imports through raw-dylib, for which rustc runs
            // `<arch>-w64-mingw32-dlltool` from PATH on `*-windows-gnu`. Append
            // ours, so a binutils dlltool the user installed still wins.
            if t.libc == Libc::Mingw && !t.is_gnullvm() {
                let bin = wrapper_root.join("bin");
                wrapper::create_dlltool(&bin, t, exe)?;
                if !path_append.contains(&bin) {
                    path_append.push(bin);
                }
            }
            // The link driver uses the generated SDK unless the user set
            // SDKROOT. Off macOS, exporting it also
            // stops rustc from asking xcrun to locate the SDK, and
            // no host compiler reads it. On macOS host C compiles (build
            // scripts) need Xcode's SDK, so leave SDKROOT alone there.
            if t.libc == Libc::Darwin
                && !cfg!(target_os = "macos")
                && std::env::var_os("SDKROOT").is_none()
                && !env.iter().any(|(k, _)| k == "SDKROOT")
            {
                env.push((
                    "SDKROOT".into(),
                    sysroot.dir.as_ref().unwrap().display().to_string(),
                ));
            }
        }
        if !path_prepend.is_empty() || !path_append.is_empty() {
            let joined = join_path_env(
                &path_prepend,
                std::env::var_os("PATH").as_deref(),
                &path_append,
            )?;
            env.push(("PATH".into(), joined));
        }
        let clang = clang.map(|c| {
            let version = c.version().ok();
            (c.exe, c.zig_builtins, version)
        });
        Ok(Self {
            env,
            cmake_env,
            path_prepend,
            path_append,
            bindgen_targets,
            clang,
        })
    }

    /// All environment variables to export.
    pub fn env_vars(&self) -> Vec<(String, String)> {
        self.env.clone()
    }

    /// `BINDGEN_EXTRA_CLANG_ARGS_<triple>` for each target, computed lazily so
    /// pure Rust builds do not download header pack parts.
    pub fn bindgen_env(&self) -> Result<Vec<(String, String)>> {
        let clang = self.clang.as_ref().map(|(exe, zig, version)| {
            cross_sysroot::clang::Clang::from_parts(exe.clone(), zig.clone(), version.clone())
        });
        let mut out = Vec::with_capacity(self.bindgen_targets.len());
        for bt in &self.bindgen_targets {
            let mut args = cross_sysroot::clang::bindgen_args(
                &bt.target,
                clang.as_ref(),
                bt.sdkroot.as_deref(),
            )?;
            for dir in &bt.cxx_includes {
                args.push("-cxx-isystem".into());
                args.push(dir.display().to_string());
            }
            if let Some(prefix) = &bt.native_prefix {
                args.push("-isystem".into());
                args.push(prefix.join("include").display().to_string());
            }
            out.push(format_bindgen_env(&bt.target, &args));
        }
        Ok(out)
    }

    /// Apply this setup's environment variables to a command.
    pub fn apply(&self, cmd: &mut Command) {
        cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
    }
}

fn join_path_env(
    prepend: &[PathBuf],
    existing: Option<&OsStr>,
    append: &[PathBuf],
) -> Result<String> {
    let mut paths = Vec::with_capacity(prepend.len() + append.len());
    paths.extend(prepend.iter().cloned());
    if let Some(p) = existing {
        paths.extend(std::env::split_paths(p));
    }
    paths.extend(append.iter().cloned());
    let joined = std::env::join_paths(paths).context("cannot add to PATH")?;
    Ok(joined.to_string_lossy().into_owned())
}

fn format_bindgen_env(target: &Target, args: &[String]) -> (String, String) {
    let lower = target.triple.replace('-', "_");
    (
        format!("BINDGEN_EXTRA_CLANG_ARGS_{lower}"),
        join_bindgen_args(args),
    )
}

/// Quote one argument for POSIX `shlex::split` (which bindgen uses to parse
/// `BINDGEN_EXTRA_CLANG_ARGS_*`).
fn posix_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./=:+,@".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn join_bindgen_args(args: &[String]) -> String {
    args.iter()
        .map(|a| posix_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// In pkg-config-rs and cmake-rs lookup order.
pub fn target_env_keys(key: &str, target: &Target, native: bool) -> [String; 4] {
    let kind = if native { "HOST" } else { "TARGET" };
    [
        format!("{key}_{}", target.triple),
        format!("{key}_{}", target.triple.replace('-', "_")),
        format!("{kind}_{key}"),
        key.into(),
    ]
}

/// Keep host libraries out of cross builds and pinned glibc sysroots.
/// Even on the host triple, glibc builds use the pack's headers, so finding
/// a system library can leave its consumers without the matching headers.
fn pkg_config_env_for_target(
    host: &str,
    target: &Target,
    sysroot: Option<&Path>,
    wrapper_dir: &Path,
    native_libdir: Option<String>,
    is_env_set: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    let native = target.triple == host;
    if native_libdir.is_none() && native && !matches!(target.libc, Libc::Glibc(_)) {
        return Vec::new();
    }
    let lower = target.triple.replace('-', "_");
    let configured = |key| {
        target_env_keys(key, target, native)
            .iter()
            .any(|k| is_env_set(k))
    };
    let custom_libdir = configured("PKG_CONFIG_LIBDIR");
    if custom_libdir && native_libdir.is_none() {
        return Vec::new();
    }
    // Only LIBDIR replaces pkg-config's default host search directories.
    let overlay = native_libdir.is_some();
    let libdir = (
        format!("PKG_CONFIG_LIBDIR_{lower}"),
        native_libdir.unwrap_or_default(),
    );
    if !overlay && (configured("PKG_CONFIG_PATH") || configured("PKG_CONFIG_SYSROOT_DIR")) {
        return vec![libdir];
    }
    let mut env = Vec::new();
    // Installed .pc files already contain the final absolute prefix.
    if !overlay {
        env.push((
            format!("PKG_CONFIG_SYSROOT_DIR_{lower}"),
            sysroot.unwrap_or(wrapper_dir).display().to_string(),
        ));
    }
    if !custom_libdir {
        env.push(libdir);
    }
    // Our pkg-config explains a library it cannot find, unless the user
    // chose another pkg-config.
    if !configured("PKG_CONFIG") {
        env.push((
            format!("PKG_CONFIG_{lower}"),
            wrapper_dir
                .join(Tool::PkgConfig.exe_name())
                .display()
                .to_string(),
        ));
    }
    env
}

/// Write a CMake toolchain file for `target` using the wrappers in `dir`.
/// `CMAKE_FIND_ROOT_PATH` keeps `find_path` and `find_library` from finding
/// the host's own headers and libraries, which they otherwise do for every
/// target, even with the cmake crate's own cross settings.
fn write_cmake_toolchain(
    path: &Path,
    target: &Target,
    native: bool,
    dir: &Path,
    root: Option<&Path>,
    native_prefix: Option<&Path>,
    mt: Option<&Path>,
) -> Result<()> {
    let elf_processor = match target.arch() {
        "riscv32gc" => "riscv32",
        "riscv64gc" | "riscv64a23" => "riscv64",
        "powerpc64le" => "ppc64le",
        a if a.starts_with("armv7") => "armv7l",
        a => a,
    };
    let (system, processor) = match target.libc {
        Libc::Android(_) => return Ok(()),
        Libc::Darwin => (
            "Darwin",
            if target.arch() == "aarch64" {
                "arm64"
            } else {
                target.arch()
            },
        ),
        Libc::Wasi => ("WASI", "wasm32"),
        Libc::Mingw | Libc::Msvc => (
            "Windows",
            match target.arch() {
                "x86_64" => "AMD64",
                "aarch64" => "ARM64",
                "i686" | "i586" => "x86",
                a => a,
            },
        ),
        Libc::Bsd(os, ..) => (
            match os {
                cross_sysroot::Bsd::FreeBsd => "FreeBSD",
                cross_sysroot::Bsd::NetBsd => "NetBSD",
                cross_sysroot::Bsd::OpenBsd => "OpenBSD",
            },
            elf_processor,
        ),
        Libc::Glibc(_) | Libc::Musl => ("Linux", elf_processor),
        Libc::Solarish(_) => ("SunOS", elf_processor),
    };
    let cmake_path = |p: &Path| p.display().to_string().replace('\\', "/");
    let tool = |t: Tool| cmake_path(&dir.join(t.exe_name()));
    // musl has no sysroot of its own; any directory without headers works
    // as the root.
    let root = cmake_path(root.unwrap_or(dir));
    let (cc, cxx) = Tool::compilers(target);
    let mut text = format!(
        "# Written by cargo-portable for {target}.\n\
         set(CMAKE_SYSTEM_NAME {system})\n\
         set(CMAKE_SYSTEM_PROCESSOR {processor})\n\
         set(CMAKE_C_COMPILER \"{}\")\n\
         set(CMAKE_CXX_COMPILER \"{}\")\n\
         set(CMAKE_AR \"{}\")\n\
         set(CMAKE_RANLIB \"{}\")\n\
         set(CMAKE_FIND_ROOT_PATH \"{}\")\n\
         set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)\n\
         set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)\n\
         set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)\n\
         set(CMAKE_FIND_ROOT_PATH_MODE_PACKAGE ONLY)\n",
        tool(cc),
        tool(cxx),
        tool(Tool::Ar),
        tool(Tool::Ranlib),
        root,
    );
    if target.libc != Libc::Wasi {
        let keys = target_env_keys("NM", target, native).join(" ");
        text.push_str(&format!(
            r#"foreach(_nm_key {keys})
  if(DEFINED ENV{{${{_nm_key}}}})
    set(CMAKE_NM "$ENV{{${{_nm_key}}}}" CACHE FILEPATH "Target nm")
    break()
  endif()
endforeach()
set(CMAKE_NM "{}" CACHE FILEPATH "Target nm")
"#,
            tool(Tool::Nm)
        ));
    }
    if let Some(prefix) = native_prefix {
        let prefix = cmake_path(prefix).replace('$', "\\$");
        text.push_str(&format!(
            r#"list(INSERT CMAKE_FIND_ROOT_PATH 0 "{prefix}")
list(INSERT CMAKE_LIBRARY_PATH 0 "{prefix}/lib" "{prefix}/lib64")
list(INSERT CMAKE_INCLUDE_PATH 0 "{prefix}/include")
set(PKG_CONFIG_EXECUTABLE "{}" CACHE FILEPATH "Target pkg-config")
set(PKG_CONFIG_USE_CMAKE_PREFIX_PATH FALSE)
"#,
            tool(Tool::PkgConfig)
        ));
    }
    // cmake-rs puts registered dependencies' OUT_DIRs on CMAKE_PREFIX_PATH.
    // Allow those target builds without importing the host's other prefixes.
    text.push_str(&format!(
        r#"file(TO_CMAKE_PATH "$ENV{{CMAKE_PREFIX_PATH}}" _portable_prefixes)
foreach(_prefix IN LISTS _portable_prefixes)
  if(_prefix MATCHES "/{}/[^/]+/build/.+/out$")
    list(APPEND CMAKE_FIND_ROOT_PATH "${{_prefix}}")
  endif()
endforeach()
unset(_portable_prefixes)
"#,
        target.triple
    ));
    if target.libc == Libc::Msvc {
        // CMake picks the debug runtime for Debug builds, which the SDK
        // lacks and Rust never links.
        // Rust's runtime, as cc-rs picks it: `+crt-static` reaches cmake-rs
        // through Cargo's CARGO_CFG_TARGET_FEATURE.
        text.push_str(
            "if(NOT DEFINED CMAKE_MSVC_RUNTIME_LIBRARY)\n  \
             if(\"$ENV{CARGO_CFG_TARGET_FEATURE}\" MATCHES \"(^|,)crt-static(,|$)\")\n    \
             set(CMAKE_MSVC_RUNTIME_LIBRARY MultiThreaded)\n  \
             else()\n    \
             set(CMAKE_MSVC_RUNTIME_LIBRARY MultiThreadedDLL)\n  \
             endif()\n\
             endif()\n",
        );
        // Pre-3.15 projects ignore CMAKE_MSVC_RUNTIME_LIBRARY. Windows-Clang
        // would bake msvcrtd into the Debug flags before our wrapper can
        // choose the CRT. Set only the default, respecting explicit flags.
        text.push_str(
            r#"if(POLICY CMP0091)
  cmake_policy(GET CMP0091 _portable_crt_policy)
  if(NOT _portable_crt_policy STREQUAL "NEW")
    foreach(lang C CXX)
      set(CMAKE_${lang}_FLAGS_DEBUG "/Od /Z7" CACHE STRING "Debug flags")
    endforeach()
  endif()
  unset(_portable_crt_policy)
endif()
"#,
        );
        // CMake's vs_link_exe needs the manifest tool even for compiler
        // checks. On Unix `mt` usually controls a tape drive.
        if let Some(mt) = mt {
            text.push_str(&format!(
                "set(CMAKE_MT \"{}\" CACHE FILEPATH \"Manifest tool\")\n",
                cmake_path(mt)
            ));
        }
        // CMake enables RC even without resources. Leave llvm-rc unresolved
        // if missing so only builds with .rc files need it. Windows-Clang
        // checks RC's name before CMake parses $RC to enable preprocessing.
        let rc = cross_sysroot::toolchain::which_versioned("llvm-rc")
            .or_else(|| cross_sysroot::toolchain::which("rc"))
            .map(|p| cmake_path(&p))
            .unwrap_or_else(|| "llvm-rc".into());
        text.push_str(&format!(
            r#"set(CMAKE_LINKER "{}")
if(NOT CMAKE_RC_COMPILER)
  if("$ENV{{RC}}" STREQUAL "")
    set(CMAKE_RC_COMPILER "{rc}")
  else()
    set(CMAKE_RC_COMPILER_INIT "$ENV{{RC}}")
  endif()
endif()
"#,
            tool(Tool::LldLink)
        ));
    }
    if target.libc == Libc::Darwin {
        // Otherwise CMake on macOS asks xcrun for Xcode's SDK.
        text.push_str(&format!("set(CMAKE_OSX_SYSROOT \"{root}\")\n"));
        if let Some(version) = target.macos_version {
            text.push_str(&format!("set(CMAKE_OSX_DEPLOYMENT_TARGET \"{version}\")\n"));
        }
    }
    if std::fs::read_to_string(path).ok().as_deref() != Some(&text) {
        std::fs::write(path, text)?;
    }
    Ok(())
}

/// Merge each `aarch64-apple-darwin` executable, dylib and static library with
/// its `x86_64-apple-darwin` twin into the same relative path under
/// `universal2-apple-darwin`, returning the written output paths.
pub fn merge_universal2<P: AsRef<Path>>(artifacts: &[P]) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for f in artifacts.iter().map(AsRef::as_ref) {
        let ext = f.extension().and_then(|e| e.to_str());
        if !matches!(ext, None | Some("dylib" | "a")) || !f.is_file() {
            continue;
        }
        let Some(arm_dir) = f
            .ancestors()
            .find(|a| a.file_name().is_some_and(|n| n == "aarch64-apple-darwin"))
        else {
            continue;
        };
        let rel = f.strip_prefix(arm_dir)?;
        let target_dir = arm_dir.parent().context("target dir")?;
        let x86 = target_dir.join("x86_64-apple-darwin").join(rel);
        let out = target_dir.join(UNIVERSAL2).join(rel);
        merge_universal2_pair(&x86, f, &out)?;
        written.push(out);
    }
    Ok(written)
}

/// Merge two macOS slices whose Cargo-generated filenames may differ.
pub fn merge_universal2_pair(x86: &Path, arm: &Path, out: &Path) -> Result<()> {
    let mut fat = fat_macho::FatWriter::new();
    fat.add_file(x86)?;
    fat.add_file(arm)?;
    std::fs::create_dir_all(out.parent().context("output dir")?)?;
    fat.write_to_file(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zero_child_exit_code_succeeds() {
        assert_eq!(child_exit_code(Some(0)), ExitCode::SUCCESS);
        assert_eq!(child_exit_code(Some(37)), ExitCode::from(37));
        assert_eq!(child_exit_code(Some(256)), ExitCode::from(255));
        assert_eq!(child_exit_code(None), ExitCode::FAILURE);
        // Windows STATUS_ACCESS_VIOLATION.
        assert_eq!(
            child_exit_code(Some(0xc0000005u32 as i32)),
            ExitCode::FAILURE
        );
    }

    #[test]
    fn tool_name_round_trip() {
        for tool in Tool::ALL {
            assert_eq!(Tool::from_name(tool.as_str()), Some(tool));
            let exe = tool.exe_name();
            if cfg!(windows) {
                assert_eq!(exe, format!("{}.exe", tool.as_str()));
            } else {
                assert_eq!(exe, tool.as_str());
            }
        }
        assert_eq!(Tool::from_name("cargo-portable"), None);
        assert_eq!(Tool::from_name("ld"), None);
    }

    #[test]
    fn universal2_builds_both_macos_targets_once() {
        let (targets, universal) =
            expand_targets(&["universal2-apple-darwin", "x86_64-apple-darwin"]).unwrap();
        let triples: Vec<_> = targets.iter().map(|t| t.triple.as_str()).collect();
        assert_eq!(triples, ["aarch64-apple-darwin", "x86_64-apple-darwin"]);
        assert!(universal);
    }

    #[test]
    fn darwin_targets_share_one_deployment_pin() {
        let spec = "universal2-apple-darwin.12.0";
        let (targets, universal) = expand_targets(&[spec]).unwrap();
        assert!(universal);
        assert_eq!(targets[0].spec(), "aarch64-apple-darwin.12.0");
        assert_eq!(targets[1].spec(), "x86_64-apple-darwin.12.0");
        assert!(expand_targets(&[spec, "x86_64-apple-darwin.13.0"]).is_err());
        assert!(expand_targets(&["x86_64-apple-darwin", spec]).is_err());
    }

    #[test]
    fn android_api_conflicts_are_not_silently_deduplicated() {
        assert!(expand_targets(&["i686-linux-android.21", "i686-linux-android.30"]).is_err());
    }

    #[test]
    fn expand_targets_deduplicates_preserving_order() {
        let (targets, universal) = expand_targets(&[
            "x86_64-unknown-linux-gnu.2.17",
            "aarch64-unknown-linux-musl",
            "x86_64-unknown-linux-gnu.2.28",
        ])
        .unwrap();
        let triples: Vec<_> = targets.iter().map(|t| t.triple.as_str()).collect();
        assert_eq!(
            triples,
            ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-musl"]
        );
        assert_eq!(targets[0].glibc(), Some(GlibcVersion::new(2, 17, 0)));
        assert!(!universal);
    }

    #[test]
    fn cmake_toolchain_sets_system_name_and_processor() {
        let dir = std::env::temp_dir().join(format!("cp-cmake-tc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cases = [
            ("x86_64-unknown-freebsd.14", "FreeBSD", "x86_64"),
            ("aarch64-unknown-freebsd", "FreeBSD", "aarch64"),
            ("x86_64-unknown-netbsd.10.1", "NetBSD", "x86_64"),
            ("riscv64gc-unknown-linux-gnu.2.29", "Linux", "riscv64"),
            ("riscv64a23-unknown-linux-gnu.2.39", "Linux", "riscv64"),
            ("aarch64-apple-darwin", "Darwin", "arm64"),
            ("aarch64-pc-windows-gnullvm", "Windows", "ARM64"),
            ("x86_64-pc-windows-msvc", "Windows", "AMD64"),
            ("wasm32-wasip1", "WASI", "wasm32"),
            ("wasm32-wasip2", "WASI", "wasm32"),
            ("wasm32-wasip1-threads", "WASI", "wasm32"),
        ];
        for (spec, system, proc) in cases {
            let t = Target::parse(spec).unwrap();
            let tc = dir.join(format!("{spec}.cmake"));
            write_cmake_toolchain(&tc, &t, false, &dir, Some(&dir), None, None).unwrap();
            let text = std::fs::read_to_string(&tc).unwrap();
            assert!(
                text.contains(&format!("set(CMAKE_SYSTEM_NAME {system})\n")),
                "{spec}: {text}"
            );
            assert!(
                text.contains(&format!("set(CMAKE_SYSTEM_PROCESSOR {proc})\n")),
                "{spec}: {text}"
            );
            assert_eq!(
                text.contains("CMAKE_OSX_SYSROOT"),
                t.libc == Libc::Darwin,
                "{spec}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Minimal POSIX shlex splitter for verifying `join_bindgen_args` round-trips.
    fn shlex_split(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut has = false;
        let mut in_single = false;
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if in_single {
                if c == '\'' {
                    in_single = false;
                } else {
                    cur.push(c);
                }
            } else {
                match c {
                    '\'' => {
                        in_single = true;
                        has = true;
                    }
                    '\\' => {
                        if let Some(n) = chars.next() {
                            cur.push(n);
                            has = true;
                        }
                    }
                    c if c.is_whitespace() => {
                        if has {
                            out.push(std::mem::take(&mut cur));
                            has = false;
                        }
                    }
                    c => {
                        cur.push(c);
                        has = true;
                    }
                }
            }
        }
        assert!(!in_single, "unterminated single quote in {s:?}");
        if has {
            out.push(cur);
        }
        out
    }

    #[test]
    fn bindgen_args_posix_quoting_round_trips() {
        let args: Vec<String> = [
            "--no-default-config",
            "--target=aarch64-unknown-linux-gnu",
            "-isystem",
            "/path/with spaces/include",
            r"C:\Users\Alice Smith\pack\include",
            "/path/it's/weird$dir\"x\"",
            "",
            "-D__GLIBC_MINOR__=28",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let joined = join_bindgen_args(&args);
        assert!(joined.contains("'/path/with spaces/include'"));
        assert!(joined.contains(r"'C:\Users\Alice Smith\pack\include'"));
        assert!(joined.contains("'/path/it'\\''s/weird$dir\"x\"'"));
        assert_eq!(shlex_split(&joined), args);
    }

    #[test]
    fn setup_bindgen_env_formats_key_and_works_with_or_without_clang() {
        struct EnvGuard(Option<OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("CARGO_PORTABLE_DATA", v),
                        None => std::env::remove_var("CARGO_PORTABLE_DATA"),
                    }
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("cp bindgen data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("parts")).unwrap();
        std::fs::create_dir_all(dir.join("include/aarch64-linux-gnu")).unwrap();
        std::fs::create_dir_all(dir.join("include/generic-glibc")).unwrap();
        std::fs::write(dir.join("parts/linux"), "0.17.1-3\n").unwrap();

        let _guard = EnvGuard(std::env::var_os("CARGO_PORTABLE_DATA"));
        unsafe {
            std::env::set_var("CARGO_PORTABLE_DATA", &dir);
        }

        let target = Target::parse("aarch64-unknown-linux-gnu.2.17").unwrap();
        let setup_no_clang = Setup {
            env: vec![],
            cmake_env: vec![],
            path_prepend: vec![],
            path_append: vec![],
            bindgen_targets: vec![BindgenTarget {
                target: target.clone(),
                sdkroot: None,
                native_prefix: None,
                cxx_includes: vec![],
            }],
            clang: None,
        };
        let vars = setup_no_clang.bindgen_env().unwrap();
        assert_eq!(vars.len(), 1);
        assert_eq!(
            vars[0].0,
            "BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu"
        );
        let parsed = shlex_split(&vars[0].1);
        assert!(!parsed.contains(&"--no-default-config".into()));
        assert!(parsed.contains(&"--target=aarch64-unknown-linux-gnu".into()));
        assert!(parsed.contains(&"-D__GLIBC_MINOR__=17".into()));
        assert!(
            parsed
                .iter()
                .any(|a| a.ends_with("include/aarch64-linux-gnu") && a.contains("cp bindgen data"))
        );

        let setup_with_clang = Setup {
            clang: Some((
                PathBuf::from("clang"),
                None,
                Some("clang version 20.1.0".into()),
            )),
            ..setup_no_clang
        };
        let vars_with_clang = setup_with_clang.bindgen_env().unwrap();
        let parsed_with_clang = shlex_split(&vars_with_clang[0].1);
        assert_eq!(
            parsed_with_clang.first().map(String::as_str),
            Some("--no-default-config")
        );

        drop(_guard);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pkg_config_guard_handles_host_cross_and_user_overrides() {
        let host = "x86_64-unknown-linux-gnu";
        let cross = Target::parse("aarch64-unknown-linux-gnu.2.17").unwrap();
        let host_target = Target::parse(host).unwrap();
        let sysroot = Path::new("/cache/sysroot");
        let wrapper_dir = Path::new("/target/cargo-portable/aarch64-unknown-linux-gnu.2.17");
        let pkg_config = wrapper_dir
            .join(Tool::PkgConfig.exe_name())
            .display()
            .to_string();

        // The host triple still uses a generated glibc sysroot, even when
        // the caller leaves the glibc version at its default.
        for spec in [host, "x86_64-unknown-linux-gnu.2.17"] {
            let target = Target::parse(spec).unwrap();
            assert_eq!(
                pkg_config_env_for_target(host, &target, Some(sysroot), wrapper_dir, None, |_| {
                    false
                }),
                vec![
                    (
                        "PKG_CONFIG_SYSROOT_DIR_x86_64_unknown_linux_gnu".into(),
                        "/cache/sysroot".into()
                    ),
                    (
                        "PKG_CONFIG_LIBDIR_x86_64_unknown_linux_gnu".into(),
                        String::new()
                    ),
                    (
                        "PKG_CONFIG_x86_64_unknown_linux_gnu".into(),
                        pkg_config.clone()
                    ),
                ]
            );
        }
        assert_eq!(
            pkg_config_env_for_target(host, &host_target, Some(sysroot), wrapper_dir, None, |k| {
                k == "HOST_PKG_CONFIG_PATH"
            }),
            vec![(
                "PKG_CONFIG_LIBDIR_x86_64_unknown_linux_gnu".into(),
                String::new()
            )]
        );
        assert!(
            pkg_config_env_for_target(host, &host_target, Some(sysroot), wrapper_dir, None, |k| {
                k == "PKG_CONFIG_LIBDIR_x86_64-unknown-linux-gnu"
            })
            .is_empty()
        );
        let mac = Target::parse("aarch64-apple-darwin").unwrap();
        assert!(
            pkg_config_env_for_target(&mac.triple, &mac, Some(sysroot), wrapper_dir, None, |_| {
                false
            })
            .is_empty()
        );

        // Cross builds with a sysroot export SYSROOT_DIR=<sysroot> and LIBDIR="".
        assert_eq!(
            pkg_config_env_for_target(host, &cross, Some(sysroot), wrapper_dir, None, |_| false),
            vec![
                (
                    "PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu".into(),
                    "/cache/sysroot".into(),
                ),
                (
                    "PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu".into(),
                    String::new(),
                ),
                (
                    "PKG_CONFIG_aarch64_unknown_linux_gnu".into(),
                    pkg_config.clone()
                ),
            ]
        );

        // Cross builds without a sysroot fall back to the wrapper directory.
        assert_eq!(
            pkg_config_env_for_target(host, &cross, None, wrapper_dir, None, |_| false),
            vec![
                (
                    "PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu".into(),
                    wrapper_dir.display().to_string(),
                ),
                (
                    "PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu".into(),
                    String::new(),
                ),
                (
                    "PKG_CONFIG_aarch64_unknown_linux_gnu".into(),
                    pkg_config.clone()
                ),
            ]
        );

        // PATH adds to the default directories and SYSROOT_DIR only rewrites paths.
        for key in [
            "PKG_CONFIG_PATH_aarch64_unknown_linux_gnu",
            "PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu",
            "PKG_CONFIG_PATH",
            "PKG_CONFIG_SYSROOT_DIR",
        ] {
            assert_eq!(
                pkg_config_env_for_target(host, &cross, Some(sysroot), wrapper_dir, None, |k| k
                    == key),
                vec![(
                    "PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu".into(),
                    String::new()
                )],
                "{key}"
            );
        }
        for key in [
            "PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu",
            "TARGET_PKG_CONFIG_LIBDIR",
            "PKG_CONFIG_LIBDIR",
        ] {
            assert!(
                pkg_config_env_for_target(host, &cross, Some(sysroot), wrapper_dir, None, |k| k
                    == key
                    || k == "PKG_CONFIG_PATH")
                .is_empty(),
                "expected {key} to suppress pkg-config guard"
            );
        }

        // An unrelated target's pkg-config var does not suppress this target's guard.
        assert_eq!(
            pkg_config_env_for_target(host, &cross, Some(sysroot), wrapper_dir, None, |k| {
                k == "PKG_CONFIG_LIBDIR_x86_64_unknown_linux_musl"
            })
            .len(),
            3
        );

        // Choosing another pkg-config keeps the guard but not ours.
        for key in [
            "PKG_CONFIG",
            "TARGET_PKG_CONFIG",
            "PKG_CONFIG_aarch64-unknown-linux-gnu",
            "PKG_CONFIG_aarch64_unknown_linux_gnu",
        ] {
            let env =
                pkg_config_env_for_target(host, &cross, Some(sysroot), wrapper_dir, None, |k| {
                    k == key
                });
            assert_eq!(env.len(), 2, "{key}");
            assert!(
                env.iter()
                    .all(|(k, _)| k.starts_with("PKG_CONFIG_SYSROOT_DIR_")
                        || k.starts_with("PKG_CONFIG_LIBDIR_"))
            );
        }
    }

    #[test]
    fn join_path_env_orders_prepend_existing_and_append() {
        let prepend = vec![PathBuf::from("/prep/first"), PathBuf::from("/prep/second")];
        let append = vec![PathBuf::from("/app/first"), PathBuf::from("/app/second")];
        let existing =
            std::env::join_paths([Path::new("/usr/local/bin"), Path::new("/usr/bin")]).unwrap();

        let with_existing = join_path_env(&prepend, Some(&existing), &append).unwrap();
        let entries: Vec<PathBuf> = std::env::split_paths(&with_existing).collect();
        assert_eq!(
            entries,
            vec![
                PathBuf::from("/prep/first"),
                PathBuf::from("/prep/second"),
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/app/first"),
                PathBuf::from("/app/second"),
            ]
        );

        let without_existing = join_path_env(&prepend, None, &append).unwrap();
        let entries: Vec<PathBuf> = std::env::split_paths(&without_existing).collect();
        assert_eq!(
            entries,
            vec![
                PathBuf::from("/prep/first"),
                PathBuf::from("/prep/second"),
                PathBuf::from("/app/first"),
                PathBuf::from("/app/second"),
            ]
        );
    }
}
