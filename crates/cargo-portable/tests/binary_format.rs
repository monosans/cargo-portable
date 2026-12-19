//! Host-independent integration tests that drive the built `cargo-portable`
//! binary and verify real output binary headers with `object`.
//!
//! Each target-specific test skips gracefully only when that rustup target is
//! not installed on the current machine (or, for the C/MinGW test, when no
//! `clang`/`zig` compiler is available).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use object::read::elf::{ElfFile64, ProgramHeader as _, SectionHeader as _};
use object::read::macho::{LoadCommandVariant, MachHeader as _, MachOFile64};
use object::read::pe::PeFile64;
use object::{Architecture, Endianness, LittleEndian, Object as _, ObjectSection as _, elf, macho};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cargo-portable-binfmt-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cargo_portable_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_cargo-portable"))
}

fn nm(dir: &TempDir, args: &[&str]) -> String {
    let output = Command::new(cargo_portable_bin())
        .current_dir(dir.path())
        .arg("nm")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn nm_coff_short_imports() {
    use cross_sysroot::ar;
    let dir = TempDir::new("imports");
    // AMD64 short imports by name: code, data and constant.
    let members = [4, 5, 6].map(|flags| {
        let mut bytes = b"\0\0\xff\xff\0\0\x64\x86\0\0\0\0\x0a\0\0\0\0\0".to_vec();
        bytes.extend([flags, 0]);
        bytes.extend(b"Foo\0k.dll\0");
        (format!("{flags}.obj"), bytes)
    });
    ar::write(&dir.path().join("k.lib"), &members, ar::Kind::Coff).unwrap();
    assert_eq!(
        nm(&dir, &["-Ag", "--defined-only", "k.lib"]),
        "k.lib:4.obj: 00000000 T Foo\nk.lib:4.obj: 00000000 T __imp_Foo\n\
         k.lib:5.obj: 00000000 D __imp_Foo\n\
         k.lib:6.obj: 00000000 R Foo\nk.lib:6.obj: 00000000 R __imp_Foo\n"
    );
    assert_eq!(nm(&dir, &["-Au", "k.lib"]), "");
}

#[test]
fn nm_coff_import_descriptors() {
    use ar_archive_writer::{MachineTypes, write_import_library};
    let dir = TempDir::new("descriptors");
    let mut lib = std::io::Cursor::new(Vec::new());
    write_import_library(
        &mut lib,
        "k.dll",
        &[],
        MachineTypes::AMD64,
        true,
        false,
        &[],
    )
    .unwrap();
    fs::write(dir.path().join("k.lib"), lib.into_inner()).unwrap();
    let listing = nm(&dir, &["-g", "--defined-only", "k.lib"]);
    assert!(listing.contains(" I __IMPORT_DESCRIPTOR_k\n"), "{listing}");
    assert!(
        listing.contains(" I __NULL_IMPORT_DESCRIPTOR\n"),
        "{listing}"
    );
}

fn nm_fixture(
    arch: Architecture,
    names: &[(&str, object::write::StandardSection, u64)],
) -> TempDir {
    use object::write::{Object, StandardSection, Symbol, SymbolSection};
    use object::{BinaryFormat, SymbolFlags, SymbolKind, SymbolScope};
    let dir = TempDir::new("nm-symbols");
    let format = if arch == Architecture::Aarch64 {
        BinaryFormat::MachO
    } else {
        BinaryFormat::Elf
    };
    let mut obj = Object::new(format, arch, Endianness::Little);
    for &(name, section, value) in names {
        let id = obj.section_id(section);
        let kind = match section {
            StandardSection::Text => SymbolKind::Text,
            StandardSection::Data => SymbolKind::Data,
            _ => {
                obj.append_section_bss(id, 4, 4);
                SymbolKind::Data
            }
        };
        obj.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value,
            size: 0,
            kind,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(id),
            flags: SymbolFlags::None,
        });
    }
    fs::write(dir.path().join("test.o"), obj.write().unwrap()).unwrap();
    dir
}

#[test]
fn nm_skips_only_unrecognized_archive_members() {
    use cross_sysroot::ar;
    use object::write::StandardSection::Text;

    let dir = nm_fixture(Architecture::X86_64, &[("after", Text, 0)]);
    let object = fs::read(dir.path().join("test.o")).unwrap();
    let notes = b"not an object file".to_vec();
    fs::write(dir.path().join("notes"), &notes).unwrap();
    ar::write(
        &dir.path().join("mixed.a"),
        &[("notes".into(), notes), ("test.o".into(), object.clone())],
        ar::Kind::Gnu,
    )
    .unwrap();
    assert_eq!(
        nm(&dir, &["mixed.a"]),
        "\ntest.o:\n0000000000000000 t after\n"
    );

    ar::write(
        &dir.path().join("bad.a"),
        &[("broken.o".into(), object[..16].to_vec())],
        ar::Kind::Gnu,
    )
    .unwrap();
    for (file, context) in [("notes", "notes"), ("bad.a", "bad.a:broken.o")] {
        let output = Command::new(cargo_portable_bin())
            .current_dir(dir.path())
            .args(["nm", file])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(context));
    }
}

#[test]
fn nm_rejects_raw_and_wrapped_bitcode_in_mixed_archives() {
    use cross_sysroot::ar;
    use object::write::StandardSection::Text;

    let dir = nm_fixture(Architecture::X86_64, &[("native", Text, 0)]);
    let native = fs::read(dir.path().join("test.o")).unwrap();
    for magic in [b"BC\xc0\xde", b"\xde\xc0\x17\x0b"] {
        let mut bitcode = vec![0; 20];
        bitcode[..4].copy_from_slice(magic);
        fs::write(dir.path().join("lto.o"), &bitcode).unwrap();
        ar::write(
            &dir.path().join("mixed.a"),
            &[("test.o".into(), native.clone()), ("lto.o".into(), bitcode)],
            ar::Kind::Gnu,
        )
        .unwrap();
        for (file, context) in [("mixed.a", "mixed.a:lto.o"), ("lto.o", "lto.o")] {
            let output = Command::new(cargo_portable_bin())
                .current_dir(dir.path())
                .args(["nm", "--defined-only", file])
                .output()
                .unwrap();
            assert!(!output.status.success(), "{file} should reject {magic:?}");
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                error.contains(context) && error.contains("LLVM bitcode"),
                "{error}"
            );
        }
    }
}

#[test]
fn nm_elf_indirect_functions_have_a_distinct_type() {
    use object::write::{Object, StandardSection, Symbol, SymbolSection};
    use object::{BinaryFormat, SymbolFlags, SymbolKind, SymbolScope};

    let dir = TempDir::new("ifunc");
    let mut obj = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
    let text = obj.section_id(StandardSection::Text);
    obj.append_section_data(text, &[0; 4], 4);
    for (name, ty) in [("dispatch", elf::STT_GNU_IFUNC), ("resolve", elf::STT_FUNC)] {
        obj.add_symbol(Symbol {
            name: name.as_bytes().to_vec(),
            value: 0,
            size: 4,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::Elf {
                st_info: (elf::STB_GLOBAL << 4) | ty,
                st_other: 0,
            },
        });
    }
    fs::write(dir.path().join("dispatch.o"), obj.write().unwrap()).unwrap();
    assert_eq!(
        nm(&dir, &["-gP", "dispatch.o"]),
        "dispatch i 0 4\nresolve T 0 4\n"
    );
}

#[test]
fn nm_debug_sections_keep_uppercase_n() {
    use object::BinaryFormat::{Coff, Elf};
    use object::SectionKind;
    use object::write::Object;

    let dir = TempDir::new("debug-sections");
    for (format, name) in [(Elf, ".debug_str"), (Coff, ".debug$S")] {
        let mut obj = Object::new(format, Architecture::X86_64, Endianness::Little);
        for (section, kind) in [(name, SectionKind::Debug), (".text", SectionKind::Text)] {
            let id = obj.add_section(Vec::new(), section.as_bytes().to_vec(), kind);
            obj.append_section_data(id, &[0; 4], 1);
            obj.section_symbol(id);
        }
        fs::write(dir.path().join("debug.o"), obj.write().unwrap()).unwrap();
        assert_eq!(nm(&dir, &["debug.o"]), "");
        let listing = nm(&dir, &["-a", "debug.o"]);
        assert!(listing.contains(&format!(" N {name}\n")), "{listing}");
        assert!(listing.contains(" t .text\n"), "{listing}");
    }
}

#[test]
fn nm_arm_thumb_bit_is_not_an_address_bit() {
    use object::write::StandardSection::{Data, Text};
    let dir = nm_fixture(Architecture::Arm, &[("thumb", Text, 5), ("byte", Data, 5)]);
    assert_eq!(
        nm(&dir, &["-n", "test.o"]),
        "00000004 t thumb\n00000005 d byte\n"
    );
}

#[test]
fn nm_macho_bss_is_distinct_from_common() {
    use object::write::StandardSection::{Common, UninitializedData};
    let dir = nm_fixture(
        Architecture::Aarch64,
        &[("zero", UninitializedData, 0), ("tentative", Common, 0)],
    );
    let listing = nm(&dir, &["test.o"]);
    assert!(listing.contains(" b _zero\n"), "{listing}");
    assert!(listing.contains(" s _tentative\n"), "{listing}");
}

#[test]
fn nm_riscv_mapping_symbols_require_all() {
    use object::write::StandardSection::Text;
    for arch in [Architecture::Riscv32, Architecture::Riscv64] {
        let dir = nm_fixture(
            arch,
            &[
                ("$x", Text, 0),
                ("$d.1", Text, 4),
                (".L0 ", Text, 0),
                (".L0", Text, 0),
            ],
        );
        assert_eq!(nm(&dir, &["-P", "test.o"]), ".L0 t 0 0\n");
        assert_eq!(
            nm(&dir, &["-aP", "test.o"]),
            "$d.1 t 4 0\n$x t 0 0\n.L0 t 0 0\n.L0  t 0 0\n"
        );
    }
}

#[test]
fn nm_lists_foreign_objects_and_archive_members() {
    use cross_sysroot::ar;
    use object::BinaryFormat::{Coff, Elf, MachO};
    use object::SymbolScope::{Compilation, Linkage, Unknown};
    use object::write::SymbolSection::{Section, Undefined};
    use object::write::{Object, StandardSection, Symbol};
    use object::{SymbolFlags, SymbolKind};

    let dir = TempDir::new("nm");
    let nm = |args: &[&str]| nm(&dir, args);
    for (format, arch, prefix, width, archive) in [
        (MachO, Architecture::Aarch64, "_", 16, ar::Kind::Darwin),
        (Elf, Architecture::X86_64, "", 16, ar::Kind::Gnu),
        (Coff, Architecture::X86_64, "", 8, ar::Kind::Coff),
    ] {
        let mut obj = Object::new(format, arch, Endianness::Little);
        let text = obj.section_id(StandardSection::Text);
        obj.append_section_data(text, &[0; 8], 4);
        for (name, scope, section, value) in [
            ("zone_register", Linkage, Section(text), 0),
            ("local", Compilation, Section(text), 4),
            ("missing", Unknown, Undefined, 0),
        ] {
            obj.add_symbol(Symbol {
                name: name.as_bytes().to_vec(),
                value,
                size: 0,
                kind: SymbolKind::Text,
                scope,
                weak: false,
                section,
                flags: SymbolFlags::None,
            });
        }
        let bytes = obj.write().unwrap();
        fs::write(dir.path().join("zone.o"), &bytes).unwrap();
        // jemalloc's private_symbols.awk expects three columns and the raw ABI prefix.
        let line = format!("{:0width$x} T {prefix}zone_register", 0);
        let all = nm(&["-a", "zone.o"]);
        assert!(all.lines().any(|l| l == line), "{format:?}: {all}");
        let numeric = nm(&["-n", "--defined-only", "zone.o"]);
        assert!(numeric.find("zone_register").unwrap() < numeric.find("local").unwrap());
        assert_eq!(nm(&["-uP", "zone.o"]), format!("{prefix}missing U 0 0\n"));
        ar::write(
            &dir.path().join("lib.a"),
            &[("zone.o".into(), bytes)],
            archive,
        )
        .unwrap();
        assert_eq!(
            nm(&["-Ag", "--defined-only", "lib.a"]),
            format!("lib.a:zone.o: {line}\n")
        );
    }
}

#[test]
fn offline_config_applies_before_header_downloads() {
    let triple = "x86_64-unknown-linux-gnu";
    if !target_installed(triple) {
        return;
    }
    let tmp = TempDir::new("offline-config");
    let dir = tmp.path();
    fs::create_dir(dir.join(".cargo")).unwrap();
    fs::write(dir.join(".cargo/config.toml"), "include=['policy.toml']\n").unwrap();
    fs::write(dir.join(".cargo/policy.toml"), "[net]\noffline = true\n").unwrap();
    let command = || {
        let mut cmd = Command::new(cargo_portable_bin());
        cmd.current_dir(dir)
            .env_remove("CARGO_PORTABLE_DATA")
            .env_remove("CARGO_NET_OFFLINE")
            .env("CARGO_PORTABLE_DATA_URL", "http://127.0.0.1:1")
            .env("CARGO_PORTABLE_CACHE_DIR", dir.join("cache"));
        cmd
    };
    let missing = format!("missing {} offline", cross_sysroot::data::asset("linux"));
    let out = command()
        .args(["prepare", "--target", triple])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(&missing),
        "{out:?}"
    );

    for config in ["net.offline=true", ".cargo/config.toml"] {
        let out = command()
            .env("CARGO_NET_OFFLINE", "false")
            .env("CARGO_PORTABLE_BINDGEN", "1")
            .args([
                "build",
                "--target",
                triple,
                "--config",
                config,
                "--manifest-path",
            ])
            .arg(hello_manifest())
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&missing),
            "{out:?}"
        );
    }

    // Model a configure script that discards the compiler's stderr.
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\n[workspace]\n",
    )
    .unwrap();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "").unwrap();
    fs::write(
        dir.join("build.rs"),
        r#"
fn main() {
    let cc = std::env::var("CC_x86_64_unknown_linux_gnu").unwrap();
    let out = std::process::Command::new(cc).args(["-c", "probe.c"]).output().unwrap();
    assert!(out.status.success(), "configure failed");
}
"#,
    )
    .unwrap();
    fs::write(dir.join("probe.c"), "#include <stdio.h>\n").unwrap();
    let out = command()
        .env("CARGO_PORTABLE_BINDGEN", "0")
        .args(["build", "--target", triple])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && stderr.contains("configure failed"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&missing) && stderr.contains("cargo portable prepare"),
        "{stderr}"
    );
}

#[test]
fn embedded_headers_control_cold_offline_prepare() {
    for (target, part, header) in [
        ("x86_64-unknown-linux-gnu", "linux", "generic-glibc/stdio.h"),
        ("aarch64-apple-darwin", "darwin", "any-darwin-any/stdio.h"),
    ] {
        if !target_installed(target) {
            continue;
        }
        let tmp = TempDir::new("offline-headers");
        let out = Command::new(cargo_portable_bin())
            .env_remove("CARGO_PORTABLE_DATA")
            .env_remove("CARGO_PORTABLE_DATA_URL")
            .env_remove("CARGO_PORTABLE_DATA_UNVERIFIED")
            .env_remove("SDKROOT")
            .env("CARGO_PORTABLE_CACHE_DIR", tmp.path())
            .args(["prepare", "--offline", "--target", target])
            .output()
            .unwrap();
        if cfg!(feature = "embedded-headers") {
            assert!(out.status.success(), "{out:?}");
            assert!(
                fs::read_dir(tmp.path().join("data"))
                    .unwrap()
                    .any(|entry| { entry.unwrap().path().join("include").join(header).is_file() })
            );
        } else {
            assert!(!out.status.success(), "{out:?}");
            let missing = format!("missing {} offline", cross_sysroot::data::asset(part));
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(&missing),
                "{out:?}"
            );
        }
    }
}

#[cfg(feature = "self-update")]
#[test]
fn self_update_requires_an_official_receipt_for_this_copy() {
    let dir = TempDir::new("update");
    let receipt = dir
        .path()
        .join("cargo-portable/cargo-portable-receipt.json");
    fs::create_dir(receipt.parent().unwrap()).unwrap();
    let name = format!("cargo-portable{}", std::env::consts::EXE_SUFFIX);
    let exe = dir.path().join("bin").join(&name);
    fs::create_dir(exe.parent().unwrap()).unwrap();
    fs::copy(cargo_portable_bin(), &exe).unwrap();
    let check = |args: &[&str], message: &str| {
        let out = Command::new(&exe)
            .args(["portable", "self", "update", "--dry-run"])
            .args(args)
            .env_remove("CARGO_NET_OFFLINE")
            .env("XDG_CONFIG_HOME", dir.path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(message),
            "{out:?}"
        );
    };
    check(&["--offline"], "offline mode");
    check(&["--version=data-0.1.0"], "expected a release version");
    check(&[], "use your package manager");
    let mut data = serde_json::json!({
        "install_prefix": dir.path().join("different"), "binaries": [name], "version": "0.0.0",
        "source": {"release_type":"github", "owner":"other", "name":"cargo-portable", "app_name":"cargo-portable"},
        "provider": {"source":"cargo-dist", "version":"0.34.0"}
    });
    fs::write(&receipt, data.to_string()).unwrap();
    check(&[], "not from messense/cargo-portable");
    data["source"]["owner"] = "messense".into();
    fs::write(&receipt, data.to_string()).unwrap();
    check(&["--version", "v0.5.1"], "install receipt is for");
    data["install_prefix"] = serde_json::json!(dir.path());
    fs::write(&receipt, data.to_string()).unwrap();
    check(
        &["--version", env!("CARGO_PKG_VERSION")],
        "receipt version does not match",
    );
    data["version"] = env!("CARGO_PKG_VERSION").into();
    fs::write(&receipt, data.to_string()).unwrap();
    let out = Command::new(&exe)
        .env_remove("CARGO_NET_OFFLINE")
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["self", "update", "--version", env!("CARGO_PKG_VERSION")])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("already up to date"));
    assert_eq!(fs::read_to_string(&receipt).unwrap(), data.to_string());
}

#[test]
fn broken_clang_override_fails_before_exporting_wrappers() {
    let tmp = TempDir::new("bad-clang");
    for command in ["env", "cc"] {
        let out = Command::new(cargo_portable_bin())
            .current_dir(tmp.path())
            .env("CLANG", tmp.path().join("missing-clang"))
            .env("CARGO_PORTABLE_CACHE_DIR", tmp.path())
            .args([command, "--target=x86_64-unknown-linux-gnu.2.17"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert!(
            error.contains("CLANG=") && error.contains("missing-clang"),
            "{error}"
        );
    }
}

#[test]
fn standalone_compile_validates_abi_before_discovery() {
    for (target, error) in [
        (
            "x86_64-unknown-linux-gnu.2.99",
            "unknown glibc version 2.99",
        ),
        (
            "aarch64-unknown-linux-gnu.2.16",
            "glibc 2.16 is older than 2.17",
        ),
        ("x86_64-unknown-netbsd.9", "older than every release"),
        ("x86_64-unknown-freebsd.6", "predates FBSD_1.0"),
        ("x86_64-unknown-openbsd.7.7", "older than every release"),
        ("riscv64gc-unknown-netbsd.10.1", "requires release 11.0"),
    ] {
        let out = Command::new(cargo_portable_bin())
            .env("RUSTC", "missing-rustc")
            .env("CLANG", "missing-clang")
            .args(["cc", "--target", target, "-c", "probe.c"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(error),
            "{out:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn standalone_compile_skips_rust_and_tracks_clang_launcher() {
    let tmp = TempDir::new("standalone");
    let root = tmp.path();
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(root.join("parts/linux"), []).unwrap();
    fs::write(root.join("args.rsp"), "-c probe.c").unwrap();
    let clang = root.join("clang");
    // A native launcher can change its compiler without changing its own file.
    fs::write(
        root.join("launcher.rs"),
        r#"fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args[0] == "--version" {
        let Ok(major) = std::env::var("MAJOR") else { std::process::exit(1) };
        println!("clang version {}.0.0", major);
    } else {
        println!("{} {}", std::process::id(), args.join(" "));
    }
}
"#,
    )
    .unwrap();
    let status = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .arg(root.join("launcher.rs"))
        .arg("-o")
        .arg(&clang)
        .status()
        .unwrap();
    assert!(status.success());
    let mut cmd = Command::new(cargo_portable_bin());
    cmd.current_dir(root)
        .env_clear()
        .env("CLANG", &clang)
        .env("RUSTC", root.join("missing-rustc"))
        .env("CARGO_PORTABLE_DATA", root)
        .env("CARGO_PORTABLE_CACHE_DIR", root.join("cache"))
        .args(["cc", "--target=aarch64-unknown-linux-gnu", "@args.rsp"])
        .stdout(std::process::Stdio::piped());
    let mut compile = |major: &str| {
        let child = cmd.env("MAJOR", major).spawn().unwrap();
        let pid = child.id();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let args = String::from_utf8(out.stdout).unwrap();
        assert!(args.starts_with(&format!("{pid} ")), "{args}");
        assert!(args.contains("-c probe.c"));
        args.contains("--no-default-config")
    };
    assert!(!compile("15"));
    assert!(compile("20"));
    let out = cmd.env_remove("MAJOR").output().unwrap();
    assert!(!out.status.success(), "explicit CLANG must pass --version");
    #[cfg(not(feature = "embedded-clang"))]
    {
        cmd.env_remove("CLANG").env("PATH", root);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let args = String::from_utf8(out.stdout).unwrap();
        assert!(args.contains("-c probe.c") && !args.contains("--no-default-config"));
    }
    fs::write(root.join("args.rsp"), "probe.o -o probe").unwrap();
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing-rustc"));
}

#[test]
fn compiler_rt_waits_for_objects_and_only_joins_final_links() {
    let triple = "x86_64-unknown-linux-gnu";
    let target = cargo_portable::Target::parse(triple).unwrap();
    if !target_installed(triple) || cross_sysroot::clang::find(&target).is_err() {
        return;
    }
    let tmp = TempDir::new("compiler-rt");
    let root = tmp.path();
    let cache = root.join("cache");
    fs::create_dir(root.join("parts")).unwrap();
    fs::write(root.join("parts/linux"), []).unwrap();
    fs::write(
        root.join("value.c"),
        r#"
extern __int128 convert(long double) __asm__("__fixxfti");
__int128 value(void) { return convert(0x1p70L); }
"#,
    )
    .unwrap();
    let cc = |args: &[&str]| {
        let out = Command::new(cargo_portable_bin())
            .current_dir(root)
            .env("CARGO_PORTABLE_DATA", root)
            .env("CARGO_PORTABLE_CACHE_DIR", &cache)
            .env("CARGO_PORTABLE_VERBOSE", "1")
            .args(["cc", "--target", triple])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    for flag in ["-E", "-M", "-fsyntax-only", "-###"] {
        cc(&[flag, "-c", "value.c"]);
    }
    assert!(!cache.join("compiler-rt").exists());
    cc(&["-c", "-fPIC", "-D__fixxfti=wrong", "value.c"]);
    let link = [
        "-shared",
        "-nodefaultlibs",
        "-Wl,-z,defs",
        "value.o",
        "-o",
        "libvalue.so",
    ];
    let log = cc(&link);
    assert_eq!(log.matches("libcompiler_rt.a").count(), 1, "{log}");
    // Simulate Cargo retaining the object after a cache clean.
    fs::remove_dir_all(cache.join("compiler-rt")).unwrap();
    let out = Command::new(cargo_portable_bin())
        .current_dir(root)
        .env("CARGO_PORTABLE_DATA", root)
        .env("CARGO_PORTABLE_CACHE_DIR", &cache)
        .args(["prepare", "--offline", "--compiler-rt", "--target", triple])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(cc(&link).contains("libcompiler_rt.a"));
    for log in [
        cc(&["-nostdlib", "-shared", "value.o", "-o", "bare.so"]),
        cc(&[
            "-Wl,-r",
            "-no-pie",
            "-nostartfiles",
            "-nodefaultlibs",
            "value.o",
            "-o",
            "partial.o",
        ]),
    ] {
        assert!(!log.contains("libcompiler_rt.a"), "{log}");
    }
}

#[cfg(feature = "embedded-clang")]
#[test]
fn embedded_clang_waits_for_native_wrappers() {
    if !target_installed("wasm32-wasip1") {
        return;
    }
    let tmp = TempDir::new("lazy-clang");
    let cache = tmp.path().join("cache");
    let mut env = Command::new(cargo_portable_bin());
    env.current_dir(tmp.path())
        .env_remove("CLANG")
        .env_remove("CARGO_TARGET_DIR")
        .env("CARGO_PORTABLE_CACHE_DIR", &cache)
        .args(["env", "--shell=sh", "--target=wasm32-wasip1", "--offline"]);
    let out = env.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let cc = PathBuf::from(unquote_sh_value(
        stdout
            .lines()
            .find_map(|l| l.strip_prefix("export CC_wasm32_wasip1="))
            .unwrap(),
    ));
    assert!(!cache.join("clang").exists());

    // Exported wrappers must not rediscover the compiler in the caller's shell.
    fs::create_dir(tmp.path().join("parts")).unwrap();
    fs::write(tmp.path().join("parts/wasi"), []).unwrap();
    fs::write(
        tmp.path().join("probe.c"),
        "#include <stddef.h>\nsize_t n;\n",
    )
    .unwrap();
    let compile = |i| {
        Command::new(&cc)
            .current_dir(tmp.path())
            .env("CARGO_PORTABLE_DATA", tmp.path())
            .env("CARGO_PORTABLE_CACHE_DIR", tmp.path().join("other"))
            .env("CLANG", "missing")
            .env("RUSTC", "missing")
            .env("PATH", "")
            .args(["-c", "probe.c", "-o"])
            .arg(format!("{i}.o"))
            .spawn()
            .unwrap()
    };
    let children: Vec<_> = (0..4).map(compile).collect();
    for (i, mut child) in children.into_iter().enumerate() {
        assert!(child.wait().unwrap().success());
        assert!(
            fs::read(tmp.path().join(format!("{i}.o")))
                .unwrap()
                .starts_with(b"\0asm")
        );
    }
    let config = cargo_portable::wrapper::Config::read(cc.parent().unwrap()).unwrap();
    let (exe, _, version) = config.clang.unwrap();
    let runtime =
        cross_sysroot::compiler_rt::cached(&cache, &config.target, Some((&exe, &version))).unwrap();
    assert!(!tmp.path().join("other/compiler-rt").exists());
    assert!(exe.is_file() && exe.starts_with(cache.join("clang")));
    let marker = exe.with_file_name("reuse-marker");
    fs::write(&marker, []).unwrap();
    assert_eq!(env.output().unwrap().stdout, stdout.as_bytes());
    assert!(compile(4).wait().unwrap().success());
    assert!(marker.exists(), "warm wrapper replaced the cache entry");
    fs::remove_file(&exe).unwrap();
    let out = Command::new(&cc)
        .current_dir(tmp.path())
        .env("CARGO_PORTABLE_VERBOSE", "1")
        .env("CARGO_PORTABLE_CACHE_DIR", tmp.path().join("other"))
        .env("PATH", "")
        .args([
            "-nodefaultlibs",
            "-nostartfiles",
            "-Wl,--no-entry",
            "0.o",
            "-o",
            "out.wasm",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(runtime.to_str().unwrap()),
        "{out:?}"
    );
    assert!(!exe.exists(), "link re-extracted the driver");
}

#[cfg(feature = "embedded-clang")]
#[test]
fn embedded_clang_compiles_without_a_system_compiler() {
    let tmp = TempDir::new("embedded-clang");
    let mut cmd = Command::new(cargo_portable_bin());
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    cmd.env(
        "RUSTC",
        cargo_portable::Toolchain::detect()
            .unwrap()
            .sysroot
            .join("bin/rustc"),
    );
    cmd.current_dir(tmp.path())
        .env("CARGO_PORTABLE_CACHE_DIR", tmp.path())
        .env("CLANG", "missing-clang")
        .env("PATH", "")
        .args([
            "clang",
            "--target=aarch64-linux-musl",
            "-ffreestanding",
            "-c",
            "probe.c",
        ]);
    fs::write(
        tmp.path().join("probe.c"),
        "#include <stddef.h>\nsize_t n;\n",
    )
    .unwrap();
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = fs::read(tmp.path().join("probe.o")).unwrap();
    let obj = ElfFile64::<LittleEndian>::parse(&*bytes).unwrap();
    assert_eq!(obj.architecture(), Architecture::Aarch64);
    let cache = |op: &str, success: bool| {
        let out = Command::new(cargo_portable_bin())
            .env("CARGO_PORTABLE_CACHE_DIR", tmp.path())
            .args(["cache", op])
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let list = cache("list", true);
    assert!(list.starts_with("clang/"), "{list}");
    let entry = tmp.path().join(list.trim());
    cache("verify", true);
    fs::remove_file(
        entry
            .join("bin")
            .join(format!("clang{}", std::env::consts::EXE_SUFFIX)),
    )
    .unwrap();
    cache("verify", false);
    assert!(cmd.output().unwrap().status.success());
    cache("verify", true);
    let major = if cfg!(any(
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    )) {
        23
    } else {
        22
    };
    fs::remove_file(entry.join(format!("lib/clang/{major}/include/stdarg.h"))).unwrap();
    assert!(cmd.output().unwrap().status.success());
    cache("verify", true);
    assert!(
        !cmd.arg("-invalid-option")
            .output()
            .unwrap()
            .status
            .success()
    );

    #[cfg(unix)]
    if target_installed("wasm32-wasip1") {
        use std::os::unix::fs::PermissionsExt;
        // An intact but incompatible driver should still allow a system fallback.
        fs::write(
            entry.join("bin/clang"),
            "#!/bin/sh\necho incompatible >&2\nexit 1\n",
        )
        .unwrap();
        let fallback = tmp.path().join("clang-20");
        fs::write(&fallback, "#!/bin/sh\necho 'clang version 20 (fallback)'\n").unwrap();
        fs::set_permissions(&fallback, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(tmp.path().join("parts")).unwrap();
        fs::write(tmp.path().join("parts/wasi"), []).unwrap();
        let mut cc = Command::new(cargo_portable_bin());
        cc.env_remove("CLANG")
            .env(
                "RUSTC",
                cargo_portable::Toolchain::detect()
                    .unwrap()
                    .sysroot
                    .join("bin/rustc"),
            )
            .env("PATH", tmp.path())
            .env("CARGO_PORTABLE_CACHE_DIR", tmp.path())
            .env("CARGO_PORTABLE_DATA", tmp.path())
            .args(["cc", "--target=wasm32-wasip1", "--version"]);
        let out = cc.output().unwrap();
        assert!(
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("(fallback)"),
            "{out:?}"
        );
        let warning = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            warning
                .matches("warning: embedded clang unavailable")
                .count(),
            1,
            "{warning}"
        );
        assert!(
            warning.contains("incompatible") && warning.contains("clang-20"),
            "{warning}"
        );
        fs::remove_file(fallback).unwrap();
        let out = cc.output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success()
                && error.contains("incompatible")
                && error.contains("install clang"),
            "{out:?}"
        );
    }
    cache("clean", true);
    assert!(!entry.exists());
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn hello_manifest() -> PathBuf {
    workspace_root().join("tests/fixtures/hello/Cargo.toml")
}

/// True when `rustc` has the standard library installed for `triple`.
fn target_installed(triple: &str) -> bool {
    let Ok(out) = Command::new("rustc")
        .args(["--print", "target-libdir", "--target", triple])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    fs::read_dir(&dir).ok().is_some_and(|mut entries| {
        entries.any(|e| {
            e.ok().is_some_and(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("libstd-") && n.ends_with(".rlib"))
            })
        })
    })
}

fn build_hello(spec: &str, target_dir: &Path, extra_env: &[(&str, &str)]) -> PathBuf {
    let triple = spec.split('.').next().unwrap();
    let mut cmd = Command::new(cargo_portable_bin());
    cmd.args(["portable", "build", "--quiet", "--target", spec])
        .arg("--manifest-path")
        .arg(hello_manifest())
        .arg("--target-dir")
        .arg(target_dir)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("MACOSX_DEPLOYMENT_TARGET");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn cargo-portable");
    assert!(
        out.status.success(),
        "cargo-portable build --target {spec} failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let exe_name = if triple.contains("windows") {
        "hello.exe"
    } else {
        "hello"
    };
    let bin = target_dir.join(triple).join("debug").join(exe_name);
    assert!(bin.is_file(), "expected built binary at {}", bin.display());
    bin
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[test]
fn cargo_runner_executes_run_and_test_and_respects_overrides() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("runner");
    let dir = tmp.path();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\n[package]\nname='probe'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(dir.join("src/main.rs"), r#"
fn main() {
    assert_eq!(std::env::args().skip(1).collect::<Vec<_>>(), ["two words", "--runner", "--runtime", ""]);
    std::process::exit(37);
}
#[test] fn selected() {}
#[test] fn other() { panic!() }
"#).unwrap();

    // Execute natively through a stand-in so CI needs neither QEMU nor binfmt.
    let shim = dir.join("qemu-x86_64");
    fs::write(
        &shim,
        "#!/bin/sh\ntest \"$QEMU_LD_PREFIX\" = / || exit 9\necho via-qemu\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(dir.to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let command = |cmd: &str| {
        let mut c = Command::new(cargo_portable_bin());
        c.current_dir(dir)
            .env("PATH", &path)
            .env_remove("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER")
            .args([
                cmd,
                "--target=x86_64-unknown-linux-gnu.2.17",
                "--runner",
                "qemu",
            ]);
        c
    };
    let missing = command("run").output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--runtime"));
    let invalid = command("run").arg("--runtime=src").output().unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("ld-linux-x86-64.so.2"));

    let run = command("run")
        .args([
            "--runtime=/",
            "--config=target.'cfg(windows)'.runner='wine'",
            "--",
            "two words",
            "--runner",
            "--runtime",
            "",
        ])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(37), "{run:?}");
    assert_eq!(run.stdout, b"via-qemu\n");
    let test = command("test")
        .args(["--runtime", "/", "--", "--exact", "selected"])
        .output()
        .unwrap();
    assert!(test.status.success(), "{test:?}");
    let stdout = String::from_utf8_lossy(&test.stdout);
    assert!(
        stdout.contains("via-qemu") && stdout.contains("1 passed"),
        "{stdout}"
    );

    let env = command("r")
        .env(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
            "echo from-env",
        )
        .output()
        .unwrap();
    assert!(
        env.status.success() && env.stdout.starts_with(b"from-env "),
        "{env:?}"
    );
    let inline = command("t")
        .args([
            "--config",
            "target.x86_64-unknown-linux-gnu.runner=['echo','inline']",
        ])
        .output()
        .unwrap();
    assert!(
        inline.status.success() && inline.stdout.starts_with(b"inline "),
        "{inline:?}"
    );
    let matching = command("run")
        .args([
            "--config",
            "target.'cfg(all(unix, not(windows)))'.runner=['echo','match']",
        ])
        .output()
        .unwrap();
    assert!(
        matching.status.success() && matching.stdout.starts_with(b"match "),
        "{matching:?}"
    );
    fs::create_dir(dir.join(".cargo")).unwrap();
    fs::write(
        dir.join(".cargo/config.toml"),
        "[target.'cfg(unix)']\nrunner = ['echo', 'configured']\n",
    )
    .unwrap();
    let file = command("run").output().unwrap();
    assert!(
        file.status.success() && file.stdout.starts_with(b"configured "),
        "{file:?}"
    );
}

fn audit(target: &str, file: &Path) -> (bool, String, String) {
    let out = Command::new(cargo_portable_bin())
        .args(["portable", "audit", "--target", target])
        .arg(file)
        .output()
        .expect("spawn cargo-portable audit");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn elf_interp(elf: &ElfFile64<'_, Endianness>, data: &[u8]) -> Option<String> {
    let endian = elf.endian();
    for ph in elf.elf_program_headers() {
        if ph.p_type(endian) == elf::PT_INTERP {
            let raw = ph.data(endian, data).expect("PT_INTERP data");
            let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
            return Some(
                std::str::from_utf8(trimmed)
                    .expect("PT_INTERP UTF-8")
                    .to_string(),
            );
        }
    }
    None
}

fn elf_gnu_build_id(elf: &ElfFile64<'_, Endianness>, data: &[u8]) -> Option<Vec<u8>> {
    let endian = elf.endian();
    for ph in elf.elf_program_headers() {
        if ph.p_type(endian) != elf::PT_NOTE {
            continue;
        }
        let Some(mut notes) = ph.notes(endian, data).expect("PT_NOTE parse") else {
            continue;
        };
        while let Some(note) = notes.next().expect("PT_NOTE next") {
            if note.name() == b"GNU" && note.n_type(endian) == elf::NT_GNU_BUILD_ID {
                return Some(note.desc().to_vec());
            }
        }
    }
    None
}

fn parse_glibc_version(name: &str) -> Option<(u32, u32, u32)> {
    let rest = name.strip_prefix("GLIBC_")?;
    let mut parts = rest.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().map_or(Ok(0), str::parse).ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn elf_glibc_verneed_versions(
    elf: &ElfFile64<'_, Endianness>,
    data: &[u8],
) -> Vec<(u32, u32, u32)> {
    let endian = elf.endian();
    let sections = elf.elf_section_table();
    let mut versions = Vec::new();
    for sh in sections.iter() {
        if sh.sh_type(endian) != elf::SHT_GNU_VERNEED {
            continue;
        }
        let Some((mut verneeds, link)) = sh.gnu_verneed(endian, data).expect("SHT_GNU_VERNEED")
        else {
            continue;
        };
        let strings = sections
            .strings(endian, data, link)
            .expect("verneed string table");
        while let Some((_verneed, mut aux_iter)) = verneeds.next().expect("verneed next") {
            while let Some(aux) = aux_iter.next().expect("vernaux next") {
                let name = std::str::from_utf8(aux.name(endian, strings).expect("vernaux name"))
                    .expect("vernaux UTF-8");
                if let Some(v) = parse_glibc_version(name) {
                    versions.push(v);
                }
            }
        }
    }
    versions
}

fn unquote_sh_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        inner.replace("'\\''", "'")
    } else {
        trimmed.to_string()
    }
}

#[test]
#[ignore = "requires nightly with rust-src"]
fn source_std_multi_target_global_flags() {
    let dir = TempDir::new("source-multi");
    fs::create_dir(dir.path().join(".cargo")).unwrap();
    fs::write(
        dir.path().join(".cargo/config.toml"),
        "[target.aarch64_be-unknown-linux-gnu]\nrustflags=['--cfg','masked']\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\n[package]\nname='multi'\nversion='0.1.0'\nedition='2021'\n[lib]\npath='lib.rs'\n",
    ).unwrap();
    for (key, flags, expected) in [
        ("RUSTFLAGS", "--cfg plain", "plain"),
        (
            "CARGO_ENCODED_RUSTFLAGS",
            "--cfg\x1fmode=\"two words\"",
            "mode=\"two words\"",
        ),
    ] {
        fs::write(dir.path().join("lib.rs"), format!(
            "#[cfg(any(masked,not({expected})))] compile_error!(\"wrong flags\");\npub fn name() -> String {{ String::new() }}"
        )).unwrap();
        let out = Command::new(cargo_portable_bin())
            .current_dir(dir.path())
            .args([
                "build",
                "--target",
                "aarch64_be-unknown-linux-gnu",
                "--target",
                "mipsisa64r6el-unknown-linux-gnuabi64",
            ])
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env("RUSTFLAGS", "--cfg masked")
            .env(key, flags)
            .output()
            .unwrap();
        assert!(out.status.success(), "{key}: {out:?}");
    }
}

#[test]
#[ignore = "requires nightly with rust-src"]
fn source_std_doc_preserves_rustdocflags() {
    let dir = TempDir::new("source-doc");
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\n[package]\nname='manual'\nversion='0.1.0'\nedition='2021'\n[lib]\npath='lib.rs'\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("lib.rs"),
        "#[cfg(not(docs_enabled))] compile_error!(\"lost rustdoc flags\");\npub fn name() -> String { String::new() }",
    )
    .unwrap();
    let out = Command::new(cargo_portable_bin())
        .current_dir(dir.path())
        .args([
            "doc",
            "--no-deps",
            "--target",
            "riscv32gc-unknown-linux-gnu",
        ])
        .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
        .env("RUSTDOCFLAGS", "--cfg docs_enabled")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
#[ignore = "requires nightly with rust-src, clang, make and network access for musl"]
fn linux_source_std_abis() {
    use cargo_portable::{Target, audit::Audit};
    let dir = TempDir::new("source-std");
    for (triple, interpreter) in [
        (
            "aarch64_be-unknown-linux-gnu",
            "/lib/ld-linux-aarch64_be.so.1",
        ),
        ("mips-unknown-linux-gnu", "/lib/ld.so.1"),
        ("mips64el-unknown-linux-gnuabi64", "/lib64/ld.so.1"),
        (
            "mipsisa32r6el-unknown-linux-gnu",
            "/lib/ld-linux-mipsn8.so.1",
        ),
        (
            "mipsisa64r6-unknown-linux-gnuabi64",
            "/lib64/ld-linux-mipsn8.so.1",
        ),
        (
            "riscv32gc-unknown-linux-gnu",
            "/lib/ld-linux-riscv32-ilp32d.so.1",
        ),
        ("mips64-openwrt-linux-musl", "/lib/ld-musl-mips64-sf.so.1"),
        ("mips64-unknown-linux-muslabi64", "/lib/ld-musl-mips64.so.1"),
        ("mipsel-unknown-linux-musl", "/lib/ld-musl-mipsel-sf.so.1"),
    ] {
        let exe = build_hello(triple, dir.path(), &[]);
        let elf = Audit::parse(&fs::read(exe).unwrap()).unwrap();
        elf.check_arch(&Target::parse(triple).unwrap()).unwrap();
        assert_eq!(elf.interpreter.as_deref(), Some(interpreter), "{triple}");
    }
}

#[test]
#[ignore = "requires nightly with rust-src"]
fn openbsd_source_std_elf() {
    use cargo_portable::{Target, audit::Audit};
    const PT_OPENBSD_NOBTCFI: u32 = 0x65a3_dbe8;
    let dir = TempDir::new("openbsd");
    for triple in [
        "x86_64-unknown-openbsd",
        "aarch64-unknown-openbsd",
        "riscv64gc-unknown-openbsd",
    ] {
        let bytes = fs::read(build_hello(triple, dir.path(), &[])).unwrap();
        let audit = Audit::parse(&bytes).unwrap();
        audit.check_arch(&Target::parse(triple).unwrap()).unwrap();
        assert_eq!(audit.interpreter.as_deref(), Some("/usr/libexec/ld.so"));
        assert!(audit.needed.iter().any(|n| n == "libc++abi.so"), "{triple}");
        let elf = ElfFile64::<LittleEndian>::parse(&*bytes).unwrap();
        assert_eq!(elf.elf_header().e_ident.os_abi, elf::ELFOSABI_OPENBSD);
        assert!(
            elf.elf_program_headers()
                .iter()
                .any(|ph| ph.p_type(LittleEndian) == PT_OPENBSD_NOBTCFI),
            "{triple}"
        );
    }
}

#[test]
#[ignore = "requires nightly with rust-src"]
fn freebsd_source_std_elf() {
    use cargo_portable::{Target, audit::Audit};
    let dir = TempDir::new("freebsd");
    for triple in [
        "riscv64gc-unknown-freebsd",
        "powerpc64-unknown-freebsd",
        "powerpc64le-unknown-freebsd",
    ] {
        let audit = Audit::parse(&fs::read(build_hello(triple, dir.path(), &[])).unwrap()).unwrap();
        audit.check_arch(&Target::parse(triple).unwrap()).unwrap();
        assert_eq!(audit.interpreter.as_deref(), Some("/libexec/ld-elf.so.1"));
        assert!(audit.needed.iter().any(|n| n == "libc.so.7"), "{triple}");
    }
}

#[test]
#[ignore = "requires nightly with rust-src"]
fn netbsd_source_std_elf() {
    use cargo_portable::{Target, audit::Audit};
    let dir = TempDir::new("netbsd");
    for triple in [
        "aarch64-unknown-netbsd",
        "i586-unknown-netbsd",
        "i686-unknown-netbsd",
        "riscv64gc-unknown-netbsd",
    ] {
        let audit = Audit::parse(&fs::read(build_hello(triple, dir.path(), &[])).unwrap()).unwrap();
        audit.check_arch(&Target::parse(triple).unwrap()).unwrap();
        assert_eq!(audit.interpreter.as_deref(), Some("/usr/libexec/ld.elf_so"));
        assert!(audit.needed.iter().any(|n| n == "libc.so.12"), "{triple}");
    }
}

#[test]
fn linux_musl_dynamic_defaults_and_static_override() {
    use cargo_portable::{Target, audit::Audit};

    let dir = TempDir::new("musl");
    for (arch, loader, libc) in [
        ("riscv64gc", "riscv64", "riscv64"),
        ("loongarch64", "loongarch64", "loongarch64"),
        ("powerpc64", "powerpc64", "ppc64"),
    ] {
        let triple = format!("{arch}-unknown-linux-musl");
        if !target_installed(&triple) {
            eprintln!("skipping {triple}: rustup target is not installed");
            continue;
        }
        let target = Target::parse(&triple).unwrap();
        let out = Command::new(cargo_portable_bin())
            .args(["build", "--quiet", "--audit", "--target", &triple])
            .arg("--manifest-path")
            .arg(workspace_root().join("tests/fixtures/rustlib/Cargo.toml"))
            .arg("--target-dir")
            .arg(dir.path())
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .unwrap();
        assert!(out.status.success(), "{triple}: {out:?}");
        let debug = dir.path().join(&triple).join("debug");
        for name in ["rustlib", "librustlib.so"] {
            let bytes = fs::read(debug.join(name)).unwrap();
            let elf = Audit::parse(&bytes).unwrap();
            elf.check_arch(&target).unwrap();
            assert_eq!(elf.needed, [format!("libc.musl-{libc}.so.1")]);
            assert_eq!(
                elf.interpreter,
                (name == "rustlib").then(|| format!("/lib/ld-musl-{loader}.so.1"))
            );
            if arch == "powerpc64" {
                let header = goblin::elf::Elf::parse(&bytes).unwrap().header;
                assert_eq!(header.e_flags & 3, 2, "expected ELFv2");
                let le = Target::parse("powerpc64le-unknown-linux-musl").unwrap();
                assert!(elf.check_arch(&le).is_err());
            }
        }
        let exe = build_hello(
            &triple,
            dir.path(),
            &[("RUSTFLAGS", "-Ctarget-feature=+crt-static")],
        );
        let elf = Audit::parse(&fs::read(&exe).unwrap()).unwrap();
        elf.check_arch(&target).unwrap();
        assert!(elf.interpreter.is_none() && elf.needed.is_empty());
        let (ok, text, stderr) = audit(&triple, &exe);
        assert!(ok, "{triple}: {text}{stderr}");
    }
}

#[test]
fn linux_powerpc_glibc_interpreter_and_arch() {
    use cargo_portable::{Target, audit::Audit};

    let triple = "powerpc-unknown-linux-gnu";
    if !target_installed(triple) {
        eprintln!("skipping {triple}: rustup target is not installed");
        return;
    }
    let dir = TempDir::new("powerpc");
    let bytes = fs::read(build_hello(triple, dir.path(), &[])).unwrap();
    let elf = Audit::parse(&bytes).unwrap();
    elf.check_arch(&Target::parse(triple).unwrap()).unwrap();
    assert!(
        elf.check_arch(&Target::parse("powerpc64-unknown-linux-musl").unwrap())
            .is_err()
    );
    assert_eq!(elf.interpreter.as_deref(), Some("/lib/ld.so.1"));
}

#[test]
fn illumos_and_solaris_link_against_illumos_stubs() {
    use goblin::elf::dynamic::{DT_GNU_HASH, DT_HASH};

    let dir = TempDir::new("solarish");
    for (triple, sysconf) in [
        ("x86_64-unknown-illumos", "sysconf"),
        ("x86_64-pc-solaris", "__sysconf_xpg7"),
    ] {
        if !target_installed(triple) {
            eprintln!("skipping {triple}: rustup target is not installed");
            continue;
        }
        let out = Command::new(cargo_portable_bin())
            .args(["build", "--quiet", "--audit", "--target", triple])
            .arg("--manifest-path")
            .arg(hello_manifest())
            .arg("--target-dir")
            .arg(dir.path())
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .unwrap();
        assert!(out.status.success(), "{triple}: {out:?}");
        let bytes = fs::read(dir.path().join(triple).join("debug/hello")).unwrap();
        let elf = goblin::elf::Elf::parse(&bytes).unwrap();
        assert_eq!(elf.interpreter, Some("/usr/lib/amd64/ld.so.1"), "{triple}");
        assert!(
            elf.libraries.contains(&"libc.so.1"),
            "{triple}: {:?}",
            elf.libraries
        );
        let tags: Vec<_> = elf.dynamic.unwrap().dyns.iter().map(|d| d.d_tag).collect();
        assert!(
            tags.contains(&DT_HASH) && !tags.contains(&DT_GNU_HASH),
            "{triple}: ld.so.1 reads only DT_HASH"
        );
        let dynsym = |name: &str| {
            elf.dynsyms
                .iter()
                .find(|s| elf.dynstrtab.get_at(s.st_name) == Some(name))
        };
        // crt1.o's values-Xa.o and values-xpg6.o objects interpose libc's.
        for name in ["_lib_version", "__xpg4", "__xpg6"] {
            assert!(
                dynsym(name).is_some_and(|s| s.st_shndx != 0),
                "{triple}: {name}"
            );
        }
        assert!(
            dynsym(sysconf).is_some_and(|s| s.st_shndx == 0),
            "{triple}: {sysconf}"
        );
        assert!(
            elf_gnu_build_id(&ElfFile64::<Endianness>::parse(&*bytes).unwrap(), &bytes).is_none()
        );
    }
}

#[test]
fn linux_glibc_headers_interp_verneed_and_build_id() {
    let cases = [
        (
            "x86_64-unknown-linux-gnu.2.17",
            "x86_64-unknown-linux-gnu",
            Architecture::X86_64,
            "/lib64/ld-linux-x86-64.so.2",
        ),
        (
            "aarch64-unknown-linux-gnu.2.17",
            "aarch64-unknown-linux-gnu",
            Architecture::Aarch64,
            "/lib/ld-linux-aarch64.so.1",
        ),
    ];

    let mut checked = 0;
    for (spec, triple, expected_arch, expected_interp) in cases {
        if !target_installed(triple) {
            eprintln!("skipping {spec}: rustup target `{triple}` is not installed");
            continue;
        }
        checked += 1;

        // Default build: arch, PT_INTERP, max GLIBC verneed <= 2.17, SHA-1 build-id.
        let default_dir = TempDir::new(&format!("glibc-default-{triple}"));
        let cache = default_dir.path().join("cache");
        let default_bin = build_hello(
            spec,
            default_dir.path(),
            &[
                ("CLANG", ""),
                ("CARGO_PORTABLE_CACHE_DIR", cache.to_str().unwrap()),
            ],
        );
        assert!(!cache.join("clang").exists(), "pure Rust unpacked Clang");
        let bytes = fs::read(&default_bin).expect("read default ELF binary");
        let elf = ElfFile64::<Endianness>::parse(&*bytes).expect("parse default ELF");
        assert_eq!(elf.architecture(), expected_arch, "{spec}: architecture");
        assert_eq!(
            elf_interp(&elf, &bytes).as_deref(),
            Some(expected_interp),
            "{spec}: default PT_INTERP"
        );
        let glibc_versions = elf_glibc_verneed_versions(&elf, &bytes);
        assert!(
            !glibc_versions.is_empty(),
            "{spec}: expected at least one GLIBC_* entry in SHT_GNU_VERNEED"
        );
        let max_ver = *glibc_versions.iter().max().unwrap();
        assert!(
            max_ver <= (2, 17, 0),
            "{spec}: max GLIBC version {max_ver:?} exceeds 2.17.0 (all: {glibc_versions:?})"
        );
        let (ok, stdout, stderr) = audit(spec, &default_bin);
        assert!(ok, "{spec}: audit failed:\n{stdout}{stderr}");
        assert!(
            stdout.contains(&format!("interpreter:  {expected_interp}")),
            "{spec}: audit output:\n{stdout}"
        );
        let build_id = elf_gnu_build_id(&elf, &bytes)
            .unwrap_or_else(|| panic!("{spec}: missing NT_GNU_BUILD_ID in PT_NOTE"));
        assert_eq!(
            build_id.len(),
            20,
            "{spec}: expected 20-byte SHA-1 NT_GNU_BUILD_ID, got {} bytes",
            build_id.len()
        );
        assert!(
            build_id.iter().any(|&b| b != 0),
            "{spec}: NT_GNU_BUILD_ID is all zeroes"
        );

        // Custom dynamic linker override via -Wl,--dynamic-linker=/custom/ld.so.
        let custom_dir = TempDir::new(&format!("glibc-custom-interp-{triple}"));
        let custom_bin = build_hello(
            spec,
            custom_dir.path(),
            &[(
                "RUSTFLAGS",
                "-C link-arg=-Wl,--dynamic-linker=/custom/ld.so",
            )],
        );
        let custom_bytes = fs::read(&custom_bin).expect("read custom-interp ELF binary");
        let custom_elf =
            ElfFile64::<Endianness>::parse(&*custom_bytes).expect("parse custom-interp ELF");
        assert_eq!(
            elf_interp(&custom_elf, &custom_bytes).as_deref(),
            Some("/custom/ld.so"),
            "{spec}: custom PT_INTERP"
        );
        let (ok, _, stderr) = audit(spec, &custom_bin);
        assert!(
            !ok && stderr.contains("/custom/ld.so") && stderr.contains(expected_interp),
            "{stderr}"
        );

        // A parser that blindly drops the last byte would accept this loader.
        let endian = elf.endian();
        let interp = elf
            .elf_program_headers()
            .iter()
            .find(|ph| ph.p_type(endian) == elf::PT_INTERP)
            .unwrap();
        let end = (interp.p_offset(endian) + interp.p_filesz(endian)) as usize;
        let mut malformed = bytes;
        malformed[end - 1] = b'x';
        fs::write(&custom_bin, malformed).unwrap();
        let (ok, _, stderr) = audit(spec, &custom_bin);
        assert!(
            !ok && stderr.contains("invalid ELF interpreter"),
            "{stderr}"
        );
    }

    if checked == 0 {
        eprintln!(
            "skipping linux_glibc_headers_interp_verneed_and_build_id: no glibc targets installed"
        );
    }
}

fn elf_builder(host: &Path) -> Option<impl Fn(&str, &str, &str, &[&str]) + '_> {
    use cargo_portable::{Target, Toolchain, cross_sysroot::clang};

    let Ok(cc) = clang::find(&Target::parse("aarch64-unknown-linux-gnu.2.17").unwrap()) else {
        eprintln!("skipping ELF audit: no clang or zig");
        return None;
    };
    let tools = Toolchain::detect().unwrap();
    Some(move |arch: &str, output: &str, src: &str, args: &[&str]| {
        fs::write(host.join("input.c"), src).unwrap();
        assert!(
            cc.command()
                .current_dir(host)
                .arg(format!("--target={arch}-linux-gnu"))
                .args(["-fPIC", "-c", "input.c"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            tools
                .lld("gnu")
                .current_dir(host)
                .args(["-o", output, "input.o"])
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    })
}

// These fixtures each import from one versioned provider.
fn version_flags_offset(elf: &goblin::elf::Elf<'_>, version: &str) -> usize {
    let need = elf.verneed.as_ref().unwrap().iter().next().unwrap();
    let section = elf
        .section_headers
        .iter()
        .find(|s| s.sh_type == elf::SHT_GNU_VERNEED)
        .unwrap();
    let mut offset = section.sh_offset as usize + need.vn_aux as usize;
    for aux in need.iter() {
        if elf.dynstrtab.get_at(aux.vna_name) == Some(version) {
            return offset + std::mem::offset_of!(elf::Vernaux<LittleEndian>, vna_flags);
        }
        offset += aux.vna_next as usize;
    }
    panic!("missing {version}");
}

#[test]
fn audit_weak_glibc_imports() {
    use goblin::elf::{Elf, symver::VER_FLG_WEAK};
    use serde_json::{Value, json};

    let dir = TempDir::new("audit-weak");
    let Some(build) = elf_builder(dir.path()) else {
        return;
    };
    let file = dir.path().join("consumer.so");
    let pin = "aarch64-unknown-linux-gnu.2.38";
    let run = |target: &str| {
        let out = Command::new(cargo_portable_bin())
            .args(["audit", "--json", "--target", target])
            .arg(&file)
            .output()
            .unwrap();
        let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reports[0]["ok"], out.status.success());
        reports[0].clone()
    };
    for (version, minimum) in [("GLIBC_2.39", "2.39"), ("GLIBC_ABI_DT_RELR", "2.36")] {
        fs::write(
            dir.path().join("versions"),
            format!("{version} {{ global: a; b; }};"),
        )
        .unwrap();
        build(
            "aarch64",
            "provider.so",
            "int a, b;",
            &["-shared", "--version-script=versions"],
        );
        build(
            "aarch64",
            "consumer.so",
            "extern __attribute__((weak)) int a, b; int f(void) { return a + b; }",
            &["-shared", "provider.so"],
        );
        let mut bytes = fs::read(&file).unwrap();
        let elf = Elf::parse(&bytes).unwrap();
        let section = |name| {
            elf.section_headers
                .iter()
                .find(|s| elf.shdr_strtab.get_at(s.sh_name) == Some(name))
                .unwrap()
        };
        let flags = version_flags_offset(&elf, version);
        let dynsym = section(".dynsym");
        let versym = section(".gnu.version").sh_offset as usize;
        let versym_size = elf.header.e_shoff as usize
            + elf
                .section_headers
                .iter()
                .position(|s| s.sh_offset as usize == versym)
                .unwrap()
                * elf.header.e_shentsize as usize
            + std::mem::offset_of!(elf::SectionHeader64<LittleEndian>, sh_size);
        let imports: Vec<_> = elf
            .dynsyms
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                matches!(elf.dynstrtab.get_at(s.st_name), Some("a" | "b")).then_some(i)
            })
            .collect();
        assert_eq!(imports.len(), 2);
        let info = |i: usize| (dynsym.sh_offset + i as u64 * dynsym.sh_entsize) as usize + 4;
        let [first, second] = [info(imports[0]), info(imports[1])];
        // Linkers differ on whether weak imports produce a weak version need.
        let original = run(pin);
        let optional = version == "GLIBC_2.39" && bytes[flags] & VER_FLG_WEAK as u8 != 0;
        assert_eq!(original["requirements"][0]["optional"], optional);
        assert_eq!(
            original["min_glibc"],
            if optional {
                Value::Null
            } else {
                json!(minimum)
            }
        );
        bytes[flags] = VER_FLG_WEAK as u8;
        fs::write(&file, &bytes).unwrap();
        if version == "GLIBC_ABI_DT_RELR" {
            let report = run("aarch64-unknown-linux-gnu.2.35");
            assert_eq!(report["min_glibc"], minimum);
            assert_eq!(report["ok"], false);
            continue;
        }
        let report = run(pin);
        assert_eq!(report["ok"], true);
        assert_eq!(report["min_glibc"], Value::Null);
        assert_eq!(report["requirements"][0]["optional"], true);
        assert_eq!(report["requirements"][0]["symbols"], json!(["a", "b"]));
        assert!(report["warnings"][0].as_str().unwrap().contains("fallback"));
        assert_eq!(run("aarch64-unknown-linux-gnu.2.39")["warnings"], json!([]));
        let (ok, text, _) = audit(pin, &file);
        assert!(
            ok && text.contains("optional:     GLIBC_2.39 from provider.so: a, b")
                && text.contains("warning:"),
            "{text}"
        );

        for (offset, value) in [
            (flags, 0),
            (first, elf::STB_GLOBAL << 4 | elf::STT_OBJECT),
            (second, elf::STB_HIPROC << 4 | elf::STT_OBJECT),
            // Truncate .gnu.version before the second import, leaving one weak match.
            (versym_size, (imports[1] * 2) as u8),
        ] {
            let mut mandatory = bytes.clone();
            mandatory[offset] = value;
            fs::write(&file, mandatory).unwrap();
            let report = run(pin);
            assert_eq!(report["ok"], false);
            assert_eq!(report["min_glibc"], minimum);
        }
        // A weak node with no associated imports is not evidence of optionality.
        for i in imports {
            bytes[versym + 2 * i] = 1;
        }
        fs::write(&file, bytes).unwrap();
        assert_eq!(run(pin)["ok"], false);
    }
}

fn detach_dynamic(bytes: &[u8]) -> Vec<u8> {
    let elf = goblin::elf::Elf::parse(bytes).unwrap();
    let (i, dynamic) = elf
        .program_headers
        .iter()
        .enumerate()
        .find(|(_, p)| p.p_type == elf::PT_DYNAMIC)
        .unwrap();
    let offset = elf.header.e_phoff as usize
        + i * elf.header.e_phentsize as usize
        + std::mem::offset_of!(elf::ProgramHeader64<LittleEndian>, p_offset);
    let mut detached = bytes.to_vec();
    detached[offset..offset + 8].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    detached.extend_from_slice(&bytes[dynamic.file_range()]);
    detached
}

#[test]
fn audit_weak_glibc_loader_tables() {
    use goblin::elf::{Elf, symver::VER_FLG_WEAK};
    use serde_json::Value;

    let dir = TempDir::new("audit-loader");
    let root = dir.path();
    let Some(build) = elf_builder(root) else {
        return;
    };
    let pin = "x86_64-unknown-linux-gnu.2.38";
    fs::write(
        root.join("versions"),
        "GLIBC_2.38 { global: old; }; GLIBC_2.39 { global: recent; copied; };",
    )
    .unwrap();
    build(
        "x86_64",
        "provider.so",
        "int old, recent, copied;",
        &["-shared", "--version-script=versions"],
    );
    let src = "extern int old; extern __attribute__((weak)) int recent; int _start(void) { return old + recent; }";
    let consumer = root.join("consumer.so");
    let fixture = |copy: bool| {
        if copy {
            // A direct reference to external data forces a copy relocation in the executable.
            build(
                "x86_64",
                "consumer.so",
                &format!(r#"{src} __asm__("movl copied(%rip), %eax");"#),
                &[
                    "--dynamic-linker=/lib64/ld-linux-x86-64.so.2",
                    "provider.so",
                ],
            );
        } else {
            build(
                "x86_64",
                "consumer.so",
                src,
                &["-shared", "-rpath", "/", "provider.so"],
            );
        }
        let mut bytes = fs::read(&consumer).unwrap();
        let elf = Elf::parse(&bytes).unwrap();
        if copy {
            assert!(elf.dynrelas.iter().any(|r| r.r_type == elf::R_X86_64_COPY));
        }
        // Force a weak node even when one of its imports is strong.
        let flags = version_flags_offset(&elf, "GLIBC_2.39");
        bytes[flags] = VER_FLG_WEAK as u8;
        (bytes, flags)
    };
    let (bytes, flags) = fixture(false);
    fs::write(&consumer, &bytes).unwrap();
    let (ok, text, _) = audit(pin, &consumer);
    assert!(
        ok && text.contains("min glibc:    2.38") && text.contains("warning:"),
        "{text}"
    );
    assert!(!audit("x86_64-unknown-linux-gnu.2.37", &consumer).0);

    build(
        "x86_64",
        "parent.so",
        "int parent;",
        &["-shared", "-rpath", "/", "consumer.so"],
    );
    let out = Command::new(cargo_portable_bin())
        .args([
            "audit",
            "--recursive",
            "--json",
            "--target",
            pin,
            "--sysroot",
        ])
        .arg(root)
        .arg(root.join("parent.so"))
        .output()
        .unwrap();
    let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{reports}");
    let child = &reports[0]["dependencies"][0];
    assert_eq!(child["min_glibc"], "2.38");
    assert!(
        child["warnings"][0]
            .as_str()
            .unwrap()
            .contains("GLIBC_2.39")
    );

    // Leave the section pointing at a stale, same-length copy while the
    // loader sees a strong node or a strong import at the weak index.
    let elf = Elf::parse(&bytes).unwrap();
    let symbol = |name| {
        elf.dynsyms
            .iter()
            .position(|s| elf.dynstrtab.get_at(s.st_name) == Some(name))
            .unwrap()
    };
    for kind in [elf::SHT_GNU_VERNEED, elf::SHT_GNU_VERSYM] {
        let mut stale = bytes.clone();
        let (i, section) = elf
            .section_headers
            .iter()
            .enumerate()
            .find(|(_, s)| s.sh_type == kind)
            .unwrap();
        let offset = elf.header.e_shoff as usize
            + i * elf.header.e_shentsize as usize
            + std::mem::offset_of!(elf::SectionHeader64<LittleEndian>, sh_offset);
        stale[offset..offset + 8].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        stale.extend_from_slice(&bytes[section.file_range().unwrap()]);
        if kind == elf::SHT_GNU_VERNEED {
            stale[flags] = 0;
        } else {
            let start = section.sh_offset as usize;
            stale[start + 2 * symbol("old")] = bytes[start + 2 * symbol("recent")];
        }
        fs::write(&consumer, stale).unwrap();
        let (ok, text, _) = audit(pin, &consumer);
        assert!(!ok && text.contains("needs glibc 2.39"), "{kind}: {text}");
    }

    // Goblin follows p_offset, while the loader reads PT_DYNAMIC at p_vaddr.
    // Even an identical detached copy cannot establish the loader's view.
    fs::write(&consumer, detach_dynamic(&bytes)).unwrap();
    let (ok, text, _) = audit(pin, &consumer);
    assert!(!ok && text.contains("needs glibc 2.39"), "{text}");

    fs::write(&consumer, fixture(true).0).unwrap();
    let (ok, text, _) = audit(pin, &consumer);
    assert!(!ok && text.contains("copied@GLIBC_2.39"), "{text}");
}

#[test]
fn audit_checks_musl_and_bsd_loaders_and_freebsd_versions() {
    use serde_json::Value;

    let dir = TempDir::new("audit-elf-targets");
    let Some(build) = elf_builder(dir.path()) else {
        return;
    };
    // FreeBSD 14.1 exports execvpe at FBSD_1.8, which FreeBSD 15.0 introduced.
    fs::write(
        dir.path().join("versions"),
        "FBSD_1.0 { global: old; }; FBSD_1.8 { global: execvpe; } FBSD_1.0;",
    )
    .unwrap();
    build(
        "x86_64",
        "libc.so.7",
        "int old, execvpe;",
        &["-shared", "--version-script=versions", "-soname=libc.so.7"],
    );
    let app = dir.path().join("app");
    let link = |loader: &str| {
        build(
            "x86_64",
            "app",
            "extern int old, execvpe; int _start(void) { return old + execvpe; }",
            &[&format!("--dynamic-linker={loader}"), "libc.so.7"],
        );
    };

    link("/libexec/ld-elf.so.1");
    let (ok, text, stderr) = audit("x86_64-unknown-freebsd.15", &app);
    assert!(
        ok && text.contains("requires:     FBSD_1.8 from libc.so.7") && !text.contains("warning:"),
        "{text}{stderr}"
    );
    let (ok, text, stderr) = audit("x86_64-unknown-freebsd.14.1", &app);
    let warning = "FBSD_1.8 from libc.so.7 (execvpe) first appeared in FreeBSD 15.0; 14.1 has it only if backported";
    assert!(
        ok && text.contains(&format!("warning:      {warning}"))
            && !text.contains("FBSD_1.0 from libc.so.7 (old)"),
        "{text}{stderr}"
    );
    let out = Command::new(cargo_portable_bin())
        .args(["audit", "--json", "--target", "x86_64-unknown-freebsd.14.1"])
        .arg(&app)
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{report}");
    assert_eq!(report[0]["warnings"], serde_json::json!([warning]));
    for (target, error) in [
        ("x86_64-unknown-netbsd", "expected /usr/libexec/ld.elf_so"),
        (
            "x86_64-unknown-linux-musl",
            "expected /lib/ld-musl-x86_64.so.1",
        ),
        ("aarch64-unknown-freebsd.15", "is aarch64"),
    ] {
        let (ok, _, stderr) = audit(target, &app);
        assert!(!ok && stderr.contains(error), "{target}: {stderr}");
    }

    link("/lib/ld-musl-x86_64.so.1");
    let (ok, text, stderr) = audit("x86_64-unknown-linux-musl", &app);
    assert!(ok, "{text}{stderr}");
    let (ok, _, stderr) = audit("x86_64-unknown-linux-gnu", &app);
    assert!(
        !ok && stderr.contains("expected /lib64/ld-linux-x86-64.so.2"),
        "{stderr}"
    );
}

#[test]
fn audit_rejects_incomplete_version_needs() {
    use std::mem::{offset_of, size_of};

    let dir = TempDir::new("audit-truncated");
    let Some(build) = elf_builder(dir.path()) else {
        return;
    };
    fs::write(
        dir.path().join("versions"),
        "GLIBC_2.38 { global: old; }; GLIBC_2.39 { global: recent; };",
    )
    .unwrap();
    build(
        "aarch64",
        "provider.so",
        "int old, recent;",
        &["-shared", "--version-script=versions"],
    );
    build(
        "aarch64",
        "consumer.so",
        "extern int old, recent; int f(void) { return old + recent; }",
        &["-shared", "provider.so"],
    );
    let file = dir.path().join("consumer.so");
    let pin = "aarch64-unknown-linux-gnu.2.39";
    assert!(audit(pin, &file).0);
    let bytes = fs::read(&file).unwrap();
    let elf = goblin::elf::Elf::parse(&bytes).unwrap();
    let (i, section) = elf
        .section_headers
        .iter()
        .enumerate()
        .find(|(_, s)| s.sh_type == elf::SHT_GNU_VERNEED)
        .unwrap();
    let header = elf.header.e_shoff as usize + i * elf.header.e_shentsize as usize;
    let size = header + offset_of!(elf::SectionHeader64<LittleEndian>, sh_size);
    let info = header + offset_of!(elf::SectionHeader64<LittleEndian>, sh_info);
    let need = section.sh_offset as usize;
    let aux = need + size_of::<elf::Verneed<LittleEndian>>();
    let next = aux + offset_of!(elf::Vernaux<LittleEndian>, vna_next);
    let stride = size_of::<elf::Vernaux<LittleEndian>>();
    // One Verneed with two Vernaux entries. Even a permissive pin must not
    // turn an incomplete parse into a successful audit.
    for (offset, value) in [
        (size, (section.sh_size as usize - stride) as u8), // missing last auxiliary
        (size, 0),                                         // missing need
        (info, 2),                                         // missing second need
        (need + offset_of!(elf::Verneed<LittleEndian>, vn_next), 16),
        (need + offset_of!(elf::Verneed<LittleEndian>, vn_cnt), 1),
        (next, 0),           // premature end
        (next + stride, 16), // unterminated auxiliary chain
    ] {
        let mut broken = bytes.clone();
        broken[offset] = value;
        fs::write(&file, broken).unwrap();
        let (ok, text, err) = audit(pin, &file);
        assert!(
            !ok && err.contains("ELF version need"),
            "{offset}: {text}{err}"
        );
    }
}

fn recursive_versions(root: &Path, input: &Path, ok: bool) -> serde_json::Value {
    let out = Command::new(cargo_portable_bin())
        .current_dir(root.parent().unwrap())
        .args([
            "audit",
            "--recursive",
            "--json",
            "--target",
            "x86_64-unknown-linux-gnu.2.17",
            "--sysroot",
        ])
        .arg(root)
        .arg(input)
        .output()
        .unwrap();
    let mut reports: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.success(), ok, "{reports:?}");
    assert_eq!(reports[0]["ok"], ok);
    reports.remove(0)
}

#[test]
fn audit_recursive_input_soname_cycle() {
    use serde_json::json;
    let dir = TempDir::new("audit-input-cycle");
    let host = dir.path();
    let Some(build) = elf_builder(host) else {
        return;
    };
    let root = host.join("root");
    fs::create_dir_all(root.join("lib")).unwrap();
    let provider = |output: &str, version: &str, deps: &[&str]| {
        fs::write(
            host.join("versions"),
            format!("{version} {{ global: foo; }};"),
        )
        .unwrap();
        let mut args = vec!["-shared", "-soname", "a.so", "--version-script=versions"];
        args.extend_from_slice(deps);
        build("x86_64", output, "int foo;", &args);
    };
    provider("root/lib/a.so", "V2", &[]);
    build(
        "x86_64",
        "root/lib/b.so",
        "extern int foo; int get(void) { return foo; }",
        &["-shared", "-soname", "b.so", "root/lib/a.so"],
    );
    // b.so binds back to the input by SONAME, not to the link-time a.so.
    provider("root/lib/old.so", "V1", &["root/lib/b.so"]);
    let staged = recursive_versions(&root, Path::new("root/lib/old.so"), false);
    let failure = &staged["dependencies"][1];
    assert_eq!(failure["chain"], json!(["root/lib/old.so", "b.so", "a.so"]));
    assert_eq!(failure["path"], "/lib/old.so");
    assert_eq!(failure["errors"][0], "/lib/old.so: version `V2` not found");

    provider("a.so", "V2", &["root/lib/b.so"]);
    for input in [PathBuf::from("a.so"), host.join("a.so")] {
        let report = recursive_versions(&root, &input, true);
        let deps = report["dependencies"].as_array().unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0]["chain"], json!([input, "b.so"]));
        assert_eq!(deps[0]["path"], "/lib/b.so");
    }
}

#[test]
fn audit_recursive_first_loaded_soname() {
    use serde_json::json;
    let dir = TempDir::new("audit-soname");
    let root = dir.path();
    let Some(build) = elf_builder(root) else {
        return;
    };
    fs::create_dir(root.join("lib")).unwrap();
    fs::create_dir(root.join("vendor")).unwrap();
    let app = root.join("app.so");
    let vendor = root.join("vendor/first.so");
    let system = root.join("lib/libcodec.so.1");
    // Link against an absolute name, then replace it with a DSO advertising
    // the SONAME that the bridge requests later.
    build(
        "x86_64",
        "vendor/first.so",
        "int first;",
        &["-shared", "-soname", "/vendor/first.so"],
    );
    let codec = |version: &str| {
        fs::write(
            root.join("versions"),
            format!("{version} {{ global: codec; }};"),
        )
        .unwrap();
        build(
            "x86_64",
            "lib/libcodec.so.1",
            "int codec;",
            &[
                "-shared",
                "-soname",
                "libcodec.so.1",
                "--version-script=versions",
            ],
        );
    };
    codec("CODEC_2");
    let good = fs::read(&system).unwrap();
    build(
        "x86_64",
        "lib/bridge.so",
        "extern int codec; int f(void) { return codec; }",
        &["-shared", "-soname", "bridge.so", "lib/libcodec.so.1"],
    );
    build(
        "x86_64",
        "app.so",
        "int app;",
        &["-shared", "vendor/first.so", "lib/bridge.so"],
    );
    codec("CODEC_1");
    let old = fs::read(&system).unwrap();
    fs::write(&vendor, &old).unwrap();
    fs::write(&system, &good).unwrap();
    let failed = recursive_versions(root, &app, false);
    let failure = &failed["dependencies"][2];
    assert_eq!(failure["chain"], json!([app, "bridge.so", "libcodec.so.1"]));
    assert_eq!(failure["path"], "/vendor/first.so");
    assert!(failure["errors"][0].as_str().unwrap().contains("CODEC_2"));

    fs::write(&vendor, &good).unwrap();
    fs::write(&system, &old).unwrap();
    assert_eq!(
        recursive_versions(root, &app, true)["dependencies"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // The unused candidate's children must not enter the active graph.
    build("x86_64", "unused.so", "int unused;", &["-shared"]);
    build(
        "x86_64",
        "lib/libcodec.so.1",
        "int codec;",
        &["-shared", "-soname", "libcodec.so.1", "unused.so"],
    );
    fs::remove_file(root.join("unused.so")).unwrap();
    recursive_versions(root, &app, true);
    fs::remove_file(system).unwrap();
    recursive_versions(root, &app, true);

    // Both the unused codec and the live plugin request extra.so. Only the
    // plugin's RUNPATH may choose it, in either direction.
    for dir in ["unused", "active"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    build(
        "x86_64",
        "unused/extra.so",
        "int extra;",
        &["-shared", "-soname", "extra.so"],
    );
    for (name, dir) in [("libcodec.so.1", "/unused"), ("plugin.so", "/active")] {
        build(
            "x86_64",
            &format!("lib/{name}"),
            "int unused;",
            &["-shared", "-soname", name, "-rpath", dir, "unused/extra.so"],
        );
    }
    build(
        "x86_64",
        "lib/bridge.so",
        "int bridge;",
        &[
            "-shared",
            "-soname",
            "bridge.so",
            "lib/libcodec.so.1",
            "lib/plugin.so",
        ],
    );
    let failed = recursive_versions(root, &app, false);
    assert_eq!(
        failed["dependencies"][3]["chain"],
        json!([app, "bridge.so", "plugin.so", "extra.so"])
    );
    fs::rename(root.join("unused/extra.so"), root.join("active/extra.so")).unwrap();
    assert_eq!(
        recursive_versions(root, &app, true)["dependencies"][3]["path"],
        "/active/extra.so"
    );
}

#[test]
fn audit_recursive_origin_is_per_consumer() {
    use serde_json::json;
    let dir = TempDir::new("audit-origin");
    let root = dir.path();
    let Some(build) = elf_builder(root) else {
        return;
    };
    let app = root.join("app.so");
    for dir in ["a", "b"] {
        fs::create_dir(root.join(dir)).unwrap();
        build(
            "x86_64",
            &format!("{dir}/codec.so"),
            "int codec;",
            &["-shared", "-soname", "$ORIGIN/codec.so"],
        );
        build(
            "x86_64",
            &format!("{dir}/plugin.so"),
            "int plugin;",
            &[
                "-shared",
                "-soname",
                &format!("/{dir}/plugin.so"),
                &format!("{dir}/codec.so"),
            ],
        );
    }
    build(
        "x86_64",
        "app.so",
        "int app;",
        &["-shared", "a/plugin.so", "b/plugin.so"],
    );
    let report = recursive_versions(root, &app, true);
    assert_eq!(report["dependencies"][2]["path"], "/a/codec.so");
    assert_eq!(report["dependencies"][3]["path"], "/b/codec.so");
    fs::remove_file(root.join("b/codec.so")).unwrap();
    let failed = recursive_versions(root, &app, false);
    assert_eq!(
        failed["dependencies"][3]["chain"],
        json!([app, "/b/plugin.so", "$ORIGIN/codec.so"])
    );
}

#[test]
fn audit_recursive_literal_dollar() {
    let dir = TempDir::new("audit-dollar");
    let root = dir.path();
    let Some(build) = elf_builder(root) else {
        return;
    };
    fs::create_dir(root.join("build$")).unwrap();
    build(
        "x86_64",
        "build$/one.so",
        "int one;",
        &["-shared", "-soname", "one.so"],
    );
    build(
        "x86_64",
        "build$/two.so",
        "int two;",
        &["-shared", "-soname", "/build$/two.so"],
    );
    build(
        "x86_64",
        "app.so",
        "int app;",
        &[
            "-shared",
            "-rpath",
            "/build$",
            "build$/one.so",
            "build$/two.so",
        ],
    );
    let report = recursive_versions(root, &root.join("app.so"), true);
    assert_eq!(report["dependencies"][0]["path"], "/build$/one.so");
    assert_eq!(report["dependencies"][1]["path"], "/build$/two.so");
}

#[test]
fn audit_recursive_provider_versions() {
    use serde_json::json;

    let dir = TempDir::new("audit-providers");
    let root = dir.path();
    let Some(build) = elf_builder(root) else {
        return;
    };
    fs::create_dir(root.join("lib")).unwrap();
    fs::create_dir(root.join("vendor")).unwrap();
    let provider = root.join("lib/libcodec.so.1");
    let bridge = root.join("lib/bridge.so");
    let app = root.join("app.so");
    let codec = |versions: &str| {
        fs::write(root.join("versions"), versions).unwrap();
        build(
            "x86_64",
            "lib/libcodec.so.1",
            "int old, recent;",
            &[
                "-shared",
                "-soname",
                "libcodec.so.1",
                "--version-script=versions",
            ],
        );
    };
    codec("CODEC_1 { global: old; }; CODEC_2 { global: recent; };");
    build(
        "x86_64",
        "lib/bridge.so",
        "extern __attribute__((weak)) int recent; int f(void) { return &recent ? recent : 0; }",
        &[
            "-shared",
            "-soname",
            "bridge.so",
            "-rpath",
            "/lib:/lib/libcodec.so.1",
            "lib/libcodec.so.1",
        ],
    );
    // The first edge only needs CODEC_1. The second consumer needs CODEC_2.
    build(
        "x86_64",
        "app.so",
        "extern int old; int g(void) { return old; }",
        &[
            "-shared",
            "-rpath",
            "/vendor:/lib",
            "lib/libcodec.so.1",
            "lib/bridge.so",
        ],
    );
    let run = |input: &Path, ok: bool| recursive_versions(root, input, ok);
    let fails_with = |input: &Path, message: &str| {
        let report = run(input, false);
        let error = report["errors"][0].as_str().unwrap();
        assert!(error.contains(message), "expected {message:?} in {error:?}");
        report
    };
    let mut bytes = fs::read(&bridge).unwrap();
    let flags = version_flags_offset(&goblin::elf::Elf::parse(&bytes).unwrap(), "CODEC_2");
    bytes[flags] = 0;
    fs::write(&bridge, &bytes).unwrap();
    let good = fs::read(&provider).unwrap();
    assert_eq!(run(&app, true)["dependencies"].as_array().unwrap().len(), 2);

    // The loader compares the hash as well as the version string.
    let mut bad_hash = bytes.clone();
    bad_hash[flags - std::mem::offset_of!(elf::Vernaux<LittleEndian>, vna_flags)] ^= 1;
    fs::write(&bridge, bad_hash).unwrap();
    fails_with(&bridge, "CODEC_2");
    fs::write(&bridge, &bytes).unwrap();

    let shadow = root.join("vendor/libcodec.so.1");
    for broken in [b"broken".as_slice(), &good[..45]] {
        fs::write(&shadow, broken).unwrap();
        let report = fails_with(&app, "truncated ELF");
        assert_eq!(report["dependencies"][0]["path"], "/vendor/libcodec.so.1");
    }
    for (offset, value) in [
        (5, 2),
        (6, 2),
        (7, elf::ELFOSABI_FREEBSD),
        (8, 9),
        (16, elf::ET_EXEC as u8),
    ] {
        let mut invalid = good.clone();
        invalid[offset] = value;
        fs::write(&shadow, invalid).unwrap();
        assert_eq!(
            run(&app, false)["dependencies"][0]["path"],
            "/vendor/libcodec.so.1"
        );
    }
    let mut wrong_arch = good.clone();
    wrong_arch[18..20].copy_from_slice(&elf::EM_AARCH64.to_le_bytes());
    fs::write(&shadow, &wrong_arch).unwrap();
    run(&app, true);
    #[cfg(unix)]
    {
        fs::remove_file(&provider).unwrap();
        std::os::unix::fs::symlink("libcodec.so.1", &provider).unwrap();
        let report = fails_with(
            &app,
            "too many levels of symbolic links: /lib/libcodec.so.1",
        );
        assert_eq!(report["dependencies"][0]["path"], "/lib/libcodec.so.1");
        fs::remove_file(&provider).unwrap();
        fs::write(&provider, &good).unwrap();
    }
    // glibc checks the machine before it needs anything beyond the header.
    let shoff = goblin::elf::Elf::parse(&good).unwrap().header.e_shoff as usize;
    fs::write(&shadow, &wrong_arch[..shoff]).unwrap();
    run(&app, true);
    fs::write(&shadow, &wrong_arch[..45]).unwrap();
    run(&app, false);
    fs::remove_file(shadow).unwrap();

    codec("CODEC_1 { global: old; }; CODEC_3 { global: recent; };");
    let report = fails_with(
        &app,
        "bridge.so -> libcodec.so.1: /lib/libcodec.so.1: version `CODEC_2` not found",
    );
    let failure = &report["dependencies"][2];
    assert_eq!(failure["chain"], json!([app, "bridge.so", "libcodec.so.1"]));
    assert_eq!(failure["path"], "/lib/libcodec.so.1");
    run(&bridge, false);

    // Keep the foreign candidate's architecture diagnostic, but do not
    // validate its imports against libraries loaded by the application.
    let mut foreign = bytes.clone();
    foreign[18..20].copy_from_slice(&elf::EM_AARCH64.to_le_bytes());
    fs::write(&bridge, foreign).unwrap();
    let rejected = fails_with(&app, "aarch64");
    assert_eq!(rejected["errors"].as_array().unwrap().len(), 1);
    fs::write(&bridge, &bytes).unwrap();

    let bad = fs::read(&provider).unwrap();
    // Keep all mapped bytes intact but end the advertised file range just
    // before DT_VERDEF. The loader continues until DT_NULL.
    let parsed = goblin::elf::Elf::parse(&bad).unwrap();
    let ph = parsed
        .program_headers
        .iter()
        .position(|p| p.p_type == elf::PT_DYNAMIC)
        .unwrap();
    let start = parsed.header.e_phoff as usize + ph * parsed.header.e_phentsize as usize;
    let size = start + std::mem::offset_of!(elf::ProgramHeader64<LittleEndian>, p_filesz);
    let count = parsed
        .dynamic
        .unwrap()
        .dyns
        .iter()
        .position(|d| d.d_tag == goblin::elf::dynamic::DT_VERDEF)
        .unwrap();
    let mut short = bad.clone();
    short[size..size + 8].copy_from_slice(&(count as u64 * 16).to_le_bytes());

    // Hide the definitions only in the detached copy that Goblin reads.
    let mut detached = detach_dynamic(&bad);
    for entry in detached[bad.len()..].as_chunks_mut::<16>().0 {
        let tag = u64::from_le_bytes(entry[..8].try_into().unwrap());
        if matches!(
            tag,
            goblin::elf::dynamic::DT_VERDEF | goblin::elf::dynamic::DT_VERDEFNUM
        ) {
            entry[..8].copy_from_slice(&goblin::elf::dynamic::DT_BIND_NOW.to_le_bytes());
        }
    }
    for invalid in [short, detached] {
        fs::write(&provider, invalid).unwrap();
        fails_with(&bridge, "PT_DYNAMIC");
    }
    fs::write(&provider, &bad).unwrap();
    fs::write(&bridge, detach_dynamic(&bytes)).unwrap();
    fails_with(&bridge, "PT_DYNAMIC");

    // vn_file may name the loaded filename rather than the DT_NEEDED string.
    let elf = goblin::elf::Elf::parse(&bytes).unwrap();
    let section = |kind| {
        elf.section_headers
            .iter()
            .find(|s| s.sh_type == kind)
            .unwrap()
    };
    let needs = section(elf::SHT_GNU_VERNEED);
    let strings = &elf.section_headers[needs.sh_link as usize];
    let path = b"/lib/libcodec.so.1\0";
    let index = bytes[strings.file_range().unwrap()]
        .windows(path.len())
        .position(|s| s == path)
        .unwrap();
    let file = needs.sh_offset as usize + std::mem::offset_of!(elf::Verneed<LittleEndian>, vn_file);
    let mut alias = bytes.clone();
    alias[file..file + 4].copy_from_slice(&(index as u32).to_le_bytes());
    fs::write(&bridge, &alias).unwrap();
    assert_eq!(run(&app, false)["errors"], report["errors"]);
    let direct = run(&bridge, false);
    let deps = direct["dependencies"].as_array().unwrap();
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0]["chain"], json!([bridge, "libcodec.so.1"]));
    assert_eq!(deps[0]["path"], "/lib/libcodec.so.1");
    assert_eq!(deps[0]["ok"], false);
    assert!(deps[0]["errors"][0].as_str().unwrap().contains("CODEC_2"));

    // The app loads the absolute path first, but the bridge's DT_NEEDED
    // still names the SONAME. Its failure must retain that spelling.
    build(
        "x86_64",
        "absolute.so",
        "int codec;",
        &["-shared", "-soname", "/lib/libcodec.so.1"],
    );
    build(
        "x86_64",
        "other.so",
        "int app;",
        &["-shared", "absolute.so", "lib/bridge.so"],
    );
    let other = root.join("other.so");
    let transitive = run(&other, false);
    let deps = transitive["dependencies"].as_array().unwrap();
    assert_eq!(deps.len(), 3);
    assert_eq!(deps[0]["chain"], json!([other, "/lib/libcodec.so.1"]));
    assert_eq!(deps[0]["ok"], true);
    assert_eq!(
        deps[2]["chain"],
        json!([other, "bridge.so", "libcodec.so.1"])
    );
    assert_eq!(deps[2]["path"], "/lib/libcodec.so.1");
    assert_eq!(deps[2]["ok"], false);

    fs::write(&provider, &good).unwrap();
    run(&app, true);
    alias[file..file + 4].copy_from_slice(&((index + 1) as u32).to_le_bytes());
    fs::write(&bridge, alias).unwrap();
    fails_with(&app, "lib/libcodec.so.1");

    // Strip ELF64 section headers from both sides of the failing edge.
    let sectionless = |mut data: Vec<u8>| {
        data[40..48].fill(0); // e_shoff
        data[58..64].fill(0); // e_shentsize, e_shnum, e_shstrndx
        data
    };
    let mut no_dynamic = sectionless(bad.clone());
    no_dynamic[start..start + 4].copy_from_slice(&elf::PT_NULL.to_le_bytes());
    fs::write(&provider, no_dynamic).unwrap();
    fails_with(&app, "/lib/libcodec.so.1: invalid or truncated ELF library");
    fs::write(&provider, sectionless(bad)).unwrap();
    fs::write(&bridge, sectionless(bytes.clone())).unwrap();
    fails_with(&app, "CODEC_2");
    bytes[flags] = elf::VER_FLG_WEAK as u8;
    fs::write(&bridge, sectionless(bytes)).unwrap();
    run(&app, true);
    build(
        "x86_64",
        "lib/libcodec.so.1",
        "int old, recent;",
        &["-shared", "-soname", "libcodec.so.1"],
    );
    run(&app, true);
}

#[cfg(unix)]
#[test]
fn audit_recursive_elf() {
    use serde_json::{Value, json};
    use std::os::unix::fs::symlink;

    let pin = "aarch64-unknown-linux-gnu.2.17";
    let newer = "aarch64-unknown-linux-gnu.2.34";
    let dir = TempDir::new("audit-recursive");
    let host = dir.path();
    let Some(build_for) = elf_builder(host) else {
        return;
    };
    let root = host.join("root");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::create_dir_all(root.join("private")).unwrap();
    let build = |output: &str, src: &str, args: &[&str]| build_for("aarch64", output, src, args);
    fs::write(
        host.join("versions"),
        "GLIBC_2.17 { global: old*; }; GLIBC_2.34 { global: recent*; };",
    )
    .unwrap();
    let leaf = "int recent(void) { return 1; }";
    build(
        "root/private/libleaf.so",
        leaf,
        &[
            "-shared",
            "-soname",
            "libleaf.so",
            "--version-script=versions",
        ],
    );
    build(
        "root/private/libbridge.so",
        "extern int recent(void); int old(void) { return recent(); }",
        &[
            "-shared",
            "-soname",
            "libbridge.so",
            "--version-script=versions",
            "root/private/libleaf.so",
        ],
    );
    // Close a cycle, and put compatible decoys on the host search path.
    build(
        "root/private/libleaf.so",
        leaf,
        &[
            "-shared",
            "-soname",
            "libleaf.so",
            "--version-script=versions",
            "root/private/libbridge.so",
        ],
    );
    build("libbridge.so", "int old(void) { return 0; }", &["-shared"]);
    fs::copy(host.join("libbridge.so"), host.join("libleaf.so")).unwrap();
    let app = root.join("bin/app");
    let interp = "--dynamic-linker=/lib/ld-linux-aarch64.so.1";
    let link = |tags: &str| {
        build(
            "root/bin/app",
            "extern int old(void); int _start(void) { return old(); }",
            &[
                interp,
                tags,
                "-rpath",
                "${ORIGIN}/../private",
                "root/private/libbridge.so",
            ],
        )
    };
    let run = |target: &str, json: bool| {
        let mut cmd = Command::new(cargo_portable_bin());
        cmd.env("LD_LIBRARY_PATH", host)
            .current_dir(host)
            .args([
                "portable",
                "audit",
                "--recursive",
                "--target",
                target,
                "--sysroot",
            ])
            .arg(&root);
        if json {
            cmd.arg("--json");
        }
        cmd.arg(&app).output().unwrap()
    };
    let entry = "int _start(void) { return 0; }";
    for flags in [vec![], vec!["-pie"]] {
        build("root/bin/app", entry, &flags);
        assert!(audit(pin, &app).0, "static {flags:?}");
        assert!(run(pin, false).status.success(), "static {flags:?}");
        let mut dynamic = flags;
        dynamic.push("libbridge.so");
        build(
            "root/bin/app",
            "extern int old(void); int _start(void) { return old(); }",
            &dynamic,
        );
        let (ok, _, stderr) = audit(pin, &app);
        assert!(!ok && stderr.contains("interpreter is missing"), "{stderr}");
    }
    build("root/bin/app", entry, &["-shared"]);
    assert!(run(pin, false).status.success());

    // A DT_NEEDED match in RUNPATH must not stand in for the exact PT_INTERP path.
    let name = "ld-linux-aarch64.so.1";
    build(
        "root/private/ld-linux-aarch64.so.1",
        leaf,
        &["-shared", "-soname", name],
    );
    build(
        "root/bin/app",
        entry,
        &[
            interp,
            "-rpath",
            "$ORIGIN/../private",
            "root/private/ld-linux-aarch64.so.1",
        ],
    );
    let out = run(pin, true);
    assert!(!out.status.success());
    let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reports[0]["dependencies"][0]["ok"], true);
    assert!(
        reports[0]["errors"][0]
            .as_str()
            .unwrap()
            .contains("/lib/ld-linux-aarch64.so.1")
    );

    fs::create_dir_all(root.join("usr/loaders")).unwrap();
    symlink("/usr/loaders", root.join("lib")).unwrap();
    let loader = root.join("usr/loaders").join(name);
    for dest in [
        host.join("libbridge.so"),
        "../../../libbridge.so".into(),
        name.into(),
    ] {
        symlink(dest, &loader).unwrap();
        let out = run(pin, false);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("/lib/ld-linux-aarch64.so.1"));
        fs::remove_file(&loader).unwrap();
    }
    symlink("../../private/loader", &loader).unwrap();
    let real = root.join("private/loader");
    assert!(!run(pin, false).status.success());
    fs::write(&real, "not ELF").unwrap();
    assert!(!run(pin, false).status.success());
    for (arch, expected) in [("x86_64", "x86_64"), ("i686", "ELF32")] {
        build_for(arch, "root/private/loader", entry, &["-shared"]);
        if arch == "i686" {
            // Isolate the class mismatch from the machine check.
            let mut bytes = fs::read(&real).unwrap();
            bytes[18..20].copy_from_slice(&elf::EM_AARCH64.to_le_bytes());
            fs::write(&real, bytes).unwrap();
        }
        let out = run(pin, false);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(expected));
    }
    build("root/private/loader", entry, &["-shared"]);
    assert!(run(pin, false).status.success());

    let custom = root.join("private/custom");
    symlink("loader", &custom).unwrap();
    build("root/bin/app", entry, &["--dynamic-linker=/private/custom"]);
    let out = run(pin, true);
    let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success());
    assert_eq!(reports[0]["errors"].as_array().unwrap().len(), 1);
    assert!(
        reports[0]["errors"][0]
            .as_str()
            .unwrap()
            .contains("expected /lib/")
    );
    fs::remove_file(custom).unwrap();
    let out = run(pin, false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("expected /lib/")
            && stderr.contains("/private/custom: not found in sysroot")
    );

    link("--disable-new-dtags");
    assert!(audit(pin, &app).0);
    let out = run(pin, true);
    assert!(!out.status.success());
    let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = &reports[0];
    assert_eq!(report["min_glibc"], "2.17");
    assert_eq!(report["ok"], false);
    let deps = report["dependencies"].as_array().unwrap();
    assert_eq!(deps.len(), 2);
    assert_eq!(deps[0]["min_glibc"], "2.34");
    assert_eq!(deps[0]["ok"], false);
    assert_eq!(deps[1]["needed"], json!(["libbridge.so"]));
    assert!(String::from_utf8_lossy(&run(pin, false).stderr).contains("recent@GLIBC_2.34"));
    assert!(run(newer, false).status.success());

    // RUNPATH finds the bridge but cannot find its child. The audit ignores
    // both host search paths and the staged loader configuration.
    fs::create_dir_all(root.join("etc")).unwrap();
    fs::write(root.join("etc/ld.so.conf"), "/private\n").unwrap();
    link("--enable-new-dtags");
    let out = run(newer, true);
    assert!(!out.status.success());
    let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
    let missing = &reports[0]["dependencies"][1];
    assert_eq!(missing["chain"], json!([app, "libbridge.so", "libleaf.so"]));
    assert!(missing["path"].is_null());
    assert!(
        String::from_utf8_lossy(&run(newer, false).stderr)
            .contains("app -> libbridge.so -> libleaf.so: not found")
    );

    let lib = root.join("usr/lib/aarch64-linux-gnu");
    fs::create_dir_all(&lib).unwrap();
    let alias = lib.join("libleaf.so");
    for escape in [
        host.join("libleaf.so"),
        PathBuf::from("../../../../libleaf.so"),
    ] {
        symlink(escape, &alias).unwrap();
        assert!(!run(newer, false).status.success());
        fs::remove_file(&alias).unwrap();
    }
    symlink("/private/libleaf.so", &alias).unwrap();
    let out = run(newer, true);
    assert!(out.status.success());
    let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        reports[0]["dependencies"][1]["path"],
        "/usr/lib/aarch64-linux-gnu/libleaf.so"
    );
    let mut bytes = fs::read(root.join("private/libleaf.so")).unwrap();
    bytes[18..20].copy_from_slice(&elf::EM_X86_64.to_le_bytes());
    fs::write(root.join("private/libleaf.so"), bytes).unwrap();
    let out = run(newer, false);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("libbridge.so -> libleaf.so: the file is x86_64")
    );

    // An absolute DT_NEEDED must not bypass the root even if that exact
    // file exists on the host. Only its staged counterpart can satisfy it.
    let absolute = host.join("libbridge.so");
    build(
        "root/bin/app",
        "extern int old(void); int _start(void) { return old(); }",
        &[interp, absolute.to_str().unwrap()],
    );
    let out = run(pin, true);
    assert!(!out.status.success());
    let reports: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reports[0]["needed"], json!([absolute]));
    let staged = root.join(absolute.strip_prefix("/").unwrap());
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    fs::copy(absolute, staged).unwrap();
    assert!(run(pin, false).status.success());
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn audit_elf_runtime_versions_and_search_paths() {
    use serde_json::{Value, json};

    if Command::new("g++").arg("--version").output().is_err() {
        eprintln!("skipping ELF runtime audit: g++ is not installed");
        return;
    }
    let dir = TempDir::new("audit-runtime");
    let src = dir.path().join("throw.cpp");
    fs::write(
        &src,
        "#include <stdexcept>\nint main() { throw std::runtime_error(\"test\"); }",
    )
    .unwrap();
    let build = |name: &str, dtags: &str, paths: &str| {
        let bin = dir.path().join(name);
        assert!(
            Command::new("g++")
                .arg(&src)
                .arg(format!("-Wl,--{dtags}-new-dtags,-rpath,{paths}"))
                .arg("-o")
                .arg(&bin)
                .status()
                .unwrap()
                .success()
        );
        bin
    };
    let old = build("old", "disable", "$ORIGIN/lib:/build/lib");
    let new = build("new", "enable", "relative::/opt/lib");
    let clean = build("clean", "enable", "$ORIGIN/../lib:relative");
    let run = |args: &[&str], files: &[&Path]| {
        Command::new(cargo_portable_bin())
            .args(["portable", "audit"])
            .args(args)
            .args(files)
            .output()
            .unwrap()
    };
    let out = run(&[], &[&old]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    for name in ["GLIBCXX_", "CXXABI_", "GCC_", "$ORIGIN/lib:/build/lib"] {
        assert!(text.contains(name), "{text}");
    }
    let flags = ["--json", "--deny-absolute-rpath"];
    assert!(run(&flags, &[&clean]).status.success());
    let out = run(&flags, &[&old, &src, &new, &clean]);
    assert_eq!(out.status.code(), Some(1));
    let reports: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reports.len(), 4);
    assert_eq!(reports[0]["rpath"], json!(["$ORIGIN/lib", "/build/lib"]));
    assert_eq!(reports[0]["runpath"], json!([]));
    assert_eq!(
        reports[0]["errors"],
        json!(["absolute RPATH entry: /build/lib"])
    );
    assert_eq!(reports[1]["file"], json!(src));
    assert_eq!(reports[1]["ok"], false);
    assert_eq!(reports[2]["runpath"], json!(["relative", "", "/opt/lib"]));
    assert_eq!(
        reports[2]["errors"],
        json!(["absolute RUNPATH entry: /opt/lib"])
    );
    let report = &reports[3];
    assert_eq!(report["ok"], true);
    assert_eq!(report["format"], "elf");
    assert_eq!(report["errors"], json!([]));
    let requirements = report["requirements"].as_array().unwrap();
    for (prefix, library) in [
        ("GLIBCXX_", "libstdc++.so.6"),
        ("CXXABI_", "libstdc++.so.6"),
        ("GCC_", "libgcc_s.so.1"),
    ] {
        assert!(
            requirements
                .iter()
                .any(|r| r["name"].as_str().unwrap().starts_with(prefix)
                    && r["library"] == library
                    && !r["symbols"].as_array().unwrap().is_empty()),
            "{report}"
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[test]
fn doctests_use_the_pinned_linker_and_invocation_config() {
    let tmp = TempDir::new("doctest");
    let dir = tmp.path();
    fs::create_dir(dir.join(".cargo")).unwrap();
    fs::create_dir_all(dir.join("nested/.cargo")).unwrap();
    fs::create_dir(dir.join("nested/src")).unwrap();
    fs::write(dir.join(".cargo/config.toml"), "include=['release.toml']\n").unwrap();
    fs::write(
        dir.join(".cargo/release.toml"),
        "[build]\nrustflags=['--cfg','production']\nrustdocflags=['--cfg','docs_enabled']\n\
         [target.x86_64-unknown-linux-gnu]\nlinker='unused-linker'\n",
    )
    .unwrap();
    fs::write(
        dir.join("nested/.cargo/config.toml"),
        "[build]\nrustflags=['--cfg','preview']\n",
    )
    .unwrap();
    fs::write(
        dir.join("nested/Cargo.toml"),
        "[workspace]\n[package]\nname='meter'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(dir.join("nested/src/lib.rs"), r#"
#![allow(unexpected_cfgs)]
#[cfg(all(not(doc), any(not(production), not(from_cli), not(from_env), preview)))]
compile_error!("wrong config");
#[cfg(all(doc, not(docs_enabled)))]
compile_error!("lost rustdoc flags");
/// ```
/// std::fs::copy(std::env::current_exe().unwrap(), std::env::var_os("SAVE_TEST").unwrap()).unwrap();
/// ```
pub fn example() {}
"#).unwrap();
    let spec = "x86_64-unknown-linux-gnu.2.17";
    let saved = dir.join("doctest");
    let out = Command::new(cargo_portable_bin())
        .current_dir(dir)
        .args([
            "test",
            "--target",
            spec,
            "--doc",
            "--config",
            "build.rustflags=['--cfg','from_cli']",
            "--manifest-path",
            "nested/Cargo.toml",
        ])
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTDOCFLAGS")
        .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
        .env("CARGO_BUILD_RUSTFLAGS", "--cfg from_env")
        .env("SAVE_TEST", &saved)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .matches("overriding the configured linker for x86_64-unknown-linux-gnu")
            .count(),
        1,
        "{stderr}"
    );
    let (ok, stdout, stderr) = audit(spec, &saved);
    assert!(ok, "{stdout}{stderr}");
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
fn host_build_scripts_keep_the_host_linker() {
    // gettid is available to modern hosts, but not in the 2.17 sysroot.
    let glibc = Command::new("getconf")
        .arg("GNU_LIBC_VERSION")
        .output()
        .unwrap();
    if String::from_utf8_lossy(&glibc.stdout).trim() < "glibc 2.30" {
        return;
    }
    let tmp = TempDir::new("host-linker");
    let dir = tmp.path();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\n[package]\nname='host-linker'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(
        dir.join("build.rs"),
        r#"
        unsafe extern "C" { fn gettid() -> i32; }
        fn main() {
            assert!(unsafe { gettid() } > 0);
        }
    "#,
    )
    .unwrap();
    let arm = "aarch64-unknown-linux-gnu";
    for args in [
        &["build", "--config", "net.offline=true"][..],
        &["test", "--no-run", "--target", arm],
    ] {
        if args.contains(&arm) && !target_installed(arm) {
            continue;
        }
        let out = Command::new(cargo_portable_bin())
            .current_dir(dir)
            .args(args)
            .args(["--target", "x86_64-unknown-linux-gnu.2.17"])
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTDOCFLAGS")
            .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
fn multi_target_build_keys_script_outputs_by_linker() {
    let arm = "aarch64-unknown-linux-gnu";
    let x86 = "x86_64-unknown-linux-gnu";
    if !target_installed(arm) || !target_installed(x86) {
        return;
    }
    let dir = TempDir::new("multi-pin");
    if dir.path().as_os_str().as_encoded_bytes().contains(&b' ') {
        return; // Target rustflags cannot encode this linker path.
    }
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::create_dir(dir.path().join(".cargo")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\n[package]\nname='pins'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        dir.path().join(".cargo/config.toml"),
        "[build]\nrustflags=['--cfg','fallback']\n[target.aarch64-unknown-linux-gnu]\nrustflags=['--cfg','arm_only']\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/main.rs"),
        r#"#[cfg(target_arch="aarch64")]
           const _: () = assert!(cfg!(arm_only) && cfg!(extra) && !cfg!(fallback));
           #[cfg(target_arch="x86_64")]
           const _: () = assert!(cfg!(fallback) && !cfg!(arm_only) && !cfg!(extra));
           fn main() {}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }",
    )
    .unwrap();
    let build = |pin: &str| {
        let out = Command::new(cargo_portable_bin())
            .current_dir(dir.path())
            .args(["build", "--message-format=json", "--target", x86])
            .arg(format!("--target={arm}.{pin}"))
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("CARGO_BUILD_RUSTFLAGS")
            .env_remove("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env(
                "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
                "--cfg extra",
            )
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let messages: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&out.stdout)
            .into_iter()
            .map(Result::unwrap)
            .collect();
        let script_dir = |triple: &str| {
            messages
                .iter()
                .filter_map(|m| m["out_dir"].as_str())
                .map(PathBuf::from)
                .find(|p| p.iter().any(|part| part == triple))
                .unwrap()
        };
        (script_dir(arm), script_dir(x86))
    };
    let old = build("2.34");
    let new = build("2.17");
    assert_ne!(old.0, new.0);
    assert_eq!(old.1, new.1);
    assert_eq!(old, build("2.34"));
}

#[test]
fn isolated_build_audits_only_reported_artifacts_even_when_fresh() {
    let triple = "x86_64-unknown-linux-gnu";
    if !target_installed(triple) {
        return;
    }
    let dir = TempDir::new("isolated");
    let external = Command::new(cargo_portable_bin())
        .current_dir(dir.path())
        .args([
            "build",
            "--target",
            triple,
            "--target-dir=external",
            "--manifest-path",
        ])
        .arg(hello_manifest())
        .env("CARGO_TARGET_DIR", dir.path().join("unused"))
        .output()
        .unwrap();
    assert!(external.status.success(), "{external:?}");
    assert!(!dir.path().join("unused").exists());
    let configured = Command::new(cargo_portable_bin())
        .current_dir(dir.path())
        .args([
            "build",
            "--isolated",
            "--target",
            triple,
            "--config",
            "build.target-dir='artifacts'",
            "--config",
            "build.build-dir='shared'",
            "--manifest-path",
        ])
        .arg(hello_manifest())
        .output()
        .unwrap();
    assert!(configured.status.success(), "{configured:?}");
    assert!(!dir.path().join("shared").exists());
    assert!(
        dir.path()
            .join("artifacts/cargo-portable/isolated")
            .is_dir()
    );
    let build = |pin: &str, success: bool| {
        let spec = format!("{triple}.{pin}");
        let out = Command::new(cargo_portable_bin())
            .args(["build", "--audit", "--isolated", "--target", &spec])
            .args(["--message-format=json", "--manifest-path"])
            .arg(hello_manifest())
            .arg("--target-dir")
            .arg(dir.path())
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .output()
            .unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.success(), success, "{stderr}");
        let messages: Vec<serde_json::Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages.last().unwrap()["success"], true);
        let artifact = messages
            .iter()
            .find(|m| m["reason"] == "compiler-artifact" && m["executable"].is_string())
            .unwrap();
        let path = PathBuf::from(artifact["executable"].as_str().unwrap());
        assert!(path.starts_with(dir.path()));
        assert!(
            stderr.contains(&spec) && stderr.contains("hello"),
            "{stderr}"
        );
        if !success {
            assert_eq!(artifact["fresh"], true);
            assert!(
                stderr.contains("needs glibc 2.34, newer than 2.17"),
                "{stderr}"
            );
            assert!(stderr.contains("@GLIBC_2.34"), "{stderr}");
        }
        (path, stderr)
    };
    let (old, _) = build("2.17", true);
    let original = fs::read(&old).unwrap();
    let (new, _) = build("2.34", true);
    assert_ne!(old, new);
    assert_eq!(fs::read(&old).unwrap(), original);
    fs::write(old.with_file_name("unrelated.so"), b"not an ELF").unwrap();
    assert_eq!(build("2.17", true).0, old);
    // Simulate a stale binary in Cargo's cache without changing its fingerprint.
    // On filesystems or Cargo versions that clone or copy the intermediate
    // binary instead of hard-linking it, replace every copy under the profile
    // directory so a fresh build does not re-uplift the original binary.
    fn replace_copies(dir: &Path, expected: &[u8], replacement: &Path) -> usize {
        let mut replaced = 0;
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                replaced += replace_copies(&path, expected, replacement);
            } else if path
                .metadata()
                .is_ok_and(|m| m.len() == expected.len() as u64)
                && fs::read(&path).is_ok_and(|bytes| bytes == expected)
            {
                fs::copy(replacement, &path).unwrap();
                replaced += 1;
            }
        }
        replaced
    }
    assert!(replace_copies(old.parent().unwrap(), &original, &new) > 0);
    build("2.17", false);

    // The same fresh-artifact path must warn but succeed for an optional excess.
    let Some(link) = elf_builder(dir.path()) else {
        return;
    };
    fs::write(
        dir.path().join("versions"),
        "GLIBC_2.39 { global: recent; };",
    )
    .unwrap();
    link(
        "x86_64",
        "provider.so",
        "int recent;",
        &["-shared", "--version-script=versions"],
    );
    link(
        "x86_64",
        "optional",
        "extern __attribute__((weak)) int recent; int _start(void) { return &recent ? recent : 0; }",
        &[
            "--dynamic-linker=/lib64/ld-linux-x86-64.so.2",
            "provider.so",
        ],
    );
    let optional = dir.path().join("optional");
    let mut bytes = fs::read(&optional).unwrap();
    let elf = goblin::elf::Elf::parse(&bytes).unwrap();
    let flags = version_flags_offset(&elf, "GLIBC_2.39");
    bytes[flags] = goblin::elf::symver::VER_FLG_WEAK as u8;
    fs::write(&optional, bytes).unwrap();
    assert!(replace_copies(old.parent().unwrap(), &fs::read(&new).unwrap(), &optional) > 0);
    let (_, stderr) = build("2.17", true);
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("cargo-portable: warning:")
                && line.contains("optional GLIBC_2.39")
                && line.contains("recent")),
        "{stderr}"
    );
}

#[test]
fn audit_fails_binaries_newer_than_the_glibc_pin() {
    let mut aarch64_bin = None;
    for triple in ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"] {
        if !target_installed(triple) {
            eprintln!("skipping audit for {triple}: rustup target is not installed");
            continue;
        }
        let dir = TempDir::new(&format!("audit-{triple}"));
        let bin = build_hello(
            &format!("{triple}.2.34"),
            dir.path(),
            &[("RUSTFLAGS", "--cfg audit_gettid")],
        );

        let (ok, stdout, stderr) = audit(&format!("{triple}.2.34"), &bin);
        assert!(ok, "{triple}: audit at 2.34 failed:\n{stdout}{stderr}");
        assert!(
            stdout.contains("min glibc:    2.34 (GLIBC_2.34 from libc.so.6)"),
            "{stdout}"
        );

        // 2.34 moved __libc_start_main and the pthread symbols into libc.
        let (ok, stdout, stderr) = audit(&format!("{triple}.2.28"), &bin);
        assert!(!ok, "{triple}: audit at 2.28 passed:\n{stdout}");
        assert!(
            stdout.contains("needs glibc 2.34, newer than 2.28"),
            "{stdout}"
        );
        assert!(
            stdout.contains("    __libc_start_main@GLIBC_2.34 (libc.so.6)\n"),
            "{stdout}"
        );
        assert!(
            stdout.contains("    gettid@GLIBC_2.30 (libc.so.6)\n"),
            "{stdout}"
        );
        assert!(
            !stdout.contains("@GLIBC_2.17 "),
            "lists symbols within the pin:\n{stdout}"
        );
        assert!(stderr.contains("needs a newer glibc than"), "{stderr}");

        // Doctor checks the same version needs before a build, but a prefix
        // can contain libraries the project never uses, so it only warns.
        fs::create_dir(dir.path().join("include")).unwrap();
        fs::create_dir(dir.path().join("lib")).unwrap();
        fs::copy(&bin, dir.path().join("lib/libdemo.so.1")).unwrap();
        for (pin, warning) in [("2.28", true), ("2.34", false)] {
            let out = Command::new(cargo_portable_bin())
                .args([
                    "portable",
                    "doctor",
                    "--project",
                    "--json",
                    &format!("--target={triple}.{pin}"),
                    "--manifest-path",
                ])
                .arg(hello_manifest())
                .arg("--native-prefix")
                .arg(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            let row = report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["check"] == "native-prefix")
                .unwrap();
            assert_eq!(row["level"], if warning { "warning" } else { "ok" });
            assert_eq!(
                row["message"].as_str().unwrap().contains("GLIBC_2.34"),
                warning
            );
        }

        let out = Command::new(cargo_portable_bin())
            .args([
                "portable",
                "audit",
                "--json",
                &format!("--target={triple}.2.28"),
            ])
            .arg(&bin)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let reports: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reports[0]["min_glibc"], "2.34");
        assert_eq!(reports[0]["ok"], false);
        assert!(
            reports[0]["requirements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| {
                    r["name"] == "GLIBC_2.34"
                        && r["symbols"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|s| s == "__libc_start_main")
                })
        );

        match aarch64_bin.take() {
            None => aarch64_bin = Some((bin, dir)),
            Some((arm, _dir)) => {
                let (ok, _, stderr) = audit(&format!("{triple}.2.34"), &arm);
                assert!(!ok, "audit passed an aarch64 binary for {triple}");
                assert!(stderr.contains("the file is aarch64"), "{stderr}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn nested_workspace_cross_build_uses_target_headers_and_prefixed_compiler() {
    use std::os::unix::fs::PermissionsExt;

    let triple = "aarch64-unknown-linux-gnu";
    let target = cargo_portable::Target::parse(triple).unwrap();
    if !target_installed(triple)
        || cargo_portable::Toolchain::detect().unwrap().host == triple
        || cross_sysroot::clang::find(&target).is_err()
    {
        return;
    }
    let tmp = TempDir::new("nested");
    let shadow_bin = tmp.path().join("shadow-bin");
    fs::create_dir_all(&shadow_bin).unwrap();
    let shadow_gcc = shadow_bin.join(format!("{triple}-gcc"));
    fs::write(
        &shadow_gcc,
        "#!/bin/sh\necho \"shadowed cross-gcc ran\" >&2\nexit 42\n",
    )
    .unwrap();
    fs::set_permissions(&shadow_gcc, fs::Permissions::from_mode(0o755)).unwrap();
    let mut paths = vec![shadow_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path_env = std::env::join_paths(paths).unwrap();
    // The outer project's lockfile says nothing about this first build.
    fs::write(tmp.path().join("Cargo.lock"), "version = 4\n").unwrap();
    let dir = tmp.path().join("inner");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\n[package]\nname='inner'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(
        dir.join("probe.c"),
        "#include <features.h>\n_Static_assert(__GLIBC_MINOR__ == 17, \"wrong glibc\");\n",
    )
    .unwrap();
    fs::write(
        dir.join("build.rs"),
        r#"
        fn main() {
            std::env::var("BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu").unwrap();
            // Like configure --host=$TARGET, look up the compiler by name.
            // Like CMake, repeat the include path when linking objects.
            assert!(std::process::Command::new("sh")
                .args(["-ec", "
                    $TARGET-gcc -isystem/usr/include -c probe.c -o probe.o
                    $TARGET-gcc -isystem /usr/include -idirafter src -shared probe.o -o probe.so
                "])
                .status().unwrap().success());
        }
    "#,
    )
    .unwrap();
    let out = Command::new(cargo_portable_bin())
        .args([
            "portable",
            "build",
            "--target",
            &format!("{triple}.2.17"),
            "--manifest-path",
        ])
        .arg(dir.join("Cargo.toml"))
        .env("PATH", &path_env)
        .env("CARGO_TARGET_DIR", tmp.path().join("target"))
        .env_remove("CARGO_PORTABLE_BINDGEN")
        .env_remove("BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bytes = fs::read(dir.join("probe.o")).unwrap();
    let elf = ElfFile64::<Endianness>::parse(&*bytes).unwrap();
    assert_eq!(elf.architecture(), Architecture::Aarch64);
}

#[test]
fn audit_pe_executables() {
    for (triple, arch, runtime) in [
        ("i686-pc-windows-gnu", "x86 (32-bit PE exe", "MSVCRT"),
        ("x86_64-pc-windows-gnu", "x86_64 (64-bit PE exe", "MSVCRT"),
        (
            "aarch64-pc-windows-gnullvm",
            "aarch64 (64-bit PE exe",
            "UCRT",
        ),
    ] {
        if !target_installed(triple) {
            eprintln!("skipping {triple}: rustup target is not installed");
            continue;
        }
        let dir = TempDir::new("audit-pe");
        let exe = build_hello(triple, dir.path(), &[]);
        let (ok, out, err) = audit(triple, &exe);
        assert!(ok, "{out}{err}");
        assert!(
            out.contains(arch) && out.contains("console (declared version"),
            "{out}"
        );
        assert!(
            out.contains(runtime) && out.to_ascii_lowercase().contains("kernel32.dll"),
            "{out}"
        );
        assert!(!audit("x86_64-unknown-linux-gnu", &exe).0);
    }
}

#[test]
fn audit_pe_delay_load_and_json_errors() {
    use serde_json::{Value, json};

    let triple = "x86_64-pc-windows-msvc";
    let Ok(clang) = cross_sysroot::clang::find(&cargo_portable::Target::parse(triple).unwrap())
    else {
        eprintln!("skipping PE DLL: no clang or zig compiler available");
        return;
    };
    let dir = TempDir::new("audit-dll");
    let run = |cmd: &mut Command| {
        let out = cmd.current_dir(dir.path()).output().unwrap();
        assert!(
            out.status.success(),
            "{cmd:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    // Link a real delay directory without requiring the Windows SDK or running the DLL.
    let tc = cargo_portable::Toolchain::detect().unwrap();
    for (lib, symbol) in [
        ("libwinpthread-1", "pthread_self"),
        ("VCRUNTIME140_1", "__CxxFrameHandler4"),
    ] {
        fs::write(
            dir.path().join("imports.def"),
            format!("LIBRARY {lib}.dll\nEXPORTS\n{symbol}\n"),
        )
        .unwrap();
        run(tc.lld("link").args([
            "/lib",
            "/machine:x64",
            "/def:imports.def",
            &format!("/out:{lib}.lib"),
        ]));
    }
    fs::write(
        dir.path().join("plugin.c"),
        r#"
        __declspec(dllimport) void pthread_self(void);
        __declspec(dllimport) void __CxxFrameHandler4(void);
        void __delayLoadHelper2(void) {}
        __declspec(dllexport) void probe(void) { pthread_self(); __CxxFrameHandler4(); }
    "#,
    )
    .unwrap();
    run(clang
        .command()
        .args(["-target", triple, "-c", "plugin.c", "-o", "plugin.obj"]));
    run(tc.lld("link").args([
        "/dll",
        "/noentry",
        "/nodefaultlib",
        "/subsystem:windows,6.3",
        "/delayload:VCRUNTIME140_1.dll",
        "plugin.obj",
        "libwinpthread-1.lib",
        "VCRUNTIME140_1.lib",
        "/out:plugin.dll",
    ]));
    let dll = dir.path().join("plugin.dll");
    assert!(audit("x86_64-pc-windows-gnu", &dll).0);
    assert!(!audit("aarch64-pc-windows-msvc", &dll).0);
    // Corrupt only the delay descriptor's DLL name RVA.
    let mut bytes = fs::read(&dll).unwrap();
    let pe = PeFile64::parse(&*bytes).unwrap();
    let (offset, _) = pe
        .data_directory(object::pe::IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT)
        .unwrap()
        .file_range(&pe.section_table())
        .unwrap();
    bytes[offset as usize + 4..offset as usize + 8].fill(0xff);
    fs::write(dir.path().join("bad.dll"), bytes).unwrap();
    fs::write(dir.path().join("bad.exe"), b"MZ").unwrap();
    let out = Command::new(cargo_portable_bin())
        .current_dir(dir.path())
        .args([
            "portable",
            "audit",
            "--json",
            "--target",
            triple,
            "bad.exe",
            "bad.dll",
            "plugin.obj",
            "plugin.dll",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let reports: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reports.len(), 4);
    for (report, path) in reports.iter().zip(["bad.exe", "bad.dll", "plugin.obj"]) {
        assert_eq!(report["file"], path);
        assert_eq!(report["ok"], false);
        assert_eq!(report.as_object().unwrap().len(), 3);
        assert!(!report["errors"].as_array().unwrap().is_empty());
    }
    assert_eq!(
        reports[3],
        json!({
            "file":"plugin.dll", "target":triple, "ok":true, "errors":[],
            "format":"pe", "kind":"dll", "arch":"x86_64", "machine":0x8664, "bits":64, "endian":"little",
            "subsystem":"Windows GUI", "subsystem_version":"6.3",
            "imports":["libwinpthread-1.dll"], "delay_imports":["VCRUNTIME140_1.dll"],
            "runtimes":[{"family":"MinGW", "library":"libwinpthread-1.dll"}, {"family":"MSVC", "library":"VCRUNTIME140_1.dll"}]
        })
    );
}

#[test]
fn windows_mingw_vfs_overlay_and_zero_timestamp() {
    let triple = "x86_64-pc-windows-gnu";
    if !target_installed(triple) {
        eprintln!("skipping {triple}: rustup target `{triple}` is not installed");
        return;
    }
    let target = cargo_portable::Target::parse(triple).unwrap();
    if cross_sysroot::clang::find(&target).is_err() {
        eprintln!("skipping {triple}: no clang or zig compiler available");
        return;
    }

    let tmp = TempDir::new("mingw-pe");
    let target_dir = tmp.path().join("target");
    fs::create_dir_all(&target_dir).unwrap();

    let env_out = Command::new(cargo_portable_bin())
        .args(["portable", "env", "--shell", "sh", "--target", triple])
        .arg("--manifest-path")
        .arg(hello_manifest())
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .expect("spawn cargo-portable env");
    assert!(
        env_out.status.success(),
        "cargo-portable env --target {triple} failed:\n{}",
        String::from_utf8_lossy(&env_out.stderr)
    );
    let stdout = String::from_utf8(env_out.stdout).expect("env UTF-8");
    let cc_wrapper = stdout
        .lines()
        .find_map(|line| line.strip_prefix("export CC_x86_64_pc_windows_gnu="))
        .map(unquote_sh_value)
        .unwrap_or_else(|| panic!("CC_x86_64_pc_windows_gnu missing from env output:\n{stdout}"));

    // Mixed-case `<Windows.h>` exercises the case-insensitive VFS overlay on
    // case-sensitive Linux/macOS hosts (mingw-w64 ships lowercase `windows.h`).
    let src = tmp.path().join("probe.c");
    let helper = tmp.path().join("helper.c");
    let exe = tmp.path().join("probe.exe");
    fs::write(&helper, "int check(unsigned long n) { return n == 0; }\n").unwrap();
    fs::write(
        &src,
        "#include <Windows.h>\n#include <dinput.h>\nint check(unsigned long);\nint main(void) { return check(GUID_XAxis.Data1); }\n",
    )
    .unwrap();

    let compile_out = Command::new(&cc_wrapper)
        .env_remove("CARGO_MAKEFLAGS")
        .env_remove("MAKEFLAGS")
        .arg(&src)
        .arg("-ldxguid")
        .arg(&helper)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("spawn cc wrapper");
    assert!(
        compile_out.status.success(),
        "one-step MinGW C build with <Windows.h> failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&compile_out.stdout),
        String::from_utf8_lossy(&compile_out.stderr),
    );

    let bytes = fs::read(&exe).expect("read PE executable");
    let pe = PeFile64::parse(&*bytes).expect("parse PE64");
    assert_eq!(pe.architecture(), Architecture::X86_64);
    assert_eq!(
        pe.nt_headers()
            .file_header
            .time_date_stamp
            .get(LittleEndian),
        0,
        "PE COFF TimeDateStamp must be 0 (--no-insert-timestamp)"
    );
}

#[test]
fn invalid_sdkroot_names_the_missing_directory() {
    let triple = "aarch64-apple-darwin";
    if !target_installed(triple)
        || cross_sysroot::clang::find(&cargo_portable::Target::parse(triple).unwrap()).is_err()
    {
        return;
    }
    let dir = TempDir::new("missing-sdkroot");
    let out = Command::new(cargo_portable_bin())
        .args(["portable", "cc", "--target", triple, "-c", "probe.c"])
        .env("SDKROOT", dir.path().join("absent.sdk"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("SDKROOT")
            && stderr.contains("absent.sdk")
            && stderr.contains("fetch-macos-sdk"),
        "{stderr}"
    );
}

#[test]
fn macos_default_frameworks_follow_the_deployment_target() {
    if !target_installed("aarch64-apple-darwin") || !target_installed("x86_64-apple-darwin") {
        return;
    }
    let dir = TempDir::new("macos-stubs");
    let sysroot = |spec: &str| {
        let mut cmd = Command::new(cargo_portable_bin());
        cmd.args(["sysroot", "--target", spec])
            .env("CARGO_PORTABLE_CACHE_DIR", dir.path())
            .env_remove("SDKROOT")
            .env_remove("MACOSX_DEPLOYMENT_TARGET");
        cmd
    };
    let roots = |cmd: &mut Command| {
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect::<Vec<_>>()
    };
    let intel = roots(&mut sysroot("x86_64-apple-darwin")).remove(0);
    for (framework, symbol) in [
        ("CoreAudio", "_AudioHardwareDestroyProcessTap"),
        ("IOKit", "_kIOMainPortDefault"),
        ("Security", "_SecTrustCopyCertificateChain"),
    ] {
        let path = format!("System/Library/Frameworks/{framework}.framework/{framework}.tbd");
        assert!(
            !fs::read_to_string(intel.join(path))
                .unwrap()
                .contains(symbol)
        );
    }
    let big_sur = roots(&mut sysroot("aarch64-apple-darwin")).remove(0);
    let types =
        "System/Library/Frameworks/UniformTypeIdentifiers.framework/UniformTypeIdentifiers.tbd";
    assert!(!intel.join(types).exists());
    assert!(big_sur.join(types).is_file());
    assert_eq!(
        roots(&mut sysroot("universal2-apple-darwin")),
        [big_sur.clone(), big_sur.clone()]
    );
    let io = "System/Library/Frameworks/IOKit.framework/IOKit.tbd";
    assert!(
        !fs::read_to_string(big_sur.join(io))
            .unwrap()
            .contains("_kIOMainPortDefault")
    );
    let monterey = roots(&mut sysroot("x86_64-apple-darwin.12.0")).remove(0);
    assert!(
        fs::read_to_string(monterey.join(io))
            .unwrap()
            .contains("_kIOMainPortDefault")
    );
    let audio = "System/Library/Frameworks/CoreAudio.framework/CoreAudio.tbd";
    let sonoma = roots(&mut sysroot("aarch64-apple-darwin.14.1")).remove(0);
    assert!(
        !fs::read_to_string(sonoma.join(audio))
            .unwrap()
            .contains("_AudioHardwareCreateProcessTap")
    );
    let taps = roots(&mut sysroot("aarch64-apple-darwin.14.2")).remove(0);
    assert!(
        fs::read_to_string(taps.join(audio))
            .unwrap()
            .contains("_AudioHardwareCreateProcessTap")
    );
    let security = fs::read_to_string(
        monterey.join("System/Library/Frameworks/Security.framework/Security.tbd"),
    )
    .unwrap();
    let (shared, arm) = security.split_once("targets: [ arm64-macos ]").unwrap();
    assert!(shared.contains("_SecTrustCopyCertificateChain"));
    assert!(!shared.contains("_SecCertificateCopyPublicKey$LEGACYMAC"));
    assert!(arm.contains("_SecCertificateCopyPublicKey$LEGACYMAC"));
    assert_eq!(
        roots(sysroot("x86_64-apple-darwin").env("MACOSX_DEPLOYMENT_TARGET", "14.2")),
        [taps]
    );
    assert_eq!(
        roots(sysroot("aarch64-apple-darwin").env("SDKROOT", &intel)),
        [intel]
    );
}

#[test]
fn macos_intel_uniform_types_only_weak_loads_before_big_sur() {
    let triple = "x86_64-apple-darwin";
    if !target_installed(triple) {
        return;
    }
    let dir = TempDir::new("uniform-types");
    let build = |spec: &str, flags: &str| {
        Command::new(cargo_portable_bin())
            .args(["build", "--target", spec, "--manifest-path"])
            .arg(hello_manifest())
            .env("CARGO_TARGET_DIR", dir.path())
            .env_remove("SDKROOT")
            .env_remove("MACOSX_DEPLOYMENT_TARGET")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env(
                "RUSTFLAGS",
                format!("-lframework=UniformTypeIdentifiers {flags}"),
            )
            .output()
            .unwrap()
    };
    let loads = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bytes = fs::read(dir.path().join(triple).join("debug/hello")).unwrap();
        let file = MachOFile64::<Endianness>::parse(&*bytes).unwrap();
        let endian = file.endian();
        let mut cmds = file
            .macho_header()
            .load_commands(endian, &*bytes, 0)
            .unwrap();
        let mut loads = Vec::new();
        while let Some(cmd) = cmds.next().unwrap() {
            if let Some(lib) = cmd.dylib().unwrap()
                && cmd.string(endian, lib.dylib.name).unwrap() == b"/System/Library/Frameworks/UniformTypeIdentifiers.framework/Versions/A/UniformTypeIdentifiers"
            {
                loads.push(cmd.cmd());
            }
        }
        loads
    };
    // Like rfd's objc2 dependency, request the framework without importing symbols.
    assert_eq!(loads(build(triple, "")), [macho::LC_LOAD_WEAK_DYLIB]);
    let import = "-Clink-arg=-Wl,-u,_UTTypeData";
    let out = build(triple, import);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--target x86_64-apple-darwin.11.0"),
        "{stderr}"
    );
    assert!(!stderr.contains("fetch-macos-sdk"));
    assert_eq!(
        loads(build("x86_64-apple-darwin.11.0", import)),
        [macho::LC_LOAD_DYLIB]
    );
}

#[test]
fn missing_macos_framework_suggests_sdkroot() {
    let triple = "aarch64-apple-darwin";
    if !target_installed(triple) {
        return;
    }
    let dir = TempDir::new("missing-framework");
    let out = Command::new(cargo_portable_bin())
        .args(["portable", "build", "--target", triple, "--manifest-path"])
        .arg(hello_manifest())
        .env("CARGO_TARGET_DIR", dir.path())
        .env_remove("SDKROOT")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("RUSTFLAGS", "-lframework=MissingTestFramework")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("framework not found"), "{stderr}");
    assert!(
        stderr.contains("SDKROOT") && stderr.contains("cargo portable fetch-macos-sdk"),
        "{stderr}"
    );
}

#[test]
fn ios_rejects_invalid_deployment_and_combined_platforms() {
    for (spec, extra, expected) in [
        ("aarch64-apple-ios.9.3", "--lib", "requires iOS 10.0"),
        ("aarch64-apple-ios-sim.13.9", "--lib", "requires iOS 14.0"),
        ("aarch64-apple-ios.15.256", "--lib", "invalid iOS"),
        ("aarch64-apple-ios", "--lib", "IPHONEOS_DEPLOYMENT_TARGET"),
        (
            "aarch64-apple-ios",
            "--target=aarch64-apple-ios-sim",
            "separately",
        ),
    ] {
        let out = Command::new(cargo_portable_bin())
            .args(["portable", "build", "--target", spec, extra])
            .env("IPHONEOS_DEPLOYMENT_TARGET", "bad")
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(expected),
            "{out:?}"
        );
    }
}

#[test]
fn ios_staticlib_tracks_platform_and_deployment_changes() {
    let dir = TempDir::new("ios");
    fs::write(
        dir.path().join("Cargo.toml"),
        r#"
[workspace]
[package]
name = "probe"
version = "0.1.0"
edition = "2021"
[lib]
path = "lib.rs"
crate-type = ["staticlib"]
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("lib.rs"),
        r#"
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" { fn CFAbsoluteTimeGetCurrent() -> f64; }
#[no_mangle]
pub extern "C" fn now() -> f64 { unsafe { CFAbsoluteTimeGetCurrent() } }
"#,
    )
    .unwrap();
    for (triple, platform) in [("aarch64-apple-ios", 2), ("aarch64-apple-ios-sim", 7)] {
        if !target_installed(triple) {
            continue;
        }
        for (suffix, expected) in [(".15.0", 0x0f0000), ("", 0x100301)] {
            let out = Command::new(cargo_portable_bin())
                .current_dir(dir.path())
                .args(["portable", "build", "--lib", "--target-dir", "out"])
                .arg(format!("--target={triple}{suffix}"))
                .env("IPHONEOS_DEPLOYMENT_TARGET", "16.3.1")
                .env_remove("SDKROOT")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let bytes =
                fs::read(dir.path().join(format!("out/{triple}/debug/libprobe.a"))).unwrap();
            let archive = object::read::archive::ArchiveFile::parse(&*bytes).unwrap();
            let mut latest = 0;
            for member in archive.members() {
                let data = member.unwrap().data(&bytes[..]).unwrap();
                let file = MachOFile64::<LittleEndian>::parse(data).unwrap();
                assert_eq!(file.architecture(), Architecture::Aarch64);
                let mut commands = file.macho_load_commands().unwrap();
                while let Some(cmd) = commands.next().unwrap() {
                    if let LoadCommandVariant::BuildVersion(v) = cmd.variant().unwrap() {
                        assert_eq!(v.platform.get(LittleEndian), platform);
                        latest = latest.max(v.minos.get(LittleEndian));
                    }
                }
            }
            assert_eq!(latest, expected);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn darwin_libtool_universal_archives_and_warnings() {
    use object::read::macho::{FatArch, MachOFatFile32};

    let dir = TempDir::new("libtool");
    let root = dir.path();
    let tool = root.join("libtool");
    std::os::unix::fs::symlink(cargo_portable_bin(), &tool).unwrap();
    let run = |out: &str, args: &[&str]| {
        Command::new(&tool)
            .current_dir(root)
            .env("PATH", root)
            .args(["-static", "-o", out])
            .args(args)
            .output()
            .unwrap()
    };
    // Empty MH_OBJECT headers exercise the no-symbol policy without an SDK.
    let mut fat = fat_macho::FatWriter::new();
    for (name, cpu, subtype) in [
        ("arm64", macho::CPU_TYPE_ARM64, macho::CPU_SUBTYPE_ARM64_ALL),
        (
            "arm64e",
            macho::CPU_TYPE_ARM64,
            macho::CPU_SUBTYPE_ARM64E | 0x80000000,
        ),
        (
            "x86_64",
            macho::CPU_TYPE_X86_64,
            macho::CPU_SUBTYPE_X86_64_ALL,
        ),
        (
            "x86_64h",
            macho::CPU_TYPE_X86_64,
            macho::CPU_SUBTYPE_X86_64_H,
        ),
    ] {
        let bytes: Vec<_> = [
            macho::MH_MAGIC_64,
            cpu,
            subtype,
            macho::MH_OBJECT,
            0,
            0,
            0,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        fs::write(root.join(format!("{name}.o")), &bytes).unwrap();
        fat.add(bytes).unwrap();
    }
    fat.write_to(&mut fs::File::create(root.join("fat.o")).unwrap())
        .unwrap();
    let out = run(
        "universal.a",
        &["-warnings_as_errors", "-no_warning_for_no_symbols", "fat.o"],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
    let bytes = fs::read(root.join("universal.a")).unwrap();
    let file = MachOFatFile32::parse(bytes.as_slice()).unwrap();
    assert_eq!(file.arches().len(), 4);
    for (arch, name) in file
        .arches()
        .iter()
        .zip(["x86_64", "x86_64h", "arm64", "arm64e"])
    {
        let members = cross_sysroot::ar::parse(arch.data(bytes.as_slice()).unwrap()).unwrap();
        let expected = fs::read(root.join(format!("{name}.o"))).unwrap();
        assert_eq!(members, [("fat.o".to_owned(), expected)]);
        let out = run("thin.a", &["-arch_only", name, "universal.a"]);
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("has no symbols"));
        assert_eq!(
            cross_sysroot::ar::read(&root.join("thin.a")).unwrap(),
            members
        );
    }
    let out = run(
        "dup.a",
        &["-no_warning_for_no_symbols", "arm64.o", "arm64.o"],
    );
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("specified multiple times"));
    assert_eq!(
        cross_sysroot::ar::read(&root.join("dup.a")).unwrap().len(),
        2
    );
    fs::write(root.join("bad.list"), "arm64.o\n\nx86_64.o\n").unwrap();
    for args in [
        &["-warnings_as_errors", "arm64.o"][..],
        &["-warnings_as_errors", "-no_warning_for_no_symbols", "dup.a"],
        &["-arch_only", "arm64", "arm64e.o"],
        &["-arch_only", "unknown", "arm64.o"],
        &["-filelist", "bad.list"],
        &["-lmissing-libtool-test"],
    ] {
        let out = run("bad.a", args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(!root.join("bad.a").exists());
    }
}

#[test]
fn macos_macho_architecture_and_build_version() {
    let cases = [
        ("aarch64-apple-darwin", Architecture::Aarch64, (11, 0, 0)),
        ("x86_64-apple-darwin", Architecture::X86_64, (10, 12, 0)),
    ];

    let mut checked = 0;
    for (triple, expected_arch, min_expected) in cases {
        if !target_installed(triple) {
            eprintln!("skipping {triple}: rustup target `{triple}` is not installed");
            continue;
        }
        checked += 1;

        let dir = TempDir::new(&format!("darwin-{triple}"));
        let env = Command::new(cargo_portable_bin())
            .env_remove("MACOSX_DEPLOYMENT_TARGET")
            .args(["env", "--target", triple, "--shell", "sh"])
            .output()
            .unwrap();
        assert!(env.status.success(), "{env:?}");
        let expected = format!(
            "export MACOSX_DEPLOYMENT_TARGET={}.{}",
            min_expected.0, min_expected.1
        );
        assert!(
            String::from_utf8_lossy(&env.stdout)
                .lines()
                .any(|line| line == expected)
        );
        let bin = build_hello(
            triple,
            dir.path(),
            &[("CARGO_TARGET_DIR", dir.path().to_str().unwrap())],
        );
        #[cfg(any(target_os = "linux", windows))]
        let wrappers = fs::read_dir(dir.path().join("cargo-portable").join(triple))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        #[cfg(target_os = "linux")]
        {
            let xcrun = dir.path().join("cargo-portable/darwin-bin/xcrun");
            let obj = dir.path().join("one.o");
            let src = dir.path().join("member.rs");
            fs::write(&src, "pub fn member() {}").unwrap();
            let out = Command::new("rustc")
                .args(["--target", triple, "--emit=obj", "--crate-type=lib", "-o"])
                .arg(&obj)
                .arg(src)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let combine = |args: &[&str]| {
                Command::new(&xcrun)
                    .current_dir(dir.path())
                    .env("PATH", dir.path())
                    .args(["libtool", "-static"])
                    .args(args)
                    .output()
                    .unwrap()
            };
            let out = combine(&["-o", "first.a", "one.o"]);
            assert!(out.status.success(), "{out:?}");
            fs::rename(&obj, dir.path().join("two.o")).unwrap();
            let out = combine(&["first.a", "two.o", "-o", "both.a"]);
            assert!(out.status.success(), "{out:?}");
            let members = cross_sysroot::ar::read(&dir.path().join("both.a")).unwrap();
            assert_eq!(
                members.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(),
                ["one.o", "two.o"]
            );
            assert!(!combine(&["-o", "bad.a", "member.rs"]).status.success());
            assert!(!dir.path().join("bad.a").exists());
            assert!(!wrappers.join("bin/libtool").exists());
            fs::create_dir(dir.path().join("objects")).unwrap();
            fs::rename(
                dir.path().join("two.o"),
                dir.path().join("objects/two words.o"),
            )
            .unwrap();
            fs::write(dir.path().join("cc.list"), "objects/two words.o\n").unwrap();
            let out = Command::new(wrappers.join("libtool"))
                .current_dir(dir.path())
                .env("PATH", dir.path())
                .args(["-static", "-D", "-o", "libtwo.a", "-filelist", "cc.list,"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            fs::write(dir.path().join("objects.list"), "two words.o\r\n").unwrap();
            fs::write(dir.path().join("rsp"), "-D \"objects/two words.o\"").unwrap();
            for args in [
                &["-filelist", "objects.list,objects"][..],
                &["-L.", "-ltwo"],
                &["-L", "objects", "-l", "two words.o"],
                &["@rsp"],
            ] {
                let out = combine(&[&["-o", "check.a"][..], args].concat());
                assert!(out.status.success(), "{args:?}: {out:?}");
                assert_eq!(
                    fs::read(dir.path().join("check.a")).unwrap(),
                    fs::read(dir.path().join("libtwo.a")).unwrap()
                );
            }
            // Stand in for a versioned LLVM install without requiring it in CI.
            fs::copy("/bin/echo", dir.path().join("llvm-libtool-darwin-19")).unwrap();
            let out = Command::new(&xcrun)
                .env("PATH", dir.path())
                .args(["libtool", "-static", "-o", "out.a", "in.a"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(out.stdout, b"-static -o out.a in.a\n");
            let sdk = dir.path().join("Test SDK");
            fs::create_dir(&sdk).unwrap();
            fs::write(sdk.join("SDKSettings.json"), r#"{"Version":"15.2"}"#).unwrap();
            for (query, expected) in [
                (
                    ["--show-sdk-path", "--sdk", "macosx"],
                    sdk.to_str().unwrap(),
                ),
                (["--show-sdk-version", "--sdk", "macosx"], "15.2"),
                (["--sdk", "macosx", "--show-sdk-version"], "15.2"),
            ] {
                let out = Command::new(&xcrun)
                    .env("SDKROOT", &sdk)
                    .args(query)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
            }
            let unsupported = Command::new(xcrun)
                .env("SDKROOT", &sdk)
                .args(["--show-sdk-path", "--sdk", "iphoneos"])
                .output()
                .unwrap();
            assert!(!unsupported.status.success());
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            let tool = wrappers.join(format!(
                "bin/install_name_tool{}",
                std::env::consts::EXE_SUFFIX
            ));
            let out = Command::new(tool)
                .env_remove("LD_LIBRARY_PATH")
                .args(["-add_rpath", "@loader_path/test"])
                .arg(&bin)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rpath = b"@loader_path/test\0";
            assert!(
                fs::read(&bin)
                    .unwrap()
                    .windows(rpath.len())
                    .any(|w| w == rpath)
            );
        }
        let bytes = fs::read(&bin).expect("read Mach-O binary");
        let macho = MachOFile64::<Endianness>::parse(&*bytes).expect("parse Mach-O 64");
        assert_eq!(
            macho.architecture(),
            expected_arch,
            "{triple}: architecture"
        );

        let endian = macho.endian();
        let mut commands = macho
            .macho_header()
            .load_commands(endian, &*bytes, 0)
            .expect("Mach-O load commands");
        let mut minos = None;
        let mut saw_build_version = false;
        while let Some(cmd) = commands.next().expect("next load command") {
            match cmd.variant().expect("load command") {
                LoadCommandVariant::BuildVersion(bv) => {
                    assert_eq!(
                        bv.platform.get(endian),
                        macho::PLATFORM_MACOS,
                        "{triple}: LC_BUILD_VERSION platform"
                    );
                    let v = bv.minos.get(endian);
                    minos = Some(((v >> 16) & 0xffff, (v >> 8) & 0xff, v & 0xff));
                    saw_build_version = true;
                    break;
                }
                LoadCommandVariant::VersionMin(vm)
                    if vm.cmd.get(endian) == macho::LC_VERSION_MIN_MACOSX =>
                {
                    let v = vm.version.get(endian);
                    minos = Some(((v >> 16) & 0xffff, (v >> 8) & 0xff, v & 0xff));
                    break;
                }
                _ => {}
            }
        }
        let minos = minos.unwrap_or_else(|| {
            panic!("{triple}: missing LC_BUILD_VERSION / LC_VERSION_MIN_MACOSX load command")
        });
        if expected_arch == Architecture::Aarch64 {
            assert!(
                saw_build_version,
                "{triple}: arm64 Mach-O must emit LC_BUILD_VERSION"
            );
        }
        assert!(
            minos >= min_expected,
            "{triple}: Mach-O minos {minos:?} < expected minimum {min_expected:?}"
        );
        let (ok, stdout, stderr) = audit(triple, &bin);
        assert!(
            ok && stdout.contains("libSystem.B.dylib"),
            "{stdout}{stderr}"
        );
        #[cfg(target_os = "linux")]
        assert!(stdout.contains("@loader_path/test"), "{stdout}");
    }

    if checked == 0 {
        eprintln!(
            "skipping macos_macho_architecture_and_build_version: no Darwin targets installed"
        );
    }
}

#[test]
fn macos_universal_all_targets_pairs_test_harnesses() {
    if !target_installed("aarch64-apple-darwin") || !target_installed("x86_64-apple-darwin") {
        return;
    }
    let dir = TempDir::new("universal-tests");
    let spec = "universal2-apple-darwin";
    let out = Command::new(cargo_portable_bin())
        .args([
            "build",
            "--target",
            spec,
            "--all-targets",
            "--message-format=json",
        ])
        .arg("--manifest-path")
        .arg(hello_manifest())
        .arg("--target-dir")
        .arg(dir.path())
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let arm = dir.path().join("aarch64-apple-darwin");
    let harness = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .find_map(|line| {
            let msg: serde_json::Value = serde_json::from_str(line).unwrap();
            if msg["profile"]["test"] != true {
                return None;
            }
            let path = Path::new(msg["executable"].as_str()?);
            Some(dir.path().join(spec).join(path.strip_prefix(&arm).ok()?))
        })
        .expect("ARM test executable");
    assert!(audit(spec, &harness).0);
    assert!(audit(spec, &dir.path().join(spec).join("debug/hello")).0);
}

#[test]
fn macos_universal_skips_arm_only_dependency_archive() {
    if !target_installed("aarch64-apple-darwin") || !target_installed("x86_64-apple-darwin") {
        return;
    }
    let dir = TempDir::new("universal-dep");
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir_all(root.join("dsp/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
[package]
name = "audio"
version = "0.1.0"
edition = "2024"
[target.'cfg(target_arch = "aarch64")'.dependencies]
dsp = { path = "dsp" }
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        "fn main() { #[cfg(target_arch = \"aarch64\")] dsp::init(); }",
    )
    .unwrap();
    fs::write(
        root.join("dsp/Cargo.toml"),
        r#"[package]
name = "dsp"
version = "0.1.0"
edition = "2024"
[lib]
crate-type = ["rlib", "staticlib"]
"#,
    )
    .unwrap();
    fs::write(root.join("dsp/src/lib.rs"), "pub fn init() {}").unwrap();
    let spec = "universal2-apple-darwin";
    let out = Command::new(cargo_portable_bin())
        .current_dir(root)
        .args(["build", "--target", spec, "--target-dir", "target"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(audit(spec, &root.join("target").join(spec).join("debug/audio")).0);
}

#[test]
fn macos_universal_deployment_pin_overrides_environment() {
    if !target_installed("aarch64-apple-darwin") || !target_installed("x86_64-apple-darwin") {
        eprintln!("skipping universal2: needs both Darwin targets");
        return;
    }
    let dir = TempDir::new("universal2");
    let spec = "universal2-apple-darwin.12.0";
    let bin = build_hello(
        spec,
        dir.path(),
        &[
            ("MACOSX_DEPLOYMENT_TARGET", "15.1"),
            (
                "RUSTFLAGS",
                "--cfg macos_12 -C link-arg=-Wl,-platform_version,macos,14.0,15.0",
            ),
        ],
    );
    let (ok, stdout, stderr) = audit(spec, &bin);
    assert!(ok, "{stdout}{stderr}");
    assert_eq!(stdout.matches("min macOS:    12.0").count(), 2, "{stdout}");
    assert!(!audit("universal2-apple-darwin.11.9", &bin).0);
    assert!(audit("aarch64-apple-darwin.12.0", &bin).0);
    let thin = dir.path().join("aarch64-apple-darwin/debug/hello");
    assert!(audit("aarch64-apple-darwin.12.0", &thin).0);
    assert!(!audit("x86_64-apple-darwin", &thin).0);
    assert!(!audit(spec, &thin).0);
    assert!(!audit("aarch64-unknown-linux-gnu", &thin).0);
    let out = Command::new(cargo_portable_bin())
        .args(["portable", "audit", "--json", "--target", spec])
        .arg(&thin)
        .arg(&bin)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let reports: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reports[0]["ok"], false);
    assert_eq!(reports[1]["ok"], true);
    assert_eq!(reports[1]["format"], "macho");
    assert_eq!(reports[1]["target"], spec);
    assert_eq!(reports[1]["slices"].as_array().unwrap().len(), 2);
    assert_eq!(reports[1]["slices"][0]["min_macos"], "12.0");
}

#[test]
fn macos_native_driver_ignores_cc_rs_default_minimum() {
    let triple = "x86_64-apple-darwin";
    if !target_installed(triple)
        || cross_sysroot::clang::find(&cargo_portable::Target::parse(triple).unwrap()).is_err()
    {
        return;
    }
    let dir = TempDir::new("macos-cc-default");
    fs::write(dir.path().join("probe.c"), "#if __ENVIRONMENT_MAC_OS_X_VERSION_MIN_REQUIRED__ != 101200\n#error wrong minimum\n#endif\n").unwrap();
    let out = Command::new(cargo_portable_bin())
        .current_dir(dir.path())
        .env_remove("MACOSX_DEPLOYMENT_TARGET")
        .args([
            "cc",
            "--target",
            triple,
            "-mmacosx-version-min=10.7",
            "-Werror=overriding-option",
            "-c",
            "probe.c",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn macos_native_driver_uses_the_pinned_deployment_target() {
    let spec = "aarch64-apple-darwin.13.0";
    let target = cross_sysroot::Target::parse(spec).unwrap();
    if !target_installed(&target.triple) || cross_sysroot::clang::find(&target).is_err() {
        eprintln!("skipping {spec}: needs clang and the Darwin target");
        return;
    }
    let dir = TempDir::new("macos-cc");
    let src = dir.path().join("main.c");
    let bin = dir.path().join("main");
    fs::write(&src, "#if __ENVIRONMENT_MAC_OS_X_VERSION_MIN_REQUIRED__ != 130000\n#error wrong deployment target\n#endif\nint main(void) { return 0; }\n").unwrap();
    let out = Command::new(cargo_portable_bin())
        .env("MACOSX_DEPLOYMENT_TARGET", "15.0")
        .args([
            "portable",
            "cc",
            "--target",
            spec,
            "-mmacosx-version-min=14.0",
        ])
        .arg(src)
        .arg("-o")
        .arg(&bin)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (ok, stdout, stderr) = audit(spec, &bin);
    assert!(
        ok && stdout.contains("min macOS:    13.0"),
        "{stdout}{stderr}"
    );
}

#[test]
fn glibc_header_probes_follow_the_version_pin() {
    let triple = "x86_64-unknown-linux-gnu";
    if !target_installed(triple)
        || cross_sysroot::clang::find(&cargo_portable::Target::parse(triple).unwrap()).is_err()
    {
        return;
    }
    let tmp = TempDir::new("glibc-headers");
    let src = tmp.path().join("probe.c");
    fs::write(
        &src,
        r#"
        #include <features.h>
        #if __has_include(<threads.h>) != (__GLIBC_MINOR__ >= 28)
        #error wrong threads.h visibility
        #endif
        #if __has_include(<sys/single_threaded.h>) != (__GLIBC_MINOR__ >= 32)
        #error wrong single_threaded.h visibility
        #endif
    "#,
    )
    .unwrap();
    for minor in [27, 28, 31, 32] {
        let out = Command::new(cargo_portable_bin())
            .args([
                "cc",
                "--target",
                &format!("{triple}.2.{minor}"),
                "-fsyntax-only",
            ])
            .arg(&src)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "glibc 2.{minor}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// `cargo portable c++` builds and links a C++ program that throws and
/// catches, pinned to glibc 2.17, and the result runs on the host.
#[test]
fn standalone_cxx_links_glibc_executable_that_catches() {
    let spec = "x86_64-unknown-linux-gnu.2.17";
    if !(cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && target_installed("x86_64-unknown-linux-gnu"))
    {
        eprintln!("skipping {spec}: needs an x86_64 Linux host with the target installed");
        return;
    }
    let target = cargo_portable::Target::parse(spec).unwrap();
    if !cross_sysroot::clang::find(&target).is_ok_and(|c| c.check_cxx_version(&target).is_ok()) {
        eprintln!("skipping {spec}: no clang that can build libc++");
        return;
    }
    let tmp = TempDir::new("standalone-cxx");
    let src = tmp.path().join("hello.cpp");
    let exe = tmp.path().join("hello");
    fs::write(
        &src,
        "#include <cstdio>\n#include <stdexcept>\nint main() { try { throw std::runtime_error(\"caught\"); } \
         catch (const std::exception &e) { std::puts(e.what()); } }\n",
    )
    .unwrap();
    let out = Command::new(cargo_portable_bin())
        .args(["portable", "c++", "--target", spec])
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("spawn cargo-portable c++");
    assert!(
        out.status.success(),
        "cargo portable c++ failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let bytes = fs::read(&exe).expect("read ELF");
    let elf = ElfFile64::<Endianness>::parse(&*bytes).expect("parse ELF");
    let max = elf_glibc_verneed_versions(&elf, &bytes).into_iter().max();
    assert!(max.is_some_and(|v| v <= (2, 17, 0)), "max GLIBC {max:?}");

    let run = Command::new(&exe).output().expect("run hello");
    assert!(run.status.success(), "hello exited with {:?}", run.status);
    assert_eq!(String::from_utf8_lossy(&run.stdout), "caught\n");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[test]
fn libstdcxx_uses_gcc_headers_and_static_runtime_in_exported_wrappers() {
    let spec = "x86_64-unknown-linux-gnu.2.44";
    let target = cargo_portable::Target::parse(spec).unwrap();
    if Command::new("g++").arg("-dumpmachine").output().is_err()
        || cross_sysroot::clang::find(&target).is_err()
    {
        eprintln!("skipping libstdc++ test: needs g++ and clang");
        return;
    }
    let tmp = TempDir::new("libstdcxx");
    let out = Command::new(cargo_portable_bin())
        .args(["env", "--shell", "sh", "--target", spec])
        .env("CARGO_PORTABLE_GXX", "g++")
        .env("CARGO_TARGET_DIR", tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let vars = String::from_utf8(out.stdout).unwrap();
    let get = |name: &str| {
        let prefix = format!("export {name}_x86_64_unknown_linux_gnu=");
        unquote_sh_value(vars.lines().find_map(|l| l.strip_prefix(&prefix)).unwrap())
    };
    assert_eq!(get("CXXSTDLIB"), "stdc++");
    fs::write(
        tmp.path().join("hello.cpp"),
        r#"
        #include <string>
        #ifndef __GLIBCXX__
        #error expected GCC headers
        #endif
        int main() { return std::string(100, 'x').size() != 100; }
    "#,
    )
    .unwrap();
    let mut direct = Command::new(cargo_portable_bin());
    direct.args([
        "c++",
        "--target",
        spec,
        "-stdlib=libstdc++",
        "-Werror",
        "hello.cpp",
        "-o",
        "direct",
    ]);
    let mut compile = Command::new(get("CXX"));
    compile.args(["-c", "hello.cpp", "-o", "hello.o"]);
    let mut link = Command::new(get("CC"));
    link.args(["hello.o", "-l", "stdc++", "-o", "wrapped"]);
    for mut cmd in [direct, compile, link] {
        let out = cmd
            .current_dir(tmp.path())
            .env_remove("CARGO_PORTABLE_GXX")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for name in ["direct", "wrapped"] {
        let exe = tmp.path().join(name);
        let (ok, stdout, stderr) = audit(spec, &exe);
        assert!(ok && !stdout.contains("libstdc++.so"), "{stdout}{stderr}");
        assert!(Command::new(exe).status().unwrap().success());
    }
}

#[cfg(unix)]
#[test]
fn automatic_libstdcxx_tracks_gxx_launcher() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = TempDir::new("gxx-probes");
    let root = tmp.path();
    symlink(cargo_portable_bin(), root.join("c++")).unwrap();
    fs::write(
        root.join("config"),
        "target=x86_64-unknown-linux-gnu\nrust_sysroot=/\nrust_lld=/unused\n\
         clang=/usr/bin/true\nclang_version=clang version 20\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("include/c++/bits")).unwrap();
    fs::create_dir(root.join("parts")).unwrap();
    for file in [
        "parts/linux",
        "libstdc++.a",
        "include/c++/vector",
        "include/c++/bits/c++config.h",
    ] {
        fs::write(root.join(file), []).unwrap();
    }
    let gxx = root.join("g++");
    fs::write(
        &gxx,
        r#"#!/bin/sh
case "$1" in
    -dumpmachine) echo "$MACHINE" ;;
    -print-file-name=*) echo "$PWD/libstdc++.a" ;;
    -E) echo '#include <...>' >&2; echo " $PWD/include/c++" >&2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&gxx, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = Command::new(root.join("c++"));
    cmd.current_dir(root)
        .env_clear()
        .env("PATH", root)
        .env("CARGO_PORTABLE_DATA", root)
        .env("CARGO_PORTABLE_CACHE_DIR", root.join("cache"))
        // This probe tests g++ discovery. /usr/bin/true cannot produce objects.
        .args(["-stdlib=libstdc++", "-fsyntax-only", "test.cpp"]);
    assert!(
        cmd.env("MACHINE", "x86_64-linux-gnu")
            .status()
            .unwrap()
            .success()
    );
    let out = cmd.env("MACHINE", "aarch64-linux-gnu").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("targets aarch64-linux-gnu"));
}

/// A second globally loaded DSO must run its own CRT callbacks, not the first one's.
#[test]
fn glibc_legacy_ctors_and_dtors_are_local_to_each_dso() {
    let spec = "x86_64-unknown-linux-gnu.2.17";
    if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
        || !target_installed("x86_64-unknown-linux-gnu")
        || cross_sysroot::clang::find(&cargo_portable::Target::parse(spec).unwrap()).is_err()
    {
        return;
    }
    let tmp = TempDir::new("glibc-ctors");
    let cc = |args: &[&str]| {
        let out = Command::new(cargo_portable_bin())
            .current_dir(tmp.path())
            .args(["cc", "--target", spec])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    fs::write(
        tmp.path().join("lib.c"),
        r#"
        #include <stdio.h>
        static void first(void) { puts(NAME "1"); }
        static void second(void) { puts(NAME "2"); }
        // Force padding after each pointer-sized CRT sentinel.
        static void (*ctors[])(void) __attribute__((used, aligned(16), section(".ctors"))) = {first, second};
        static void (*dtors[])(void) __attribute__((used, aligned(16), section(".dtors"))) = {first, second};
        "#,
    )
    .unwrap();
    for name in ["a", "b"] {
        cc(&[
            "-shared",
            "-fPIC",
            &format!("-DNAME=\"{name}\""),
            "lib.c",
            "-o",
            &format!("{name}.so"),
        ]);
    }
    fs::write(
        tmp.path().join("main.c"),
        r#"
        #include <dlfcn.h>
        #include <stdio.h>
        int main(void) {
            void *a = dlopen("./a.so", RTLD_NOW | RTLD_GLOBAL);
            void *b = dlopen("./b.so", RTLD_NOW | RTLD_GLOBAL);
            puts("loaded");
            return !a || !b || dlclose(b) || dlclose(a);
        }
        "#,
    )
    .unwrap();
    cc(&["main.c", "-ldl", "-o", "main"]);
    let out = Command::new(tmp.path().join("main"))
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a2\na1\nb2\nb1\nloaded\nb1\nb2\na1\na2\n"
    );
}

/// `-Clink-arg=-fuse-ld=mold` (or wild, or `--ld-path=`) links with that linker instead of
/// rust-lld, with the same glibc 2.17 pin, and the binary runs.
#[test]
fn linux_glibc_links_with_mold_and_wild() {
    let spec = "x86_64-unknown-linux-gnu.2.17";
    if !(cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && target_installed("x86_64-unknown-linux-gnu"))
    {
        eprintln!("skipping {spec}: needs an x86_64 Linux host with the target installed");
        return;
    }
    for (linker, flag, comment) in [
        ("mold", "-fuse-ld=mold", "mold "),
        // clang's spelling, which takes precedence over rustc's -fuse-ld=lld.
        ("mold", "--ld-path=mold", "mold "),
        ("wild", "-fuse-ld=wild", "Wild "),
    ] {
        if Command::new(linker).arg("--version").output().is_err() {
            eprintln!("skipping {linker}: not on PATH");
            continue;
        }
        let tmp = TempDir::new(&format!("fuse-ld-{linker}"));
        let flags = format!("-Clink-arg={flag}");
        let bin = build_hello(spec, tmp.path(), &[("RUSTFLAGS", &flags)]);

        let bytes = fs::read(&bin).expect("read ELF");
        let elf = ElfFile64::<Endianness>::parse(&*bytes).expect("parse ELF");
        let section = elf.section_by_name(".comment").expect(".comment section");
        let text = String::from_utf8_lossy(section.data().unwrap()).into_owned();
        assert!(
            text.contains(comment),
            "{linker} did not link hello: {text:?}"
        );
        let max = elf_glibc_verneed_versions(&elf, &bytes).into_iter().max();
        assert!(max.is_some_and(|v| v <= (2, 17, 0)), "max GLIBC {max:?}");

        let run = Command::new(&bin).output().expect("run hello");
        assert!(run.status.success(), "hello exited with {:?}", run.status);
        assert!(String::from_utf8_lossy(&run.stdout).starts_with("hello "));
    }
}

#[test]
fn offline_sdk_fetches_stop_before_http_and_keep_the_license_prompt() {
    let tmp = TempDir::new("offline-sdk");
    let error = |args: &[&str]| {
        let out = Command::new(cargo_portable_bin())
            .args(args)
            .env("CARGO_PORTABLE_CACHE_DIR", tmp.path())
            .env("CARGO_NET_OFFLINE", "true")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success(), "{args:?}");
        assert!(!stderr.contains("cargo-portable: downloading"), "{stderr}");
        stderr
    };
    assert!(error(&["fetch-msvc-sdk"]).contains("--accept-license"));
    for command in ["fetch-msvc-sdk", "fetch-macos-sdk"] {
        let stderr = error(&[command, "--list"]);
        assert!(stderr.contains("offline mode"), "{stderr}");
    }
}

#[cfg(unix)]
#[test]
fn project_wrappers_track_clang_upgrades_within_a_pack() {
    use std::os::unix::fs::PermissionsExt;
    let triple = "x86_64-unknown-linux-gnu";
    if !target_installed(triple) {
        return;
    }
    let tmp = TempDir::new("clang-upgrade");
    let clang = tmp.path().join("clang");
    let wrapper = |major: u8| {
        fs::write(
            &clang,
            format!("#!/bin/sh\necho 'clang version {major}.0.0'\n"),
        )
        .unwrap();
        fs::set_permissions(&clang, fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new(cargo_portable_bin())
            .args(["env", "--shell", "sh", "--target", triple])
            .current_dir(tmp.path())
            .env("CLANG", "./clang")
            .env("CARGO_TARGET_DIR", tmp.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        PathBuf::from(unquote_sh_value(
            stdout
                .lines()
                .find_map(|l| l.strip_prefix("export CXX_x86_64_unknown_linux_gnu="))
                .unwrap(),
        ))
    };
    let old = wrapper(20);
    assert_eq!(old, wrapper(20));
    fs::create_dir(tmp.path().join("parts")).unwrap();
    fs::write(tmp.path().join("parts/linux"), []).unwrap();
    let out = Command::new(old.with_file_name("cc"))
        .current_dir(old.parent().unwrap())
        .env("CLANG", "./clang")
        .env("CARGO_PORTABLE_DATA", tmp.path())
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("clang version 20"),
        "{out:?}"
    );
    assert_ne!(old, wrapper(21));
    assert!(
        fs::read_to_string(old.with_file_name("config"))
            .unwrap()
            .contains("clang version 20.0.0")
    );
}

/// `env` outside a project keeps wrappers in the cache directory. A second
/// run with another `SDKROOT` must get its own wrappers and leave the first
/// shell's config alone.
#[test]
fn cached_env_wrappers_are_isolated_by_sdkroot() {
    let triple = "aarch64-apple-darwin";
    if !target_installed(triple) {
        eprintln!("skipping {triple}: rustup target `{triple}` is not installed");
        return;
    }
    let tmp = TempDir::new("sdkroot-cache");
    let cwd = tmp.path().join("shell");
    fs::create_dir_all(&cwd).unwrap();
    let env_linker = |sdkroot: Option<&Path>| {
        let mut cmd = Command::new(cargo_portable_bin());
        cmd.args(["portable", "env", "--shell", "sh", "--target", triple])
            .current_dir(&cwd)
            .env("CARGO_PORTABLE_CACHE_DIR", tmp.path().join("cache"))
            .env_remove("CARGO_TARGET_DIR");
        match sdkroot {
            Some(sdk) => cmd.env("SDKROOT", sdk),
            None => cmd.env_remove("SDKROOT"),
        };
        let out = cmd.output().expect("spawn cargo-portable env");
        assert!(
            out.status.success(),
            "cargo-portable env --target {triple} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("env UTF-8");
        let linker = stdout
            .lines()
            .find_map(|line| line.strip_prefix("export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER="))
            .map(unquote_sh_value)
            .unwrap_or_else(|| panic!("linker missing from env output:\n{stdout}"));
        PathBuf::from(linker)
    };
    let config = |linker: &Path| fs::read_to_string(linker.with_file_name("config")).unwrap();

    let (sdk_a, sdk_b) = (tmp.path().join("sdk-A"), tmp.path().join("sdk-B"));
    let a = env_linker(Some(&sdk_a));
    let b = env_linker(Some(&sdk_b));
    let unset = env_linker(None);
    assert_ne!(a, b);
    assert_ne!(a, unset);
    assert_ne!(b, unset);
    let sdk_line = |sdk: &Path| format!("sdkroot={}\n", sdk.display());
    assert!(config(&a).contains(&sdk_line(&sdk_a)), "{}", config(&a));
    assert!(config(&b).contains(&sdk_line(&sdk_b)), "{}", config(&b));
    assert!(!config(&unset).contains("sdkroot="), "{}", config(&unset));
    assert_eq!(env_linker(Some(&sdk_a)), a);
    assert!(
        fs::read_dir(&cwd).unwrap().next().is_none(),
        "env wrote to the current directory"
    );
}
