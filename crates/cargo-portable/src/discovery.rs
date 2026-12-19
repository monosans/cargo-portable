//! Read-only discovery. Never prepare sysroots, wrapper directories or packs here.
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use cargo_portable::{Libc, Target, Toolchain, UNIVERSAL2, expand_targets};
use cross_sysroot::{cache, clang, glibc, msvc_sdk, toolchain};
use serde_json::json;

use crate::ios;

mod project;
pub use project::Project;

#[derive(Default)]
struct Report {
    target: Option<String>,
    checks: Option<Vec<serde_json::Value>>,
    blocked: bool,
}

impl Report {
    fn add(&mut self, level: &str, check: &str, message: impl Into<String>) {
        self.blocked |= level == "blocker";
        let message = message.into();
        if let Some(checks) = &mut self.checks {
            checks.push(
                json!({"target": self.target, "level": level, "check": check, "message": message}),
            );
        } else if matches!(check, "rust-lld" | "target" | "baseline") && level == "info" {
            println!("{message}");
        } else {
            println!("[{level}] {message}");
        }
    }

    fn required(&mut self, check: &str, result: Result<()>) {
        if let Err(e) = result {
            self.add("blocker", check, format!("{e:#}"));
        }
    }
}

fn baseline(t: &Target) -> Option<String> {
    match t.libc {
        Libc::Android(api) => Some(format!("Android API {api}")),
        Libc::Glibc(v) => Some(format!("glibc {v}")),
        Libc::Bsd(_, major, minor) => Some(format!("{} {major}.{minor}", t.pack_part())),
        Libc::Darwin => Some(format!("macOS {}", t.macos_deployment_target())),
        Libc::Solarish(cross_sysroot::Solarish::Solaris) => Some("Solaris 11.4".into()),
        _ => None,
    }
}

pub fn list(json: bool) -> Result<ExitCode> {
    let tc = Toolchain::detect_read_only();
    if let Err(e) = &tc {
        eprintln!("Rust installation status unknown: {e:#}");
    }
    if !json {
        println!(
            "{:<36} {:<13} {:<14} CLANG TARGET",
            "SUPPORTED TARGET", "RUST STD", "BASELINE"
        );
    }
    let mut rows = Vec::new();
    for spec in Target::supported_triples().chain([UNIVERSAL2, ios::DEVICE, ios::SIM]) {
        // Show a usable example for targets without a default API.
        let android_spec;
        let spec = if cross_sysroot::android::TRIPLES.contains(&spec) {
            android_spec = format!("{spec}.21");
            &android_spec
        } else {
            spec
        };
        let mappings: Vec<_> = if ios::matches_spec(spec) {
            let version = ios::floor(spec);
            let variant = if spec == ios::SIM { "-simulator" } else { "" };
            vec![(
                spec.to_owned(),
                format!("arm64-apple-ios{version}{variant}"),
                Some(format!("iOS {version}")),
            )]
        } else {
            expand_targets(&[spec])?
                .0
                .into_iter()
                .map(|t| {
                    let base = baseline(&t);
                    (t.triple.clone(), t.clang_triple(), base)
                })
                .collect()
        };
        let installed = tc.as_ref().ok().map(|tc| {
            mappings
                .iter()
                .all(|(rust, _, _)| tc.check_target_installed(rust).is_ok())
        });
        if json {
            let mappings: Vec<_> = mappings
                .iter()
                .map(|(rust, clang, base)| {
                    json!({
                        "rust": rust, "clang": clang, "baseline": base,
                    })
                })
                .collect();
            rows.push(json!({"target": spec, "installed": installed, "mappings": mappings}));
        } else {
            let status = match installed {
                Some(true) => "installed",
                Some(false) => "not installed",
                None => "unknown",
            };
            for (rust, clang, base) in mappings {
                let base = base.unwrap_or_else(|| "-".into());
                print!("{spec:<36} {status:<13} {base:<14} {clang}");
                if spec != rust {
                    print!(" (Rust: {rust})");
                } else if ios::matches_spec(spec) {
                    print!(" (Rust staticlib only)");
                }
                println!();
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    }
    Ok(ExitCode::SUCCESS)
}

fn check_baseline(t: &Target) -> Result<()> {
    match t.libc {
        Libc::Glibc(_) => glibc::check_version(t)?,
        Libc::Bsd(..) => {
            let default = Target::parse(&t.triple)?;
            ensure!(
                t.bsd_version() >= default.bsd_version(),
                "{t} is too old; use {default} or later"
            );
        }
        Libc::Darwin => {
            let version = t.macos_deployment_target();
            let parts: Vec<_> = version.split('.').collect();
            ensure!(
                (1..=3).contains(&parts.len()) && parts.iter().all(|p| p.parse::<u16>().is_ok()),
                "invalid macOS deployment target `{version}`; unset MACOSX_DEPLOYMENT_TARGET or use e.g. 11.0"
            );
        }
        _ => {}
    }
    Ok(())
}

fn check_sdk(t: &Target, report: &mut Report) -> Result<()> {
    match t.libc {
        Libc::Android(api) if cross_sysroot::android::portable()? => {
            let status = cross_sysroot::android::portable_status(t, api)?;
            report.add("ok", "sdk", format!("Portable Android API {api}: {status}"));
        }
        Libc::Android(_) => {
            let c = clang::find(t)?;
            report.add("ok", "sdk", format!("Android NDK: {} ({})", c.exe.display(), c.version()?));
        }
        Libc::Msvc => {
            let root = msvc_sdk::locate(t)?;
            for dir in msvc_sdk::lib_dirs(&root, t)? {
                ensure!(
                    dir.is_dir(),
                    "missing {}; fix CARGO_PORTABLE_MSVC_SDK or run `cargo portable fetch-msvc-sdk --arch {}`",
                    dir.display(),
                    t.arch()
                );
            }
            report.add("ok", "sdk", format!("MSVC SDK: {}", root.display()));
        }
        Libc::Darwin => match std::env::var_os("SDKROOT").map(PathBuf::from) {
            Some(root) => {
                ensure!(
                    root.join("usr/lib/libSystem.tbd").is_file(),
                    "SDKROOT={} lacks usr/lib/libSystem.tbd; unset SDKROOT to use bundled stubs or point it to a macOS SDK",
                    root.display()
                );
                report.add("ok", "sdk", format!("macOS SDK: {}", root.display()));
            }
            None => report.add("optional", "sdk",
                "Using bundled macOS stubs. For a full SDK, set SDKROOT to the path from `cargo portable fetch-macos-sdk`."
            ),
        },
        Libc::Mingw => report.add("info", "sdk", "The first build may download rust-mingw import libraries."),
        _ => {}
    }
    Ok(())
}

fn check_cache(report: &mut Report) -> Result<()> {
    let root = std::path::absolute(cache::root()?)?;
    for path in root.ancestors() {
        if !path.try_exists()? {
            continue;
        }
        let meta = path.metadata()?;
        ensure!(meta.is_dir(), "{} is not a directory", path.display());
        ensure!(
            !meta.permissions().readonly(),
            "{} is read-only",
            path.display()
        );
        let state = if path == root {
            "exists"
        } else {
            "not created yet"
        };
        report.add(
            "ok",
            "cache",
            format!("Cache: {} ({state})", root.display()),
        );
        return Ok(());
    }
    bail!("no accessible parent for {}", root.display())
}

fn check_clang(t: &Target, report: &mut Report) -> Result<()> {
    if matches!(t.libc, Libc::Android(_)) && !cross_sysroot::android::portable()? {
        return Ok(());
    }
    let libstdcxx = cargo_portable::Libstdcxx::from_env(t)?;
    if let Some(lib) = &libstdcxx {
        report.add(
            "optional",
            "clang",
            format!("C++ runtime: {}", lib.archive.display()),
        );
    }
    let compiler = clang::find_read_only(t, |err| {
        report.add(
            "warning",
            "clang",
            format!("embedded clang unavailable: {err:#}; falling back to a system compiler"),
        );
    })?;
    let description = match &compiler {
        Some(c) => format!("{} ({})", c.exe.display(), c.version()?),
        None => format!(
            "embedded clang {} (archive checked, driver not run)",
            clang::EMBEDDED_MAJOR
        ),
    };
    if matches!(t.libc, Libc::Android(_)) {
        report.add("optional", "clang", format!("C: {description}"));
        return Ok(());
    }
    report.add("optional", "clang", format!("C/C++: {description}"));
    if t.libc == Libc::Msvc {
        report.add("optional", "clang", "C++ uses the MSVC SDK");
    } else if let Libc::Solarish(_) = t.libc {
        report.add(
            "optional",
            "clang",
            "C++ is not supported: libc++ supports neither illumos nor Solaris",
        );
    } else if libstdcxx.is_none() {
        let pack = match compiler {
            Some(c) => c.libcxx_pack(t)?,
            None => cross_sysroot::libcxx::Pack::Current,
        };
        report.add("optional", "clang", format!("C++ pack: {}", pack.name()));
    }
    Ok(())
}

fn check_search_paths(t: &Target, native: bool, report: &mut Report) {
    for (key, resource) in [
        ("CPATH", "headers"),
        ("C_INCLUDE_PATH", "C headers"),
        ("CPLUS_INCLUDE_PATH", "C++ headers"),
        ("OBJC_INCLUDE_PATH", "Objective-C headers"),
        ("OBJCPLUS_INCLUDE_PATH", "Objective-C++ headers"),
        ("LIBRARY_PATH", "libraries"),
        ("COMPILER_PATH", "compiler tools"),
        ("GCC_EXEC_PREFIX", "compiler tools and headers"),
        ("PKG_CONFIG_PATH", "pkg-config packages"),
        ("PKG_CONFIG_LIBDIR", "pkg-config packages"),
        ("PKG_CONFIG_SYSROOT_DIR", "pkg-config headers and libraries"),
        ("CMAKE_PREFIX_PATH", "CMake packages"),
        ("CMAKE_INCLUDE_PATH", "CMake headers"),
        ("CMAKE_LIBRARY_PATH", "CMake libraries"),
    ] {
        if std::env::var_os(key).is_none_or(|v| v.is_empty()) {
            continue;
        }
        // Only these settings go through pkg-config-rs or cmake-rs. Clang
        // reads CPATH directly, even if CPATH_<target> is also set.
        let remedy = if key.starts_with("PKG_CONFIG_") || key == "CMAKE_PREFIX_PATH" {
            let keys = cargo_portable::target_env_keys(key, t, native);
            if keys[..3].iter().any(|k| std::env::var_os(k).is_some()) {
                continue;
            }
            format!("set {} for target dependencies", keys[1])
        } else if matches!(key, "COMPILER_PATH" | "GCC_EXEC_PREFIX") {
            "select the compiler with CLANG if needed".to_owned()
        } else {
            "use --native-prefix for target headers and libraries".to_owned()
        };
        report.add(
            "warning",
            "host-search-path",
            format!(
                "{key} may expose host {resource} to {t}; unset {key} for this build and {remedy}"
            ),
        );
    }
}

pub fn doctor(targets: &[Target], json: bool, project: Option<&Project>) -> Result<ExitCode> {
    let mut report = Report {
        checks: json.then(Vec::new),
        ..Report::default()
    };
    if targets.len() > 1 && project.is_some_and(|p| p.prefix.is_some()) {
        report.add(
            "warning",
            "native-prefix",
            "--native-prefix requires a single build target; check each architecture separately",
        );
    }
    let tc = Toolchain::detect_read_only();
    match &tc {
        Ok(tc) => {
            report.add(
                "ok",
                "rustc",
                format!(
                    "rustc {} ({}), sysroot: {}",
                    tc.release,
                    tc.host,
                    tc.sysroot.display()
                ),
            );
            let lld = tc.rust_lld();
            report.add("info", "rust-lld", format!("rust-lld: {}", lld.display()));
            report.required(
                "rust-lld",
                toolchain::run(tc.lld("gnu").arg("--version"))
                    .context("cannot run rust-lld; reinstall the selected Rust toolchain"),
            );
        }
        Err(e) => report.add(
            "blocker",
            "rustc",
            format!("install the selected Rust toolchain or fix RUSTC: {e:#}"),
        ),
    }
    let cache =
        check_cache(&mut report).context("set CARGO_PORTABLE_CACHE_DIR to a writable directory");
    report.required("cache", cache);
    for t in targets {
        report.target = Some(t.to_string());
        report.add(
            "info",
            "target",
            format!("Target: {t} (clang: {})", t.clang_triple()),
        );
        if !Target::supported_triples().any(|s| s == t.triple) {
            report.add(
                "blocker",
                "target",
                format!("unsupported mapping `{t}`; see `cargo portable targets`"),
            );
            continue;
        }
        if let Some(base) = baseline(t) {
            report.add("info", "baseline", format!("Deployment baseline: {base}"));
            report.required("baseline", check_baseline(t));
        }
        if let Ok(tc) = &tc {
            let lib = tc.target_libdir(&t.triple);
            let installed = tc.needs_build_std(t).and_then(|source| {
                if source && t.libc == Libc::Musl {
                    for tool in ["sh", "make", "ar", "ranlib"] {
                        ensure!(
                            toolchain::which(tool).is_some(),
                            "building musl requires {tool}"
                        );
                    }
                    clang::find_read_only(t, |_| {})?;
                } else if matches!(t.libc, Libc::Musl | Libc::Wasi) {
                    ensure!(
                        lib.join("self-contained/libc.a").is_file(),
                        "missing self-contained/libc.a; reinstall the {} Rust target",
                        t.triple
                    );
                }
                Ok(source)
            });
            match installed {
                Ok(true) => report.add(
                    "ok",
                    "rust-std",
                    "No prebuilt std; using nightly build-std with rust-src",
                ),
                Ok(false) => report.add(
                    "ok",
                    "rust-std",
                    format!("Rust standard library: {}", lib.display()),
                ),
                Err(e) => report.add("blocker", "rust-std", format!("{e:#}")),
            }
        }
        let sdk = check_sdk(t, &mut report);
        report.required("sdk", sdk);
        if let Err(e) = check_clang(t, &mut report) {
            report.add(
                "optional",
                "clang",
                format!("{e:#}; for native dependencies set CLANG to a working clang or zig"),
            );
        }
        let native = tc.as_ref().is_ok_and(|tc| tc.host == t.triple);
        if !native
            || matches!(t.libc, Libc::Glibc(_))
            || project.is_some_and(|p| p.prefix.is_some())
        {
            check_search_paths(t, native, &mut report);
        }
        if let Some(project) = project {
            project.check(t, native, &mut report);
        }
    }
    if let Some(checks) = report.checks {
        println!("{}", json!({"ok": !report.blocked, "checks": checks}));
    }
    Ok(if report.blocked {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
