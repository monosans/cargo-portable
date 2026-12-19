//! `cargo portable`: cross-compile portable Rust binaries without Docker,
//! `gcc`, or preinstalled cross-compiler sysroots. The same executable is the
//! `cc`, `c++`, `ar`, `ranlib`, and `nm` driver, chosen by its invocation name.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail};
use cargo_config::CargoConfig;
use cargo_portable::{Setup, Target, Toolchain, UNIVERSAL2, cross_sysroot, expand_targets};
use cross_sysroot::clang::Clang;

mod audit_elf;
mod build;
mod cargo_config;
mod config;
mod discovery;
mod ios;
mod runner;
#[cfg(feature = "self-update")]
mod self_update;

const USAGE: &str = "\
cargo-portable: cross-compile portable Rust binaries without Docker, gcc, or preinstalled cross-compiler sysroots

usage:
  cargo portable build --target <target> [--audit] [--isolated] [cargo args]
  cargo portable <build|check|clippy|test|run|rustc|doc|install> [--target <target> [--native-prefix <dir>]] [cargo args]
  cargo portable <other cargo subcommand> [subcommand words] [--target <target>] [args]
  cargo portable targets [--json]
  cargo portable doctor --target <target> [--json] [--project [--manifest-path <path>] [--native-prefix <dir>]]
  cargo portable env --target <target> [--native-prefix <dir>] [--shell sh|fish|powershell] [--cmake] [--bindgen] [--manifest-path <path>]
  cargo portable sysroot --target <target>
  cargo portable prepare --target <spec> [--target <spec> ...] [--compiler-rt] [--cxx] [--offline]
  cargo portable cache <dir|list|verify|clean>
  cargo portable self update [--dry-run] [--version <version>]
  cargo portable fetch-macos-sdk [--version <ver>] [--catalog-url <url>] [--list]
  cargo portable fetch-msvc-sdk [--accept-license] [--arch <arch>] [--crt-version <ver>] [--sdk-version <ver>] [--list]
  cargo portable <cc|c++> --target <target> [--native-prefix <dir>] [clang/gcc args]
  cargo portable clang [clang args] (with the embedded-clang feature)
  cargo portable nm [options] <file>...
  cargo portable audit [--json] [--deny-absolute-rpath] [--recursive --sysroot <root>] [--target <target>] <file>...
  cargo portable --licenses  Show bundled third-party notices

Without --target, Cargo subcommands run without cross-compilation setup.

run and test: [--runner qemu|wine|wasmtime] [--runtime <root>] [-- <args>...]
  QEMU needs a real --runtime for glibc, not the generated link stubs.
  Existing Cargo runners take precedence.

targets: <arch>-unknown-linux-gnu*[.<glibc version>], <arch>-unknown-linux-musl*,
         mips64-openwrt-linux-musl (use cargo +nightly portable with rust-src
         for Linux targets without prebuilt Rust standard libraries),
         {aarch64,x86_64,i686}-linux-android.<minSdk>,
         {arm,armv7,thumbv7neon}-linux-androideabi.<minSdk>
         (Rust and C JNI cdylibs; set ANDROID_NDK_HOME to NDK r28 or newer),
         <arch>-unknown-freebsd[.<release>], <arch>-unknown-netbsd[.<release>],
         {x86_64,aarch64,riscv64gc}-unknown-openbsd[.<release>] (nightly with rust-src),
         x86_64-unknown-illumos, x86_64-pc-solaris,
         wasm32-wasip1, wasm32-wasip2,
         <arch>-apple-darwin[.<version>], {x86_64,i686}-pc-windows-gnu,
         aarch64-apple-ios[.<version>], aarch64-apple-ios-sim[.<version>] (build: Rust staticlib only),
         {x86_64,aarch64}-pc-windows-gnullvm,
         {x86_64,aarch64,i686}-pc-windows-msvc (after fetch-msvc-sdk),
         universal2-apple-darwin[.<version>] (builds both macOS targets; `build` merges
         them into target/universal2-apple-darwin)
";

const SELF_UPDATE_USAGE: &str = "\
Update cargo-portable installed by the GitHub release shell or PowerShell installer
Installation requires an authenticated GitHub CLI (gh) to verify build attestations.

usage:
  cargo portable self update [--dry-run] [--version <version>]

  --dry-run            Report the update without installing it
  --version <version>  Install a specific release, even an older one (default: latest stable)
";

const ENV_USAGE: &str = "\
Print environment variables to cross compile with plain cargo

usage:
  cargo portable env --target <target> [--native-prefix <dir>] [--shell sh|fish|powershell] [--cmake] [--bindgen] [--manifest-path <path>]

--native-prefix adds a dependency installation for one target, including
its headers, libraries and pkg-config files, without replacing the sysroot

--cmake also sets CMAKE_TOOLCHAIN_FILE_<target> to a CMake toolchain file
for the `cmake` crate, which stops CMake from finding the host's headers
and libraries

--bindgen also sets BINDGEN_EXTRA_CLANG_ARGS_<target> with the target and
header pack flags for bindgen
";

const PREPARE_USAGE: &str = "\
Warm sysroots and C headers, optionally building compiler builtins or the C++ runtime

usage:
  cargo portable prepare --target <spec> [--target <spec> ...] [--compiler-rt] [--cxx] [--offline]

Install Rust targets first. For MSVC, run fetch-msvc-sdk separately.
";

const CACHE_USAGE: &str = "\
Manage cargo-portable's cache, independently of Cargo and rustup

usage:
  cargo portable cache dir      Print the cache directory
  cargo portable cache list     List managed entries
  cargo portable cache verify   Check cached contents without downloading
  cargo portable cache clean    Remove managed entries, including cached SDKs
";

const TARGETS_USAGE: &str = "List supported mappings and Rust standard library installation status

usage:
  cargo portable targets [--json]
";

const DOCTOR_USAGE: &str =
    "Check build prerequisites without preparing a sysroot or downloading assets

usage:
  cargo portable doctor --target <target> [--json] [--project [--manifest-path <path>] [--native-prefix <dir>]]

--project checks Cargo metadata and native dependencies without running build scripts.
Blockers return a nonzero exit status. Optional tools and project findings do not.
";

const SYSROOT_USAGE: &str = "\
Prepare and print the sysroot path for each target

usage:
  cargo portable sysroot --target <target>
";

const FETCH_MACOS_SDK_USAGE: &str = "\
Fetch and cache an official macOS SDK from Apple's Software Update catalog

usage:
  cargo portable fetch-macos-sdk [--version <ver>] [--catalog-url <url>] [--list]

Prints the cached SDK path to stdout, suitable for:
  export SDKROOT=\"$(cargo portable fetch-macos-sdk)\"

options:
  --version <ver>      Select a specific SDK version (e.g. 15.4, 15, or MacOSX15.4.sdk)
  --catalog-url <url>  Override Apple's Software Update catalog URL
  --list               List available SDK packages from the catalog without downloading
";

const FETCH_MSVC_SDK_USAGE: &str = "\
Fetch Microsoft's Visual C++ runtime and Windows SDK, which
*-pc-windows-msvc targets build with, from Microsoft's Visual Studio servers

usage:
  cargo portable fetch-msvc-sdk [--accept-license] [--arch <arch>] [--crt-version <ver>] [--sdk-version <ver>] [--list]

The files come under the Visual Studio Build Tools license, which asks to be
accepted first. Builds then use the SDK this fetched last for their
architecture; set CARGO_PORTABLE_MSVC_SDK to use another one, such as an
`xwin splat` output. Prints each fetched SDK's path to stdout.

options:
  --accept-license     Accept Microsoft's license without asking
  --arch <arch>        x86_64 (default), aarch64, or i686; repeat or separate with commas
  --crt-version <ver>  Pin the Visual C++ runtime (e.g. 14.44); default: 14.51, the newest clang 20 can use
  --sdk-version <ver>  Pin the Windows SDK (e.g. 10.0.26100); default: the newest
  --list               List the available versions without downloading them
";

const CC_USAGE: &str = "\
Compile and link C or C++ for a target, as Cargo builds do

usage:
  cargo portable cc --target <target> [--native-prefix <dir>] [clang/gcc args]
  cargo portable c++ --target <target> [--native-prefix <dir>] [clang/gcc args]

Runs the same driver as the `cc` and `c++` wrappers that `cargo portable`
gives Cargo, with the same sysroot, headers, and rust-lld link, for example:
  cargo portable cc --target aarch64-unknown-linux-gnu.2.17 hello.c -o hello
  cargo portable c++ --target x86_64-pc-windows-gnullvm hello.cpp -o hello.exe

For GNU/Linux, use -stdlib=libstdc++ to select g++'s headers and static
runtime, or set CARGO_PORTABLE_GXX to the target's g++ executable.

Every other argument goes to the driver. Pass exactly one target;
universal2-apple-darwin is not supported here.
";

const AUDIT_USAGE: &str = "\
Report ELF architecture, interpreter, dependencies, RPATH/RUNPATH, minimum
glibc and GLIBCXX, CXXABI, GCC and FBSD version requirements; Mach-O architecture,
minimum macOS, dylibs and rpaths per slice; or PE architecture, subsystem,
declared subsystem version, DLL imports and runtime libraries.

usage:
  cargo portable audit [--json] [--deny-absolute-rpath] [--recursive --sysroot <root>] [--target <target>] <file>...

--recursive checks PT_INTERP and follows DT_NEEDED inside --sysroot only.
It checks required versions against each versioned library it resolves.
Requires a Linux GNU --target.
Stage the input under that root to use its $ORIGIN search paths.
--json writes one array of per-file reports to stdout, even on check failures.
--deny-absolute-rpath fails on any RPATH or RUNPATH entry starting with /.
For *-apple-darwin[.<version>], require the requested slice (both for
universal2) and check its deployment minimum against any explicit version.
For Linux GNU, check architecture and the target's standard interpreter path,
and list symbols requiring newer glibc than the target's version (2.17 on
most targets without a suffix). For musl and the BSDs, check architecture and
the standard interpreter path; for FreeBSD, warn about symbol versions newer
than the target's release, which may be backported.
For Windows, check format and architecture. PE imports do not establish
a compiler or minimum Windows version. Files are only read, never executed.
";

const CARGO_COMMANDS: &[&str] = &[
    "build", "b", "check", "c", "clippy", "test", "t", "run", "r", "rustc", "doc", "install",
    "bench",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shell {
    Sh,
    Fish,
    Powershell,
}

impl Shell {
    fn parse(s: &str) -> Result<Self> {
        match s {
            "sh" => Ok(Self::Sh),
            "fish" => Ok(Self::Fish),
            "powershell" | "pwsh" => Ok(Self::Powershell),
            other => bail!("unsupported shell `{other}` (expected sh, fish, or powershell)"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    UsageError,
    Help(&'static str),
    Licenses,
    Version,
    Prepare {
        targets: Vec<Target>,
        compiler_rt: bool,
        cxx: bool,
    },
    Cache(CacheCommand),
    #[cfg(feature = "self-update")]
    SelfUpdate {
        version: Option<String>,
        dry_run: bool,
    },
    #[cfg(feature = "embedded-clang")]
    Clang(Vec<OsString>),
    Nm(Vec<OsString>),
    Targets {
        json: bool,
    },
    Doctor {
        targets: Vec<Target>,
        json: bool,
        project: Option<discovery::Project>,
    },
    Sysroot {
        targets: Vec<Target>,
    },
    Audit {
        target: Option<Target>,
        sysroot: Option<PathBuf>,
        json: bool,
        deny_absolute_rpath: bool,
        files: Vec<PathBuf>,
    },
    FetchMacosSdk {
        version: Option<String>,
        catalog_url: Option<String>,
        list: bool,
    },
    FetchMsvcSdk {
        arches: Vec<String>,
        crt_version: Option<String>,
        sdk_version: Option<String>,
        accept_license: bool,
        list: bool,
    },
    Env {
        targets: Vec<Target>,
        native_prefix: Option<PathBuf>,
        shell: Shell,
        cmake: bool,
        bindgen: bool,
        manifest_path: Option<PathBuf>,
    },
    CargoPassthrough {
        subcommand: String,
        args: Vec<OsString>,
    },
    Cc {
        target: Target,
        native_prefix: Option<PathBuf>,
        args: Vec<OsString>,
        cxx: bool,
    },
    IosBuild {
        target: ios::Target,
        build: BuildOptions,
        rest: Vec<OsString>,
        user_message_format: Option<String>,
    },
    Cargo(CargoArgs),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BuildOptions {
    audit: bool,
    isolated: bool,
    target_dir: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct CargoArgs {
    build: BuildOptions,
    subcommand: String,
    targets: Vec<Target>,
    native_prefix: Option<PathBuf>,
    rest: Vec<OsString>,
    universal: bool,
    manifest_path: Option<PathBuf>,
    user_message_format: Option<String>,
    runner: Option<runner::Runner>,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("cargo-portable: error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode> {
    if let Some(code) = cargo_portable::run_wrapper_cli()? {
        return Ok(code);
    }

    // Cargo runs wrappers from package directories, not necessarily our cwd.
    if std::env::var_os("CARGO_PORTABLE_CACHE_DIR").is_some_and(|p| Path::new(&p).is_relative()) {
        let root = cross_sysroot::cache::root()?;
        // SAFETY: no threads have been started at this point.
        unsafe { std::env::set_var("CARGO_PORTABLE_CACHE_DIR", root) };
    }
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let cmd = usize::from(args.first().is_some_and(|s| s == "portable"));
    let native = matches!(
        args.get(cmd).and_then(|s| s.to_str()),
        Some(
            "self"
                | "prepare"
                | "sysroot"
                | "env"
                | "cc"
                | "c++"
                | "fetch-msvc-sdk"
                | "fetch-macos-sdk"
        )
    );
    let offline_flag = args
        .iter()
        .take_while(|s| *s != "--")
        .position(|s| s == "--offline" || (!native && s == "--frozen"));
    if let Some(i) = offline_flag.filter(|_| native) {
        args.remove(i);
    }
    let action = parse_cli(args)?;
    let config = match &action {
        CliAction::Cargo(args) => config::Config::load(&args.subcommand, &args.rest)?,
        _ if native && offline_flag.is_none() => config::Config::load("", &[])?,
        _ => config::Config::default(),
    };
    let offline = if offline_flag.is_some() {
        Some(true)
    } else {
        config.offline()
    };
    if let Some(offline) = offline {
        // SAFETY: startup is still single-threaded. Cargo metadata, build
        // scripts and wrappers must inherit the same policy as setup.
        unsafe { std::env::set_var("CARGO_NET_OFFLINE", offline.to_string()) };
    }
    match action {
        #[cfg(feature = "self-update")]
        CliAction::SelfUpdate { version, dry_run } => {
            self_update::run(version, dry_run)?;
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(feature = "embedded-clang")]
        CliAction::Clang(args) => {
            let mut cmd = Command::new(cross_sysroot::clang::embedded()?);
            cmd.args(args);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                Err(cmd.exec()).context("failed to run embedded clang")
            }
            #[cfg(not(unix))]
            {
                let status = cmd.status().context("failed to run embedded clang")?;
                Ok(cargo_portable::child_exit_code(status.code()))
            }
        }
        CliAction::Nm(args) => cargo_portable::nm::run(args),
        CliAction::UsageError => {
            eprint!("{USAGE}");
            Ok(ExitCode::FAILURE)
        }
        CliAction::Help(text) => {
            print!("{text}");
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Licenses => {
            print!("{}", cross_sysroot::VENDORED_LICENSES);
            #[cfg(feature = "embedded-notices")]
            {
                let data = include_bytes!(env!("CARGO_PORTABLE_RUST_NOTICES"));
                let mut notices = lzma_rust2::XzReader::new(&data[..], false);
                std::io::copy(&mut notices, &mut std::io::stdout().lock())?;
            }
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Version => {
            println!("cargo-portable {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        CliAction::Targets { json } => discovery::list(json),
        CliAction::Doctor {
            targets,
            json,
            project,
        } => discovery::doctor(&targets, json, project.as_ref()),
        CliAction::Sysroot { targets } => run_sysroot(targets),
        CliAction::Prepare {
            targets,
            compiler_rt,
            cxx,
        } => run_prepare(targets, compiler_rt, cxx),
        CliAction::Cache(command) => run_cache(command),
        CliAction::Audit {
            target,
            sysroot,
            json,
            deny_absolute_rpath,
            files,
        } => run_audit(target, sysroot, json, deny_absolute_rpath, files),
        CliAction::FetchMacosSdk {
            version,
            catalog_url,
            list,
        } => run_fetch_macos_sdk(version, catalog_url, list),
        CliAction::FetchMsvcSdk {
            arches,
            crt_version,
            sdk_version,
            accept_license,
            list,
        } => run_fetch_msvc_sdk(arches, crt_version, sdk_version, accept_license, list),
        CliAction::Env {
            targets,
            native_prefix,
            shell,
            cmake,
            bindgen,
            manifest_path,
        } => print_env(targets, native_prefix, shell, cmake, bindgen, manifest_path),
        CliAction::Cc {
            target,
            native_prefix,
            args,
            cxx,
        } => {
            // Leave probing to the driver: compile-only invocations may not need Rust.
            let config = CargoConfig::current()?;
            // SAFETY: CLI startup is still single-threaded.
            unsafe { std::env::set_var("RUSTC", config.rustc) };
            cargo_portable::run_cc_cli(&target, args, cxx, native_prefix.as_deref())
        }
        CliAction::CargoPassthrough { subcommand, args } => {
            if matches!(subcommand.as_str(), "build" | "b") {
                println!(
                    "Portable build options:\n  --audit     Check linked outputs against the deployment target\n  --isolated  Separate Cargo output directories by deployment target\n"
                );
            }
            let status = Command::new(cargo())
                .arg(subcommand)
                .args(args)
                .status()
                .context("failed to run cargo")?;
            Ok(cargo_portable::child_exit_code(status.code()))
        }
        CliAction::IosBuild {
            target,
            build,
            rest,
            user_message_format,
        } => target.build(build, &rest, user_message_format.as_deref()),
        CliAction::Cargo(args) => run_cargo(args, &config),
    }
}

fn strip_os_prefix<'a>(arg: &'a OsStr, prefix: &str) -> Option<&'a OsStr> {
    let rest = arg.as_encoded_bytes().strip_prefix(prefix.as_bytes())?;
    // SAFETY: `prefix` is valid UTF-8, so splitting immediately after it
    // preserves the OsStr encoding invariant guaranteed by `as_encoded_bytes`.
    Some(unsafe { OsStr::from_encoded_bytes_unchecked(rest) })
}

fn os_to_utf8(val: &OsStr, flag: &str) -> Result<String> {
    val.to_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("non-UTF-8 value for {flag}: {val:?}"))
}

fn parse_cli(mut args: Vec<OsString>) -> Result<CliAction> {
    // `cargo portable ...` passes "portable" as the first argument.
    if args.first().is_some_and(|a| a == "portable") {
        args.remove(0);
    }
    if args.is_empty() {
        return Ok(CliAction::UsageError);
    }
    let cmd = args
        .remove(0)
        .into_string()
        .map_err(|a| anyhow::anyhow!("non-UTF-8 command {a:?}"))?;
    match cmd.as_str() {
        "-h" | "--help" => Ok(CliAction::Help(USAGE)),
        "help" => parse_help(args),
        "-V" | "--version" => Ok(CliAction::Version),
        "--licenses" => Ok(CliAction::Licenses),
        "self" => parse_self(args),
        "cache" => match args.as_slice() {
            [op] if op == "-h" || op == "--help" => Ok(CliAction::Help(CACHE_USAGE)),
            [op] if op == "dir" => Ok(CliAction::Cache(CacheCommand::Dir)),
            [op] if op == "list" => Ok(CliAction::Cache(CacheCommand::List)),
            [op] if op == "verify" => Ok(CliAction::Cache(CacheCommand::Verify)),
            [op] if op == "clean" => Ok(CliAction::Cache(CacheCommand::Clean)),
            _ => bail!("expected one cache command\n\n{CACHE_USAGE}"),
        },
        #[cfg(feature = "embedded-clang")]
        "clang" => Ok(CliAction::Clang(args)),
        #[cfg(not(feature = "embedded-clang"))]
        "clang" => bail!("this binary was built without the `embedded-clang` feature"),
        "targets" => match args.as_slice() {
            [] => Ok(CliAction::Targets { json: false }),
            [a] if a == "--json" => Ok(CliAction::Targets { json: true }),
            [a] if a == "--help" || a == "-h" => Ok(CliAction::Help(TARGETS_USAGE)),
            _ => bail!("unexpected arguments for `targets`\n\n{TARGETS_USAGE}"),
        },
        "sysroot" | "doctor" | "prepare" => parse_target_args(&cmd, args),
        "audit" => parse_audit(args),
        "nm" => Ok(CliAction::Nm(args)),
        "fetch-macos-sdk" => parse_fetch_macos_sdk(args),
        "fetch-msvc-sdk" => parse_fetch_msvc_sdk(args),
        "env" => parse_env(args),
        "cc" => parse_cc(args, false),
        "c++" => parse_cc(args, true),
        c if c.starts_with('+') => bail!(
            "put the toolchain before `portable`, as in `cargo {c} portable {}`",
            args.first()
                .map(|a| a.to_string_lossy())
                .unwrap_or("build".into())
        ),
        // Cargo's own subcommands and installed ones such as `nextest`.
        c if !c.starts_with('-') => parse_cargo(c, args),
        other => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}

fn parse_help(args: Vec<OsString>) -> Result<CliAction> {
    let mut it = args.into_iter();
    let Some(topic) = it.next() else {
        return Ok(CliAction::Help(USAGE));
    };
    if topic == "self" && matches!(it.as_slice(), [cmd] if cmd == "update") {
        return Ok(CliAction::Help(SELF_UPDATE_USAGE));
    }
    if let Some(extra) = it.next() {
        bail!(
            "unexpected argument `{}` for `help`",
            extra.to_string_lossy()
        );
    }
    let topic = topic
        .into_string()
        .map_err(|a| anyhow::anyhow!("non-UTF-8 command {a:?}"))?;
    match topic.as_str() {
        "self" => Ok(CliAction::Help(SELF_UPDATE_USAGE)),
        "clang" => parse_cli(vec!["clang".into(), "--help".into()]),
        "env" => Ok(CliAction::Help(ENV_USAGE)),
        "targets" => Ok(CliAction::Help(TARGETS_USAGE)),
        "doctor" => Ok(CliAction::Help(DOCTOR_USAGE)),
        "sysroot" => Ok(CliAction::Help(SYSROOT_USAGE)),
        "prepare" => Ok(CliAction::Help(PREPARE_USAGE)),
        "cache" => Ok(CliAction::Help(CACHE_USAGE)),
        "audit" => Ok(CliAction::Help(AUDIT_USAGE)),
        "nm" => Ok(CliAction::Nm(vec!["--help".into()])),
        "fetch-macos-sdk" => Ok(CliAction::Help(FETCH_MACOS_SDK_USAGE)),
        "fetch-msvc-sdk" => Ok(CliAction::Help(FETCH_MSVC_SDK_USAGE)),
        "cc" | "c++" => Ok(CliAction::Help(CC_USAGE)),
        c if !c.starts_with('-') => Ok(CliAction::CargoPassthrough {
            subcommand: c.to_string(),
            args: vec![OsString::from("--help")],
        }),
        other => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}

fn parse_self(args: Vec<OsString>) -> Result<CliAction> {
    let mut args = args.into_iter();
    match args.next().as_deref().and_then(OsStr::to_str) {
        Some("-h" | "--help") => return Ok(CliAction::Help(SELF_UPDATE_USAGE)),
        Some("update") => {}
        _ => bail!("expected `self update`\n\n{SELF_UPDATE_USAGE}"),
    }
    let mut version = None;
    let mut dry_run = false;
    while let Some(arg) = args.next() {
        if arg == "-h" || arg == "--help" {
            return Ok(CliAction::Help(SELF_UPDATE_USAGE));
        } else if arg == "--dry-run" && !dry_run {
            dry_run = true;
        } else if let Some(value) = option_value(&arg, "--version", &mut args)? {
            if version.is_some() {
                bail!("--version may only be specified once");
            }
            version = Some(os_to_utf8(&value, "--version")?);
        } else {
            bail!(
                "unexpected argument `{}`\n\n{SELF_UPDATE_USAGE}",
                arg.to_string_lossy()
            );
        }
    }
    #[cfg(feature = "self-update")]
    return Ok(CliAction::SelfUpdate { version, dry_run });
    #[cfg(not(feature = "self-update"))]
    bail!(
        "this binary was built without self-update; update cargo-portable with your package manager"
    )
}

fn parse_target_args(cmd: &str, args: Vec<OsString>) -> Result<CliAction> {
    let usage = match cmd {
        "doctor" => DOCTOR_USAGE,
        "prepare" => PREPARE_USAGE,
        _ => SYSROOT_USAGE,
    };
    let mut cxx = false;
    let mut compiler_rt = false;
    let mut json = false;
    let mut project = false;
    let mut options = discovery::Project::default();
    let mut specs = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "-h" || a == "--help" {
            return Ok(CliAction::Help(usage));
        } else if cmd == "prepare" && a == "--cxx" {
            cxx = true;
        } else if cmd == "prepare" && a == "--compiler-rt" {
            compiler_rt = true;
        } else if cmd == "doctor" && a == "--json" {
            json = true;
        } else if cmd == "doctor" && a == "--project" {
            project = true;
        } else if cmd == "doctor" && native_prefix_arg(&a, &mut it, &mut options.prefix)? {
            continue;
        } else if cmd == "doctor"
            && let Some(path) = option_value(&a, "--manifest-path", &mut it)?
        {
            if path.as_encoded_bytes().starts_with(b"--") {
                bail!("--manifest-path needs a path");
            }
            if options.manifest.replace(path.into()).is_some() {
                bail!("pass --manifest-path only once");
            }
        } else if a == "--target" {
            let v = it.next().context("--target needs a value")?;
            specs.push(os_to_utf8(&v, "--target")?);
        } else if let Some(v) = strip_os_prefix(&a, "--target=") {
            specs.push(os_to_utf8(v, "--target")?);
        } else {
            bail!(
                "unexpected argument `{}` for `{cmd}`\n\n{usage}",
                a.to_string_lossy()
            );
        }
    }
    if specs.is_empty() {
        bail!("pass --target, for example --target aarch64-unknown-linux-gnu.2.17");
    }
    if cmd == "prepare" {
        // Cargo can only build a triple once, but a cache can hold
        // multiple libc versions of the same triple.
        let mut targets = Vec::new();
        for spec in specs {
            for target in expand_targets(&[spec])?.0 {
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
        return Ok(CliAction::Prepare {
            targets,
            compiler_rt,
            cxx,
        });
    }
    if cmd == "doctor" && specs.len() != 1 {
        bail!("pass exactly one --target to doctor");
    }
    let (targets, _) = expand_targets(&specs)?;
    if cmd == "doctor" {
        if !project && (options.manifest.is_some() || options.prefix.is_some()) {
            bail!("--manifest-path and --native-prefix require --project");
        }
        Ok(CliAction::Doctor {
            targets,
            json,
            project: project.then_some(options),
        })
    } else {
        Ok(CliAction::Sysroot { targets })
    }
}

fn parse_audit(args: Vec<OsString>) -> Result<CliAction> {
    let mut target = None;
    let mut recursive = false;
    let mut sysroot = None;
    let mut json = false;
    let mut deny_absolute_rpath = false;
    let mut files = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let spec = if a == "-h" || a == "--help" {
            return Ok(CliAction::Help(AUDIT_USAGE));
        } else if a == "--recursive" {
            recursive = true;
            continue;
        } else if a == "--sysroot" {
            sysroot = Some(PathBuf::from(it.next().context("--sysroot needs a value")?));
            continue;
        } else if let Some(v) = strip_os_prefix(&a, "--sysroot=") {
            sysroot = Some(PathBuf::from(v));
            continue;
        } else if a == "--json" {
            json = true;
            continue;
        } else if a == "--deny-absolute-rpath" {
            deny_absolute_rpath = true;
            continue;
        } else if a == "--target" {
            os_to_utf8(&it.next().context("--target needs a value")?, "--target")?
        } else if let Some(v) = strip_os_prefix(&a, "--target=") {
            os_to_utf8(v, "--target")?
        } else if a.as_encoded_bytes().starts_with(b"-") {
            bail!(
                "unexpected argument `{}` for `audit`\n\n{AUDIT_USAGE}",
                a.to_string_lossy()
            );
        } else {
            files.push(PathBuf::from(a));
            continue;
        };
        let t = Target::parse(&spec)?;
        check_audit_target(&t)?;
        target = Some(t);
    }
    if recursive && (sysroot.is_none() || target.is_none()) {
        bail!("audit --recursive requires --sysroot and --target");
    }
    if recursive && target.as_ref().is_some_and(|t| t.glibc().is_none()) {
        bail!("audit --recursive requires a Linux GNU target");
    }
    if !recursive && sysroot.is_some() {
        bail!("audit --sysroot requires --recursive");
    }
    if files.is_empty() {
        bail!("pass a file to audit\n\n{AUDIT_USAGE}");
    }
    Ok(CliAction::Audit {
        target,
        sysroot,
        json,
        deny_absolute_rpath,
        files,
    })
}

fn parse_fetch_macos_sdk(args: Vec<OsString>) -> Result<CliAction> {
    let mut version = None;
    let mut catalog_url = None;
    let mut list = false;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "-h" || a == "--help" {
            return Ok(CliAction::Help(FETCH_MACOS_SDK_USAGE));
        } else if a == "--version" {
            let v = it.next().context("--version needs a value")?;
            let s = os_to_utf8(&v, "--version")?;
            if s.is_empty() {
                bail!("--version needs a value");
            }
            version = Some(s);
        } else if let Some(v) = strip_os_prefix(&a, "--version=") {
            let s = os_to_utf8(v, "--version")?;
            if s.is_empty() {
                bail!("--version needs a value");
            }
            version = Some(s);
        } else if a == "--catalog-url" {
            let v = it.next().context("--catalog-url needs a value")?;
            let s = os_to_utf8(&v, "--catalog-url")?;
            if s.is_empty() {
                bail!("--catalog-url needs a value");
            }
            catalog_url = Some(s);
        } else if let Some(v) = strip_os_prefix(&a, "--catalog-url=") {
            let s = os_to_utf8(v, "--catalog-url")?;
            if s.is_empty() {
                bail!("--catalog-url needs a value");
            }
            catalog_url = Some(s);
        } else if a == "--list" {
            list = true;
        } else {
            bail!(
                "unexpected argument `{}` for `fetch-macos-sdk`\n\n{FETCH_MACOS_SDK_USAGE}",
                a.to_string_lossy()
            );
        }
    }
    Ok(CliAction::FetchMacosSdk {
        version,
        catalog_url,
        list,
    })
}

fn parse_fetch_msvc_sdk(args: Vec<OsString>) -> Result<CliAction> {
    let (mut arches, mut crt_version, mut sdk_version) = (Vec::new(), None, None);
    let (mut accept_license, mut list) = (false, false);
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = |flag: &str| -> Result<Option<String>> {
            let v = if a == flag {
                it.next().with_context(|| format!("{flag} needs a value"))?
            } else if let Some(v) = strip_os_prefix(&a, &format!("{flag}=")) {
                v.to_os_string()
            } else {
                return Ok(None);
            };
            let s = os_to_utf8(&v, flag)?;
            if s.is_empty() {
                bail!("{flag} needs a value");
            }
            Ok(Some(s))
        };
        if a == "-h" || a == "--help" {
            return Ok(CliAction::Help(FETCH_MSVC_SDK_USAGE));
        } else if a == "--accept-license" {
            accept_license = true;
        } else if a == "--list" {
            list = true;
        } else if let Some(v) = value("--arch")? {
            arches.extend(v.split(',').filter(|a| !a.is_empty()).map(String::from));
        } else if let Some(v) = value("--crt-version")? {
            crt_version = Some(v);
        } else if let Some(v) = value("--sdk-version")? {
            sdk_version = Some(v);
        } else {
            bail!(
                "unexpected argument `{}` for `fetch-msvc-sdk`\n\n{FETCH_MSVC_SDK_USAGE}",
                a.to_string_lossy()
            );
        }
    }
    for a in &arches {
        if !matches!(a.as_str(), "x86_64" | "aarch64" | "i686") {
            bail!("--arch `{a}` is not one of x86_64, aarch64, or i686");
        }
    }
    if arches.is_empty() {
        arches.push("x86_64".into());
    }
    Ok(CliAction::FetchMsvcSdk {
        arches,
        crt_version,
        sdk_version,
        accept_license,
        list,
    })
}

fn native_prefix_arg(
    a: &OsStr,
    it: &mut impl Iterator<Item = OsString>,
    prefix: &mut Option<PathBuf>,
) -> Result<bool> {
    let value = if a == "--native-prefix" {
        it.next().context("--native-prefix needs a directory")?
    } else if let Some(value) = strip_os_prefix(a, "--native-prefix=") {
        value.to_owned()
    } else {
        return Ok(false);
    };
    if value.is_empty() || value.as_encoded_bytes().starts_with(b"--") {
        bail!("--native-prefix needs a directory");
    }
    if prefix.replace(value.into()).is_some() {
        bail!("pass --native-prefix only once");
    }
    Ok(true)
}

fn parse_env(args: Vec<OsString>) -> Result<CliAction> {
    let mut specs = Vec::new();
    let mut native_prefix = None;
    let mut shell = Shell::Sh;
    let mut cmake = false;
    let mut bindgen = false;
    let mut manifest_path = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "-h" || a == "--help" {
            return Ok(CliAction::Help(ENV_USAGE));
        } else if native_prefix_arg(&a, &mut it, &mut native_prefix)? {
            continue;
        } else if a == "--target" {
            let v = it.next().context("--target needs a value")?;
            specs.push(os_to_utf8(&v, "--target")?);
        } else if let Some(v) = strip_os_prefix(&a, "--target=") {
            specs.push(os_to_utf8(v, "--target")?);
        } else if a == "--shell" {
            let v = it.next().context("--shell needs a value")?;
            shell = Shell::parse(&os_to_utf8(&v, "--shell")?)?;
        } else if let Some(v) = strip_os_prefix(&a, "--shell=") {
            shell = Shell::parse(&os_to_utf8(v, "--shell")?)?;
        } else if a == "--cmake" {
            cmake = true;
        } else if a == "--bindgen" {
            bindgen = true;
        } else if a == "--manifest-path" {
            let v = it.next().context("--manifest-path needs a value")?;
            manifest_path = Some(PathBuf::from(v));
        } else if let Some(v) = strip_os_prefix(&a, "--manifest-path=") {
            manifest_path = Some(PathBuf::from(v));
        } else {
            bail!(
                "unexpected argument `{}` for `env`\n\n{ENV_USAGE}",
                a.to_string_lossy()
            );
        }
    }
    if specs.is_empty() {
        bail!("pass --target, for example --target aarch64-unknown-linux-gnu.2.17");
    }
    let (targets, _) = expand_targets(&specs)?;
    Ok(CliAction::Env {
        targets,
        native_prefix,
        shell,
        cmake,
        bindgen,
        manifest_path,
    })
}

/// `cargo portable cc|c++`: take our options out and pass every other
/// argument to the driver unchanged. A lone `-h`/`--help` prints our usage;
/// with other arguments it reaches clang as usual.
fn parse_cc(args: Vec<OsString>, cxx: bool) -> Result<CliAction> {
    if matches!(args.as_slice(), [a] if a == "-h" || a == "--help") {
        return Ok(CliAction::Help(CC_USAGE));
    }
    let mut specs = Vec::new();
    let mut native_prefix = None;
    let mut rest = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if native_prefix_arg(&a, &mut it, &mut native_prefix)? {
            continue;
        } else if a == "--target" {
            let v = it.next().context("--target needs a value")?;
            specs.push(os_to_utf8(&v, "--target")?);
        } else if let Some(v) = strip_os_prefix(&a, "--target=") {
            specs.push(os_to_utf8(v, "--target")?);
        } else {
            rest.push(a);
        }
    }
    let (mut targets, universal) = expand_targets(&specs)?;
    if universal {
        bail!("{UNIVERSAL2} is not supported here; run once per macOS target");
    }
    let target = match (targets.pop(), targets.is_empty()) {
        (Some(t), true) => t,
        (None, _) => bail!(
            "pass --target, for example --target aarch64-unknown-linux-gnu.2.17\n\n{CC_USAGE}"
        ),
        (Some(_), false) => bail!("pass exactly one --target"),
    };
    Ok(CliAction::Cc {
        target,
        native_prefix,
        args: rest,
        cxx,
    })
}

fn check_audit_target(t: &Target) -> Result<()> {
    use cargo_portable::Libc;
    if !t.is_elf() && !matches!(t.libc, Libc::Darwin | Libc::Mingw | Libc::Msvc) {
        bail!(
            "audit --target takes a Linux (GNU or musl), BSD, illumos, Solaris, macOS or Windows target, not `{t}`"
        );
    }
    Ok(())
}

/// Cargo queries rustc for cfg values using the unversioned triple. Leave
/// custom targets and invalid specifications to Cargo.
fn normalize_metadata_filters(args: &mut [OsString]) {
    let mut flags = args.iter_mut().take_while(|a| *a != "--");
    while let Some(arg) = flags.next() {
        let (value, prefix) = if arg == "--filter-platform" {
            let Some(value) = flags.next() else { break };
            (value, "")
        } else {
            (arg, "--filter-platform=")
        };
        if let Some(spec) = value.to_str().and_then(|s| s.strip_prefix(prefix))
            && spec.contains('.')
            && let Ok(target) = Target::parse(spec)
        {
            *value = format!("{prefix}{}", target.triple).into();
        }
    }
}

fn parse_cargo(subcommand: &str, mut args: Vec<OsString>) -> Result<CliAction> {
    let mut flags = args.iter().take_while(|a| *a != "--");
    let help = flags.clone().any(|a| a == "-h" || a == "--help");
    let targeted = flags.any(|a| a == "--target" || strip_os_prefix(a, "--target=").is_some());
    if help || !targeted {
        if !help && subcommand == "metadata" {
            normalize_metadata_filters(&mut args);
        }
        return Ok(CliAction::CargoPassthrough {
            subcommand: subcommand.to_string(),
            args,
        });
    }

    let mut specs = Vec::new();
    let mut rest = Vec::new();
    let mut manifest_path = None;
    let mut user_message_format = None;
    let mut native_prefix = None;
    let is_build = matches!(subcommand, "build" | "b");
    // --target-dir may precede --isolated. Otherwise leave it to Cargo.
    let mut build = BuildOptions {
        isolated: is_build
            && args
                .iter()
                .take_while(|a| *a != "--")
                .any(|a| a == "--isolated"),
        ..Default::default()
    };
    let execution = matches!(subcommand, "run" | "r" | "test" | "t");
    let mut runner = None;
    let mut runtime = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "--" {
            rest.push(a);
            rest.extend(it);
            break;
        } else if native_prefix_arg(&a, &mut it, &mut native_prefix)? {
            continue;
        } else if let Some(v) = option_value(&a, "--target", &mut it)? {
            specs.push(os_to_utf8(&v, "--target")?);
        } else if is_build && a == "--audit" {
            build.audit = true;
        } else if build.isolated && a == "--isolated" {
            continue;
        } else if build.isolated
            && let Some(v) = option_value(&a, "--target-dir", &mut it)?
        {
            if build.target_dir.replace(v.into()).is_some() {
                bail!("pass --target-dir only once");
            }
        } else if a == "--manifest-path" {
            let v = it.next().context("--manifest-path needs a value")?;
            manifest_path = Some(PathBuf::from(&v));
            rest.push(a);
            rest.push(v);
        } else if let Some(v) = strip_os_prefix(&a, "--manifest-path=") {
            manifest_path = Some(PathBuf::from(v));
            rest.push(a);
        } else if a == "--message-format" {
            let v = it.next().context("--message-format needs a value")?;
            user_message_format = Some(os_to_utf8(&v, "--message-format")?);
            rest.push(a);
            rest.push(v);
        } else if let Some(v) = strip_os_prefix(&a, "--message-format=") {
            user_message_format = Some(os_to_utf8(v, "--message-format")?);
            rest.push(a);
        } else if execution && let Some(v) = option_value(&a, "--runner", &mut it)? {
            if runner.replace(os_to_utf8(&v, "--runner")?).is_some() {
                bail!("pass --runner only once");
            }
        } else if execution && let Some(v) = option_value(&a, "--runtime", &mut it)? {
            if runtime.replace(PathBuf::from(v)).is_some() {
                bail!("pass --runtime only once");
            }
        } else {
            rest.push(a);
        }
    }
    if let Some(spec) = specs.iter().find(|s| ios::matches_spec(s)) {
        if specs.len() != 1 {
            bail!("build each iOS device or simulator target separately");
        }
        if !is_build || native_prefix.is_some() || build.audit {
            bail!(
                "iOS supports only `build` for Rust staticlib crates without --native-prefix or --audit; {}",
                ios::SDK_HINT
            );
        }
        return Ok(CliAction::IosBuild {
            target: ios::Target::parse(spec)?,
            build,
            rest,
            user_message_format,
        });
    }
    let (targets, universal) = expand_targets(&specs)?;
    if build.audit {
        for target in &targets {
            check_audit_target(target)?;
        }
    }
    for spec in &specs {
        let t = Target::parse(spec)?;
        if let Some(other) = targets.iter().find(|o| o.triple == t.triple && **o != t) {
            bail!("conflicting deployment targets `{other}` and `{t}`; run separately");
        }
    }
    let runner = match runner {
        Some(name) => Some(runner::Runner::new(&name, &targets, runtime)?),
        None if runtime.is_some() => bail!("--runtime requires --runner qemu"),
        None => None,
    };
    Ok(CliAction::Cargo(CargoArgs {
        build,
        subcommand: subcommand.to_string(),
        targets,
        native_prefix,
        rest,
        universal,
        manifest_path,
        user_message_format,
        runner,
    }))
}

fn option_value(
    arg: &OsStr,
    flag: &str,
    args: &mut impl Iterator<Item = OsString>,
) -> Result<Option<OsString>> {
    let value = if arg == flag {
        args.next().filter(|v| v != "--")
    } else if let Some(v) = strip_os_prefix(arg, flag).and_then(|v| strip_os_prefix(v, "=")) {
        Some(v.to_owned())
    } else {
        return Ok(None);
    };
    value
        .filter(|v| !v.is_empty())
        .map(Some)
        .with_context(|| format!("{flag} needs a value"))
}

fn cargo() -> OsString {
    // A frontend may set CARGO to this very binary.
    std::env::var_os("CARGO")
        .filter(|exe| Path::new(exe).file_stem() != Some(OsStr::new("cargo-portable")))
        .unwrap_or_else(|| "cargo".into())
}

const CACHEDIR_TAG: &str = "\
Signature: 8a477f597d28d172789f06886806bc55
# This file is a cache directory tag created by cargo-portable.
# For information about cache directory tags see https://bford.info/cachedir/
";

/// Ensure the cargo target directory exists, writing `CACHEDIR.TAG` when we
/// create it before cargo does (cargo skips tagging an existing directory).
fn ensure_target_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        return Ok(());
    }
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => {
            let tag = dir.join("CACHEDIR.TAG");
            std::fs::write(&tag, CACHEDIR_TAG)
                .with_context(|| format!("failed to write {}", tag.display()))?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("failed to create {}", dir.display())),
    }
}

fn wrapper_root(target: &Path) -> Result<PathBuf> {
    ensure_target_dir(target)?;
    Ok(target.join("cargo-portable"))
}

/// Wrappers for builds outside any project: `cargo install` builds in a
/// temporary directory, and `env` may run from a plain shell. The wrapper
/// config records the toolchain, `SDKROOT` and the clang it runs, so each
/// combination gets its own directory: a later run with another SDK or
/// compiler would otherwise rewrite the config an earlier shell still uses.
fn cache_wrapper_root(tc: &Toolchain, clang: Option<&Clang>) -> Result<PathBuf> {
    let clang = clang.map(|c| {
        (
            c.exe.as_path(),
            c.version().unwrap_or_default(),
            c.zig_builtins.as_deref(),
        )
    });
    let sdkroot = std::env::var_os("SDKROOT");
    let key = wrapper_cache_key(&tc.sysroot, sdkroot.as_deref(), clang);
    cross_sysroot::cache::entry(&format!("wrappers/{key}"), |_| Ok(()))
}

/// A hash of everything a cached wrapper's config depends on: the Rust
/// sysroot, cargo-portable's version, `SDKROOT` (set or not) and the
/// clang executable, its version and, for zig, its builtin headers.
fn wrapper_cache_key(
    rust_sysroot: &Path,
    sdkroot: Option<&OsStr>,
    clang: Option<(&Path, String, Option<&Path>)>,
) -> String {
    let mut id = Vec::new();
    let mut part = |tag: &str, value: Option<&[u8]>| {
        id.extend_from_slice(tag.as_bytes());
        // Distinguish an unset value from an empty one.
        if let Some(v) = value {
            id.push(b'=');
            id.extend_from_slice(v);
        }
        id.push(0);
    };
    part(
        "rust_sysroot",
        Some(rust_sysroot.as_os_str().as_encoded_bytes()),
    );
    part("version", Some(env!("CARGO_PKG_VERSION").as_bytes()));
    part("sdkroot", sdkroot.map(OsStr::as_encoded_bytes));
    let (exe, version, zig) = match &clang {
        Some((exe, version, zig)) => (Some(*exe), Some(version.as_str()), *zig),
        None => (None, None, None),
    };
    part("clang", exe.map(|p| p.as_os_str().as_encoded_bytes()));
    part("clang_version", version.map(str::as_bytes));
    part(
        "clang_zig_builtins",
        zig.map(|p| p.as_os_str().as_encoded_bytes()),
    );
    cross_sysroot::cache::hash(&id)
}

fn cargo_configs(args: &[OsString]) -> impl Iterator<Item = &OsStr> {
    let mut it = args.iter().take_while(|a| *a != "--");
    std::iter::from_fn(move || {
        while let Some(arg) = it.next() {
            if arg == "--config" {
                return it.next().map(OsString::as_os_str);
            }
            if let Some(value) = strip_os_prefix(arg, "--config=") {
                return Some(value);
            }
        }
        None
    })
}

/// The value of a cargo flag such as `--target-dir`, in either form, before
/// any `--`.
fn cargo_flag_value<'a>(args: &'a [OsString], flag: &str) -> Option<&'a OsStr> {
    let mut it = args.iter().take_while(|a| *a != "--");
    let eq = format!("{flag}=");
    while let Some(a) = it.next() {
        if a == flag {
            return it.next().map(OsString::as_os_str);
        }
        if let Some(v) = strip_os_prefix(a, &eq) {
            return Some(v);
        }
    }
    None
}

/// True when `dir` or a parent holds a `Cargo.toml`, as `cargo metadata`
/// needs.
fn in_cargo_project(dir: &Path) -> bool {
    dir.ancestors().any(|d| d.join("Cargo.toml").is_file())
}

/// The wrapper directory for a `cargo install`. Cargo builds the installed
/// crate in `--target-dir`, `CARGO_TARGET_DIR`, the `--path` crate's
/// workspace or a temporary directory, never in the current project, so
/// its target directory is no place for the wrappers.
fn install_wrapper_root(
    tc: &Toolchain,
    clang: Option<&Clang>,
    rest: &[OsString],
) -> Result<PathBuf> {
    let dir = cargo_flag_value(rest, "--target-dir")
        .map(OsStr::to_os_string)
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR"));
    match dir {
        Some(d) => wrapper_root(&std::path::absolute(d)?),
        None => cache_wrapper_root(tc, clang),
    }
}

/// The wrapper directory and the workspace root, which `cargo metadata`
/// reports for the project in the current directory or at `manifest`.
/// A workspace may set its own target directory, so ask Cargo for it. A
/// nested workspace may have no lockfile yet, or a member may have a stale
/// one of its own. `env` also runs outside a project, with
/// `CARGO_TARGET_DIR` or else the wrappers in the cache directory.
fn cargo_dirs(
    tc: &Toolchain,
    clang: Option<&Clang>,
    manifest: Option<&Path>,
    standalone: bool,
    target_dir: Option<&Path>,
    args: &[OsString],
) -> Result<(PathBuf, Option<PathBuf>)> {
    if standalone {
        if let Some(d) = std::env::var_os("CARGO_TARGET_DIR") {
            return Ok((wrapper_root(&std::path::absolute(d)?)?, None));
        }
        if manifest.is_none() && !in_cargo_project(&std::env::current_dir()?) {
            return Ok((cache_wrapper_root(tc, clang)?, None));
        }
    }
    let mut cmd = Command::new(cargo());
    cmd.args(["metadata", "--no-deps", "--format-version", "1"]);
    for value in cargo_configs(args) {
        cmd.arg("--config").arg(value);
    }
    if let Some(m) = manifest {
        cmd.arg("--manifest-path").arg(m);
    }
    let out = cmd.output().context("failed to run `cargo metadata`")?;
    if !out.status.success() {
        bail!(
            "`cargo metadata` failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let json = String::from_utf8(out.stdout)?;
    let dir = |key| {
        json_string_field(&json, key)
            .map(PathBuf::from)
            .with_context(|| format!("`cargo metadata` printed no {key}"))
    };
    let target_dir = target_dir.or_else(|| cargo_flag_value(args, "--target-dir").map(Path::new));
    let base = match target_dir {
        Some(path) => std::path::absolute(path)?,
        None => dir("target_directory")?,
    };
    Ok((wrapper_root(&base)?, Some(dir("workspace_root")?)))
}

/// Read a top-level string field from cargo's JSON without a JSON parser.
/// Nested objects, such as a package's `metadata`, may use the same key.
fn json_string_field(json: &str, key: &str) -> Option<String> {
    let mut depth = 0;
    let mut rest = json;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            '"' => {
                let (s, after) = json_string(rest)?;
                rest = after;
                if depth == 1 && s == key {
                    let value = rest.trim_start().strip_prefix(':')?.trim_start();
                    return json_string(value.strip_prefix('"')?).map(|(v, _)| v);
                }
            }
            _ => {}
        }
    }
    None
}

/// Decode the JSON string starting just after its opening quote; returns it
/// and the text after its closing quote.
fn json_string(json: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = json.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some((out, chars.as_str())),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'u' => {
                    fn unit(chars: &mut std::str::Chars) -> Option<u32> {
                        let hex: String = chars.by_ref().take(4).collect();
                        u32::from_str_radix(&hex, 16).ok()
                    }
                    let mut c = unit(&mut chars)?;
                    // A UTF-16 surrogate pair: \uD83D\uDE00.
                    if (0xD800..0xDC00).contains(&c) {
                        if chars.next()? != '\\' || chars.next()? != 'u' {
                            return None;
                        }
                        let low = unit(&mut chars)?;
                        c = 0x10000 + ((c - 0xD800) << 10) + low.checked_sub(0xDC00)?;
                    }
                    out.push(char::from_u32(c)?);
                }
                c => out.push(c),
            },
            c => out.push(c),
        }
    }
    None
}

fn cargo_config(cmd: &str, args: &[OsString]) -> Result<CargoConfig> {
    let project = if cmd == "install" {
        cargo_flag_value(args, "--path").map(Path::new)
    } else {
        Some(Path::new("."))
    };
    CargoConfig::load(project, cargo_configs(args))
}

fn configured_toolchain() -> Result<Toolchain> {
    Ok(Toolchain::probe_compiler(CargoConfig::current()?.rustc)?.into_toolchain())
}

fn run_prepare(targets: Vec<Target>, compiler_rt: bool, cxx: bool) -> Result<ExitCode> {
    let tc = configured_toolchain()?;
    for target in &targets {
        let sr = cross_sysroot::prepare_for_targets(&tc, target, &targets)?;
        anyhow::ensure!(
            !cxx || !matches!(target.libc, cross_sysroot::Libc::Android(_)),
            "Android support is limited to Rust and C"
        );
        cross_sysroot::clang::bindgen_args(target, None, sr.dir.as_deref())
            .with_context(|| format!("preparing headers for {target}"))?;
        if compiler_rt {
            cross_sysroot::compiler_rt::warm(&tc, target)?;
        }
        if cxx
            && cargo_portable::Libstdcxx::from_env(target)?.is_none()
            && target.libc != cross_sysroot::Libc::Msvc
        {
            let clang = cross_sysroot::clang::find(target)?;
            cross_sysroot::libcxx::prepare(&clang, target)?;
        }
        println!("prepared {target}");
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, PartialEq, Eq)]
enum CacheCommand {
    Dir,
    List,
    Verify,
    Clean,
}

fn run_cache(command: CacheCommand) -> Result<ExitCode> {
    use cross_sysroot::cache;
    if command == CacheCommand::Dir {
        println!("{}", cache::root()?.display());
        return Ok(ExitCode::SUCCESS);
    }
    let entries = cache::entries()?;
    if entries.is_empty() {
        println!("no managed cache entries");
    }
    let mut failed = false;
    for entry in entries {
        let key = entry.key();
        match command {
            CacheCommand::Dir => unreachable!(),
            CacheCommand::List => println!("{key}"),
            CacheCommand::Verify => match entry.verify() {
                Ok(()) => println!("ok {key}"),
                Err(e) => {
                    eprintln!("invalid {key}: {e:#}");
                    failed = true;
                }
            },
            CacheCommand::Clean => {
                entry.remove()?;
                println!("removed {key}");
            }
        }
    }
    if failed {
        bail!("cache verification failed; run `cargo portable cache clean` and prepare again");
    }
    Ok(ExitCode::SUCCESS)
}

fn run_sysroot(targets: Vec<Target>) -> Result<ExitCode> {
    let tc = configured_toolchain()?;
    for t in &targets {
        let sr = cross_sysroot::prepare_for_targets(&tc, t, &targets)?;
        match sr.dir {
            Some(d) => println!("{}", d.display()),
            None => println!(
                "{}",
                sr.rust_sysroot
                    .join("lib/rustlib")
                    .join(&t.triple)
                    .join("lib/self-contained")
                    .display()
            ),
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_audit(
    target: Option<Target>,
    sysroot: Option<PathBuf>,
    json: bool,
    deny_absolute_rpath: bool,
    files: Vec<PathBuf>,
) -> Result<ExitCode> {
    use serde_json::json;

    enum Binary {
        Elf(cargo_portable::audit::Audit),
        MachO(cargo_portable::macho::Audit),
        Pe(cargo_portable::pe::Audit),
    }

    let resolver = sysroot
        .as_deref()
        .zip(target.as_ref())
        .map(|(root, target)| audit_elf::Resolver::new(root, target))
        .transpose()?;
    let mut reports = Vec::new();
    let mut failed = Vec::new();
    for file in &files {
        let path = file.display().to_string();
        let result = std::fs::read(file)
            .with_context(|| format!("failed to read {path}"))
            .and_then(|bytes| {
                if cargo_portable::macho::Audit::recognizes(&bytes) {
                    cargo_portable::macho::Audit::parse(&bytes).map(Binary::MachO)
                } else if cargo_portable::pe::Audit::recognizes(&bytes) {
                    cargo_portable::pe::Audit::parse(&bytes).map(Binary::Pe)
                } else if bytes.starts_with(b"\x7fELF") {
                    cargo_portable::audit::Audit::parse(&bytes).map(Binary::Elf)
                } else {
                    bail!("failed to audit {path}: expected ELF, Mach-O or PE image");
                }
                .with_context(|| format!("failed to audit {path}"))
            });
        let audit = match result {
            Ok(audit) => audit,
            Err(e) if json => {
                reports.push(json!({"file": path, "ok": false, "errors": [format!("{e:#}")]}));
                continue;
            }
            Err(e) => return Err(e),
        };
        let (report, errors) = match audit {
            Binary::Pe(audit) => {
                if !json {
                    print!("{path}:\n{audit}");
                }
                let mut errors = Vec::new();
                if let Some(target) = &target {
                    match audit.check(target) {
                        Err(e) => errors.push(e.to_string()),
                        Ok(()) if !json => println!("  target:       {target}: ok"),
                        Ok(()) => {}
                    }
                }
                (json.then(|| audit.json()), errors)
            }
            Binary::MachO(audit) => {
                let errors = audit.errors(target.as_ref(), deny_absolute_rpath);
                if !json {
                    print!("{path}:\n{audit}");
                    if let Some(target) = &target
                        && errors.is_empty()
                    {
                        println!("  target:       {target}: ok");
                    }
                }
                (json.then(|| audit.json()), errors)
            }
            Binary::Elf(audit) => {
                if !json {
                    audit_elf::print_report(&path, &audit, target.as_ref());
                }
                let mut errors = Vec::new();
                if deny_absolute_rpath {
                    errors.extend(audit_elf::absolute_paths(&audit));
                }
                if let Some(target) = &target {
                    match audit.check(target) {
                        Err(e) if json || resolver.is_some() => errors.push(e.to_string()),
                        Err(e) => return Err(e.context(path)),
                        Ok(exceeding) => {
                            if !json && (resolver.is_none() || !exceeding.is_empty()) {
                                print_glibc_check(target, &exceeding);
                            }
                            if !exceeding.is_empty() {
                                errors.push(format!("needs a newer glibc than {target}"));
                            }
                        }
                    }
                }
                let mut report = json.then(|| audit_elf::json_report(&audit, target.as_ref()));
                if let Some(resolver) = &resolver {
                    if let Some(interpreter) = &audit.interpreter
                        && let Err(e) = resolver.check_interpreter(interpreter)
                    {
                        errors.push(format!("ELF interpreter {interpreter}: {e:#}"));
                    }
                    let mut dependencies = Vec::new();
                    let resolved = match resolver.walk(file, audit, deny_absolute_rpath) {
                        Ok(deps) => deps,
                        Err(e) => {
                            errors.push(format!("{e:#}"));
                            Vec::new()
                        }
                    };
                    for dep in resolved {
                        let chain = dep.chain.join(" -> ");
                        let diagnostics = dep.errors.iter().map(|e| format!("{chain}: {e}"));
                        if json {
                            errors.extend(diagnostics);
                            dependencies.push(dep.json(target.as_ref()));
                        } else {
                            failed.extend(diagnostics);
                            if let (Some(child), Some(path)) = (dep.audit, dep.path) {
                                audit_elf::print_report(
                                    &format!("{chain} ({path})"),
                                    &child,
                                    target.as_ref(),
                                );
                            }
                        }
                    }
                    if let Some(report) = &mut report {
                        report["dependencies"] = dependencies.into();
                    }
                }
                (report, errors)
            }
        };
        if let Some(mut report) = report {
            report["file"] = json!(path);
            report["target"] = json!(target.as_ref().map(ToString::to_string));
            report["ok"] = json!(errors.is_empty());
            report["errors"] = json!(errors);
            reports.push(report);
        } else if !errors.is_empty() {
            failed.push(format!("{path} {}", errors.join("; ")));
        }
    }
    if json {
        let success = reports.iter().all(|report| report["ok"] == true);
        println!("{}", serde_json::Value::Array(reports));
        if !success {
            return Ok(ExitCode::FAILURE);
        }
    }
    if !failed.is_empty() {
        bail!("{}", failed.join("\n"));
    }
    Ok(ExitCode::SUCCESS)
}

fn print_glibc_check(target: &Target, exceeding: &[&cargo_portable::audit::GlibcRequirement]) {
    let Some(last) = exceeding.last() else {
        println!("  target:       {target}: ok");
        return;
    };
    let (need, pin) = (last.glibc, target.glibc().unwrap());
    println!("  target:       {target}: needs glibc {need}, newer than {pin}, for");
    for req in exceeding {
        for line in req.to_string().lines() {
            println!("    {line}");
        }
    }
}

fn run_fetch_macos_sdk(
    version: Option<String>,
    catalog_url: Option<String>,
    list: bool,
) -> Result<ExitCode> {
    if list {
        let url = catalog_url
            .as_deref()
            .unwrap_or(cross_sysroot::macos_sdk::DEFAULT_CATALOG_URL);
        for pkg in cross_sysroot::macos_sdk::list_catalog(url)? {
            println!("{}\t{}\t{}", pkg.package_name, pkg.hash_id, pkg.url);
        }
        return Ok(ExitCode::SUCCESS);
    }
    eprintln!(
        "cargo-portable: downloading Apple Command Line Tools macOS SDK from swcdn.apple.com \
         (subject to Apple's Xcode/SDK license terms)"
    );
    let sdk = cross_sysroot::macos_sdk::fetch(version.as_deref(), catalog_url.as_deref())?;
    println!("{}", sdk.display());
    Ok(ExitCode::SUCCESS)
}

fn run_fetch_msvc_sdk(
    arches: Vec<String>,
    crt_version: Option<String>,
    sdk_version: Option<String>,
    accept_license: bool,
    list: bool,
) -> Result<ExitCode> {
    use cross_sysroot::msvc_sdk;
    use std::io::IsTerminal;
    if list {
        let packages = msvc_sdk::Packages::load()?;
        let default = packages.default_crt_version();
        println!("Visual C++ runtime versions:");
        for v in packages.crt_versions() {
            let mark = if Some(&v) == default.as_ref() {
                " (default)"
            } else {
                ""
            };
            println!("  {v}{mark}");
        }
        println!("Windows SDK versions:");
        for (i, v) in packages.sdk_versions().iter().enumerate() {
            println!("  {v}{}", if i == 0 { " (default)" } else { "" });
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !accept_license {
        let question = format!(
            "The Visual C++ runtime and Windows SDK come under Microsoft's license at\n  {}\n",
            msvc_sdk::LICENSE_URL
        );
        if !std::io::stdin().is_terminal() {
            bail!("{question}Pass --accept-license to accept it.");
        }
        eprint!("{question}Do you accept it (yes/no)? ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            bail!("the license was not accepted");
        }
    }
    let packages = msvc_sdk::Packages::load()?;
    for root in msvc_sdk::fetch(
        &packages,
        &arches,
        crt_version.as_deref(),
        sdk_version.as_deref(),
    )? {
        println!("{}", root.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn env_flag(val: Option<&OsStr>) -> bool {
    val.and_then(OsStr::to_str)
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn may_use_bindgen(workspace: Option<&Path>, args: &[OsString]) -> Result<bool> {
    // Cargo can enable a dependency's optional build dependencies without
    // ever adding them to the workspace lockfile. Keep the no-download fast
    // path for plain Rust builds that don't select extra features.
    if args.iter().take_while(|a| *a != "--").any(|a| {
        let a = a.as_encoded_bytes();
        a == b"--all-features"
            || a == b"--features"
            || a.starts_with(b"--features=")
            || a.starts_with(b"-F")
    }) {
        return Ok(true);
    }
    let Some(workspace) = workspace else {
        return Ok(true);
    };
    let lock = workspace.join("Cargo.lock");
    if !lock.try_exists()? {
        return Ok(true);
    }
    let text = std::fs::read_to_string(&lock)
        .with_context(|| format!("failed to read {}", lock.display()))?;
    Ok(text.lines().any(|l| l.trim() == "name = \"bindgen\""))
}

fn run_cargo(args: CargoArgs, config: &config::Config) -> Result<ExitCode> {
    let CargoArgs {
        build,
        subcommand,
        targets,
        native_prefix,
        mut rest,
        universal,
        manifest_path,
        user_message_format,
        runner,
    } = args;
    let cmd = subcommand.as_str();
    if cmd == "install" {
        build::install_profile(&mut rest, &targets);
    }
    // Auditing and universal2 share Cargo's artifact stream. Echo only
    // explicitly requested JSON, leaving the default diagnostics on stderr.
    let merge = universal && matches!(cmd, "build" | "b");
    let mut c = Command::new(cargo());
    c.arg(cmd);
    if merge || build.audit {
        let option = if build.audit { "--audit" } else { UNIVERSAL2 };
        capture_artifacts(&mut c, user_message_format.as_deref(), option)?;
    }
    let compiler = cargo_config(cmd, &rest)?;
    let (tc, clang) =
        Setup::detect_with_probe(&targets, Toolchain::probe_compiler(compiler.rustc)?)?;
    if let Some(runner) = runner
        && !config.has_target_setting(&tc.rustc, &targets[0].triple, "runner")?
    {
        runner.apply(&mut c, &targets[0])?;
    }
    let (root, workspace) = if cmd == "install" {
        (install_wrapper_root(&tc, clang.as_ref(), &rest)?, None)
    } else {
        cargo_dirs(
            &tc,
            clang.as_ref(),
            manifest_path.as_deref(),
            false,
            build.target_dir.as_deref(),
            &rest,
        )?
    };
    let mut s = Setup::prepare_resolved(&tc, &targets, &root, native_prefix.as_deref(), clang)?;
    // Even on the host triple, Linux C code uses the pack's libc headers.
    let use_pack = |t: &Target| {
        t.triple != tc.host
            || matches!(
                t.libc,
                cross_sysroot::Libc::Glibc(_) | cross_sysroot::Libc::Musl
            )
    };
    match std::env::var_os("CARGO_PORTABLE_BINDGEN") {
        Some(v) => {
            if env_flag(Some(&v)) {
                s.env.extend(s.bindgen_env()?);
            }
        }
        None if targets.iter().any(use_pack) && may_use_bindgen(workspace.as_deref(), &rest)? => {
            let skip = targets
                .iter()
                .find(|t| !use_pack(t))
                .map(|t| format!("BINDGEN_EXTRA_CLANG_ARGS_{}", t.triple.replace('-', "_")));
            match s.bindgen_env() {
                Ok(vars) => s
                    .env
                    .extend(vars.into_iter().filter(|(k, _)| Some(k) != skip.as_ref())),
                Err(e) => {
                    eprintln!("cargo-portable: warning: skipping bindgen header flags: {e:#}")
                }
            }
        }
        None => {}
    }
    for target in &targets {
        if config.has_target_setting(&tc.rustc, &target.triple, "linker")? {
            eprintln!(
                "cargo-portable: warning: overriding the configured linker for {} with the cargo-portable wrapper to link against the target sysroot",
                target.triple
            );
        }
    }
    linker_in_rustflags(&tc, &targets, config, cmd, &rest, &mut s.env)?;

    // A subcommand cargo installs, such as `nextest run`, takes `--target`
    // only after its own subcommand words.
    let at = if CARGO_COMMANDS.contains(&cmd) {
        0
    } else {
        external_words(&rest)
    };
    c.args(&rest[..at]);
    for t in &targets {
        c.args(["--target", &t.triple]);
    }
    if build.isolated {
        let dir = build::isolated_dir(&root, &targets)?;
        c.arg("--target-dir").arg(&dir);
        build_dir_args(&mut c, &dir, &rest[at..])?;
    } else {
        c.args(&rest[at..]);
    }
    s.apply(&mut c);
    let (status, mut artifacts) = run_with_artifacts(c, user_message_format.is_some())?;
    // Configure scripts can bury the wrapper's stderr in config.log. Check
    // headers only on failure so pure Rust builds still work with a cold cache.
    if !status.success()
        && env_flag(std::env::var_os("CARGO_NET_OFFLINE").as_deref())
        && targets.iter().any(use_pack)
        && let Err(err) = s.bindgen_env()
    {
        eprintln!("cargo-portable: note: if this build needs native headers: {err:#}");
    }
    if status.success() && merge {
        artifacts.merge_universal2()?;
    }
    if status.success() && build.audit {
        artifacts.audit(&targets, merge)?;
    }
    Ok(cargo_portable::child_exit_code(status.code()))
}

// A command-line build.build-dir overrides the environment. Keep OUT_DIR and
// fingerprints under the deployment pin even when a config file sets it.
fn build_dir_args(cmd: &mut Command, dir: &Path, args: &[OsString]) -> Result<()> {
    cmd.env("CARGO_BUILD_BUILD_DIR", dir);
    let end = args.iter().position(|s| s == "--").unwrap_or(args.len());
    cmd.args(&args[..end]);
    if cargo_configs(args).next().is_some() {
        cmd.arg("--config")
            .arg(format!("build.build-dir={}", serde_json::to_string(dir)?));
    }
    cmd.args(&args[end..]);
    Ok(())
}

fn capture_artifacts(c: &mut Command, format: Option<&str>, option: &str) -> Result<()> {
    if format.is_some_and(|f| !f.split(',').all(|v| v == "json" || v.starts_with("json-"))) {
        bail!("{option} needs a JSON --message-format, or none");
    }
    if format.is_none() {
        c.arg("--message-format=json-render-diagnostics");
    }
    c.stdout(Stdio::piped());
    Ok(())
}

fn run_with_artifacts(
    mut c: Command,
    echo: bool,
) -> Result<(std::process::ExitStatus, build::Artifacts)> {
    let mut child = c.spawn().context("failed to run cargo")?;
    let mut artifacts = build::Artifacts::default();
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines() {
            let line = line?;
            if echo {
                println!("{line}");
            }
            artifacts.record(&line);
        }
    }
    let status = child.wait().context("failed to run cargo")?;
    Ok((status, artifacts))
}

/// The leading words of an installed subcommand's arguments, such as `run`
/// in `nextest run --release`, which name its own subcommand.
fn external_words(rest: &[OsString]) -> usize {
    rest.iter()
        .take_while(|a| !a.as_encoded_bytes().starts_with(b"-"))
        .count()
}

fn target_prefix(t: &Target) -> String {
    format!(
        "CARGO_TARGET_{}",
        t.triple.to_uppercase().replace(['-', '.'], "_")
    )
}

// Global flags mask target flags. Keep their precedence and argument boundaries
// by giving rustc one sysroot with a rustlib directory for each requested ABI.
fn multi_target_sysroot(
    tc: &Toolchain,
    targets: &[Target],
    env: &[(String, String)],
) -> Result<Option<PathBuf>> {
    use cross_sysroot::cache;
    if !env.iter().any(|(k, _)| k.ends_with("_RUSTFLAGS")) {
        return Ok(None);
    }
    let mut dirs = Vec::new();
    for t in targets {
        let key = format!("{}_RUSTFLAGS", target_prefix(t));
        let root = env
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.strip_prefix("--sysroot="))
            .map(Path::new)
            .unwrap_or(&tc.sysroot);
        dirs.push(root.join("lib/rustlib").join(&t.triple));
    }
    dirs.sort();
    dirs.dedup();
    let key = cache::hash(format!("{dirs:?}").as_bytes());
    let root = cache::entry(&format!("rust-std/multi-{key}"), |out| {
        let lib = out.join("lib/rustlib");
        std::fs::create_dir_all(&lib)?;
        for dir in &dirs {
            let dest = lib.join(dir.file_name().unwrap());
            #[cfg(unix)]
            std::os::unix::fs::symlink(dir, dest)?;
            #[cfg(windows)]
            std::os::windows::fs::symlink_dir(dir, dest)?;
        }
        Ok(())
    })?;
    Ok(Some(root))
}

/// `-Lall=` for the profile runtime when `flags` instrument a target whose
/// standard library lacks one and don't already search it, as after
/// `cargo portable env`. `sysroot` is the target's `--sysroot=` flag, if any.
fn profiler_flag(
    tc: &Toolchain,
    t: &Target,
    sysroot: Option<&str>,
    forwarded: &[OsString],
    flags: &[String],
) -> Result<Option<String>> {
    // Cargo passes `rustc -- ...` before configured rustflags on the final crate.
    let args = forwarded
        .iter()
        .filter_map(|a| a.to_str())
        .chain(flags.iter().map(String::as_str));
    if !cross_sysroot::profiler::requested(args) {
        return Ok(None);
    }
    let root = sysroot
        .and_then(|s| s.strip_prefix("--sysroot="))
        .map_or(tc.sysroot.as_path(), Path::new);
    Ok(cross_sysroot::profiler::prepare(tc, root, t)?
        // rustc looks the runtime up as a direct dependency of each
        // instrumented crate and, through every instrumented dependency it
        // loads, as a transitive one; `crate=` covers only the first.
        .map(|dir| format!("-Lall={}", dir.display()))
        .filter(|flag| !flags.contains(flag)))
}

fn has_sysroot(flags: &cargo_config2::Flags) -> bool {
    flags
        .flags
        .iter()
        .any(|f| f == "--sysroot" || f.starts_with("--sysroot="))
}

/// Cargo applies `target.<host triple>.linker` to build scripts and proc
/// macros as well (`target-applies-to-host` is unstable), so building for
/// the host triple and then for another target rebuilds every host artifact
/// and reruns every build script. With `--target`, rustflags reach only
/// target artifacts and key their build script OUT_DIRs. This also keeps
/// CMake from reconfiguring a previous compiler's build tree and losing
/// its cross settings. Global flags mask per-target flags in multi builds.
fn linker_in_rustflags(
    tc: &Toolchain,
    targets: &[Target],
    config: &config::Config,
    cmd: &str,
    rest: &[OsString],
    env: &mut Vec<(String, String)>,
) -> Result<()> {
    let test = matches!(cmd, "test" | "t");
    let multi = targets.len() > 1;
    let docs = test || cmd == "doc";
    let forwarded = if cmd == "rustc" {
        rest.splitn(2, |a| a == "--").nth(1).unwrap_or_default()
    } else {
        &[]
    };
    let mut global_rust = config::global_flags("RUSTFLAGS").filter(|_| multi);
    let mut global_doc = config::global_flags("RUSTDOCFLAGS").filter(|_| multi && docs);
    if global_rust.is_some() || global_doc.is_some() {
        let root = multi_target_sysroot(tc, targets, env)?;
        let mut runtimes = Vec::new();
        if let Some(flags) = &global_rust {
            for t in targets {
                let key = format!("{}_RUSTFLAGS", target_prefix(t));
                let sysroot = env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str());
                runtimes.extend(profiler_flag(tc, t, sysroot, forwarded, &flags.flags)?);
            }
        }
        for (key, flags) in [
            ("RUSTFLAGS", &mut global_rust),
            ("RUSTDOCFLAGS", &mut global_doc),
        ] {
            let Some(flags) = flags else { continue };
            let sysroot = root.as_ref().filter(|_| !has_sysroot(flags));
            let runtimes = if key == "RUSTFLAGS" {
                &runtimes[..]
            } else {
                &[]
            };
            if sysroot.is_none() && runtimes.is_empty() {
                continue;
            }
            flags
                .flags
                .extend(sysroot.map(|root| format!("--sysroot={}", root.display())));
            flags.flags.extend_from_slice(runtimes);
            env.push((format!("CARGO_ENCODED_{key}"), flags.encode()?));
        }
        if global_rust.is_some() && (root.is_none() || global_doc.is_some() || !docs) {
            return Ok(());
        }
    }
    for t in targets {
        let prefix = target_prefix(t);
        let key = format!("{prefix}_LINKER");
        let target_key = format!("{prefix}_RUSTFLAGS");
        let sysroot = env
            .iter()
            .find(|(k, _)| *k == target_key)
            .map(|(_, v)| v.clone());
        let Some((name, linker)) = env.iter_mut().find(|(k, _)| *k == key) else {
            continue;
        };
        let cfgs = config.matching_cfgs(&tc.rustc, &t.triple, &["rustflags", "rustdocflags"])?;
        let user = config.user_flags(&t.triple, &cfgs, &prefix, "rustflags");
        let runtime = profiler_flag(tc, t, sysroot.as_deref(), forwarded, &user.effective.flags)?;
        let Some(user) = user.for_linker(multi) else {
            continue;
        };
        let mut flags = cargo_config2::Flags::from(vec![format!("-Clinker={linker}")]);
        // Rustdoc doesn't read RUSTFLAGS. Doctests need the linker too.
        let doc = if global_doc.is_none() && (test || (cmd == "doc" && sysroot.is_some())) {
            let Some(user) = config
                .user_flags(&t.triple, &cfgs, &prefix, "rustdocflags")
                .for_linker(multi)
            else {
                continue;
            };
            let mut doc = if test {
                flags.clone()
            } else {
                cargo_config2::Flags::default()
            };
            if !has_sysroot(&user) {
                doc.flags.extend(sysroot.clone());
            }
            doc.flags.extend(user.flags);
            Some(doc)
        } else {
            None
        };
        // An environment from `cargo portable env` already has the sysroot,
        // and rustc rejects a second one.
        if !has_sysroot(&user) {
            flags.flags.extend(sysroot);
        }
        flags.flags.extend(runtime);
        flags.flags.extend(user.flags);
        if multi {
            // Unlike encoded flags, target variables cannot quote paths with spaces.
            let Ok(doc) = doc.map(|d| d.encode_space_separated()).transpose() else {
                continue;
            };
            if global_rust.is_none() {
                let Ok(value) = flags.encode_space_separated() else {
                    continue;
                };
                *name = target_key;
                *linker = value;
            }
            if let Some(doc) = doc {
                env.push((format!("{prefix}_RUSTDOCFLAGS"), doc));
            }
        } else {
            *name = "CARGO_ENCODED_RUSTFLAGS".into();
            *linker = flags.encode()?;
            if let Some(doc) = doc {
                env.push(("CARGO_ENCODED_RUSTDOCFLAGS".into(), doc.encode()?));
            }
        }
    }
    Ok(())
}

fn print_env(
    targets: Vec<Target>,
    native_prefix: Option<PathBuf>,
    shell: Shell,
    cmake: bool,
    bindgen: bool,
    manifest_path: Option<PathBuf>,
) -> Result<ExitCode> {
    if cmake
        && targets
            .iter()
            .any(|t| matches!(t.libc, cross_sysroot::Libc::Android(_)))
    {
        bail!("Android does not support env --cmake; use the NDK's CMake toolchain");
    }
    let config = CargoConfig::current()?;
    let (tc, clang) = Setup::detect_with_probe(&targets, Toolchain::probe_compiler(config.rustc)?)?;
    let (root, _) = cargo_dirs(
        &tc,
        clang.as_ref(),
        manifest_path.as_deref(),
        true,
        None,
        &[],
    )?;
    let s = Setup::prepare_resolved(&tc, &targets, &root, native_prefix.as_deref(), clang)?;
    let mut vars = s.env_vars();
    profiler_env(&tc, &targets, &mut vars)?;
    if env_flag(std::env::var_os("CARGO_NET_OFFLINE").as_deref()) {
        vars.push(("CARGO_NET_OFFLINE".into(), "true".into()));
    }
    if cmake {
        vars.extend(s.cmake_env.iter().cloned());
    }
    if bindgen {
        vars.extend(s.bindgen_env()?);
    }
    let sep = if cfg!(windows) { ';' } else { ':' };
    for (k, v) in vars {
        // PATH holds this process's PATH plus our directories. Print only the
        // additions against the shell's own PATH, so eval-ing the output never
        // replaces the PATH of the shell that runs it.
        if k == "PATH" {
            for line in format_path_lines(shell, sep, &s.path_prepend, &s.path_append) {
                println!("{line}");
            }
            continue;
        }
        match shell {
            Shell::Fish => println!("set -gx {k} {};", sh_quote(&v)),
            Shell::Powershell => println!(
                "$env:{k} = \"{}\"",
                v.replace('`', "``")
                    .replace('"', "`\"")
                    .replace('$', "`$")
                    .replace('\x1f', "`u{1f}")
            ),
            Shell::Sh => println!("export {k}={}", sh_quote(&v)),
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Add the profile runtime to the rustflags that instrument a target. Cargo
/// merges target variables with configured rustflags, but `RUSTFLAGS`
/// replaces them, so extend whichever applies.
fn profiler_env(
    tc: &Toolchain,
    targets: &[Target],
    vars: &mut Vec<(String, String)>,
) -> Result<()> {
    let config = config::Config::load("env", &[])?;
    let mut global = config::global_flags("RUSTFLAGS");
    let mut extended = false;
    for t in targets {
        let prefix = target_prefix(t);
        let key = format!("{prefix}_RUSTFLAGS");
        let cfgs = config.matching_cfgs(&tc.rustc, &t.triple, &["rustflags"])?;
        let flags = config.user_flags(&t.triple, &cfgs, &prefix, "rustflags");
        let set = vars.iter().position(|(k, _)| *k == key);
        let sysroot = set.map(|i| vars[i].1.as_str());
        let Some(runtime) = profiler_flag(tc, t, sysroot, &[], &flags.effective.flags)? else {
            continue;
        };
        if let Some(global) = &mut global {
            global.flags.push(runtime);
            extended = true;
        } else {
            let mut export = flags.into_target_env();
            if let Some(i) = set
                && !has_sysroot(&export)
            {
                export.flags.push(vars[i].1.clone());
            }
            export.flags.push(runtime);
            let value = export.encode_space_separated()?;
            if let Some(i) = set {
                vars[i].1 = value;
            } else {
                vars.push((key, value));
            }
        }
    }
    if let Some(global) = global.filter(|_| extended) {
        if std::env::var_os("CARGO_ENCODED_RUSTFLAGS").is_some() {
            vars.push(("CARGO_ENCODED_RUSTFLAGS".into(), global.encode()?));
        } else {
            vars.push(("RUSTFLAGS".into(), global.encode_space_separated()?));
        }
    }
    Ok(())
}

fn format_path_lines(
    shell: Shell,
    sep: char,
    prepend: &[PathBuf],
    append: &[PathBuf],
) -> Vec<String> {
    let ps_escape = |s: &str| s.replace('`', "``").replace('"', "`\"").replace('$', "`$");
    let mut lines = Vec::with_capacity(prepend.len() + append.len());
    for dir in prepend.iter().rev() {
        let dir = dir.to_string_lossy();
        let line = match shell {
            Shell::Fish => format!("set -gx PATH {} $PATH;", sh_quote(&dir)),
            Shell::Powershell => format!("$env:PATH = \"{}{sep}\" + $env:PATH", ps_escape(&dir)),
            Shell::Sh => format!("export PATH={}\"$PATH\"", sh_quote(&format!("{dir}{sep}"))),
        };
        lines.push(line);
    }
    for dir in append {
        let dir = dir.to_string_lossy();
        let line = match shell {
            Shell::Fish => format!("set -gx PATH $PATH {};", sh_quote(&dir)),
            Shell::Powershell => format!("$env:PATH = $env:PATH + \"{sep}{}\"", ps_escape(&dir)),
            Shell::Sh => format!("export PATH=\"$PATH\"{}", sh_quote(&format!("{sep}{dir}"))),
        };
        lines.push(line);
    }
    lines
}

fn sh_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./=:+,@".contains(c))
    {
        s.to_string()
    } else if s.contains('\x1f') {
        // POSIX shells cannot write \x1f literally in a readable way.
        format!(
            "\"$(printf '{}')\"",
            s.replace('\\', "\\\\")
                .replace('\'', "'\\''")
                .replace('%', "%%")
                .replace('\x1f', "\\037")
        )
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn recursive_audit_requires_an_explicit_target_and_root() {
        let target = "--target=aarch64-unknown-linux-gnu.2.17";
        assert!(parse_audit(os(&["--recursive", target, "app"])).is_err());
        assert!(parse_audit(os(&["--recursive", "--sysroot=root", "app"])).is_err());
        assert!(parse_audit(os(&[target, "--sysroot=root", "app"])).is_err());
        assert!(parse_audit(os(&["--recursive", target, "--sysroot=root", "app"])).is_ok());
        assert!(
            parse_audit(os(&[
                "--recursive",
                "--target=x86_64-pc-windows-msvc",
                "--sysroot=root",
                "app.exe"
            ]))
            .is_err()
        );
    }

    #[test]
    fn audit_targets_include_musl_and_bsd() {
        for (target, ok) in [
            ("x86_64-unknown-linux-gnu.2.17", true),
            ("x86_64-unknown-linux-musl", true),
            ("i686-unknown-freebsd.14", true),
            ("x86_64-unknown-netbsd", true),
            ("aarch64-apple-darwin", true),
            ("x86_64-pc-windows-msvc", true),
            ("aarch64-linux-android.24", false),
            ("wasm32-wasip1", false),
        ] {
            let target = format!("--target={target}");
            assert_eq!(parse_audit(os(&[&target, "app"])).is_ok(), ok, "{target}");
            assert_eq!(
                parse_cargo("build", os(&["--audit", &target])).is_ok(),
                ok,
                "{target}"
            );
        }
    }

    #[test]
    fn ensure_target_dir_writes_cachedir_tag_only_when_creating() {
        let base = std::env::temp_dir().join(format!("cp-cachedir-tag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // Fresh target dir (with missing parents) gets CACHEDIR.TAG.
        let fresh = base.join("nested/target");
        ensure_target_dir(&fresh).unwrap();
        assert_eq!(
            std::fs::read_to_string(fresh.join("CACHEDIR.TAG")).unwrap(),
            CACHEDIR_TAG
        );

        // Pre-existing dir without CACHEDIR.TAG is left untouched, matching cargo.
        let existing = base.join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        ensure_target_dir(&existing).unwrap();
        assert!(!existing.join("CACHEDIR.TAG").exists());

        // Existing CACHEDIR.TAG is not overwritten.
        let custom = "Signature: 8a477f597d28d172789f06886806bc55\n# custom\n";
        std::fs::write(existing.join("CACHEDIR.TAG"), custom).unwrap();
        ensure_target_dir(&existing).unwrap();
        assert_eq!(
            std::fs::read_to_string(existing.join("CACHEDIR.TAG")).unwrap(),
            custom
        );

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn reads_cargo_metadata_target_dir() {
        let json = r#"{"packages":[],"target_directory":"C:\\work\\t \"x\"\u00e9","version":1}"#;
        assert_eq!(
            json_string_field(json, "target_directory").unwrap(),
            "C:\\work\\t \"x\"é"
        );
        // A package's metadata may use the key; only the top level counts.
        let json = r#"{"packages":[{"metadata":{"target_directory":"/wrong"}}],"target_directory":"/a\r\ud83d\ude00","version":1}"#;
        assert_eq!(
            json_string_field(json, "target_directory").unwrap(),
            "/a\r😀"
        );
    }

    #[test]
    fn finds_cargo_flag_values_before_double_dash() {
        let args = os(&["--locked", "--target-dir", "/t", "--", "--target-dir=x"]);
        assert_eq!(
            cargo_flag_value(&args, "--target-dir"),
            Some(OsStr::new("/t"))
        );
        let args = os(&["--target-dir=/t", "--root", "r"]);
        assert_eq!(
            cargo_flag_value(&args, "--target-dir"),
            Some(OsStr::new("/t"))
        );
        let args = os(&["--", "--target-dir", "/t"]);
        assert_eq!(cargo_flag_value(&args, "--target-dir"), None);
        assert_eq!(
            cargo_flag_value(&os(&["--target-dir"]), "--target-dir"),
            None
        );
    }

    #[test]
    fn wrapper_cache_key_separates_sdks_and_compilers() {
        let rust = Path::new("/rust");
        let clang = |exe: &'static str, version: &str| {
            Some((Path::new(exe), version.to_string(), None::<&Path>))
        };
        let key = |sdk: Option<&str>, c| wrapper_cache_key(rust, sdk.map(OsStr::new), c);
        let base = key(
            Some("/sdk/A"),
            clang("/usr/bin/clang", "clang version 20.1.0"),
        );
        assert_eq!(
            base,
            key(
                Some("/sdk/A"),
                clang("/usr/bin/clang", "clang version 20.1.0")
            )
        );
        let others = [
            key(
                Some("/sdk/B"),
                clang("/usr/bin/clang", "clang version 20.1.0"),
            ),
            key(None, clang("/usr/bin/clang", "clang version 20.1.0")),
            key(Some(""), clang("/usr/bin/clang", "clang version 20.1.0")),
            key(
                Some("/sdk/A"),
                clang("/opt/clang/bin/clang", "clang version 20.1.0"),
            ),
            key(
                Some("/sdk/A"),
                clang("/usr/bin/clang", "clang version 21.1.0"),
            ),
            key(Some("/sdk/A"), None),
            wrapper_cache_key(
                Path::new("/other-rust"),
                Some(OsStr::new("/sdk/A")),
                clang("/usr/bin/clang", "clang version 20.1.0"),
            ),
        ];
        for (i, other) in others.iter().enumerate() {
            assert_ne!(&base, other, "case {i}");
        }
        assert_ne!(others[1], others[2], "unset and empty SDKROOT");
    }

    #[test]
    fn features_can_enable_bindgen_outside_the_lockfile() {
        let dir = std::env::temp_dir().join(format!("cargo-portable-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
        let check = |args: &[&str]| may_use_bindgen(Some(&dir), &os(args)).unwrap();
        assert!(!check(&[]));
        assert!(!check(&["--", "--features", "foo"]));
        assert!(check(&["--features", "aws-lc-rs/bindgen"]));
        assert!(check(&["--features=foo"]));
        assert!(check(&["-F", "foo"]));
        assert!(check(&["-Ffoo"]));
        assert!(check(&["--all-features"]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn finds_cargo_projects_in_parent_directories() {
        let root =
            std::env::temp_dir().join(format!("cargo-portable-project-{}", std::process::id()));
        let nested = root.join("crate/src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("crate/Cargo.toml"), "").unwrap();
        assert!(in_cargo_project(&nested));
        assert!(in_cargo_project(&root.join("crate")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn parse_cli_handles_prefix_and_missing_subcommand() {
        assert_eq!(parse_cli(os(&[])).unwrap(), CliAction::UsageError);
        assert_eq!(parse_cli(os(&["portable"])).unwrap(), CliAction::UsageError);
        assert_eq!(
            parse_cli(os(&["portable", "--version"])).unwrap(),
            CliAction::Version
        );
        assert!(parse_cli(os(&["portable", "--unknown"])).is_err());
        let err = parse_cli(os(&["portable", "+nightly", "build"])).unwrap_err();
        assert!(
            err.to_string().contains("`cargo +nightly portable build`"),
            "{err}"
        );
    }

    #[test]
    fn parse_cli_passes_installed_subcommands_to_cargo() {
        assert_eq!(
            parse_cli(os(&["portable", "update", "-p", "serde"])).unwrap(),
            CliAction::CargoPassthrough {
                subcommand: "update".into(),
                args: os(&["-p", "serde"]),
            }
        );
        let action = parse_cli(os(&[
            "portable",
            "nextest",
            "run",
            "--target",
            "x86_64-unknown-linux-gnu.2.17",
            "--release",
        ]))
        .unwrap();
        assert_eq!(
            action,
            CliAction::Cargo(CargoArgs {
                build: BuildOptions::default(),
                subcommand: "nextest".into(),
                targets: vec![Target::parse("x86_64-unknown-linux-gnu.2.17").unwrap()],
                rest: os(&["run", "--release"]),
                universal: false,
                native_prefix: None,
                manifest_path: None,
                user_message_format: None,
                runner: None,
            })
        );
        assert_eq!(
            parse_cli(os(&["portable", "nextest", "run"])).unwrap(),
            CliAction::CargoPassthrough {
                subcommand: "nextest".into(),
                args: os(&["run"])
            }
        );
        assert_eq!(
            parse_cli(os(&["portable", "help", "nextest"])).unwrap(),
            CliAction::CargoPassthrough {
                subcommand: "nextest".into(),
                args: os(&["--help"]),
            }
        );
        assert_eq!(external_words(&os(&["run", "--release", "x"])), 1);
        assert_eq!(external_words(&os(&["llvm-cov", "nextest"])), 2);
        assert_eq!(external_words(&os(&["--open"])), 0);
    }

    #[test]
    fn parse_cli_limits_runners_to_run_and_test() {
        for cmd in ["run", "r", "test", "t"] {
            let CliAction::Cargo(CargoArgs { runner, rest, .. }) = parse_cli(os(&[
                cmd,
                "--target=aarch64-unknown-linux-gnu",
                "--runtime=real root",
                "--runner=qemu",
                "--",
                "--runtime",
                "--runner=wine",
            ]))
            .unwrap() else {
                panic!()
            };
            assert!(runner.is_some());
            assert_eq!(rest, os(&["--", "--runtime", "--runner=wine"]));
        }
        let CliAction::Cargo(CargoArgs { runner, rest, .. }) = parse_cli(os(&[
            "nextest",
            "run",
            "--target=wasm32-wasip1",
            "--runner",
            "custom",
        ]))
        .unwrap() else {
            panic!()
        };
        assert!(runner.is_none());
        assert_eq!(rest, os(&["run", "--runner", "custom"]));

        for extra in [
            &["--runner"][..],
            &["--runner=wine"],
            &["--runner=unknown"],
            &["--runtime=root"],
            &["--runner=wasmtime", "--runtime=root"],
            &["--runner=wasmtime", "--target=wasm32-wasip2"],
            &["--runner=wasmtime", "--runner=wasmtime"],
        ] {
            let mut args = os(&["run", "--target=wasm32-wasip1"]);
            args.extend(os(extra));
            assert!(parse_cli(args).is_err(), "{extra:?}");
        }
    }

    #[test]
    fn parse_cli_preserves_double_dash_and_trailing_args() {
        let action = parse_cli(os(&[
            "portable",
            "test",
            "--release",
            "--target",
            "aarch64-unknown-linux-gnu.2.28",
            "--native-prefix=deps",
            "--",
            "--target",
            "x",
            "--native-prefix",
            "--help",
        ]))
        .unwrap();
        assert_eq!(
            action,
            CliAction::Cargo(CargoArgs {
                build: BuildOptions::default(),
                subcommand: "test".into(),
                targets: vec![Target::parse("aarch64-unknown-linux-gnu.2.28").unwrap()],
                rest: os(&[
                    "--release",
                    "--",
                    "--target",
                    "x",
                    "--native-prefix",
                    "--help"
                ]),
                universal: false,
                native_prefix: Some("deps".into()),
                manifest_path: None,
                user_message_format: None,
                runner: None,
            })
        );
    }

    #[test]
    fn parse_cli_extracts_message_format_both_forms() {
        let spaced = parse_cli(os(&[
            "build",
            "--target=universal2-apple-darwin",
            "--message-format",
            "json",
        ]))
        .unwrap();
        assert_eq!(
            spaced,
            CliAction::Cargo(CargoArgs {
                build: BuildOptions::default(),
                subcommand: "build".into(),
                targets: vec![
                    Target::parse("aarch64-apple-darwin").unwrap(),
                    Target::parse("x86_64-apple-darwin").unwrap(),
                ],
                rest: os(&["--message-format", "json"]),
                universal: true,
                native_prefix: None,
                manifest_path: None,
                user_message_format: Some("json".into()),
                runner: None,
            })
        );

        let eq_short = parse_cli(os(&[
            "build",
            "--target=universal2-apple-darwin",
            "--message-format=short",
        ]))
        .unwrap();
        match eq_short {
            CliAction::Cargo(CargoArgs {
                rest,
                user_message_format,
                ..
            }) => {
                assert_eq!(rest, os(&["--message-format=short"]));
                assert_eq!(user_message_format.as_deref(), Some("short"));
            }
            other => panic!("expected Cargo, got {other:?}"),
        }

        let eq_json = parse_cli(os(&[
            "build",
            "--target=universal2-apple-darwin",
            "--message-format=json-diagnostic-rendered-ansi",
        ]))
        .unwrap();
        match eq_json {
            CliAction::Cargo(CargoArgs {
                rest,
                user_message_format,
                ..
            }) => {
                assert_eq!(
                    rest,
                    os(&["--message-format=json-diagnostic-rendered-ansi"])
                );
                assert_eq!(
                    user_message_format.as_deref(),
                    Some("json-diagnostic-rendered-ansi")
                );
            }
            other => panic!("expected Cargo, got {other:?}"),
        }
    }

    #[test]
    fn only_prepare_can_use_two_pins_for_one_triple() {
        for (old, new) in [
            (
                "--target=aarch64-unknown-linux-gnu.2.17",
                "--target=aarch64-unknown-linux-gnu.2.28",
            ),
            (
                "--target=x86_64-unknown-freebsd.14",
                "--target=x86_64-unknown-freebsd.15",
            ),
        ] {
            for cmd in ["build", "check", "test"] {
                let err = parse_cli(os(&[cmd, new, old])).unwrap_err();
                assert!(err.to_string().contains("conflicting deployment targets"));
                assert!(parse_cli(os(&[cmd, old, old])).is_ok());
            }
            assert!(matches!(parse_cli(os(&["prepare", old, new])).unwrap(),
                CliAction::Prepare { targets, .. } if targets.len() == 2));
        }
    }

    #[test]
    fn prepare_expands_universal_and_cache_rejects_extra_args() {
        let args = os(&[
            "portable",
            "prepare",
            "--cxx",
            "--compiler-rt",
            "--target",
            UNIVERSAL2,
            "--target=x86_64-apple-darwin",
        ]);
        assert_eq!(
            parse_cli(args).unwrap(),
            CliAction::Prepare {
                targets: vec![
                    Target::parse("aarch64-apple-darwin").unwrap(),
                    Target::parse("x86_64-apple-darwin").unwrap()
                ],
                compiler_rt: true,
                cxx: true
            }
        );
        assert!(parse_cli(os(&["prepare", "--cxx"])).is_err());
        assert!(parse_cli(os(&["prepare", "--accept-license"])).is_err());
        assert!(parse_cli(os(&["cache", "clean", "/"])).is_err());
        assert!(parse_cli(os(&["cache", "unknown"])).is_err());
    }

    #[test]
    fn parse_cli_sysroot_rejects_unknown_args() {
        assert!(
            parse_cli(os(&[
                "sysroot",
                "--target",
                "x86_64-unknown-linux-musl",
                "--release",
            ]))
            .is_err()
        );
        assert!(parse_cli(os(&["sysroot", "extra"])).is_err());
        let ok = parse_cli(os(&["sysroot", "--target=x86_64-unknown-linux-musl"])).unwrap();
        assert_eq!(
            ok,
            CliAction::Sysroot {
                targets: vec![Target::parse("x86_64-unknown-linux-musl").unwrap()],
            }
        );
    }

    #[test]
    fn parse_cli_env_validates_shell_and_unknown_args() {
        for (name, expected) in [
            ("sh", Shell::Sh),
            ("fish", Shell::Fish),
            ("powershell", Shell::Powershell),
            ("pwsh", Shell::Powershell),
        ] {
            let action = parse_cli(os(&[
                "env",
                "--target",
                "x86_64-unknown-linux-musl",
                "--shell",
                name,
                "--cmake",
                "--manifest-path=/tmp/Cargo.toml",
            ]))
            .unwrap();
            assert_eq!(
                action,
                CliAction::Env {
                    targets: vec![Target::parse("x86_64-unknown-linux-musl").unwrap()],
                    shell: expected,
                    cmake: true,
                    bindgen: false,
                    native_prefix: None,
                    manifest_path: Some(PathBuf::from("/tmp/Cargo.toml")),
                }
            );
        }

        let bindgen_only = parse_cli(os(&[
            "env",
            "--target",
            "aarch64-unknown-linux-gnu.2.17",
            "--bindgen",
        ]))
        .unwrap();
        assert_eq!(
            bindgen_only,
            CliAction::Env {
                targets: vec![Target::parse("aarch64-unknown-linux-gnu.2.17").unwrap()],
                shell: Shell::Sh,
                cmake: false,
                bindgen: true,
                native_prefix: None,
                manifest_path: None,
            }
        );

        let both = parse_cli(os(&[
            "env",
            "--target=aarch64-apple-darwin",
            "--cmake",
            "--bindgen",
        ]))
        .unwrap();
        assert_eq!(
            both,
            CliAction::Env {
                targets: vec![Target::parse("aarch64-apple-darwin").unwrap()],
                shell: Shell::Sh,
                cmake: true,
                bindgen: true,
                native_prefix: None,
                manifest_path: None,
            }
        );

        assert!(
            parse_cli(os(&[
                "env",
                "--target",
                "x86_64-unknown-linux-musl",
                "--shell",
                "zsh",
            ]))
            .is_err()
        );
        assert!(
            parse_cli(os(&[
                "env",
                "--target",
                "x86_64-unknown-linux-musl",
                "--unknown",
            ]))
            .is_err()
        );
    }

    #[test]
    fn parse_cli_help_forms_and_cargo_passthrough() {
        assert_eq!(parse_cli(os(&["-h"])).unwrap(), CliAction::Help(USAGE));
        assert_eq!(parse_cli(os(&["--help"])).unwrap(), CliAction::Help(USAGE));
        assert_eq!(parse_cli(os(&["help"])).unwrap(), CliAction::Help(USAGE));
        assert_eq!(
            parse_cli(os(&["env", "--help"])).unwrap(),
            CliAction::Help(ENV_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["env", "-h"])).unwrap(),
            CliAction::Help(ENV_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["sysroot", "--help"])).unwrap(),
            CliAction::Help(SYSROOT_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["help", "env"])).unwrap(),
            CliAction::Help(ENV_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["help", "sysroot"])).unwrap(),
            CliAction::Help(SYSROOT_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["build", "--help"])).unwrap(),
            CliAction::CargoPassthrough {
                subcommand: "build".into(),
                args: os(&["--help"]),
            }
        );
        assert_eq!(
            parse_cli(os(&["build", "--release", "-h"])).unwrap(),
            CliAction::CargoPassthrough {
                subcommand: "build".into(),
                args: os(&["--release", "-h"]),
            }
        );
    }

    #[test]
    fn targetless_cargo_preserves_arguments_except_metadata_versions() {
        for (cmd, args, expected) in [
            (
                "run",
                vec!["--", "--target=custom"],
                vec!["--", "--target=custom"],
            ),
            (
                "metadata",
                vec![
                    "--filter-platform",
                    "aarch64-unknown-linux-gnu.2.28",
                    "--filter-platform=x86_64-unknown-freebsd.14",
                    "--filter-platform=custom.json",
                    "--",
                    "--filter-platform=x86_64-unknown-linux-gnu.2.17",
                ],
                vec![
                    "--filter-platform",
                    "aarch64-unknown-linux-gnu",
                    "--filter-platform=x86_64-unknown-freebsd",
                    "--filter-platform=custom.json",
                    "--",
                    "--filter-platform=x86_64-unknown-linux-gnu.2.17",
                ],
            ),
        ] {
            assert_eq!(
                parse_cargo(cmd, os(&args)).unwrap(),
                CliAction::CargoPassthrough {
                    subcommand: cmd.into(),
                    args: os(&expected)
                }
            );
        }
        assert!(parse_cargo("build", os(&["--target"])).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn parse_cli_preserves_non_utf8_manifest_path_and_cargo_args() {
        use std::os::unix::ffi::OsStringExt;

        let raw_path = OsString::from_vec(b"/tmp/bad\xff/Cargo.toml".to_vec());
        let raw_eq = OsString::from_vec(b"--manifest-path=/tmp/bad\xff/Cargo.toml".to_vec());
        let raw_extra = OsString::from_vec(b"arg\xff".to_vec());

        let env_action = parse_cli(vec![
            OsString::from("env"),
            OsString::from("--target=x86_64-unknown-linux-musl"),
            raw_eq.clone(),
        ])
        .unwrap();
        assert_eq!(
            env_action,
            CliAction::Env {
                targets: vec![Target::parse("x86_64-unknown-linux-musl").unwrap()],
                shell: Shell::Sh,
                cmake: false,
                bindgen: false,
                native_prefix: None,
                manifest_path: Some(PathBuf::from(&raw_path)),
            }
        );

        let cargo_action = parse_cli(vec![
            OsString::from("build"),
            OsString::from("--target"),
            OsString::from("x86_64-unknown-linux-musl"),
            OsString::from("--manifest-path"),
            raw_path.clone(),
            raw_extra.clone(),
        ])
        .unwrap();
        assert_eq!(
            cargo_action,
            CliAction::Cargo(CargoArgs {
                build: BuildOptions::default(),
                subcommand: "build".into(),
                targets: vec![Target::parse("x86_64-unknown-linux-musl").unwrap()],
                rest: vec![
                    OsString::from("--manifest-path"),
                    raw_path.clone(),
                    raw_extra
                ],
                universal: false,
                native_prefix: None,
                manifest_path: Some(PathBuf::from(raw_path)),
                user_message_format: None,
                runner: None,
            })
        );
    }

    #[test]
    fn parse_cli_cc_takes_target_anywhere_and_keeps_driver_args() {
        assert_eq!(
            parse_cli(os(&[
                "portable",
                "c++",
                "hello.cpp",
                "-o",
                "hello.exe",
                "--target=x86_64-pc-windows-gnullvm",
                "-O2",
            ]))
            .unwrap(),
            CliAction::Cc {
                target: Target::parse("x86_64-pc-windows-gnullvm").unwrap(),
                native_prefix: None,
                args: os(&["hello.cpp", "-o", "hello.exe", "-O2"]),
                cxx: true,
            }
        );
        assert_eq!(
            parse_cli(os(&[
                "cc",
                "--target",
                "aarch64-unknown-linux-gnu.2.17",
                "-c",
                "x.c"
            ]))
            .unwrap(),
            CliAction::Cc {
                target: Target::parse("aarch64-unknown-linux-gnu.2.17").unwrap(),
                native_prefix: None,
                args: os(&["-c", "x.c"]),
                cxx: false,
            }
        );
        assert_eq!(
            parse_cli(os(&["cc", "--help"])).unwrap(),
            CliAction::Help(CC_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["help", "c++"])).unwrap(),
            CliAction::Help(CC_USAGE)
        );
        // With a target, --help goes to clang.
        assert!(matches!(
            parse_cli(os(&["cc", "--target=x86_64-unknown-linux-musl", "--help"])).unwrap(),
            CliAction::Cc { args, .. } if args == os(&["--help"])
        ));
        assert!(parse_cli(os(&["cc", "x.c"])).is_err());
        assert!(parse_cli(os(&["cc", "--target"])).is_err());
        assert!(parse_cli(os(&["cc", "--target=universal2-apple-darwin", "x.c"])).is_err());
        assert!(
            parse_cli(os(&[
                "cc",
                "--target=x86_64-unknown-linux-musl",
                "--target=aarch64-unknown-linux-musl",
                "x.c",
            ]))
            .is_err()
        );
    }

    #[test]
    fn linker_in_rustflags_keys_host_and_cross_builds() {
        let host = "x86_64-unknown-linux-gnu";
        let tc = Toolchain {
            rustc: PathBuf::from("rustc"),
            sysroot: PathBuf::from("/rust"),
            target_root: None,
            host: host.into(),
            release: "1.100.0".into(),
            commit_date: None,
        };
        let target = Target::parse(host).unwrap();
        let mut env = vec![(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER".into(),
            "/wrap/cc".into(),
        )];
        linker_in_rustflags(
            &tc,
            &[target],
            &config::Config::default(),
            "build",
            &[],
            &mut env,
        )
        .unwrap();
        assert!(
            !env.iter()
                .any(|(k, _)| k == "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER")
        );
        let rf = env
            .iter()
            .find_map(|(k, v)| (k == "CARGO_ENCODED_RUSTFLAGS").then_some(v.as_str()))
            .unwrap();
        let parts: Vec<&str> = rf.split('\x1f').collect();
        assert_eq!(parts[0], "-Clinker=/wrap/cc");
        // Cross builds also need the wrapper path in the OUT_DIR fingerprint.
        let cross = Target::parse("aarch64-unknown-linux-gnu").unwrap();
        let mut env = vec![(
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER".into(),
            "/cross/cc".into(),
        )];
        linker_in_rustflags(
            &tc,
            &[cross],
            &config::Config::default(),
            "test",
            &[],
            &mut env,
        )
        .unwrap();
        assert!(env.iter().any(|(k, v)| k == "CARGO_ENCODED_RUSTFLAGS" && v.starts_with("-Clinker=/cross/cc")));
        assert!(
            env.iter()
                .any(|(k, v)| k == "CARGO_ENCODED_RUSTDOCFLAGS"
                    && v.starts_with("-Clinker=/cross/cc"))
        );
    }

    #[test]
    fn linker_in_rustflags_passes_source_std_sysroot_once() {
        if ["CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS"]
            .iter()
            .any(|k| std::env::var_os(k).is_some())
        {
            return;
        }
        let tc = Toolchain {
            rustc: PathBuf::from("rustc"),
            sysroot: PathBuf::from("/rust"),
            target_root: None,
            host: "x86_64-unknown-linux-gnu".into(),
            release: "1.100.0-nightly".into(),
            commit_date: None,
        };
        // What `eval "$(cargo portable env)"` leaves for the next build.
        let config = config::Config::load(
            "build",
            &[
                "--config".into(),
                r#"target.aarch64_be-unknown-linux-gnu.rustflags=["--sysroot=/std","-Copt-level=1"]"#
                    .into(),
            ],
        )
        .unwrap();
        let target = Target::parse("aarch64_be-unknown-linux-gnu").unwrap();
        let mut env = vec![
            (
                "CARGO_TARGET_AARCH64_BE_UNKNOWN_LINUX_GNU_LINKER".into(),
                "/wrap/cc".into(),
            ),
            (
                "CARGO_TARGET_AARCH64_BE_UNKNOWN_LINUX_GNU_RUSTFLAGS".into(),
                "--sysroot=/std".into(),
            ),
        ];
        linker_in_rustflags(&tc, &[target], &config, "build", &[], &mut env).unwrap();
        let rf = env
            .iter()
            .find_map(|(k, v)| (k == "CARGO_ENCODED_RUSTFLAGS").then_some(v.as_str()))
            .unwrap();
        let parts: Vec<&str> = rf.split('\x1f').collect();
        assert_eq!(
            parts,
            ["-Clinker=/wrap/cc", "--sysroot=/std", "-Copt-level=1"]
        );
    }

    #[test]
    fn env_flag_parses_truthy_and_falsy_values() {
        for truthy in ["1", "true", "TRUE", "True", "yes", "YES", " Yes "] {
            assert!(env_flag(Some(OsStr::new(truthy))), "{truthy:?}");
        }
        assert!(!env_flag(None));
        for falsy in ["", " ", "0", "false", "FALSE", "no", "NO", "2", "on"] {
            assert!(!env_flag(Some(OsStr::new(falsy))), "{falsy:?}");
        }
    }

    #[test]
    fn sh_quote_quotes_empty_string() {
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("/usr/bin/cc"), "/usr/bin/cc");
        assert_eq!(sh_quote("a b"), "'a b'");
    }

    #[test]
    fn format_path_lines_prepends_in_order_and_appends_for_all_shells() {
        let prepend = vec![
            PathBuf::from("/first with space/bin"),
            PathBuf::from("/second/bin"),
        ];
        let append = vec![PathBuf::from("/fallback/bin")];

        assert_eq!(
            format_path_lines(Shell::Sh, ':', &prepend, &append),
            vec![
                "export PATH=/second/bin:\"$PATH\"",
                "export PATH='/first with space/bin:'\"$PATH\"",
                "export PATH=\"$PATH\":/fallback/bin",
            ]
        );
        assert_eq!(
            format_path_lines(Shell::Fish, ':', &prepend, &append),
            vec![
                "set -gx PATH /second/bin $PATH;",
                "set -gx PATH '/first with space/bin' $PATH;",
                "set -gx PATH $PATH /fallback/bin;",
            ]
        );
        assert_eq!(
            format_path_lines(Shell::Powershell, ';', &prepend, &append),
            vec![
                "$env:PATH = \"/second/bin;\" + $env:PATH",
                "$env:PATH = \"/first with space/bin;\" + $env:PATH",
                "$env:PATH = $env:PATH + \";/fallback/bin\"",
            ]
        );
    }

    #[test]
    fn parse_cli_fetch_macos_sdk_flags_and_help() {
        assert_eq!(
            parse_cli(os(&["fetch-macos-sdk"])).unwrap(),
            CliAction::FetchMacosSdk {
                version: None,
                catalog_url: None,
                list: false,
            }
        );
        assert_eq!(
            parse_cli(os(&[
                "portable",
                "fetch-macos-sdk",
                "--version",
                "15.4",
                "--catalog-url",
                "https://example.test/catalog.sucatalog",
                "--list",
            ]))
            .unwrap(),
            CliAction::FetchMacosSdk {
                version: Some("15.4".into()),
                catalog_url: Some("https://example.test/catalog.sucatalog".into()),
                list: true,
            }
        );
        assert_eq!(
            parse_cli(os(&[
                "fetch-macos-sdk",
                "--version=MacOSX15.4.sdk",
                "--catalog-url=https://example.test/c.sucatalog",
            ]))
            .unwrap(),
            CliAction::FetchMacosSdk {
                version: Some("MacOSX15.4.sdk".into()),
                catalog_url: Some("https://example.test/c.sucatalog".into()),
                list: false,
            }
        );
        assert_eq!(
            parse_cli(os(&["fetch-macos-sdk", "--help"])).unwrap(),
            CliAction::Help(FETCH_MACOS_SDK_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["fetch-macos-sdk", "-h"])).unwrap(),
            CliAction::Help(FETCH_MACOS_SDK_USAGE)
        );
        assert_eq!(
            parse_cli(os(&["help", "fetch-macos-sdk"])).unwrap(),
            CliAction::Help(FETCH_MACOS_SDK_USAGE)
        );
        assert!(parse_cli(os(&["fetch-macos-sdk", "--unknown"])).is_err());
        assert!(parse_cli(os(&["fetch-macos-sdk", "--version"])).is_err());
        assert!(parse_cli(os(&["fetch-macos-sdk", "--version="])).is_err());
        assert!(parse_cli(os(&["fetch-macos-sdk", "--catalog-url"])).is_err());
        assert!(parse_cli(os(&["fetch-macos-sdk", "--catalog-url="])).is_err());
    }
}
