//! Cross-compilation sysroots for Rust, generated from `rustc` and `rust-lld`
//! alone: versioned glibc stubs and startup objects, macOS `.tbd` files, and
//! the mingw import libraries. C and C++ support adds a header pack, a stock
//! clang, and a libc++ built and cached per target.

pub mod android;
pub mod ar;
pub mod bsd;
pub mod cache;
pub mod clang;
pub mod data;
pub mod download;
pub mod glibc;
pub mod libcxx;
pub mod macos_sdk;
pub mod msvc_sdk;
pub mod musl;
pub mod target;
pub mod toolchain;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub use target::{Bsd, GlibcVersion, Libc, Target};
pub use toolchain::Toolchain;

/// The cache layout version: the crate version and a hash of its sources,
/// so changed generators never reuse stale cache entries.
pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "-",
    env!("CROSS_SYSROOT_SRC_HASH")
);

static LIBSYSTEM_TBD: &[u8] = include_bytes!("../data/libSystem.tbd");
static DARWIN_STUBS: &[(&str, &[u8])] = &[
    ("AppKit", include_bytes!("../data/AppKit.tbd")),
    ("AudioToolbox", include_bytes!("../data/AudioToolbox.tbd")),
    ("CoreAudio", include_bytes!("../data/CoreAudio.tbd")),
    (
        "CoreFoundation",
        include_bytes!("../data/CoreFoundation.tbd"),
    ),
    ("CoreGraphics", include_bytes!("../data/CoreGraphics.tbd")),
    ("CoreServices", include_bytes!("../data/CoreServices.tbd")),
    ("CoreText", include_bytes!("../data/CoreText.tbd")),
    ("Foundation", include_bytes!("../data/Foundation.tbd")),
    ("IOKit", include_bytes!("../data/IOKit.tbd")),
    ("OpenDirectory", include_bytes!("../data/OpenDirectory.tbd")),
    ("Security", include_bytes!("../data/Security.tbd")),
    (
        "SystemConfiguration",
        include_bytes!("../data/SystemConfiguration.tbd"),
    ),
    (
        "UniformTypeIdentifiers",
        include_bytes!("../data/UniformTypeIdentifiers.tbd"),
    ),
    ("libiconv", include_bytes!("../data/libiconv.tbd")),
    ("libobjc", include_bytes!("../data/libobjc.tbd")),
];
static SDK_SETTINGS: &[u8] = include_bytes!("../data/SDKSettings.json");
pub(crate) const ATOMIC_RT: &str = include_str!("rt/atomic.rs");
pub(crate) const ARM_SYNC_RT: &str = include_str!("rt/arm_sync.rs");

/// A prepared sysroot for one target.
#[derive(Clone, Debug)]
pub struct Sysroot {
    pub target: Target,
    pub portable_android: bool,
    /// Root containing the target Rust libraries, including source builds.
    pub rust_sysroot: PathBuf,
    /// Directory the linker searches (`-L`), or the SDK root on macOS.
    /// `None` for WASI. On musl it holds only what rustup's self-contained
    /// files lack (see [`musl`]).
    pub dir: Option<PathBuf>,
}

/// Prepare (or reuse from the cache) the sysroot for `target`.
pub fn prepare(tc: &Toolchain, target: &Target) -> Result<Sysroot> {
    let local;
    let tc = if tc.needs_build_std(target)? {
        local = Toolchain {
            target_root: Some(tc.build_std(&target.triple)?),
            ..tc.clone()
        };
        &local
    } else {
        tc
    };
    let personality = |out: &Path| {
        runtime_archive(
            tc,
            target,
            out,
            "personality",
            include_str!("rt/personality.rs"),
        )
    };
    let portable_android = matches!(target.libc, Libc::Android(_)) && android::portable()?;
    let dir = match target.libc {
        Libc::Glibc(v) => {
            let key = format!(
                "glibc/{}-{v}-{VERSION}-{}",
                target.triple,
                cache::hash(glibc::abilists(target)?)
            );
            Some(cache::entry(&key, |out| {
                glibc::build(tc, target, out)?;
                personality(out)
            })?)
        }
        // The stub libc.so comes from rustup's libc.a, which a toolchain
        // update can change.
        Libc::Musl => {
            let key = format!(
                "musl/{}-{}{}-{VERSION}",
                target.triple,
                tc.release,
                tc.commit_date
                    .as_deref()
                    .map(|d| format!("-{d}"))
                    .unwrap_or_default()
            );
            Some(cache::entry(&key, |out| {
                musl::build(tc, target, out)?;
                personality(out)
            })?)
        }
        Libc::Wasi => None,
        Libc::Android(api) if portable_android => Some(android::portable_root(target, api)?),
        Libc::Android(api) => Some(android::locate(api)?),
        // Microsoft's libraries, which cargo-portable never ships.
        Libc::Msvc => Some(msvc_sdk::locate(target)?),
        Libc::Bsd(os, ..) => {
            let key = format!(
                "{}/{}-{VERSION}-{}",
                target.pack_part(),
                target.spec(),
                cache::hash(bsd::abilists(os))
            );
            Some(cache::entry(&key, |out| {
                bsd::build(tc, target, out)?;
                personality(out)
            })?)
        }
        Libc::Darwin => {
            let tbd = drop_tbd_targets(std::str::from_utf8(LIBSYSTEM_TBD)?, "arm64e.x1-");
            let settings = darwin_sdk_settings(SDK_SETTINGS)?;
            let key = format!(
                "darwin/sdk-{VERSION}-{}-{}-{}",
                cache::hash(&settings),
                cache::hash(tbd.as_bytes()),
                cache::hash_parts(DARWIN_STUBS.iter().map(|&(_, data)| data))
            );
            Some(cache::entry(&key, |out| {
                build_darwin_sdk(&tbd, &settings, out)
            })?)
        }
        Libc::Mingw => {
            let key = format!("mingw/{}-{}-{VERSION}", target.triple, tc.release);
            Some(cache::entry(&key, |out| {
                download::mingw_libs(tc, &target.triple, out)?;
                runtime_archive(tc, target, out, "atomic", ATOMIC_RT)?;
                if target.is_gnullvm() {
                    personality(out)?;
                }
                if target.triple == "i686-pc-windows-gnu" {
                    patch_i686_rs_objects(tc, &target.triple, out)?;
                }
                // gnullvm links the UCRT, which has what this adds to msvcrt.
                if !target.is_gnullvm() {
                    add_mingw_compat(tc, &target.triple, out)?;
                } else if !out.join("libuuid.a").exists() {
                    // CMake links every Windows program with -luuid, a static
                    // library of COM GUIDs gnullvm's rust-mingw lacks. Code
                    // that uses one of them fails to link, naming it.
                    ar::write(&out.join("libuuid.a"), &[], ar::Kind::Gnu)?;
                }
                add_imp_pointers(&[out.join("libmsvcrt.a"), out.join("libmingwex.a")])
            })?)
        }
    };
    Ok(Sysroot {
        target: target.clone(),
        portable_android,
        rust_sysroot: tc.target_root.as_ref().unwrap_or(&tc.sysroot).clone(),
        dir,
    })
}

/// Keep fallback helpers in lazy archives, separate from user libraries.
fn runtime_archive(
    tc: &Toolchain,
    target: &Target,
    out: &Path,
    name: &str,
    src: &str,
) -> Result<()> {
    let work = out.join("work");
    fs::create_dir_all(&work)?;
    let obj = tc.compile_obj(&target.triple, src, &work, name)?;
    ar::write(
        &out.join(format!("libportable_{name}.a")),
        &[(format!("{name}.o"), fs::read(obj)?)],
        ar::Kind::Gnu,
    )?;
    fs::remove_dir_all(work)?;
    Ok(())
}

/// Zig only ships Version. Clang 20 requires MaximumDeploymentTarget, and
/// Clang 22 also needs a recognized SDK name to infer the supported targets.
fn darwin_sdk_settings(data: &[u8]) -> Result<Vec<u8>> {
    let mut settings: serde_json::Value = serde_json::from_slice(data)?;
    if settings.get("CanonicalName").is_none() {
        settings["CanonicalName"] = "macosx".into();
    }
    if settings.get("MaximumDeploymentTarget").is_none() {
        let version = settings["Version"]
            .as_str()
            .context("missing SDK version")?;
        let mut parts = version.split('.');
        let major = parts.next().unwrap();
        let minor = parts.next().unwrap_or("0");
        settings["MaximumDeploymentTarget"] = format!("{major}.{minor}.99").into();
    }
    Ok(serde_json::to_vec(&settings)?)
}

/// A minimal macOS SDK with libSystem, its aliases and link-only stubs.
fn build_darwin_sdk(tbd: &str, settings: &[u8], out: &Path) -> Result<()> {
    let lib = out.join("usr/lib");
    fs::create_dir_all(&lib)?;
    fs::write(lib.join("libSystem.tbd"), tbd)?;
    for alias in ["libc", "libm", "libpthread", "libdl", "libresolv"] {
        fs::write(lib.join(format!("{alias}.tbd")), tbd)?;
    }
    for &(name, data) in DARWIN_STUBS {
        let dir = if name.starts_with("lib") {
            lib.clone()
        } else {
            out.join(format!("System/Library/Frameworks/{name}.framework"))
        };
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(format!("{name}.tbd")), data)?;
    }
    fs::write(out.join("SDKSettings.json"), settings)?;
    Ok(())
}

/// Remove targets starting with `prefix` from every `targets: [ ... ]` list.
/// The `rust-lld` in rustc 1.99 and older rejects the whole file when it
/// meets a target it does not know, such as zig 0.17.1's `arm64e.x1-macos`.
fn drop_tbd_targets(tbd: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(tbd.len());
    let mut rest = tbd;
    while let Some(i) = rest.find("targets:") {
        let (head, tail) = rest.split_at(i);
        out.push_str(head);
        let (Some(open), Some(close)) = (tail.find('['), tail.find(']')) else {
            break;
        };
        let kept: Vec<&str> = tail[open + 1..close]
            .split(',')
            .map(str::trim)
            .filter(|t| !t.starts_with(prefix))
            .collect();
        out.push_str(&tail[..open]);
        out.push_str(&format!("[ {} ]", kept.join(", ")));
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Unlike a DLL import library, libdxguid.a contains data. Instantiate the
/// DirectX GUIDs from the same mingw-w64 headers used to compile the caller.
pub fn mingw_dxguid(clang: &clang::Clang, target: &Target) -> Result<PathBuf> {
    let headers = data::part_for(target, "windows")?;
    let key = format!(
        "mingw/dxguid/{}-{VERSION}-{}-{}",
        target.spec(),
        data::id(&headers, "windows"),
        cache::hash(clang.version()?.as_bytes())
    );
    cache::entry(&key, |out| {
        let src = out.join("dxguid.c");
        let obj = out.join("dxguid.o");
        fs::write(
            &src,
            "\
#define INITGUID
#include <windows.h>
#include <dinput.h>
#include <ddraw.h>
#include <dsound.h>
#include <d3d9.h>
#include <d3d10.h>
#include <d3d11_4.h>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <dxgidebug.h>
",
        )?;
        toolchain::run(
            clang
                .compile_command(target, false)?
                .arg("-c")
                .arg(&src)
                .arg("-o")
                .arg(&obj),
        )?;
        ar::write(
            &out.join("libdxguid.a"),
            &[("dxguid.o".into(), fs::read(&obj)?)],
            ar::Kind::Gnu,
        )?;
        fs::remove_file(src)?;
        fs::remove_file(obj)?;
        Ok(())
    })
}

/// A directory holding `lib<name>.a`, the import library of a Windows DLL,
/// generated with `rust-lld` from the header pack's mingw-w64 definition, or
/// `None` when the pack has no definition by that name for the target.
pub fn mingw_import_lib(rust_lld: &Path, target: &Target, name: &str) -> Result<Option<PathBuf>> {
    let (arch, machine) = match target.arch() {
        "x86_64" => ("x86_64", "x64"),
        "aarch64" => ("aarch64", "arm64"),
        "i686" | "i586" => ("i686", "x86"),
        _ => return Ok(None),
    };
    let def = data::part_for(target, "windows")?
        .join("mingw")
        .join(arch)
        .join(format!("{}.def", name.to_ascii_lowercase()));
    let Ok(text) = fs::read(&def) else {
        return Ok(None);
    };
    let key = format!("mingw/implib/{arch}/{name}-{}", cache::hash(&text));
    let dir = cache::entry(&key, |out| {
        toolchain::run(
            toolchain::lld_command(rust_lld)
                .args(["-flavor", "link", "/lib", &format!("/machine:{machine}")])
                .arg(format!("/def:{}", def.display()))
                .arg(format!(
                    "/out:{}",
                    out.join(format!("lib{name}.a")).display()
                )),
        )
    })?;
    Ok(Some(dir))
}

/// The header pack's mingw-w64 headers are newer than the mingw-w64 that
/// built rust-mingw's `libmsvcrt.a`. They declare C99 functions such as
/// `mbrtowc` `dllimport`, so callers reference `__imp_mbrtowc`, but the older
/// library defines those functions statically without an import pointer.
/// Newer mingw-w64 ships such pointers; add them, one archive member each,
/// for every function the libraries define that has none.
fn add_imp_pointers(libs: &[PathBuf]) -> Result<()> {
    use object::write::{Object, Relocation, StandardSection, Symbol, SymbolSection};
    use object::{
        Architecture, BinaryFormat, Endianness, Object as _, ObjectSymbol, RelocationFlags,
        SymbolFlags, SymbolKind, SymbolScope,
    };

    let mut all = Vec::new();
    let mut defined = std::collections::BTreeSet::new();
    let mut arch = None;
    for lib in libs {
        let members = ar::read(lib)?;
        let mut own = std::collections::BTreeSet::new();
        for (_, data) in &members {
            let Ok(obj) = object::File::parse(data.as_slice()) else {
                continue;
            };
            arch.get_or_insert(obj.architecture());
            for s in obj.symbols().filter(|s| s.is_global() && s.is_definition()) {
                own.insert(s.name()?.to_string());
            }
        }
        defined.extend(own.iter().cloned());
        all.push((lib, members, own));
    }
    let arch = arch.context("the mingw libraries have no objects")?;
    let (word, reloc) = match arch {
        Architecture::X86_64 => (8, object::pe::IMAGE_REL_AMD64_ADDR64),
        Architecture::Aarch64 => (8, object::pe::IMAGE_REL_ARM64_ADDR64),
        Architecture::I386 => (4, object::pe::IMAGE_REL_I386_DIR32),
        _ => return Ok(()),
    };
    for (lib, mut members, own) in all {
        let missing = own
            .iter()
            .filter(|s| !s.starts_with("__imp_") && !defined.contains(&format!("__imp_{s}")));
        for name in missing {
            let mut obj = Object::new(BinaryFormat::Coff, arch, Endianness::Little);
            // The names come from the objects already mangled (`_foo` on
            // i386); writing them must not add another underscore.
            obj.set_mangling(object::write::Mangling::None);
            let section = obj.section_id(StandardSection::Data);
            let offset = obj.append_section_data(section, &vec![0; word], word as u64);
            let target = obj.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value: 0,
                size: 0,
                kind: SymbolKind::Text,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Undefined,
                flags: SymbolFlags::None,
            });
            obj.add_symbol(Symbol {
                name: format!("__imp_{name}").into_bytes(),
                value: offset,
                size: word as u64,
                kind: SymbolKind::Data,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Section(section),
                flags: SymbolFlags::None,
            });
            obj.add_relocation(
                section,
                Relocation {
                    offset,
                    symbol: target,
                    addend: 0,
                    flags: RelocationFlags::Coff { typ: reloc },
                },
            )?;
            members.push((format!("imp_{name}.o"), obj.write()?));
        }
        ar::write(lib, &members, ar::Kind::Gnu)?;
    }
    Ok(())
}

/// Functions newer mingw-w64 headers call that rust-mingw's libraries lack,
/// built on the data exports the old import library does have.
fn add_mingw_compat(tc: &Toolchain, triple: &str, dir: &Path) -> Result<()> {
    // On i386 C symbols get a leading underscore, which LLVM adds unless the
    // name starts with \x01: the import pointer of `_sys_nerr` is
    // `__imp___sys_nerr` there.
    let imp = if triple.starts_with("x86_64") || triple.starts_with("aarch64") {
        "__imp_"
    } else {
        "\\u{1}__imp__"
    };
    let src = r#"#![no_std]
unsafe extern "C" {
    #[link_name = "IMP_sys_nerr"] static SYS_NERR: *mut i32;
    #[link_name = "IMP_sys_errlist"] static SYS_ERRLIST: *mut *mut u8;
}
#[unsafe(no_mangle)] pub extern "C" fn __sys_nerr() -> *mut i32 { unsafe { SYS_NERR } }
#[unsafe(no_mangle)] pub extern "C" fn __sys_errlist() -> *mut *mut u8 { unsafe { SYS_ERRLIST } }
"#
    .replace("IMP", imp);
    let work = dir.join("work");
    fs::create_dir_all(&work)?;
    let obj = tc.compile_obj(triple, &src, &work, "mingw_compat")?;
    let lib = dir.join("libmsvcrt.a");
    let mut members = ar::read(&lib)?;
    members.push(("mingw_compat.o".into(), fs::read(obj)?));
    ar::write(&lib, &members, ar::Kind::Gnu)?;
    fs::remove_dir_all(work)?;
    Ok(())
}

/// rustup's `rsbegin.o` and `rsend.o` for i686-pc-windows-gnu, fixed for
/// rust-lld. i686 unwinds with DWARF tables that `rsbegin.o`'s constructor
/// registers, from `__EH_FRAME_BEGIN__` up to the zero `__EH_FRAME_END__`
/// in `rsend.o`. Two things break that with rust-lld:
///
/// - `rsbegin.o`'s `.ctors.65535` is read-only, mingw-w64's `.ctors` is
///   writable, so lld keeps them in different output sections and the
///   constructor never runs;
/// - lld appends archive members (the standard library's objects) after
///   `rsend.o`, so the terminator comes before std's tables. Renaming its
///   section to `.eh_frame$z` makes lld sort it last.
///
/// Either way panics cannot be caught. The fixed copies go in the sysroot,
/// where the link driver uses them in place of rustup's.
fn patch_i686_rs_objects(tc: &Toolchain, triple: &str, out: &Path) -> Result<()> {
    const MEM_WRITE: u32 = 0x8000_0000;
    let libdir = tc.target_libdir(triple);
    let mut begin = fs::read(libdir.join("rsbegin.o"))?;
    for (hdr, name) in coff_sections(&begin)? {
        if name.starts_with(".ctors") || name.starts_with(".dtors") {
            let flags = u32::from_le_bytes(begin[hdr + 36..hdr + 40].try_into()?);
            begin[hdr + 36..hdr + 40].copy_from_slice(&(flags | MEM_WRITE).to_le_bytes());
        }
    }
    fs::write(out.join("rsbegin.o"), begin)?;

    let mut end = fs::read(libdir.join("rsend.o"))?;
    let (hdr, _) = coff_sections(&end)?
        .into_iter()
        .find(|s| s.1 == ".eh_frame")
        .context("rsend.o has no .eh_frame")?;
    // A name longer than 8 bytes lives in the string table, which ends the
    // file: append it there.
    let (strtab, strsize) = coff_strtab(&end)?;
    if strtab + strsize != end.len() {
        bail!("rsend.o's string table does not end the file");
    }
    end.extend_from_slice(b".eh_frame$z\0");
    let new_size = (end.len() - strtab) as u32;
    end[strtab..strtab + 4].copy_from_slice(&new_size.to_le_bytes());
    let mut field = format!("/{strsize}").into_bytes();
    field.resize(8, 0);
    end[hdr..hdr + 8].copy_from_slice(&field);
    fs::write(out.join("rsend.o"), end)?;
    Ok(())
}

/// The offset and size of a COFF object's string table.
fn coff_strtab(d: &[u8]) -> Result<(usize, usize)> {
    let u32_at = |o: usize| -> Result<usize> {
        Ok(u32::from_le_bytes(
            d.get(o..o + 4)
                .context("truncated COFF object")?
                .try_into()?,
        ) as usize)
    };
    let strtab = u32_at(8)? + 18 * u32_at(12)?;
    Ok((strtab, u32_at(strtab)?))
}

/// Each section header's offset and name in a COFF object.
fn coff_sections(d: &[u8]) -> Result<Vec<(usize, String)>> {
    let u16_at = |o: usize| -> Result<usize> {
        Ok(u16::from_le_bytes(
            d.get(o..o + 2)
                .context("truncated COFF object")?
                .try_into()?,
        ) as usize)
    };
    let (strtab, _) = coff_strtab(d)?;
    let first = 20 + u16_at(16)?;
    (0..u16_at(2)?)
        .map(|i| {
            let hdr = first + 40 * i;
            let raw = d.get(hdr..hdr + 8).context("truncated COFF object")?;
            let raw = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(8)];
            let name = match raw.strip_prefix(b"/") {
                Some(off) => {
                    let off: usize = std::str::from_utf8(off)?.parse()?;
                    let rest = d.get(strtab + off..).context("bad COFF section name")?;
                    &rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())]
                }
                None => raw,
            };
            Ok((hdr, String::from_utf8_lossy(name).into_owned()))
        })
        .collect()
}

/// The `SDKSettings.json` version, used as the SDK version for ld64.
pub fn darwin_sdk_version(sdk: &Path) -> Result<String> {
    let s = fs::read_to_string(sdk.join("SDKSettings.json"))?;
    let v = s
        .split("\"Version\"")
        .nth(1)
        .context("no Version in SDKSettings.json")?;
    Ok(v.split('"')
        .nth(1)
        .context("bad SDKSettings.json")?
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::{Object as _, ObjectSymbol as _, SymbolFlags};
    use std::process::Command;

    const EXPECTED_ATOMIC_SYMS: &[&str] = &[
        "__atomic_is_lock_free",
        "__atomic_load",
        "__atomic_store",
        "__atomic_exchange",
        "__atomic_compare_exchange",
        "__atomic_load_1",
        "__atomic_load_2",
        "__atomic_load_4",
        "__atomic_load_8",
        "__atomic_store_1",
        "__atomic_store_2",
        "__atomic_store_4",
        "__atomic_store_8",
        "__atomic_exchange_1",
        "__atomic_exchange_2",
        "__atomic_exchange_4",
        "__atomic_exchange_8",
        "__atomic_compare_exchange_1",
        "__atomic_compare_exchange_2",
        "__atomic_compare_exchange_4",
        "__atomic_compare_exchange_8",
        "__atomic_fetch_add_1",
        "__atomic_fetch_add_2",
        "__atomic_fetch_add_4",
        "__atomic_fetch_add_8",
        "__atomic_fetch_sub_1",
        "__atomic_fetch_sub_2",
        "__atomic_fetch_sub_4",
        "__atomic_fetch_sub_8",
        "__atomic_fetch_and_1",
        "__atomic_fetch_and_2",
        "__atomic_fetch_and_4",
        "__atomic_fetch_and_8",
        "__atomic_fetch_or_1",
        "__atomic_fetch_or_2",
        "__atomic_fetch_or_4",
        "__atomic_fetch_or_8",
        "__atomic_fetch_xor_1",
        "__atomic_fetch_xor_2",
        "__atomic_fetch_xor_4",
        "__atomic_fetch_xor_8",
        "__atomic_fetch_nand_1",
        "__atomic_fetch_nand_2",
        "__atomic_fetch_nand_4",
        "__atomic_fetch_nand_8",
        "__atomic_load_16",
        "__atomic_store_16",
        "__atomic_exchange_16",
        "__atomic_compare_exchange_16",
        "__atomic_fetch_add_16",
        "__atomic_fetch_sub_16",
        "__atomic_fetch_and_16",
        "__atomic_fetch_or_16",
        "__atomic_fetch_xor_16",
        "__atomic_fetch_nand_16",
    ];

    fn temp_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cp-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn darwin_settings_fill_only_missing_fields() {
        let settings = darwin_sdk_settings(br#"{"Version":"27.1.2"}"#).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&settings).unwrap(),
            serde_json::json!({"Version":"27.1.2", "MaximumDeploymentTarget":"27.1.99", "CanonicalName":"macosx"})
        );
        let upstream = br#"{"Version":"27.1","MaximumDeploymentTarget":"27.9","CanonicalName":"macosx27.1","Other":true}"#;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&darwin_sdk_settings(upstream).unwrap())
                .unwrap(),
            serde_json::from_slice::<serde_json::Value>(upstream).unwrap()
        );
    }

    #[test]
    fn drops_unknown_tbd_targets_only_from_target_lists() {
        let tbd = "targets:         [ x86_64-macos, arm64e-macos,\n    arm64e.x1-macos, arm64e.x1-maccatalyst ]\nsymbols: [ _a, _b ]\n  - targets: [ arm64e.x1-macos, arm64-macos ]\n";
        assert_eq!(
            drop_tbd_targets(tbd, "arm64e.x1-"),
            "targets:         [ x86_64-macos, arm64e-macos ]\nsymbols: [ _a, _b ]\n  - targets: [ arm64-macos ]\n"
        );
        let full = drop_tbd_targets(std::str::from_utf8(LIBSYSTEM_TBD).unwrap(), "arm64e.x1-");
        assert!(!full.contains("arm64e.x1"));
        assert!(full.contains("_pthread_mutex_trylock"));
    }

    #[test]
    fn atomic_rt_compiles_with_hidden_elf_symbols_and_no_libc_deps() {
        let tc = Toolchain::detect().unwrap();
        let dir = temp_test_dir("atomic-elf");
        for triple in [
            "x86_64-unknown-linux-gnu",
            "i686-unknown-linux-gnu",
            "armv5te-unknown-linux-gnueabi",
        ] {
            if tc.check_target_installed(triple).is_err() {
                continue;
            }
            let sub = dir.join(triple);
            fs::create_dir_all(&sub).unwrap();
            let obj_path = tc.compile_obj(triple, ATOMIC_RT, &sub, "atomic").unwrap();
            let bytes = fs::read(&obj_path).unwrap();
            let obj = object::File::parse(bytes.as_slice()).unwrap();

            let mut defined = std::collections::BTreeMap::new();
            let mut undefined = std::collections::BTreeSet::new();
            for sym in obj.symbols() {
                let Ok(name) = sym.name() else { continue };
                if sym.is_definition() && sym.is_global() {
                    let st_other = match sym.flags() {
                        SymbolFlags::Elf { st_other, .. } => st_other,
                        _ => 0,
                    };
                    defined.insert(name.to_string(), st_other);
                } else if sym.is_undefined() && !name.is_empty() {
                    undefined.insert(name.to_string());
                }
            }

            for &expected in EXPECTED_ATOMIC_SYMS {
                let st_other = defined
                    .get(expected)
                    .unwrap_or_else(|| panic!("{triple}: missing symbol {expected}"));
                assert_eq!(
                    st_other & 0x3,
                    object::elf::STV_HIDDEN,
                    "{triple}: {expected} should have STV_HIDDEN visibility"
                );
            }
            for forbidden in ["memcpy", "memcmp", "bcmp", "memset", "memmove"] {
                assert!(
                    !undefined.contains(forbidden),
                    "{triple}: atomic.o should not depend on {forbidden} (undefs: {undefined:?})"
                );
            }
            assert!(
                !undefined.iter().any(|s| s.starts_with("__atomic_")),
                "{triple}: atomic.o must not recurse into __atomic_* (undefs: {undefined:?})"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_rt_host_behavior_aligned_misaligned_16byte_and_concurrent() {
        let tc = Toolchain::detect().unwrap();
        let dir = temp_test_dir("atomic-host");
        let atomic_obj = tc.compile_obj(&tc.host, ATOMIC_RT, &dir, "atomic").unwrap();
        let harness = dir.join("harness.rs");
        let exe = dir.join(if cfg!(windows) {
            "harness.exe"
        } else {
            "harness"
        });
        fs::write(
            &harness,
            r#"
use std::sync::Arc;
use std::thread;

unsafe extern "C" {
    fn __atomic_is_lock_free(size: usize, ptr: *const u8) -> bool;
    fn __atomic_load(size: usize, src: *const u8, dest: *mut u8, model: i32);
    fn __atomic_store(size: usize, dest: *mut u8, src: *const u8, model: i32);
    fn __atomic_exchange(size: usize, ptr: *mut u8, val: *const u8, ret: *mut u8, model: i32);
    fn __atomic_compare_exchange(
        size: usize,
        ptr: *mut u8,
        expected: *mut u8,
        desired: *const u8,
        success: i32,
        failure: i32,
    ) -> bool;

    fn __atomic_load_8(src: *const u64, model: i32) -> u64;
    fn __atomic_store_8(dest: *mut u64, val: u64, model: i32);
    fn __atomic_exchange_8(dest: *mut u64, val: u64, model: i32) -> u64;
    fn __atomic_compare_exchange_8(
        ptr: *mut u64,
        expected: *mut u64,
        desired: u64,
        success: i32,
        failure: i32,
    ) -> bool;
    fn __atomic_fetch_add_8(ptr: *mut u64, val: u64, model: i32) -> u64;
    fn __atomic_fetch_sub_8(ptr: *mut u64, val: u64, model: i32) -> u64;
    fn __atomic_fetch_and_8(ptr: *mut u64, val: u64, model: i32) -> u64;
    fn __atomic_fetch_or_8(ptr: *mut u64, val: u64, model: i32) -> u64;
    fn __atomic_fetch_xor_8(ptr: *mut u64, val: u64, model: i32) -> u64;
    fn __atomic_fetch_nand_8(ptr: *mut u64, val: u64, model: i32) -> u64;
    fn __atomic_fetch_add_4(ptr: *mut u32, val: u32, model: i32) -> u32;
    fn __atomic_fetch_nand_2(ptr: *mut u16, val: u16, model: i32) -> u16;
    fn __atomic_fetch_xor_1(ptr: *mut u8, val: u8, model: i32) -> u8;
}

#[repr(align(16))]
struct Buf([u8; 32]);

fn exercise_u64(ptr: *mut u8) {
    unsafe {
        let init = 0x1122_3344_5566_7788u64.to_ne_bytes();
        __atomic_store(8, ptr, init.as_ptr(), 5);

        // Unaligned destination buffer (offset +1).
        let mut out_buf = [0u8; 16];
        __atomic_load(8, ptr, out_buf.as_mut_ptr().add(1), 5);
        assert_eq!(&out_buf[1..9], &init);

        // Exchange with aliasing val == ret.
        let mut xchg = 0xAABB_CCDD_EEFF_0011u64.to_ne_bytes();
        __atomic_exchange(8, ptr, xchg.as_ptr(), xchg.as_mut_ptr(), 5);
        assert_eq!(xchg, init);

        let mut loaded = [0u8; 8];
        __atomic_load(8, ptr, loaded.as_mut_ptr(), 5);
        assert_eq!(u64::from_ne_bytes(loaded), 0xAABB_CCDD_EEFF_0011);

        // CAS failure writes current value into expected.
        let mut wrong = 0xDEAD_BEEFu64.to_ne_bytes();
        let desired = 0xCAFE_BABE_1234_5678u64.to_ne_bytes();
        assert!(!__atomic_compare_exchange(8, ptr, wrong.as_mut_ptr(), desired.as_ptr(), 5, 5));
        assert_eq!(u64::from_ne_bytes(wrong), 0xAABB_CCDD_EEFF_0011);

        // CAS success updates ptr and leaves expected untouched.
        assert!(__atomic_compare_exchange(8, ptr, wrong.as_mut_ptr(), desired.as_ptr(), 5, 5));
        assert_eq!(__atomic_load_8(ptr.cast(), 5), 0xCAFE_BABE_1234_5678);

        // Sized helpers on the same (possibly misaligned) address.
        __atomic_store_8(ptr.cast(), 100, 5);
        assert_eq!(__atomic_exchange_8(ptr.cast(), 200, 5), 100);
        let mut exp = 199u64;
        assert!(!__atomic_compare_exchange_8(ptr.cast(), &mut exp, 300, 5, 5));
        assert_eq!(exp, 200);
        assert!(__atomic_compare_exchange_8(ptr.cast(), &mut exp, 300, 5, 5));
        assert_eq!(__atomic_fetch_add_8(ptr.cast(), 50, 5), 300);
        assert_eq!(__atomic_fetch_sub_8(ptr.cast(), 10, 5), 350);
        assert_eq!(__atomic_fetch_and_8(ptr.cast(), 0xFF, 5), 340);
        assert_eq!(__atomic_fetch_or_8(ptr.cast(), 0x100, 5), 340 & 0xFF);
        assert_eq!(__atomic_fetch_xor_8(ptr.cast(), 0x0F, 5), (340 & 0xFF) | 0x100);
        let before_nand = __atomic_load_8(ptr.cast(), 5);
        assert_eq!(__atomic_fetch_nand_8(ptr.cast(), 0x0FF, 5), before_nand);
        assert_eq!(__atomic_load_8(ptr.cast(), 5), !(before_nand & 0x0FF));
    }
}

fn main() {
    let mut buf = Buf([0u8; 32]);
    let base = buf.0.as_mut_ptr();
    unsafe {
        // Lock-free checks.
        assert!(__atomic_is_lock_free(1, base));
        assert!(__atomic_is_lock_free(2, base));
        assert!(!__atomic_is_lock_free(2, base.add(1)));
        assert!(__atomic_is_lock_free(4, base));
        assert!(!__atomic_is_lock_free(4, base.add(2)));
        assert_eq!(__atomic_is_lock_free(8, base), cfg!(target_has_atomic = "64"));
        assert!(!__atomic_is_lock_free(8, base.add(4)));
        assert!(!__atomic_is_lock_free(0, base));
        assert!(!__atomic_is_lock_free(3, base));
        assert!(!__atomic_is_lock_free(16, base));
        assert!(__atomic_is_lock_free(4, std::ptr::null()));
        assert!(!__atomic_is_lock_free(16, std::ptr::null()));

        // Aligned 8-byte (lock-free path) and misaligned 8-byte (spinlock path).
        exercise_u64(base);
        exercise_u64(base.add(4));

        // 1/2/4-byte sized fetch ops.
        let mut v4 = 10u32;
        assert_eq!(__atomic_fetch_add_4(&mut v4, 5, 5), 10);
        assert_eq!(v4, 15);
        let mut v2 = 0x00F0u16;
        assert_eq!(__atomic_fetch_nand_2(&mut v2, 0x0030, 5), 0x00F0);
        assert_eq!(v2, !(0x00F0u16 & 0x0030));
        let mut v1 = 0xAAu8;
        assert_eq!(__atomic_fetch_xor_1(&mut v1, 0x55, 5), 0xAA);
        assert_eq!(v1, 0xFF);

        // 16-byte generic CAS/load/store/exchange.
        let a = 0x0123_4567_89AB_CDEF_FEDC_BA98_7654_3210u128.to_ne_bytes();
        let b = 0x1111_2222_3333_4444_5555_6666_7777_8888u128.to_ne_bytes();
        let c = 0x9999_AAAA_BBBB_CCCC_DDDD_EEEE_FFFF_0000u128.to_ne_bytes();
        __atomic_store(16, base, a.as_ptr(), 5);
        let mut out = [0u8; 16];
        __atomic_load(16, base, out.as_mut_ptr(), 5);
        assert_eq!(out, a);
        let mut old = [0u8; 16];
        __atomic_exchange(16, base, b.as_ptr(), old.as_mut_ptr(), 5);
        assert_eq!(old, a);
        let mut wrong = a;
        assert!(!__atomic_compare_exchange(16, base, wrong.as_mut_ptr(), c.as_ptr(), 5, 5));
        assert_eq!(wrong, b);
        assert!(__atomic_compare_exchange(16, base, wrong.as_mut_ptr(), c.as_ptr(), 5, 5));
        __atomic_load(16, base, out.as_mut_ptr(), 5);
        assert_eq!(out, c);
    }

    // Multi-threaded contention on misaligned 8-byte and 16-byte CAS.
    struct Shared {
        raw: std::cell::UnsafeCell<Buf>,
    }
    unsafe impl Sync for Shared {}
    let shared = Arc::new(Shared {
        raw: std::cell::UnsafeCell::new(Buf([0u8; 32])),
    });
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let shared = Arc::clone(&shared);
            thread::spawn(move || unsafe {
                let p8 = (*shared.raw.get()).0.as_mut_ptr().add(4);
                let p16 = (*shared.raw.get()).0.as_mut_ptr().add(16);
                for _ in 0..2000 {
                    let mut cur = [0u8; 8];
                    __atomic_load(8, p8, cur.as_mut_ptr(), 5);
                    loop {
                        let next = (u64::from_ne_bytes(cur) + 1).to_ne_bytes();
                        if __atomic_compare_exchange(8, p8, cur.as_mut_ptr(), next.as_ptr(), 5, 5) {
                            break;
                        }
                    }
                    let mut cur16 = [0u8; 16];
                    __atomic_load(16, p16, cur16.as_mut_ptr(), 5);
                    loop {
                        let next16 = (u128::from_ne_bytes(cur16) + 1).to_ne_bytes();
                        if __atomic_compare_exchange(
                            16,
                            p16,
                            cur16.as_mut_ptr(),
                            next16.as_ptr(),
                            5,
                            5,
                        ) {
                            break;
                        }
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    unsafe {
        let p8 = (*shared.raw.get()).0.as_mut_ptr().add(4);
        let p16 = (*shared.raw.get()).0.as_mut_ptr().add(16);
        let mut r8 = [0u8; 8];
        let mut r16 = [0u8; 16];
        __atomic_load(8, p8, r8.as_mut_ptr(), 5);
        __atomic_load(16, p16, r16.as_mut_ptr(), 5);
        assert_eq!(u64::from_ne_bytes(r8), 8000);
        assert_eq!(u128::from_ne_bytes(r16), 8000);
    }
}
"#,
        )
        .unwrap();

        toolchain::run(
            Command::new(&tc.rustc)
                .args(["--edition=2024", "-Copt-level=2", "-o"])
                .arg(&exe)
                .arg(format!("-Clink-arg={}", atomic_obj.display()))
                .arg(&harness),
        )
        .unwrap();
        toolchain::run(&mut Command::new(&exe)).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn i686_glibc_sysroot_links_misaligned_64bit_c_atomics() {
        let tc = Toolchain::detect().unwrap();
        let target = Target::parse("i686-unknown-linux-gnu.2.17").unwrap();
        if tc.check_target_installed(&target.triple).is_err() {
            return;
        }
        let Ok(clang) = clang::find(&target) else {
            return;
        };

        let sysroot = prepare(&tc, &target).unwrap();
        let sr = sysroot.dir.expect("glibc target has a sysroot dir");
        let dir = temp_test_dir("i686-c-atomic");
        let c_src = dir.join("probe.c");
        let c_obj = dir.join("probe.o");
        let out_bin = dir.join("probe");

        // Mirrors OpenSSL's threads_pthread.c: on i686 System V ABI,
        // alignof(unsigned long long) == 4, so Clang lowers __atomic_* on a
        // uint64_t* to generic runtime helpers.
        fs::write(
            &c_src,
            r#"
struct S {
    unsigned int pad;
    unsigned long long val;
};

int exercise(struct S *s) {
    unsigned long long out = 0;
    unsigned long long want = 42;
    unsigned long long next = 99;
    if (__atomic_is_lock_free(sizeof(s->val), &s->val)) {
        __atomic_store(&s->val, &want, __ATOMIC_SEQ_CST);
    } else {
        __atomic_store(&s->val, &want, __ATOMIC_SEQ_CST);
    }
    __atomic_load(&s->val, &out, __ATOMIC_SEQ_CST);
    _Bool ok = __atomic_compare_exchange(&s->val, &out, &next, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
    unsigned long long prev = 0;
    __atomic_exchange(&s->val, &want, &prev, __ATOMIC_SEQ_CST);
    return (int)(ok ? prev : out);
}

int main(void) {
    struct S s = { 0, 1 };
    return exercise(&s) == 99 ? 0 : 1;
}
"#,
        )
        .unwrap();

        toolchain::run(
            clang
                .command()
                .args([
                    "--target=i686-unknown-linux-gnu",
                    "-O2",
                    "-fPIE",
                    "-c",
                    "-o",
                ])
                .arg(&c_obj)
                .arg(&c_src),
        )
        .unwrap();

        // Confirm Clang genuinely emitted the undefined __atomic_* libcalls
        // that broke openssl-sys on i686.
        let obj_bytes = fs::read(&c_obj).unwrap();
        let obj = object::File::parse(obj_bytes.as_slice()).unwrap();
        let undefs: std::collections::BTreeSet<_> = obj
            .symbols()
            .filter(|s| s.is_undefined())
            .filter_map(|s| s.name().ok().map(str::to_string))
            .collect();
        for sym in [
            "__atomic_is_lock_free",
            "__atomic_load",
            "__atomic_store",
            "__atomic_compare_exchange",
            "__atomic_exchange",
        ] {
            assert!(
                undefs.contains(sym),
                "expected clang to emit undefined {sym} on i686 (got {undefs:?})"
            );
        }

        // Link with rust-lld against the generated glibc 2.17 sysroot.
        let libdir = tc.target_libdir(&target.triple);
        let cb = fs::read_dir(&libdir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libcompiler_builtins-") && n.ends_with(".rlib"))
            })
            .expect("compiler_builtins rlib");
        toolchain::run(
            tc.lld("gnu")
                .arg(sr.join("Scrt1.o"))
                .arg(sr.join("crtbeginS.o"))
                .arg(format!("-L{}", sr.display()))
                .args(["--dynamic-linker=/lib/ld-linux.so.2", "-pie"])
                .arg(&c_obj)
                .args(["-lc"])
                .arg(&cb)
                .args(["-o"])
                .arg(&out_bin),
        )
        .unwrap();
        assert!(out_bin.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumb_glibc_sysroot_builds_arm_helpers() {
        use object::ObjectSection as _;
        let tc = Toolchain::detect().unwrap();
        let target = Target::parse("thumbv7neon-unknown-linux-gnueabihf.2.17").unwrap();
        if tc.check_target_installed(&target.triple).is_err() {
            return;
        }
        let dir = prepare(&tc, &target).unwrap().dir.unwrap();
        let members = ar::read(&dir.join("libc_nonshared.a")).unwrap();
        assert!(members.iter().any(|(n, _)| n == "ns_clear_cache.o"));
        // __aeabi_read_tp's symbol is ARM, so its `bx lr` must be ARM too.
        let (_, tp) = members
            .iter()
            .find(|(n, _)| n == "ns___aeabi_read_tp.o")
            .unwrap();
        let obj = object::File::parse(tp.as_slice()).unwrap();
        let text = obj.section_by_name(".text").unwrap().data().unwrap();
        assert_eq!(text[4..8], 0xe12f_ff1e_u32.to_le_bytes());
    }

    #[test]
    fn armv6_glibc_sysroot_links_c_sync_atomics() {
        let tc = Toolchain::detect().unwrap();
        let target = Target::parse("arm-unknown-linux-gnueabi.2.17").unwrap();
        if tc.check_target_installed(&target.triple).is_err() {
            return;
        }
        let sr = prepare(&tc, &target).unwrap().dir.unwrap();
        let members = ar::read(&sr.join("libc_nonshared.a")).unwrap();
        let (_, sync) = members.iter().find(|(n, _)| n == "ns_arm_sync.o").unwrap();
        let obj = object::File::parse(sync.as_slice()).unwrap();
        for name in [
            "__sync_val_compare_and_swap_1",
            "__sync_fetch_and_add_4",
            "__sync_synchronize",
        ] {
            let sym = obj.symbol_by_name(name).unwrap();
            let SymbolFlags::Elf { st_other, .. } = sym.flags() else {
                unreachable!()
            };
            assert_eq!(st_other & 0x3, object::elf::STV_HIDDEN, "{name}");
        }
        let Ok(clang) = clang::find(&target) else {
            return;
        };

        // Clang targets a pre-ARMv6 core for arm-*-gnueabi, which has no
        // ldrex/strex, so these become __sync_* libcalls. Clang 20 and 23 emit
        // the same calls for C11 atomics, as in aws-lc's refcount_c11.c.
        let dir = temp_test_dir("armv6-c-sync");
        let c_src = dir.join("probe.c");
        let c_obj = dir.join("probe.o");
        fs::write(
            &c_src,
            r#"
int main(void) {
    static unsigned char b;
    static unsigned short h;
    static unsigned int w;
    __sync_val_compare_and_swap(&b, 0, 1);
    __sync_val_compare_and_swap(&h, 0, 2);
    __sync_val_compare_and_swap(&w, 0, 3);
    __sync_fetch_and_add(&w, 4);
    __sync_synchronize();
    return __sync_lock_test_and_set(&w, 0) == 7 ? 0 : 1;
}
"#,
        )
        .unwrap();
        toolchain::run(
            clang
                .command()
                .args([
                    "--target=arm-unknown-linux-gnueabi",
                    "-O2",
                    "-fPIE",
                    "-c",
                    "-o",
                ])
                .arg(&c_obj)
                .arg(&c_src),
        )
        .unwrap();
        let obj_bytes = fs::read(&c_obj).unwrap();
        let obj = object::File::parse(obj_bytes.as_slice()).unwrap();
        let undefs: std::collections::BTreeSet<_> = obj
            .symbols()
            .filter(|s| s.is_undefined())
            .filter_map(|s| s.name().ok().map(str::to_string))
            .collect();
        assert!(
            undefs.contains("__sync_val_compare_and_swap_4"),
            "expected clang to emit __sync_* libcalls (got {undefs:?})"
        );

        let libdir = tc.target_libdir(&target.triple);
        let cb = fs::read_dir(&libdir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libcompiler_builtins-") && n.ends_with(".rlib"))
            })
            .expect("compiler_builtins rlib");
        let out_bin = dir.join("probe");
        toolchain::run(
            tc.lld("gnu")
                .arg(sr.join("Scrt1.o"))
                .arg(sr.join("crtbeginS.o"))
                .arg(format!("-L{}", sr.display()))
                .args(["--dynamic-linker=/lib/ld-linux.so.3", "-pie"])
                .arg(&c_obj)
                .args(["-lc"])
                .arg(&cb)
                .args(["-o"])
                .arg(&out_bin),
        )
        .unwrap();
        assert!(out_bin.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn musl_nonshared_has_atomic_helpers_on_both_pointer_widths() {
        let tc = Toolchain::detect().unwrap();
        let t32 = Target::parse("i686-unknown-linux-musl").unwrap();
        if tc.check_target_installed(&t32.triple).is_ok() {
            let sr = prepare(&tc, &t32).unwrap();
            let dir = sr.dir.expect("i686 musl should build libc_nonshared.a");
            let members = ar::read(&dir.join("libc_nonshared.a")).unwrap();
            assert!(
                members.iter().any(|(n, _)| n == "atomic.o"),
                "i686 musl libc_nonshared.a should contain atomic.o"
            );
        }
        let tarm = Target::parse("armv7-unknown-linux-musleabihf").unwrap();
        if tc.check_target_installed(&tarm.triple).is_ok() {
            let sr = prepare(&tc, &tarm).unwrap();
            let dir = sr.dir.expect("armv7 musl should build libc_nonshared.a");
            let members = ar::read(&dir.join("libc_nonshared.a")).unwrap();
            let names: Vec<_> = members.iter().map(|(n, _)| n.as_str()).collect();
            assert!(
                names.contains(&"atomic.o")
                    && names.contains(&"eh_personality.o")
                    && names.contains(&"arm_sync.o"),
                "armv7 musl libc_nonshared.a should contain atomic.o, eh_personality.o and arm_sync.o, got {names:?}"
            );
        }
        let t64 = Target::parse("aarch64-unknown-linux-musl").unwrap();
        if tc.check_target_installed(&t64.triple).is_ok() {
            let dir = prepare(&tc, &t64).unwrap().dir.unwrap();
            let members = ar::read(&dir.join("libc_nonshared.a")).unwrap();
            assert!(members.iter().any(|(name, _)| name == "atomic.o"));
        }
    }

    #[test]
    fn musl_stub_libc_has_alpine_soname_and_only_public_symbols() {
        use object::{Object as _, ObjectSymbol as _};
        let tc = Toolchain::detect().unwrap();
        for (spec, soname) in [
            ("x86_64-unknown-linux-musl", "libc.musl-x86_64.so.1"),
            ("i686-unknown-linux-musl", "libc.musl-x86.so.1"),
            ("armv7-unknown-linux-musleabihf", "libc.musl-armv7.so.1"),
        ] {
            let t = Target::parse(spec).unwrap();
            if tc.check_target_installed(&t.triple).is_err() {
                continue;
            }
            let dir = prepare(&tc, &t).unwrap().dir.unwrap();
            let data = fs::read(dir.join(soname)).unwrap();
            let elf = object::File::parse(data.as_slice()).unwrap();
            let syms: Vec<_> = elf
                .dynamic_symbols()
                .map(|s| s.name().unwrap().to_string())
                .collect();
            // environ is data, which a function stub would break.
            for public in ["malloc", "memcpy", "dlopen", "pthread_create", "environ"] {
                assert!(syms.iter().any(|s| s == public), "{spec}: no {public}");
            }
            // musl's hidden internals are not part of libc.so.
            assert!(
                !syms.iter().any(|s| s == "__libc"),
                "{spec}: exports __libc"
            );
            let environ = elf
                .dynamic_symbols()
                .find(|s| s.name() == Ok("environ"))
                .unwrap();
            assert_eq!(environ.kind(), object::SymbolKind::Data, "{spec}");
            assert_eq!(
                environ.size(),
                if spec.starts_with("x86_64") { 8 } else { 4 }
            );
        }
    }
}
