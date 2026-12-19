//! Clang discovery and the compile command line. The include directories
//! follow zig's `LibCDirs.detectFromBuilding`, and the libc++ defines its
//! `libcxx.zig` (`addCxxArgs`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use crate::{Libc, Target, cache, data, libcxx::Pack, toolchain::Probe};

/// A clang driver: a stock clang, or zig's bundled one run as `zig clang`.
pub struct Clang {
    pub exe: PathBuf,
    /// Only present for wrapper setup. Resolve before running the driver.
    #[cfg(feature = "embedded-clang")]
    pub embedded: Option<Embedded>,
    /// For zig, `<zig lib dir>/include`: clang's builtin headers
    /// (`stddef.h`, `stdarg.h`, the intrinsics), which `zig clang` cannot
    /// find on its own because zig has no clang resource directory.
    pub zig_builtins: Option<PathBuf>,
    version: OnceLock<String>,
}

impl Clang {
    /// A clang driver at `exe`; runs `zig env` when it is zig.
    pub fn new(exe: PathBuf) -> Result<Self> {
        let is_zig = exe
            .file_stem()
            .is_some_and(|s| s.eq_ignore_ascii_case("zig"));
        let zig_builtins = if is_zig {
            Some(zig_lib_dir(&exe)?.join("include"))
        } else {
            None
        };
        Ok(Self::from_parts(exe, zig_builtins, None))
    }

    /// A clang driver already resolved, with its `version()` line if known,
    /// so using it runs nothing but clang itself.
    pub fn from_parts(
        exe: PathBuf,
        zig_builtins: Option<PathBuf>,
        version: Option<String>,
    ) -> Self {
        Self {
            exe,
            #[cfg(feature = "embedded-clang")]
            embedded: None,
            zig_builtins,
            version: version.map(OnceLock::from).unwrap_or_default(),
        }
    }

    /// A command running the clang driver, with no arguments yet.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.exe);
        if self.zig_builtins.is_some() {
            cmd.arg("clang");
        }
        cmd
    }

    /// The flags that point clang at the target and the pack's headers:
    /// the target OS's part, and for C++ the libcxx part.
    pub fn target_flags(&self, target: &Target, libcxx: Option<&Path>) -> Result<Vec<String>> {
        let libcxx = match libcxx {
            Some(path) => Some((path, self.libcxx_pack(target)?)),
            None => None,
        };
        target_flags_for(target, Some(self), libcxx, None, true)
    }

    /// Clang flags `bindgen` (`BINDGEN_EXTRA_CLANG_ARGS_<target>`) needs to
    /// parse C headers for `target`: target and sysroot include flags plus
    /// macOS `SDKROOT` framework and header paths when provided, omitting
    /// codegen-only flags (`-mllvm`, `-mno-incremental-linker-compatible`)
    /// that libclang's parser does not need.
    pub fn bindgen_args(&self, target: &Target, sdkroot: Option<&Path>) -> Result<Vec<String>> {
        bindgen_args(target, Some(self), sdkroot)
    }

    /// Whether this clang driver supports `--no-default-config`: stock Clang 16+,
    /// Apple Clang 15+, or `zig clang`. Returns `false` when the version line
    /// cannot be parsed so unknown drivers stay safe.
    fn supports_no_default_config(&self) -> bool {
        if self.zig_builtins.is_some() {
            return true;
        }
        self.version()
            .ok()
            .is_some_and(|v| version_supports_no_default_config(&v))
    }

    /// `clang --version`'s first line, for cache keys.
    pub fn version(&self) -> Result<String> {
        if let Some(v) = self.version.get() {
            return Ok(v.clone());
        }
        let out = crate::toolchain::output(self.command().arg("--version"))?;
        let line = out.lines().next().unwrap_or_default().to_string();
        Ok(self.version.get_or_init(|| line).clone())
    }

    // Standalone invocations have no wrapper config to carry the version.
    // Keep discovery and doctor live, and never cache a failed probe.
    fn cache_version(&self) -> Result<()> {
        if self.exe.components().count() == 1 {
            return self.version().map(|_| ());
        }
        let Some(id) = cache::compiler_id(&self.exe, "clang") else {
            return self.version().map(|_| ());
        };
        let key = format!("clang/version-v2-{id}");
        if let Some(version) = cache::read_metadata(&key) {
            let _ = self.version.set(version);
        } else {
            cache::store_metadata(&key, &self.version()?);
        }
        Ok(())
    }

    /// A clang command for `target` with the header pack's include
    /// directories, ready to receive the user's compile arguments.
    pub fn compile_command(&self, target: &Target, cxx: bool) -> Result<Command> {
        // MSVC targets use Microsoft's C++ standard library, from the SDK.
        let libcxx = if cxx && !matches!(target.libc, Libc::Msvc | Libc::Android(_)) {
            Some(data::part_for(target, self.libcxx_pack(target)?.name())?)
        } else {
            None
        };
        let mut cmd = self.command();
        cmd.args(self.target_flags(target, libcxx.as_deref())?);
        Ok(cmd)
    }

    /// Check whether either libc++ pack supports this compiler.
    pub fn check_cxx_version(&self, target: &Target) -> Result<()> {
        self.libcxx_pack(target).map(|_| ())
    }

    /// Select a compatible libc++ without downloading it.
    pub fn libcxx_pack(&self, target: &Target) -> Result<Pack> {
        if let Libc::Solarish(_) = target.libc {
            bail!("C++ is not supported for {target}: libc++ supports neither illumos nor Solaris");
        }
        let line = self.version()?;
        if let Some((apple, major)) = parse_version(&line) {
            let (min, current) = if apple { (15, 17) } else { (16, 20) };
            if major < min {
                let kind = if apple { "Apple clang" } else { "clang" };
                bail!(
                    "compiling C++ for {target} needs {kind} {min} or newer for libc++, but {} is `{line}`; \
                     install a newer clang or zig, or set CLANG to one",
                    self.exe.display()
                );
            }
            if major < current {
                return Ok(Pack::V18);
            }
        }
        Ok(Pack::Current)
    }
}

/// zig's lib directory, from `zig env` (JSON before zig 0.14, ZON since).
fn zig_lib_dir(zig: &Path) -> Result<PathBuf> {
    let out = crate::toolchain::output(Command::new(zig).arg("env"))?;
    match parse_zig_lib_dir(&out) {
        Some(dir) => Ok(dir),
        None => bail!("`{} env` printed no lib_dir:\n{out}", zig.display()),
    }
}

fn parse_zig_lib_dir(env: &str) -> Option<PathBuf> {
    let line = env.lines().find(|l| l.contains("lib_dir"))?;
    let (_, rest) = line.split_once(['=', ':'])?;
    let value = rest
        .trim()
        .trim_end_matches(',')
        .strip_prefix('"')?
        .strip_suffix('"')?;
    Some(PathBuf::from(value.replace("\\\\", "\\")))
}

/// The `zig` executable of the `ziglang` Python package, if `python3` has it.
fn python_ziglang() -> Option<PathBuf> {
    let python = ["python3", "python"]
        .into_iter()
        .find_map(crate::toolchain::which)?;
    let dir = crate::toolchain::output(Command::new(python).args([
        "-c",
        "import os, ziglang; print(os.path.dirname(ziglang.__file__))",
    ]))
    .ok()?;
    let dir = PathBuf::from(dir.trim());
    ["zig", "zig.exe"]
        .into_iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
}

/// Clang flags `bindgen` (`BINDGEN_EXTRA_CLANG_ARGS_<target>`) needs to parse
/// C headers for `target`. Works with a resolved [`Clang`] (carrying zig
/// builtins and `--no-default-config` support) or with `clang = None` when
/// only `libclang` (for example via `LIBCLANG_PATH`) is present.
pub fn bindgen_args(
    target: &Target,
    clang: Option<&Clang>,
    sdkroot: Option<&Path>,
) -> Result<Vec<String>> {
    target_flags_for(target, clang, None, sdkroot, false)
}

fn target_flags_for(
    target: &Target,
    clang: Option<&Clang>,
    libcxx: Option<(&Path, Pack)>,
    sdkroot: Option<&Path>,
    codegen: bool,
) -> Result<Vec<String>> {
    let libc = match target.libc {
        Libc::Android(api) if crate::android::portable()? => {
            let root = crate::android::portable_root(target, api)?;
            return Ok(crate::android::portable_flags(target, &root));
        }
        Libc::Android(api) => {
            let root = crate::android::locate(api)?;
            return Ok(vec![
                format!("--target={}", target.clang_triple()),
                format!("--sysroot={}", root.display()),
            ]);
        }
        Libc::Msvc => crate::msvc_sdk::locate(target)?,
        _ => data::part_for(target, target.pack_part())?,
    };
    let libc = if libc.is_absolute() {
        libc
    } else {
        std::path::absolute(&libc)?
    };
    let shims = match target.libc {
        Libc::Darwin => Some(darwin_shims()?),
        _ => None,
    };
    let vfs_overlay = match target.libc {
        Libc::Glibc(v) => glibc_vfs_overlay(&libc, v, target.arch())?,
        _ if cfg!(windows) => None,
        Libc::Mingw => windows_vfs_overlay(&libc)?,
        Libc::Msvc => {
            let dirs = crate::msvc_sdk::INCLUDE_DIRS.map(|d| libc.join(d));
            Some(msvc_vfs_overlay(&dirs)?)
        }
        _ => None,
    };
    Ok(build_target_flags(
        target,
        &TargetFlagOptions {
            libc: &libc,
            libcxx,
            builtins: clang.and_then(|c| c.zig_builtins.as_deref()),
            shims: shims.as_deref(),
            vfs_overlay: vfs_overlay.as_deref(),
            sdkroot,
            no_default_config: clang.is_some_and(Clang::supports_no_default_config),
            codegen,
        },
    ))
}

// Only GNU/Linux and macOS rustup hosts ship a usable shared LLVM. Keep the
// link private to this driver: loader environment variables also affect child
// tools such as rust-lld, which may need a different library.
#[cfg(feature = "embedded-clang")]
fn shared_llvm(selected: Option<&Probe<'_>>) -> Result<Option<PathBuf>> {
    if !cfg!(any(
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    )) {
        return Ok(None);
    }
    let detected;
    let rust = match selected {
        Some(rust) => rust,
        None => {
            detected = crate::Toolchain::probe_read_only()?;
            &detected
        }
    };
    let llvm = rust.llvm_version()?.context(
        "selected rustc did not report its LLVM version; embedded clang requires LLVM 23.1",
    )?;
    if !llvm.starts_with("23.1.") {
        bail!("selected rustc uses LLVM {llvm}, but embedded clang requires LLVM 23.1");
    }
    let lib = rust.toolchain().sysroot.join("lib");
    if cfg!(target_os = "macos") {
        let name = "libLLVM.dylib";
        let path = lib.join(name);
        let resolved = path
            .canonicalize()
            .with_context(|| format!("cannot resolve {}", path.display()))?;
        return Ok(Some(resolved));
    }
    let path = std::fs::read_dir(&lib)?
        .filter_map(Result::ok)
        .find(|e| {
            e.file_name()
                .as_encoded_bytes()
                .starts_with(b"libLLVM.so.23.1-rust-")
        })
        .with_context(|| format!("no Rust LLVM 23.1 library in {}", lib.display()))?
        .path();
    Ok(Some(path.canonicalize()?))
}

/// Resource directory version of the bundled driver for this host.
pub const EMBEDDED_MAJOR: u8 = if cfg!(any(
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
)) {
    23
} else {
    22
};

#[cfg(feature = "embedded-clang")]
fn archive() -> tar::Archive<impl std::io::Read> {
    // Keep one payload even when validation and extraction inline this function.
    static BYTES: &[u8] = include_bytes!(env!("CLANG_ARCHIVE"));
    tar::Archive::new(lzma_rust2::XzReader::new(BYTES, false))
}

/// Read the payload once even when doctor checks several targets. Do not
/// unpack anything or execute a cached driver during read-only discovery.
#[cfg(feature = "embedded-clang")]
fn check_archive() -> Result<()> {
    static CHECK: OnceLock<Result<(), String>> = OnceLock::new();
    fn inspect() -> Result<()> {
        let mut required = vec![
            format!("bin/clang{}", std::env::consts::EXE_SUFFIX),
            format!("lib/clang/{EMBEDDED_MAJOR}/include/stddef.h"),
            format!("lib/clang/{EMBEDDED_MAJOR}/include/stdarg.h"),
        ];
        let mut tar = archive();
        for file in tar.entries()? {
            let file = file?;
            if file.header().entry_type().is_file() && file.size() > 0 {
                let path = file.path()?;
                required.retain(|p| path != Path::new(p));
            }
        }
        std::io::copy(&mut tar.into_inner(), &mut std::io::sink())?;
        if let Some(missing) = required.first() {
            bail!("missing or empty {missing}");
        }
        Ok(())
    }
    CHECK
        .get_or_init(|| inspect().map_err(|e| e.to_string()))
        .clone()
        .map_err(anyhow::Error::msg)
}

/// Extract the bundled driver and builtin headers once per archive and LLVM path.
#[cfg(feature = "embedded-clang")]
pub fn embedded() -> Result<PathBuf> {
    Ok(Embedded::detect(None)?.extract()?.0)
}

/// Freeze the cache location and Rust LLVM at setup, even for wrappers
/// exported into a different shell with no rustc on PATH.
#[cfg(feature = "embedded-clang")]
#[derive(Clone, Debug)]
pub struct Embedded {
    pub root: PathBuf,
    pub llvm: Option<PathBuf>,
}

#[cfg(feature = "embedded-clang")]
impl Embedded {
    fn detect(tc: Option<&Probe<'_>>) -> Result<Self> {
        Ok(Self {
            root: cache::root()?,
            llvm: shared_llvm(tc)?,
        })
    }

    fn key(&self) -> String {
        let key = concat!("clang/", env!("CLANG_ARCHIVE_HASH"));
        match &self.llvm {
            Some(path) => format!("{key}-{}", cache::hash(path.as_os_str().as_encoded_bytes())),
            None => key.to_owned(),
        }
    }

    const EXE: &str = if cfg!(windows) {
        "bin/clang.exe"
    } else {
        "bin/clang"
    };
    const LLVM: &str = if cfg!(target_os = "macos") {
        "lib/libLLVM.dylib"
    } else {
        "lib/libLLVM.so.23.1"
    };

    fn check(&self, dir: &Path) -> Result<()> {
        anyhow::ensure!(dir.join(Self::EXE).is_file(), "missing {}", Self::EXE);
        let include = dir.join(format!("lib/clang/{EMBEDDED_MAJOR}/include"));
        for header in ["stddef.h", "stdarg.h"] {
            anyhow::ensure!(
                include.join(header).is_file(),
                "missing Clang builtin {header}"
            );
        }
        if let Some(path) = &self.llvm {
            anyhow::ensure!(
                std::fs::read_link(dir.join(Self::LLVM))? == *path,
                "wrong LLVM link"
            );
        }
        Ok(())
    }

    // A freshly published driver has already passed the live loader probe.
    fn extract(&self) -> Result<(PathBuf, Option<String>)> {
        let mut fresh = None;
        let dir = cache::checked_entry(
            &self.root,
            &self.key(),
            |dir| self.check(dir),
            |out| {
                archive().unpack(out)?;
                #[cfg(unix)]
                if let Some(path) = &self.llvm {
                    std::os::unix::fs::symlink(path, out.join(Self::LLVM))?;
                }
                let version = probe(&out.join(Self::EXE))?;
                std::fs::write(out.join("version"), &version)?;
                fresh = Some(version);
                Ok(())
            },
        )?;
        Ok((dir.join(Self::EXE), fresh))
    }

    /// Old entries predate the version file. Probe those in place.
    pub fn resolve(
        &self,
        target: &Target,
        on_fallback: impl FnOnce(&anyhow::Error, &Path),
    ) -> Result<Clang> {
        self.extract()
            .and_then(|(exe, fresh)| {
                let version = match fresh {
                    Some(version) => version,
                    None => std::fs::read_to_string(self.root.join(self.key()).join("version"))
                        .or_else(|_| probe(&exe))?,
                };
                Ok(Clang::from_parts(exe, None, Some(version)))
            })
            .or_else(|err| fallback(target, err, on_fallback))
    }
}

#[cfg(feature = "embedded-clang")]
fn probe(exe: &Path) -> Result<String> {
    let version =
        crate::toolchain::output(Command::new(exe).env("LD_BIND_NOW", "1").arg("--version"))?;
    Ok(version
        .lines()
        .next()
        .context("empty clang version")?
        .to_owned())
}

#[derive(Clone, Copy, PartialEq)]
enum Discovery {
    Inspect,
    Setup,
    Execute { cache_version: bool },
}

fn discover(
    target: &Target,
    mode: Discovery,
    _rust: Option<&Probe<'_>>,
    _warn: impl FnOnce(&anyhow::Error, &Path),
) -> Result<Option<Clang>> {
    if let Libc::Android(api) = target.libc
        && !crate::android::portable()?
    {
        return Clang::new(crate::android::tool(&crate::android::locate(api)?, "clang")).map(Some);
    }
    let cache_version = mode
        == Discovery::Execute {
            cache_version: true,
        };
    if let Some(value) = std::env::var_os("CLANG").filter(|c| !c.is_empty()) {
        let mut path = PathBuf::from(value);
        if path.is_relative() && path.components().count() > 1 {
            path = std::path::absolute(path)?;
        }
        let clang =
            Clang::new(path.clone()).with_context(|| format!("CLANG={}", path.display()))?;
        if cache_version {
            clang.cache_version()
        } else {
            clang.version().map(|_| ())
        }
        .with_context(|| format!("CLANG={}", path.display()))?;
        return Ok(Some(clang));
    }
    #[cfg(feature = "embedded-clang")]
    let system = match discover_bundle(mode, _rust) {
        Ok(result) => return Ok(result),
        Err(err) => fallback(target, err, _warn),
    };
    #[cfg(not(feature = "embedded-clang"))]
    let system = find_system(target);
    // Rust-only builds can proceed without an automatically discovered compiler.
    if mode == Discovery::Setup {
        return Ok(system.ok());
    }
    let clang = system?;
    if cache_version {
        // A PATH launcher may compile even when it rejects --version.
        let _ = clang.cache_version();
    }
    Ok(Some(clang))
}

#[cfg(feature = "embedded-clang")]
fn discover_bundle(mode: Discovery, rust: Option<&Probe<'_>>) -> Result<Option<Clang>> {
    if mode == Discovery::Inspect {
        shared_llvm(rust)?;
        check_archive().context("invalid Clang archive")?;
        return Ok(None);
    }
    let bundle = Embedded::detect(rust)?;
    if mode == Discovery::Setup {
        let dir = bundle.root.join(bundle.key());
        let exe = dir.join(Embedded::EXE);
        if bundle.check(&dir).is_ok() {
            probe(&exe)?;
        }
        // Keep wrapper keys stable across extraction. Bindgen only needs the major.
        let mut clang = Clang::from_parts(
            exe,
            None,
            Some(format!("clang version {EMBEDDED_MAJOR} (embedded)")),
        );
        clang.embedded = Some(bundle);
        return Ok(Some(clang));
    }
    let (exe, fresh) = bundle.extract()?;
    let version = match fresh {
        Some(version) => version,
        None => probe(&exe)?,
    };
    Ok(Some(Clang::from_parts(exe, None, Some(version))))
}

/// Inspect discovery without extracting the bundled driver. `None` means the
/// bundle's prerequisites are present, but the driver hasn't been tested.
/// Report why the bundle was skipped when a system compiler is found instead.
pub fn find_read_only(
    target: &Target,
    on_fallback: impl FnOnce(&anyhow::Error),
) -> Result<Option<Clang>> {
    discover(target, Discovery::Inspect, None, |err, _| on_fallback(err))
}

/// Prefer `$CLANG`, then the embedded driver, then system clang or zig.
pub fn find(target: &Target) -> Result<Clang> {
    discover(
        target,
        Discovery::Execute {
            cache_version: false,
        },
        None,
        |_, _| {},
    )?
    .context("missing clang")
}

/// Standalone commands can reuse the linker probe and cache native versions.
pub fn for_driver(
    target: &Target,
    rust: Option<&Probe<'_>>,
    on_fallback: impl FnOnce(&anyhow::Error, &Path),
) -> Result<Clang> {
    discover(
        target,
        Discovery::Execute {
            cache_version: true,
        },
        rust,
        on_fallback,
    )?
    .context("missing clang")
}

/// A missing compiler is fine for Rust-only builds, but an explicit override
/// must work. Pin the bundle without unpacking it. Check an existing driver
/// once here so a loader failure does not surprise every compiler wrapper.
pub fn for_setup(
    target: &Target,
    on_fallback: impl FnOnce(&anyhow::Error, &Path),
) -> Result<Option<Clang>> {
    discover(target, Discovery::Setup, None, on_fallback)
}

/// Pin the compiler using the Rust installation already selected for linking.
pub fn for_toolchain(
    target: &Target,
    rust: &Probe<'_>,
    on_fallback: impl FnOnce(&anyhow::Error, &Path),
) -> Result<Option<Clang>> {
    discover(target, Discovery::Setup, Some(rust), on_fallback)
}

#[cfg(feature = "embedded-clang")]
fn fallback(
    target: &Target,
    err: anyhow::Error,
    warn: impl FnOnce(&anyhow::Error, &Path),
) -> Result<Clang> {
    let clang =
        find_system(target).with_context(|| format!("embedded clang unavailable: {err:#}"))?;
    warn(&err, &clang.exe);
    Ok(clang)
}

fn find_system(target: &Target) -> Result<Clang> {
    if let Some(p) = crate::toolchain::which_versioned("clang") {
        return Clang::new(p);
    }
    if let Some(p) = crate::toolchain::which("zig").or_else(python_ziglang) {
        return Clang::new(p);
    }
    bail!(
        "compiling C or C++ for {target} needs clang, which was not found; install clang \
         (any version, for example `apt install clang` or `brew install llvm`) or zig \
         (for example `pip install ziglang`), or set CLANG to its path"
    )
}

fn glibc_arch(arch: &str) -> &str {
    match arch {
        "x86_64" | "i686" | "i586" => "x86",
        "aarch64_be" => "aarch64",
        a if a.starts_with("mips") => "mips",
        a if a.starts_with("arm") || a.starts_with("thumb") => "arm",
        a if a.starts_with("riscv") => "riscv",
        "powerpc64le" | "powerpc64" | "powerpc" => "powerpc",
        "loongarch64" => "loongarch",
        a => a,
    }
}

fn musl_arch(arch: &str) -> &str {
    match arch {
        "i686" | "i586" => "x86",
        a if a.starts_with("arm") || a.starts_with("thumb") => "arm",
        "powerpc64le" => "powerpc64",
        "aarch64_be" => "aarch64",
        "mipsel" => "mips",
        "mips64el" => "mips64",
        "riscv32gc" => "riscv32",
        "riscv64gc" => "riscv64",
        a => a,
    }
}

/// zig's arch name in BSD header directories.
fn bsd_arch(arch: &str) -> &str {
    match arch {
        "i686" | "i586" => "x86",
        "riscv64gc" => "riscv64",
        a if a.starts_with("arm") => "arm",
        a => a,
    }
}

/// zig's ABI in BSD header directories: `none`, except on 32-bit ARM and
/// powerpc, whose directories differ per OS; `generic-*` covers them.
fn bsd_abi(arch: &str) -> &str {
    if arch.starts_with("arm") {
        "eabihf"
    } else {
        "none"
    }
}

/// The libc include directories for `target` in its OS's part of the
/// header pack, most specific first.
pub fn libc_include_dirs(libc: &Path, target: &Target) -> Vec<PathBuf> {
    // The MSVC SDK keeps them under its root, in `xwin splat`'s layout.
    let inc = match target.libc {
        Libc::Android(_) => libc.join("usr/include"),
        Libc::Msvc => libc.to_path_buf(),
        _ => libc.join("include"),
    };
    let arch = target.arch();
    let names: Vec<String> = match target.libc {
        Libc::Android(_) => vec![target.triple.replacen("armv7-", "arm-", 1), String::new()],
        Libc::Glibc(_) => {
            let a = glibc_arch(arch);
            vec![
                format!("{a}-linux-gnu"),
                "generic-glibc".into(),
                format!("{a}-linux-any"),
                "any-linux-any".into(),
            ]
        }
        Libc::Musl => vec![
            format!("{}-linux-musl", musl_arch(arch)),
            "generic-musl".into(),
            format!("{}-linux-any", glibc_arch(arch)),
            "any-linux-any".into(),
        ],
        Libc::Darwin => vec!["any-darwin-any".into()],
        Libc::Mingw => vec!["any-windows-any".into()],
        Libc::Msvc => crate::msvc_sdk::INCLUDE_DIRS.map(String::from).into(),
        Libc::Wasi => vec!["wasm-wasi-musl".into(), "generic-musl".into()],
        Libc::Bsd(os, ..) => {
            let os = match os {
                crate::Bsd::FreeBsd => "freebsd",
                crate::Bsd::NetBsd => "netbsd",
                crate::Bsd::OpenBsd => "openbsd",
            };
            vec![
                format!("{}-{os}-{}", bsd_arch(arch), bsd_abi(arch)),
                format!("generic-{os}"),
            ]
        }
        // The headers of the illumos sysroot, for both illumos and Solaris.
        Libc::Solarish(_) => vec!["illumos".into()],
    };
    names
        .into_iter()
        .map(|n| inc.join(n))
        .filter(|d| d.is_dir())
        .collect()
}

/// Current libc++ configuration defines, shared by user code and the libc++ build.
pub fn libcxx_defines(target: &Target) -> Vec<String> {
    let wasi = target.libc == Libc::Wasi;
    let has_threads = !wasi || target.is_wasi_threads();
    let has_filesystem = !wasi;
    let mut d: Vec<String> = [
        "-D_LIBCPP_ABI_VERSION=1",
        "-D_LIBCPP_ABI_NAMESPACE=__1",
        "-D_LIBCPP_HAS_MONOTONIC_CLOCK",
        "-D_LIBCPP_HAS_TERMINAL",
        "-D_LIBCXXABI_DISABLE_VISIBILITY_ANNOTATIONS",
        "-D_LIBCPP_DISABLE_VISIBILITY_ANNOTATIONS",
        "-D_LIBCPP_HAS_VENDOR_AVAILABILITY_ANNOTATIONS=0",
        "-D_LIBCPP_HAS_RANDOM_DEVICE",
        "-D_LIBCPP_HAS_LOCALIZATION",
        "-D_LIBCPP_HAS_UNICODE",
        "-D_LIBCPP_HAS_WIDE_CHARACTERS",
        "-D_LIBCPP_HAS_NO_STD_MODULES",
        "-D_LIBCPP_PSTL_BACKEND_SERIAL",
        "-D_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_NONE",
        "-D_LIBCPP_ASSERTION_SEMANTIC_DEFAULT=_LIBCPP_ASSERTION_SEMANTIC_IGNORE",
    ]
    .map(String::from)
    .into();
    d.push(format!("-D_LIBCPP_HAS_THREADS={}", u8::from(has_threads)));
    d.push(format!(
        "-D_LIBCPP_HAS_FILESYSTEM={}",
        u8::from(has_filesystem)
    ));
    d.push(format!(
        "-D_LIBCPP_HAS_MUSL_LIBC={}",
        u8::from(matches!(target.libc, Libc::Musl | Libc::Wasi))
    ));
    if target.is_elf() {
        d.push("-D_LIBCPP_HAS_TIME_ZONE_DATABASE".into());
    }
    d
}

// libc++ 18 tests for the presence of these macros, not their numeric value.
fn libcxx18_defines(target: &Target) -> Vec<String> {
    let mut d: Vec<String> = [
        "-D_LIBCPP_ABI_VERSION=1",
        "-D_LIBCPP_ABI_NAMESPACE=__1",
        "-D_LIBCXXABI_DISABLE_VISIBILITY_ANNOTATIONS",
        "-D_LIBCPP_DISABLE_VISIBILITY_ANNOTATIONS",
        "-D_LIBCPP_HAS_NO_VENDOR_AVAILABILITY_ANNOTATIONS",
        "-D_LIBCPP_PSTL_CPU_BACKEND_SERIAL",
        "-D_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_NONE",
    ]
    .map(String::from)
    .into();
    if matches!(target.libc, Libc::Musl | Libc::Wasi) {
        d.push("-D_LIBCPP_HAS_MUSL_LIBC".into());
    }
    if target.libc == Libc::Mingw && !target.is_gnullvm() {
        // libc++ 18 includes ctype.h before sdkddkver.h. Make the SDK's
        // Vista constant available to its msvcrt declaration guards when
        // a caller passes -D_WIN32_WINNT=_WIN32_WINNT_VISTA (RocksDB).
        d.push("-D_WIN32_WINNT_VISTA=0x0600".into());
    }
    if target.libc == Libc::Wasi {
        d.push("-D_LIBCPP_HAS_NO_FILESYSTEM".into());
        if !target.is_wasi_threads() {
            d.push("-D_LIBCPP_HAS_NO_THREADS".into());
        }
    }
    d
}

/// macOS's math.h defines INFINITY and NAN through float.h's
/// `__need_infinity_nan` when modules are on (C++20 and later). clang before
/// 22 ignores it, and libc++'s guarded float.h skips it on a second include,
/// so this math.h, searched between libc++'s and the SDK's, fills them in
/// with clang's own definitions.
const DARWIN_MATH_H: &str = "\
#include_next <math.h>
#ifndef INFINITY
#define INFINITY (__builtin_inff())
#endif
#ifndef NAN
#define NAN (__builtin_nanf(\"\"))
#endif
";

fn darwin_shims() -> Result<PathBuf> {
    let key = format!("darwin/include-{}", cache::hash(DARWIN_MATH_H.as_bytes()));
    cache::entry(&key, |out| {
        Ok(std::fs::write(out.join("math.h"), DARWIN_MATH_H)?)
    })
}

/// The pack guards these headers with #error, but __has_include only checks
/// whether a file exists. Redirect unavailable headers to a missing file in
/// the pack so different pins can share the unmodified headers.
fn glibc_vfs_overlay(
    pack: &Path,
    version: crate::GlibcVersion,
    arch: &str,
) -> Result<Option<PathBuf>> {
    let inc = pack.join("include/generic-glibc");
    let mut roots = Vec::new();
    // Zig omits the NaN-2008 variants. The list of unimplemented libc
    // functions depends on the ABI, not the floating-point encoding.
    if arch.starts_with("mipsisa") {
        let abi = if arch.starts_with("mipsisa64") {
            "n64"
        } else {
            "o32"
        };
        roots.push(serde_json::json!({
            "type": "file", "name": inc.join(format!("gnu/stubs-{abi}_hard_2008.h")),
            "external-contents": inc.join(format!("gnu/stubs-{abi}_hard.h"))
        }));
    }
    // Zig keeps only PowerPC's 64-bit ELFv2 list, which matches the 32-bit one.
    if arch == "powerpc" {
        let gnu = pack.join("include/powerpc-linux-gnu/gnu");
        roots.push(serde_json::json!({
            "type": "file", "name": gnu.join("stubs-32.h"),
            "external-contents": gnu.join("stubs-64-v2.h")
        }));
    }
    for (minor, header) in [(28, "threads.h"), (32, "sys/single_threaded.h")] {
        if version < crate::GlibcVersion::new(2, minor, 0) {
            roots.push(serde_json::json!({
                "type": "file", "name": inc.join(header), "external-contents": inc.join(".missing")
            }));
        }
    }
    if roots.is_empty() {
        return Ok(None);
    }
    let json = serde_json::to_vec(&serde_json::json!({
        "version": 0, "roots": roots
    }))?;
    let key = format!("glibc/vfs-{}", cache::hash(&json));
    let dir = cache::entry(&key, |out| Ok(std::fs::write(out.join("vfs.json"), json)?))?;
    Ok(Some(dir.join("vfs.json")))
}

fn windows_vfs_cache_key(pack: &Path, inc: &Path) -> String {
    format!(
        "windows/vfs-{}-{}",
        data::id(pack, "windows"),
        cache::hash(inc.as_os_str().as_encoded_bytes())
    )
}

/// Generate and cache a case-insensitive Clang JSON VFS overlay for MinGW
/// headers so mixed-case `#include <Windows.h>` works on case-sensitive hosts.
fn windows_vfs_overlay(pack: &Path) -> Result<Option<PathBuf>> {
    let inc = pack.join("include").join("any-windows-any");
    if !inc.is_dir() {
        return Ok(None);
    }
    let inc = if inc.is_absolute() {
        inc
    } else {
        std::path::absolute(&inc)?
    };
    let key = windows_vfs_cache_key(pack, &inc);
    let dir = cache::entry(&key, |out| {
        let json = build_vfs_overlay(&[inc])?;
        Ok(std::fs::write(out.join("vfs.json"), json)?)
    })?;
    Ok(Some(dir.join("vfs.json")))
}

/// Clang and lld-link both need case-insensitive SDK lookups. Cache their
/// overlays separately so linking doesn't require the headers.
pub fn msvc_vfs_overlay(dirs: &[PathBuf]) -> Result<PathBuf> {
    let key = format!(
        "msvc/vfs-{}-{}",
        crate::VERSION,
        cache::hash(std::env::join_paths(dirs)?.as_encoded_bytes())
    );
    let dir = cache::entry(&key, |out| {
        Ok(std::fs::write(
            out.join("vfs.json"),
            build_vfs_overlay(dirs)?,
        )?)
    })?;
    Ok(dir.join("vfs.json"))
}

fn build_vfs_overlay(roots: &[PathBuf]) -> Result<String> {
    let mut out = String::from("{\"version\":0,\"case-sensitive\":false,\"roots\":[");
    for (i, root) in roots.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_vfs_dir(&mut out, root, &root.to_string_lossy())?;
    }
    out.push_str("]}");
    Ok(out)
}

fn write_vfs_dir(out: &mut String, dir: &Path, name: &str) -> Result<()> {
    out.push_str("{\"type\":\"directory\",\"name\":");
    write_json_str(out, name);
    out.push_str(",\"contents\":[");

    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        let is_dir = if ft.is_dir() {
            true
        } else if ft.is_file() {
            false
        } else if ft.is_symlink() {
            if path.is_dir() {
                true
            } else if path.is_file() {
                false
            } else {
                continue;
            }
        } else {
            continue;
        };
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            path,
            is_dir,
        ));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (i, (entry_name, path, is_dir)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if *is_dir {
            write_vfs_dir(out, path, entry_name)?;
        } else {
            out.push_str("{\"type\":\"file\",\"name\":");
            write_json_str(out, entry_name);
            out.push_str(",\"external-contents\":");
            write_json_str(out, &path.to_string_lossy());
            out.push('}');
        }
    }
    out.push_str("]}");
    Ok(())
}

fn write_json_str(out: &mut String, s: &str) {
    use std::fmt::Write;
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct TargetFlagOptions<'a> {
    libc: &'a Path,
    libcxx: Option<(&'a Path, Pack)>,
    builtins: Option<&'a Path>,
    shims: Option<&'a Path>,
    vfs_overlay: Option<&'a Path>,
    sdkroot: Option<&'a Path>,
    no_default_config: bool,
    codegen: bool,
}

fn build_target_flags(target: &Target, opts: &TargetFlagOptions<'_>) -> Vec<String> {
    let mut f = Vec::new();
    if opts.no_default_config {
        f.push("--no-default-config".into());
    }
    f.push(format!("--target={}", target.clang_triple()));
    f.push("-nostdlibinc".into());
    if let Some((dir, pack)) = opts.libcxx {
        let libcxx = pack.root(dir);
        // libc++'s headers wrap the libc ones, so they must come first.
        f.push("-nostdinc++".into());
        for d in ["libcxx/include", "libcxxabi/include"] {
            f.push("-isystem".into());
            f.push(libcxx.join(d).display().to_string());
        }
        f.extend(match pack {
            Pack::Current => libcxx_defines(target),
            Pack::V18 => libcxx18_defines(target),
        });
    }
    // The builtin headers (stddef.h, stdarg.h, ...) go between libc++ and
    // libc: libc++'s stddef.h `#include_next`s the builtin one, and macOS's
    // own stddef.h, found first, would leave size_t undefined. Stock clang
    // searches its resource directory after every -isystem directory and
    // before -Xclang -internal-[externc-]isystem, while user -idirafter
    // (such as macOS SDKROOT/usr/include) comes after that. Glibc headers
    // need -internal-externc-isystem for implicit `extern "C"` in C++.
    for d in opts.builtins.into_iter().chain(opts.shims) {
        f.push("-isystem".into());
        f.push(d.display().to_string());
    }
    if let Some(vfs) = opts.vfs_overlay {
        f.push("-ivfsoverlay".into());
        f.push(vfs.display().to_string());
    }
    let libc_flag = match target.libc {
        Libc::Glibc(_) => "-internal-externc-isystem",
        _ => "-internal-isystem",
    };
    for d in libc_include_dirs(opts.libc, target) {
        f.extend([
            "-Xclang".into(),
            libc_flag.into(),
            "-Xclang".into(),
            d.display().to_string(),
        ]);
    }
    if target.libc == Libc::Darwin
        && let Some(sdk) = opts.sdkroot
    {
        f.extend([
            "-iframework".into(),
            sdk.join("System/Library/Frameworks").display().to_string(),
            "-idirafter".into(),
            sdk.join("usr/include").display().to_string(),
        ]);
    }
    f.extend(linux_abi_flags(target).iter().map(|s| s.to_string()));
    if matches!(target.arch(), "riscv64gc" | "riscv64a23") {
        let march = if target.arch() == "riscv64a23" {
            "rva23u64"
        } else {
            "rv64gc"
        };
        f.push(format!("-march={march}"));
        f.push("-mabi=lp64d".into());
        if opts.codegen {
            f.push("-mllvm".into());
            f.push("-enable-machine-outliner=never".into());
        }
    }
    match target.libc {
        Libc::Glibc(v) => f.push(format!("-D__GLIBC_MINOR__={}", v.minor)),
        // zig's mingw headers default to UCRT, which gnullvm links; Rust's
        // windows-gnu links the system msvcrt.dll, which these headers call
        // version 0x600.
        Libc::Mingw => {
            if !target.is_gnullvm() {
                f.push("-D__MSVCRT_VERSION__=0x600".into());
            }
            if opts.codegen {
                // GNU-driver equivalent of /Brepro: zeroes COFF timestamps in .o files.
                f.push("-mno-incremental-linker-compatible".into());
            }
        }
        // clang compiles for the BSDs without PIC unless told, but their
        // executables link as PIE, as rustc's do. -fPIC, which shared
        // libraries need, still wins when given.
        // Clang's spelling of /Brepro, as for MinGW.
        Libc::Msvc if opts.codegen => f.push("-mno-incremental-linker-compatible".into()),
        Libc::Bsd(..) => f.push("-fPIE".into()),
        // GCC on illumos defines it; Clang knows illumos only as Solaris.
        Libc::Solarish(crate::Solarish::Illumos) => f.push("-D__illumos__".into()),
        Libc::Wasi => {
            if opts.libcxx.is_some() {
                f.push("-fno-exceptions".into());
            }
            if target.is_wasi_threads() {
                f.extend(
                    ["-pthread", "-matomics", "-mbulk-memory", "-D_REENTRANT"].map(String::from),
                );
            }
        }
        _ => {}
    }
    f
}

/// `(is Apple clang, major version)` from `clang --version`'s first line.
fn parse_version(line: &str) -> Option<(bool, u32)> {
    let rest = line.split("clang version ").nth(1)?;
    let major = rest.split(['.', ' ']).next()?.parse().ok()?;
    Some((line.contains("Apple"), major))
}

fn version_supports_no_default_config(line: &str) -> bool {
    match parse_version(line) {
        Some((true, major)) => major >= 15,
        Some((false, major)) => major >= 16,
        None => false,
    }
}

pub(crate) fn linux_abi_flags(target: &Target) -> &'static [&'static str] {
    match target.arch() {
        "mipsisa32r6" | "mipsisa32r6el" => &["-march=mips32r6", "-mnan=2008"],
        "mipsisa64r6" | "mipsisa64r6el" => &["-march=mips64r6", "-mnan=2008"],
        "mips" | "mipsel" if target.libc == Libc::Musl => &["-march=mips32r2", "-msoft-float"],
        "mips" | "mipsel" => &["-march=mips32r2", "-mfpxx"],
        "mips64" if target.triple == "mips64-openwrt-linux-musl" => {
            &["-march=mips64r2", "-msoft-float"]
        }
        "mips64" | "mips64el" => &["-march=mips64r2"],
        "riscv32gc" => &["-march=rv32gc", "-mabi=ilp32d"],
        // Rust uses the secure PLT, the only kind rust-lld links.
        "powerpc" => &["-msecure-plt"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cross-sysroot-clang-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn default_opts(libc: &Path) -> TargetFlagOptions<'_> {
        TargetFlagOptions {
            libc,
            libcxx: None,
            builtins: None,
            shims: None,
            vfs_overlay: None,
            sdkroot: None,
            no_default_config: false,
            codegen: true,
        }
    }

    #[test]
    fn parses_clang_versions() {
        assert_eq!(
            parse_version("Ubuntu clang version 18.1.3 (1ubuntu1)"),
            Some((false, 18))
        );
        assert_eq!(
            parse_version("Debian clang version 19.1.7 (3+b1)"),
            Some((false, 19))
        );
        assert_eq!(
            parse_version("Apple clang version 17.0.0 (clang-1700.0.13.5)"),
            Some((true, 17))
        );
        assert_eq!(parse_version("clang version 20.1.8"), Some((false, 20)));
        assert_eq!(parse_version("something else"), None);
    }

    #[test]
    fn selects_libcxx_by_compiler_version() {
        let target = Target::parse("x86_64-unknown-linux-gnu").unwrap();
        for (line, expected) in [
            ("clang version 15.0.7", None),
            ("clang version 16.0.0", Some(Pack::V18)),
            ("Debian clang version 19.1.7", Some(Pack::V18)),
            ("clang version 20.1.0", Some(Pack::Current)),
            ("Apple clang version 14.0.3", None),
            ("Apple clang version 15.0.0", Some(Pack::V18)),
            ("Apple clang version 16.0.0", Some(Pack::V18)),
            ("Apple clang version 17.0.0", Some(Pack::Current)),
            ("custom compiler", Some(Pack::Current)),
        ] {
            let clang = Clang::from_parts("clang".into(), None, Some(line.into()));
            assert_eq!(clang.libcxx_pack(&target).ok(), expected, "{line}");
        }
    }

    #[test]
    fn no_default_config_version_gating() {
        let stock15 = Clang::from_parts("clang".into(), None, Some("clang version 15.0.7".into()));
        let stock16 = Clang::from_parts("clang".into(), None, Some("clang version 16.0.0".into()));
        let apple14 = Clang::from_parts(
            "clang".into(),
            None,
            Some("Apple clang version 14.0.3 (clang-1403.0.22.14.1)".into()),
        );
        let apple15 = Clang::from_parts(
            "clang".into(),
            None,
            Some("Apple clang version 15.0.0 (clang-1500.0.40.1)".into()),
        );
        let zig = Clang::from_parts("zig".into(), Some(PathBuf::from("/zig/lib/include")), None);
        let unknown = Clang::from_parts(
            "custom-cc".into(),
            None,
            Some("custom compiler 99.0".into()),
        );

        assert!(!stock15.supports_no_default_config());
        assert!(stock16.supports_no_default_config());
        assert!(!apple14.supports_no_default_config());
        assert!(apple15.supports_no_default_config());
        assert!(zig.supports_no_default_config());
        assert!(!unknown.supports_no_default_config());

        let pack = test_temp_dir("no-default-config");
        let t = Target::parse("aarch64-unknown-linux-gnu.2.28").unwrap();
        let with = build_target_flags(
            &t,
            &TargetFlagOptions {
                no_default_config: true,
                ..default_opts(&pack)
            },
        );
        let without = build_target_flags(&t, &default_opts(&pack));
        assert_eq!(
            with.first().map(String::as_str),
            Some("--no-default-config")
        );
        assert!(!without.iter().any(|a| a == "--no-default-config"));
        let _ = std::fs::remove_dir_all(&pack);
    }

    #[test]
    fn parses_zig_env() {
        let zon = ".{\n    .zig_exe = \"/z/bin/zig\",\n    .lib_dir = \"/z/lib/zig\",\n}";
        assert_eq!(parse_zig_lib_dir(zon), Some(PathBuf::from("/z/lib/zig")));
        let json = "{\n \"zig_exe\": \"C:\\\\z\\\\zig.exe\",\n \"lib_dir\": \"C:\\\\z\\\\lib\",\n}";
        assert_eq!(parse_zig_lib_dir(json), Some(PathBuf::from("C:\\z\\lib")));
    }

    #[test]
    fn libcxx_headers_come_before_libc_headers() {
        let pack = test_temp_dir("include-order");
        for d in [
            "include/aarch64-linux-gnu",
            "include/generic-glibc",
            "include/any-linux-any",
            "include/aarch64-linux-musl",
            "include/generic-musl",
            "include/any-darwin-any",
        ] {
            std::fs::create_dir_all(pack.join(d)).unwrap();
        }

        let glibc = Target::parse("aarch64-unknown-linux-gnu.2.28").unwrap();
        let f = build_target_flags(
            &glibc,
            &TargetFlagOptions {
                libcxx: Some((Path::new("/libcxx"), Pack::Current)),
                builtins: Some(Path::new("/zig/lib/include")),
                ..default_opts(&pack)
            },
        );
        let pos = |s: &str| f.iter().position(|a| a.ends_with(s)).unwrap();
        assert_eq!(f[pos("libcxx/include") - 1], "-isystem");
        assert_eq!(f[pos("libcxxabi/include") - 1], "-isystem");
        assert_eq!(f[pos("/zig/lib/include") - 1], "-isystem");
        assert!(pos("libcxx/include") < pos("/zig/lib/include"));
        assert!(pos("/zig/lib/include") < pos("aarch64-linux-gnu"));
        assert!(pos("aarch64-linux-gnu") < pos("generic-glibc"));
        assert!(!f.iter().any(|a| a == "-idirafter"));
        for dir in ["aarch64-linux-gnu", "generic-glibc", "any-linux-any"] {
            let i = pos(dir);
            assert_eq!(
                &f[i - 3..i],
                ["-Xclang", "-internal-externc-isystem", "-Xclang"]
            );
        }
        assert!(f.contains(&"-D__GLIBC_MINOR__=28".to_string()));
        assert!(
            !build_target_flags(&glibc, &default_opts(&pack))
                .iter()
                .any(|a| a.contains("libcxx"))
        );

        let musl = Target::parse("aarch64-unknown-linux-musl").unwrap();
        let mf = build_target_flags(&musl, &default_opts(&pack));
        let mpos = |s: &str| mf.iter().position(|a| a.ends_with(s)).unwrap();
        assert!(!mf.iter().any(|a| a == "-idirafter"));
        assert!(!mf.iter().any(|a| a == "-internal-externc-isystem"));
        for dir in ["aarch64-linux-musl", "generic-musl", "any-linux-any"] {
            let i = mpos(dir);
            assert_eq!(&mf[i - 3..i], ["-Xclang", "-internal-isystem", "-Xclang"]);
        }

        let darwin = Target::parse("aarch64-apple-darwin").unwrap();
        let df = build_target_flags(
            &darwin,
            &TargetFlagOptions {
                shims: Some(Path::new("/darwin-shims")),
                ..default_opts(&pack)
            },
        );
        let shim_pos = df.iter().position(|a| a == "/darwin-shims").unwrap();
        let libc_pos = df
            .iter()
            .position(|a| a.ends_with("any-darwin-any"))
            .unwrap();
        assert_eq!(df[shim_pos - 1], "-isystem");
        assert!(shim_pos < libc_pos);
        assert_eq!(
            &df[libc_pos - 3..libc_pos],
            ["-Xclang", "-internal-isystem", "-Xclang"]
        );

        let _ = std::fs::remove_dir_all(&pack);
    }

    #[test]
    fn riscv64_flags() {
        let pack = test_temp_dir("riscv64");
        for (spec, march) in [
            ("riscv64gc-unknown-linux-gnu.2.29", "-march=rv64gc"),
            ("riscv64a23-unknown-linux-gnu.2.39", "-march=rva23u64"),
        ] {
            let rv = Target::parse(spec).unwrap();
            let compile = build_target_flags(&rv, &default_opts(&pack));
            assert!(compile.windows(4).any(|w| {
                w == [
                    march,
                    "-mabi=lp64d",
                    "-mllvm",
                    "-enable-machine-outliner=never",
                ]
            }));
        }

        let x86 = Target::parse("x86_64-unknown-linux-gnu.2.28").unwrap();
        let x86_flags = build_target_flags(&x86, &default_opts(&pack));
        assert!(!x86_flags.iter().any(|a| a.starts_with("-march=")));
        assert!(!x86_flags.iter().any(|a| a == "-mllvm"));
        let _ = std::fs::remove_dir_all(&pack);
    }

    #[test]
    fn mingw_flags_and_case_insensitive_vfs_overlay() {
        let pack = test_temp_dir("mingw-vfs");
        let inc = pack.join("include/any-windows-any");
        std::fs::create_dir_all(inc.join("sys")).unwrap();
        std::fs::create_dir_all(pack.join("parts")).unwrap();
        std::fs::write(pack.join("parts/windows"), "0.17.1-3\n").unwrap();
        std::fs::write(inc.join("windows.h"), "#define WIN_VFS_OK 42\n").unwrap();
        std::fs::write(inc.join("sys/sub.h"), "#define SUB_VFS_OK 7\n").unwrap();

        // Cache key includes pack id and hash of the include path.
        let key = windows_vfs_cache_key(&pack, &inc);
        assert!(key.starts_with("windows/vfs-0.17.1-3-"), "key={key}");

        // JSON escaping handles quotes, backslashes, and control characters.
        let mut escaped = String::new();
        write_json_str(&mut escaped, "a\"b\\c\n\t\x01");
        assert_eq!(escaped, "\"a\\\"b\\\\c\\n\\t\\u0001\"");

        // Generated VFS overlay has sorted deterministic entries.
        let json = build_vfs_overlay(std::slice::from_ref(&inc)).unwrap();
        assert!(json.starts_with("{\"version\":0,\"case-sensitive\":false,\"roots\":["));
        let sub_pos = json.find("\"name\":\"sys\"").unwrap();
        let win_pos = json.find("\"name\":\"windows.h\"").unwrap();
        assert!(sub_pos < win_pos, "entries should be sorted: {json}");

        let vfs_path = pack.join("vfs.json");
        std::fs::write(&vfs_path, &json).unwrap();

        let gnu = Target::parse("x86_64-pc-windows-gnu").unwrap();
        let gnu_flags = build_target_flags(
            &gnu,
            &TargetFlagOptions {
                vfs_overlay: Some(&vfs_path),
                ..default_opts(&pack)
            },
        );
        assert!(gnu_flags.contains(&"-D__MSVCRT_VERSION__=0x600".to_string()));
        assert!(gnu_flags.contains(&"-mno-incremental-linker-compatible".to_string()));
        assert!(
            gnu_flags
                .windows(2)
                .any(|w| w[0] == "-ivfsoverlay" && w[1] == vfs_path.display().to_string())
        );

        let gnullvm = Target::parse("x86_64-pc-windows-gnullvm").unwrap();
        let gnullvm_flags = build_target_flags(&gnullvm, &default_opts(&pack));
        assert!(
            !gnullvm_flags
                .iter()
                .any(|a| a.contains("__MSVCRT_VERSION__"))
        );
        assert!(gnullvm_flags.contains(&"-mno-incremental-linker-compatible".to_string()));

        // Real clang compilation of mixed-case includes via the generated VFS overlay.
        if let Ok(clang) = find(&gnu) {
            let src = pack.join("test.c");
            std::fs::write(
                &src,
                "#include <WiNdOwS.H>\n#include <SyS/SuB.H>\nint v = WIN_VFS_OK + SUB_VFS_OK;\n",
            )
            .unwrap();
            let flags = build_target_flags(
                &gnu,
                &TargetFlagOptions {
                    vfs_overlay: Some(&vfs_path),
                    no_default_config: clang.supports_no_default_config(),
                    ..default_opts(&pack)
                },
            );
            let out = clang
                .command()
                .args(&flags)
                .args(["-fsyntax-only", "-H"])
                .arg(&src)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "clang failed:\n{stderr}");
            assert!(
                stderr.contains("windows.h") && stderr.contains("sub.h"),
                "VFS overlay did not resolve lowercase external-contents:\n{stderr}"
            );
        }

        let _ = std::fs::remove_dir_all(&pack);
    }

    #[test]
    fn bindgen_args_shape_and_clang_syntax_check() {
        let pack = test_temp_dir("bindgen");
        for d in [
            "include/any-darwin-any",
            "include/riscv-linux-gnu",
            "include/generic-glibc",
            "include/any-windows-any",
        ] {
            std::fs::create_dir_all(pack.join(d)).unwrap();
        }
        let sdk = pack.join("MacOSX.sdk");
        std::fs::create_dir_all(sdk.join("System/Library/Frameworks")).unwrap();
        std::fs::create_dir_all(sdk.join("usr/include")).unwrap();

        let darwin = Target::parse("aarch64-apple-darwin").unwrap();
        let df = build_target_flags(
            &darwin,
            &TargetFlagOptions {
                shims: Some(Path::new("/darwin-shims")),
                sdkroot: Some(&sdk),
                no_default_config: true,
                codegen: false,
                ..default_opts(&pack)
            },
        );
        let libc_pos = df
            .iter()
            .position(|a| a.ends_with("any-darwin-any"))
            .unwrap();
        let fw_pos = df.iter().position(|a| a == "-iframework").unwrap();
        let sdk_inc_pos = df.iter().position(|a| a == "-idirafter").unwrap();
        assert_eq!(
            df[fw_pos + 1],
            sdk.join("System/Library/Frameworks").display().to_string()
        );
        assert_eq!(
            df[sdk_inc_pos + 1],
            sdk.join("usr/include").display().to_string()
        );
        assert!(libc_pos < sdk_inc_pos);
        assert!(!df.iter().any(|a| a.contains("libcxx")));

        let rv = Target::parse("riscv64gc-unknown-linux-gnu.2.29").unwrap();
        let rvf = build_target_flags(
            &rv,
            &TargetFlagOptions {
                sdkroot: Some(&sdk),
                no_default_config: true,
                codegen: false,
                ..default_opts(&pack)
            },
        );
        assert!(rvf.contains(&"-march=rv64gc".to_string()));
        assert!(rvf.contains(&"-mabi=lp64d".to_string()));
        assert!(rvf.contains(&"-D__GLIBC_MINOR__=29".to_string()));
        assert!(!rvf.iter().any(|a| a == "-mllvm"));
        assert!(!rvf.iter().any(|a| a == "-enable-machine-outliner=never"));
        assert!(!rvf.iter().any(|a| a == "-iframework"));

        let mingw = Target::parse("x86_64-pc-windows-gnu").unwrap();
        let mf = build_target_flags(
            &mingw,
            &TargetFlagOptions {
                no_default_config: true,
                codegen: false,
                ..default_opts(&pack)
            },
        );
        assert!(mf.contains(&"-D__MSVCRT_VERSION__=0x600".to_string()));
        assert!(!mf.iter().any(|a| a == "-mno-incremental-linker-compatible"));

        if let Ok(clang) = find(&darwin) {
            let src = pack.join("probe.c");
            std::fs::write(&src, "int ok(void) { return 0; }\n").unwrap();
            for (target, sdkroot) in [(&darwin, Some(sdk.as_path())), (&rv, None), (&mingw, None)] {
                let flags = build_target_flags(
                    target,
                    &TargetFlagOptions {
                        sdkroot,
                        no_default_config: clang.supports_no_default_config(),
                        codegen: false,
                        ..default_opts(&pack)
                    },
                );
                let out = clang
                    .command()
                    .args(&flags)
                    .args(["-fsyntax-only", "-Werror"])
                    .arg(&src)
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    out.status.success(),
                    "clang -fsyntax-only -Werror failed for {target}:\n{stderr}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&pack);
    }

    #[test]
    fn wasi_cxx_defines_and_target_flags() {
        let pack = test_temp_dir("wasi-flags");
        for d in ["include/wasm-wasi-musl", "include/generic-musl"] {
            std::fs::create_dir_all(pack.join(d)).unwrap();
        }

        let clang20 = Clang::from_parts("clang".into(), None, Some("clang version 20.1.0".into()));

        for spec in ["wasm32-wasip1", "wasm32-wasip2"] {
            let t = Target::parse(spec).unwrap();
            clang20.check_cxx_version(&t).unwrap();
            let defs = libcxx_defines(&t);
            assert!(
                defs.contains(&"-D_LIBCPP_HAS_THREADS=0".to_string()),
                "{spec}"
            );
            assert!(
                defs.contains(&"-D_LIBCPP_HAS_FILESYSTEM=0".to_string()),
                "{spec}"
            );
            assert!(
                defs.contains(&"-D_LIBCPP_HAS_MUSL_LIBC=1".to_string()),
                "{spec}"
            );
            assert!(
                !defs.contains(&"-D_LIBCPP_HAS_TIME_ZONE_DATABASE".to_string()),
                "{spec}"
            );

            let c_flags = build_target_flags(&t, &default_opts(&pack));
            assert!(!c_flags.contains(&"-fno-exceptions".to_string()));
            assert!(!c_flags.contains(&"-pthread".to_string()));

            let cxx_flags = build_target_flags(
                &t,
                &TargetFlagOptions {
                    libcxx: Some((Path::new("/libcxx"), Pack::Current)),
                    ..default_opts(&pack)
                },
            );
            assert!(cxx_flags.contains(&"-fno-exceptions".to_string()));
            assert!(!cxx_flags.contains(&"-pthread".to_string()));
        }

        let threads = Target::parse("wasm32-wasip1-threads").unwrap();
        clang20.check_cxx_version(&threads).unwrap();
        let defs = libcxx_defines(&threads);
        assert!(defs.contains(&"-D_LIBCPP_HAS_THREADS=1".to_string()));
        assert!(defs.contains(&"-D_LIBCPP_HAS_FILESYSTEM=0".to_string()));
        assert!(defs.contains(&"-D_LIBCPP_HAS_MUSL_LIBC=1".to_string()));

        let c_flags = build_target_flags(&threads, &default_opts(&pack));
        for flag in ["-pthread", "-matomics", "-mbulk-memory", "-D_REENTRANT"] {
            assert!(c_flags.contains(&flag.to_string()), "missing {flag}");
        }
        assert!(!c_flags.contains(&"-fno-exceptions".to_string()));

        let cxx_flags = build_target_flags(
            &threads,
            &TargetFlagOptions {
                libcxx: Some((Path::new("/libcxx"), Pack::Current)),
                ..default_opts(&pack)
            },
        );
        for flag in [
            "-fno-exceptions",
            "-pthread",
            "-matomics",
            "-mbulk-memory",
            "-D_REENTRANT",
        ] {
            assert!(cxx_flags.contains(&flag.to_string()), "missing {flag}");
        }

        let _ = std::fs::remove_dir_all(&pack);
    }
}
