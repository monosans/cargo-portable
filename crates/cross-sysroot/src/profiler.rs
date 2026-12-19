//! LLVM's profile runtime as the `profiler_builtins` crate, which rustc links
//! for `-C profile-generate` and `-C instrument-coverage`. rustup's std lacks
//! it on many targets (rust-lang/rust#79556), so build it with the selected
//! rustc and keep it outside the toolchain.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

use crate::{Bsd, Libc, Target, Toolchain, VERSION, ar, cache, clang, toolchain};

const FILES: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/profile.rs"));
/// The LLVM release of `rt/profile`. Its raw profile layout must match the
/// counters rustc's LLVM emits.
const LLVM_MAJOR: &str = "23";
/// rust-src's `library/profiler_builtins/src/lib.rs`, which stable
/// toolchains often lack.
const LIB_RS: &str = r#"#![allow(internal_features)]
#![feature(no_core)]
#![feature(profiler_runtime)]
#![feature(staged_api)]
#![no_core]
#![profiler_runtime]
#![unstable(
    feature = "profiler_runtime_lib",
    reason = "internal implementation detail of rustc right now",
    issue = "none"
)]
"#;

/// Whether rustc `args` instrument code for the profile runtime. As in
/// rustc, the last `instrument-coverage` wins.
pub fn requested<'a>(args: impl IntoIterator<Item = &'a str>) -> bool {
    let (mut generate, mut coverage) = (false, false);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let option = match arg {
            "-C" | "--codegen" => args.next(),
            _ => arg
                .strip_prefix("-C")
                .or_else(|| arg.strip_prefix("--codegen=")),
        };
        let Some(option) = option else { continue };
        let (name, value) = option
            .split_once('=')
            .map_or((option, None), |(n, v)| (n, Some(v)));
        match name.replace('_', "-").as_str() {
            "profile-generate" => generate = true,
            "instrument-coverage" => {
                coverage = !matches!(value, Some("n" | "no" | "off" | "false"));
            }
            _ => {}
        }
    }
    generate || coverage
}

/// Return the directory holding `profiler_builtins` for `rustc -L all=`,
/// or `None` when the target's standard library under `rust_sysroot` has
/// one or the runtime has no port to the target.
pub fn prepare(tc: &Toolchain, rust_sysroot: &Path, target: &Target) -> Result<Option<PathBuf>> {
    // ELF targets whose linkers bound the profile sections with
    // __start_/__stop_ symbols, as InstrProfilingPlatformLinux.c expects.
    let ported = matches!(
        target.libc,
        Libc::Glibc(_) | Libc::Musl | Libc::Solarish(_) | Libc::Bsd(Bsd::FreeBsd | Bsd::NetBsd, ..)
    );
    let lib = rust_sysroot
        .join("lib/rustlib")
        .join(&target.triple)
        .join("lib");
    if !ported
        || fs::read_dir(&lib)
            .with_context(|| format!("cannot read {}", lib.display()))?
            .any(|e| {
                e.is_ok_and(|e| {
                    e.file_name()
                        .as_encoded_bytes()
                        .starts_with(b"libprofiler_builtins-")
                })
            })
    {
        return Ok(None);
    }
    let vv = toolchain::output(Command::new(&tc.rustc).arg("-vV"))?;
    let llvm = vv
        .lines()
        .find_map(|line| line.strip_prefix("LLVM version: "))
        .unwrap_or("unknown");
    anyhow::ensure!(
        llvm.split('.').next() == Some(LLVM_MAJOR),
        "rustc {} uses LLVM {llvm}, but cargo-portable's profile runtime for {target} needs LLVM {LLVM_MAJOR}",
        tc.release
    );
    let key = format!(
        "profiler/{}-{VERSION}-{}",
        target.spec(),
        cache::hash(vv.as_bytes())
    );
    cache::entry(&key, |out| {
        eprintln!("cargo-portable: building the profile runtime for {target}");
        build(tc, target, out)
    })
    .with_context(|| format!("building profiler_builtins for {target}"))
    .map(Some)
}

fn build(tc: &Toolchain, target: &Target, out: &Path) -> Result<()> {
    let clang = clang::for_driver(target, Some(&tc.into()), |_, _| {})?;
    let work = out.join("work");
    for &(name, bytes) in FILES {
        let path = work.join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)?;
    }
    // Never inherit project flags. These follow profiler_builtins' build.rs.
    let mut flags = clang.target_flags(target, None)?;
    flags.extend(
        [
            "-O2",
            "-w",
            "-fPIC",
            "-ffunction-sections",
            "-fdata-sections",
            "-fno-builtin",
            "-fomit-frame-pointer",
            "-fvisibility=hidden",
            "-DVISIBILITY_HIDDEN",
            "-DCOMPILER_RT_HAS_UNAME=1",
            "-DCOMPILER_RT_HAS_FCNTL_LCK=1",
        ]
        .map(String::from),
    );
    let cfg = toolchain::output(Command::new(&tc.rustc).args([
        "--print=cfg",
        "--target",
        &target.triple,
    ]))?;
    if cfg.lines().any(|l| l == "target_has_atomic=\"ptr\"") {
        flags.push("-DCOMPILER_RT_HAS_ATOMICS=1".into());
    }
    // Clang defines _XOPEN_SOURCE for Solaris, and the illumos headers then
    // hide madvise(). GCC leaves it unset.
    if matches!(target.libc, Libc::Solarish(_)) {
        flags.push("-U_XOPEN_SOURCE".into());
    }
    let mut members = Vec::new();
    let obj = work.join("temp.o");
    for &(name, _) in FILES {
        if !name.ends_with(".c") && !name.ends_with(".cpp") {
            continue;
        }
        let mut cmd = clang.command();
        cmd.args(&flags).arg("-I").arg(work.join("include"));
        if name.ends_with(".cpp") {
            cmd.arg("-nostdinc++");
        }
        toolchain::run(cmd.arg("-c").arg(work.join(name)).arg("-o").arg(&obj))?;
        let stem = name.rsplit_once('.').unwrap().0;
        members.push((format!("{stem}.o"), fs::read(&obj)?));
    }
    ar::write(&work.join("libprofiler-rt.a"), &members, ar::Kind::Gnu)?;
    let lib = work.join("lib.rs");
    fs::write(&lib, LIB_RS)?;
    // The crate is `#![no_core]` and bundles the archive, so it needs neither
    // the target's std nor this directory once built.
    toolchain::run(
        Command::new(&tc.rustc)
            .env("RUSTC_BOOTSTRAP", "1")
            .args([
                "--crate-name=profiler_builtins",
                "--crate-type=rlib",
                "--edition=2021",
                "-Cdebuginfo=0",
                "--target",
                &target.triple,
                "-lstatic=profiler-rt",
            ])
            .arg(format!("-Lnative={}", work.display()))
            .arg("-o")
            .arg(out.join("libprofiler_builtins.rlib"))
            .arg(&lib),
    )?;
    fs::remove_dir_all(work)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_reads_codegen_options_like_rustc() {
        for args in [
            &["-Cprofile-generate"][..],
            &["-C", "profile-generate=/tmp/pgo"],
            &["--codegen=profile_generate"],
            &["--codegen", "instrument-coverage"],
            &["-Cinstrument-coverage=no", "-Cinstrument-coverage=yes"],
            &["-Cinstrument-coverage=off", "-Cprofile-generate"],
        ] {
            assert!(requested(args.iter().copied()), "{args:?}");
        }
        for args in [
            &[][..],
            &["-Cprofile-use=/tmp/merged.profdata"],
            &["-Cinstrument-coverage", "-Cinstrument-coverage=n"],
            &["-C", "opt-level=3", "--cfg", "profile_generate"],
            &["-Zinstrument-coverage"],
        ] {
            assert!(!requested(args.iter().copied()), "{args:?}");
        }
    }

    #[test]
    fn prepare_leaves_targets_with_a_runtime_alone() {
        let root = std::env::temp_dir().join(format!("cp-profiler-{}", std::process::id()));
        // Neither case may run rustc.
        let tc = Toolchain {
            rustc: root.join("missing-rustc"),
            sysroot: root.clone(),
            target_root: None,
            host: "x86_64-unknown-linux-gnu".into(),
            release: "1.100.1".into(),
            commit_date: None,
        };
        let target = Target::parse("armv7-unknown-linux-musleabihf").unwrap();
        let lib = tc.target_libdir(&target.triple);
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("libprofiler_builtins-0123456789abcdef.rlib"), b"").unwrap();
        assert_eq!(prepare(&tc, &root, &target).unwrap(), None);
        // Without a port, rustc reports the missing crate itself.
        let openbsd = Target::parse("x86_64-unknown-openbsd").unwrap();
        assert_eq!(prepare(&tc, &root, &openbsd).unwrap(), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embeds_the_profile_runtime_sources() {
        for name in [
            "InstrProfilingRuntime.cpp",
            "include/profile/InstrProfData.inc",
        ] {
            assert!(FILES.iter().any(|(file, _)| *file == name), "{name}");
        }
        let data = FILES
            .iter()
            .find(|(file, _)| *file == "include/profile/InstrProfData.inc")
            .unwrap()
            .1;
        // rustc's LLVM 23 writes raw profile version 11.
        assert!(
            std::str::from_utf8(data)
                .unwrap()
                .contains("#define INSTR_PROF_RAW_VERSION 11\n")
        );
    }
}
