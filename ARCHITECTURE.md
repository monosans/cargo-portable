# Architecture

This document explains how `cargo-portable` and `cross-sysroot` work under
the hood, how each target family is supported without external cross
toolchains, and how data files and tests are maintained.

## Workspace layout

The workspace has two crates:

- [`crates/cross-sysroot`](crates/cross-sysroot): library that prepares and
  caches target sysroots (glibc/BSD stub shared libraries, startup objects,
  macOS `.tbd` SDK, MinGW import libraries), discovers `clang` / `zig`,
  loads target headers, and builds `libc++`/`libc++abi`.
- [`crates/cargo-portable`](crates/cargo-portable): CLI (`cargo portable`)
  and multi-call wrapper executable (`cc`, `c++`, `ar`, `ranlib`, `nm`, `wasm-ld`),
  plus universal2 Mach-O merging via `fat-macho` and `cargo portable audit`,
  which reads ELF symbol version requirements with `goblin`.

## Wrapper model and environment scoping

For each target, `Setup::prepare` writes wrappers in `target/cargo-portable/<target>/<key>/`.
The key hashes the wrapper config (including Clang's path and version) and
the driver's version, path, size and modification time. This makes `cc-rs`
rebuild native objects even when both compilers use the same libc++ pack.
Each directory contains:

- Links to the `cargo-portable`
  executable named `cc`, `c++`, `clang-cl`, `ar`, `ranlib`, `nm`, `wasm-ld`, `lld-link`,
  and `pkg-config`. Unix prefers symlinks. On filesystems that reject them,
  and on Windows, setup tries hard links and then copies.
- For cross targets except MSVC and WASI, a `bin/` subdirectory containing
  `<triple>-gcc`, `-cc`, `-g++`, `-c++`, `-ar`, `-ranlib` and `-nm` for Autoconf.
  Prepending this subdirectory to `PATH` makes target-prefixed tools use
  `cargo-portable`'s pinned sysroot instead of any pre-installed cross
  toolchain, while unprefixed host compilers such as `gcc` stay untouched.
  On Linux and Windows, Darwin targets also get `install_name_tool` here.
  That name selects LLVM's Mach-O editor in the Rust toolchain's `rust-objcopy`,
  which CMake requires even for static libraries. Windows links or copies
  `rust-objcopy.exe` directly when available. Linux uses a wrapper to set
  `LD_LIBRARY_PATH` so the editor finds `libLLVM`. On Linux, a separate
  `darwin-bin/` under the wrapper root goes last on `PATH` so an installed
  `xcrun` wins over the fallback for `xcrun libtool -static`.
- For `*-windows-gnu`, a shared `target/cargo-portable/bin/` with a link
  named `<arch>-w64-mingw32-dlltool` (`dlltool.exe` on Windows hosts), the
  name rustc looks up for raw-dylib imports. It is appended to `PATH`, so a
  binutils `dlltool` on `PATH` wins. `implib` parses rustc's `.def` file and
  `ar_archive_writer` writes the import library as `llvm-dlltool` does.
- A `config` file storing the resolved target spec, sysroot path, user
  `SDKROOT` (if any), `rust_sysroot`, `rust_lld` path, and resolved `clang`
  path, zig builtins path, and version line. For embedded Clang, setup pins
  the archive-specific executable path, cache root and shared Rust LLVM path
  without unpacking the driver. The first native wrapper extracts and probes
  it under the cache lock, publishing its exact version alongside the driver.
  The wrapper key uses the bundled major and archive identity so extraction
  does not change Cargo's compiler path on the next build.
- A `toolchain.cmake` file for `env --cmake`.

`cargo portable install` builds outside the current project, so its
wrappers go under `--target-dir` or `CARGO_TARGET_DIR` when set, and
otherwise under `<cache>/wrappers/<key>/`, keyed by the Rust sysroot,
`cargo-portable` version, `SDKROOT`, compiler path and version, and Zig
builtin headers path. `cargo portable env` uses the same cache directory
when run outside a Cargo project.

`cargo portable cc` and `cargo portable c++` expand response files before
deciding whether to prepare a linker sysroot. Compile-only commands use
the same header flags as the wrappers without requiring the Rust target.
Standalone commands cache Clang versions and automatic G++ paths only for
ELF drivers in `/usr/bin` or Linux's `/usr/lib/llvm-N/bin` after resolving
symlinks. Scripts and custom installations get a live probe. Compiler and local archive
metadata are optional: a read-only cache can still serve warmed builds. Hosts
without Unix file change stamps skip these metadata shortcuts.
Object-only links resolve Clang only if they need it, for example to build
libc++. On shared LLVM hosts, embedded Clang uses the selected Rust
toolchain's LLVM version and sysroot, detecting them only if needed.

For repeated compiles, use the wrappers from `cargo portable env` so setup
resolves `rustc`, `rust-lld`, and `clang` once. On Unix, compile-only `cc`
and `c++` commands replace themselves with Clang unless they need to inspect
diagnostics for missing macOS SDK headers. Library calls and multi-step
compiles still wait for Clang. Compare two release builds on x86_64 Linux
with `scripts/bench-wrappers.py <before> <after>`; add `--standalone` to
measure the commands without generated wrappers.

`cargo-portable` exports only target-scoped variables (`CARGO_TARGET_<T>_LINKER`,
`CC_<t>`, `CXX_<t>`, `AR_<t>`, `RANLIB_<t>`, `CXXSTDLIB_<t>`, and optionally
`CMAKE_TOOLCHAIN_FILE_<t>` with `--cmake` and `BINDGEN_EXTRA_CLANG_ARGS_<t>`
with `--bindgen`), plus `PATH` for cross tools. Build commands export
`BINDGEN_EXTRA_CLANG_ARGS_<t>` for cross targets and host glibc or musl
when the workspace's `Cargo.lock` lists `bindgen`, is absent, or the command
selects extra features. Other builds avoid the header pack download. `CARGO_PORTABLE_BINDGEN`
forces it on (`1`) or off (`0`). Cross targets and glibc targets matching
the host get target-scoped `PKG_CONFIG_LIBDIR` and `PKG_CONFIG_SYSROOT_DIR`
so `pkg-config` cannot select host libraries outside the sysroot, and
`PKG_CONFIG_<t>` naming the `pkg-config` wrapper, which runs the first other
`pkg-config` or `pkgconf` on `PATH` and, when a query fails, names the
variables that supply target libraries. Explicit search path or sysroot
settings take precedence, and a user's `PKG_CONFIG` keeps the guard but
replaces the wrapper. Build scripts and proc
macros keep using the host toolchain, and user `RUSTFLAGS` / `.cargo/config.toml`
settings remain intact.

### Host-triple builds

Cargo applies `target.<host>.linker` to build scripts and proc macros as
well (`target-applies-to-host` is unstable), which would rebuild every host
artifact whenever you alternate between the host triple and another target.
When `cargo portable <cmd>` builds a single target (with no `--config`
CLI flags), `linker_in_rustflags` in
[`crates/cargo-portable/src/main.rs`](crates/cargo-portable/src/main.rs)
reads the user's effective rustflags from the invocation directory with
`cargo-config2` and passes `-Clinker=<wrapper>` ahead of them in
`CARGO_ENCODED_RUSTFLAGS`. Tests also pass the linker and sysroot to rustdoc
alongside the user's rustdoc flags. With `--target`, rustflags apply
only to target artifacts, so host artifacts stay cached. Cargo also gives
each set of rustflags its own build script output directory, keeping CMake
from reusing another compiler's configuration.

### Driver translation (`cc`, `c++`, `ar`, `ranlib`, `nm`)

- **Compile-only invocations** (`-c`, `-E`, `-S`, `-M`, `-MM`, `-fsyntax-only`,
  `--version`, `-dumpmachine`, `-dumpversion`, `-print-*`, `-v` with no
  inputs) strip any incoming `--target`/`-target` (working around `cc-rs` passing
  `arm-unknown-linux-gnueabihf` for `armv7`) and invoke `clang` with the
  header pack flags. Clang receives `--no-default-config` (on Clang 16+,
  Apple Clang 15+, and `zig clang`) to ignore host `.cfg` files, plus
  `-Xclang -internal-externc-isystem` for glibc headers (or
  `-Xclang -internal-isystem` on other targets) so clang's builtin headers
  stay ahead of libc without shadowing user `-isystem` paths. `riscv64gc`
  and `riscv64a23` select `-march=rv64gc` and `-march=rva23u64` respectively.
  Both add `-mabi=lp64d` and `-mllvm -enable-machine-outliner=never`.
  32-bit `powerpc` adds `-msecure-plt`, matching Rust and the only PLT
  `rust-lld` links. MinGW adds `-mno-incremental-linker-compatible`
  (reproducible COFF timestamps) and, on non-Windows hosts, a cached
  case-insensitive JSON VFS overlay (`-ivfsoverlay`) over `any-windows-any`
  headers.
- **Link-only invocations** translate gcc-style link lines into `rust-lld`
  arguments (`-flavor gnu`, `darwin`, or `wasm`). Like `gcc`, `cc` adds
  startup objects and default libraries (`-lc`, and `-lc++` for `c++`)
  unless `-nostartfiles`, `-nodefaultlibs`, or `-nostdlib` is present
  (`rustc` passes `-nodefaultlibs`, and `-nolibc` on `gnullvm`). On ELF targets
  `-lstdc++` defaults to bundled `libc++` for build scripts written for gcc.
  GNU/Linux builds can opt into GCC's C++ headers and static archive with
  `CARGO_PORTABLE_GXX` or `-stdlib=libstdc++`. Setup records an explicit G++
  in the wrapper config. For the flag alone, wrappers cache the discovered
  paths by target and G++ file identity. Only the archive path reaches
  the linker, keeping GCC's library search paths out of the sysroot. Default
  flags stay deterministic and overridable: Linux ELF adds `--build-id=sha1`
  (unless `--build-id*` or `-r` is given), ELF executables and shared
  libraries get `--eh-frame-hdr` as with gcc (without it, C++ exceptions
  terminate), `riscv64gc` and `riscv64a23` add
  `--plugin-opt=-target-abi=lp64d` for LTO, glibc and BSD skip their default
  `--dynamic-linker` when the caller passes an explicit one, MinGW adds
  `--no-insert-timestamp`, and macOS adds `-headerpad_max_install_names` and
  `-no_warn_duplicate_libraries`. ThinLTO passes through to `rust-lld` for
  pure-Rust `-Clto=thin` builds and for cross-language LTO when the clang
  bitcode version matches `rustc`'s LLVM version. Link lines over 4096 bytes
  are written to a temporary response file with POSIX or Windows quoting as
  required by `rust-lld`. For Linux targets, the last `-fuse-ld=mold` or
  `-fuse-ld=wild` (overriding the `-fuse-ld=lld` rustc passes), or the last
  `--ld-path=`, which clang lets override any `-fuse-ld=`, runs that
  linker with the same GNU ld arguments instead; wild also gets `-m
  <emulation>`, since it otherwise assumes the host architecture, and runs
  only on `x86_64`, `aarch64`, `riscv64gc`, and `loongarch64` (it rejects
  other emulations, and its `powerpc64le` output crashes). Any other
  `-fuse-ld=` value or target links with `rust-lld` and prints a note.
- **One-step invocations** (`cc x.c -o x`, used by autoconf and CMake
  compiler probes) separate compile and link flags (including two-token
  flags such as `-I <dir>`, `-D <def>`, `-L <dir>`, `-l <lib>`, and
  `-framework <Name>`), compile each source to a temporary `.o`, and link
  with `rust-lld`.
- **`ar` and `ranlib`** are implemented in pure Rust using
  `ar_archive_writer` and `object`, supporting `@rsp` files and rejecting
  non-basename extraction paths on `ar x`.
- **`nm`** uses `object` to read ELF, Mach-O and COFF symbols directly,
  including archive members. Autoconf can inspect foreign objects even
  when the host's `nm` cannot read their format.

## Sysroot generation by platform

Everything that needs assembling or compiling during sysroot generation runs
through `rustc --emit=obj` and `core::arch::global_asm!`, and linking runs
through `rust-lld`.

### Linux glibc

[`crates/cross-sysroot/src/glibc.rs`](crates/cross-sysroot/src/glibc.rs)
parses Zig's vendored `abilists` file and generates, per target and glibc
version (32-bit PowerPC, which Zig 0.17 dropped, uses the part of Zig
0.16.0's file that `scripts/update-powerpc-abilists.py` extracts):

- Stub shared libraries (`libc.so.6`, `libm.so.6`, `libpthread.so.0`,
  `libdl.so.2`, `librt.so.1`, `libutil.so.1`, `libresolv.so.2`,
  `ld-linux*.so.*`) exporting each symbol only at the versions present in
  the requested glibc release.
- `Scrt1.o` (ported from glibc's `sysdeps/<arch>/start.S`), `crtbeginS.o`
  (`__dso_handle`), and a `libgcc_s.so.1` stub.
- `lld/crtbeginS.o` and `lld/crtendS.o`, which rust-lld links use instead of
  `crtbeginS.o`. They run the `.ctors` and `.dtors` tables that GCCs built
  without `--enable-initfini-array` emit, rustup's s390x profiler runtime
  among them, the way GCC's crtstuff.c does. GNU ld, mold and wild move those
  tables into `.init_array` and `.fini_array` themselves; rust-lld doesn't.
- `libc_nonshared.a` holding glibc's nonshared wrappers (`stat`, `mknod`,
  `__libc_csu_init` on glibc < 2.34) plus compiler-rt helpers that clang-built
  C calls and Rust's `compiler_builtins` lacks: `__atomic_*` helpers (built
  from [`crates/cross-sysroot/src/rt/atomic.rs`](crates/cross-sysroot/src/rt/atomic.rs)),
  `__cpu_model` on x86, `__clear_cache` on ARM, `__aeabi_read_tp` on
  32-bit ARM (using the `0xffff0fe0` kernel helper on `armv5te`), and the
  `__sync_*` helpers on 32-bit ARM (built from
  [`crates/cross-sysroot/src/rt/arm_sync.rs`](crates/cross-sysroot/src/rt/arm_sync.rs)
  on the `0xffff0fc0` and `0xffff0fa0` kernel helpers), which clang calls
  for atomics when it targets cores older than ARMv6.

Platform-specific link adjustments in
[`crates/cargo-portable/src/link.rs`](crates/cargo-portable/src/link.rs):

- On 32-bit ARM with glibc < 2.23, `rust-lld` places `.ARM.exidx` between
  `.rel.dyn` and `.rel.plt`, which breaks `BIND_NOW` in older `ld.so`
  (glibc bug 14341), so `-z lazy` is appended.
- `-latomic` (passed unconditionally on 32-bit targets by crates such as
  `openssl-sys`) is dropped because `libc.so` groups `libc_nonshared.a`,
  which supplies the `__atomic_*` helpers.

### Linux musl

Uses rustup's `self-contained` musl (`crt1.o`, `rcrt1.o`, `crti.o`, `crtn.o`,
`crtbegin*.o`, `crtend*.o`, `libc.a`, `libunwind.a`), dropping `-lm`,
`-lpthread`, `-ldl`, `-lrt`, `-lutil`, `-lcrypt`, `-lresolv`, `-lxnet`, and
`-latomic` because musl folds them into `libc.a`. On 32-bit x86 and 32-bit
ARM musl, [`crates/cross-sysroot/src/musl.rs`](crates/cross-sysroot/src/musl.rs)
builds a `libc_nonshared.a` with the `__atomic_*` helpers (plus the
`__sync_*` helpers and the weak EH personality routine on 32-bit ARM, and
`__stack_chk_fail_local` on i386),
which the link driver appends even under `-nodefaultlibs` or `-shared`.

Links with `-shared`, or non-static links that ask for `-lgcc_s` (rustc's
default on `riscv64gc`, `loongarch64` and `powerpc64`, or an explicit
`-C target-feature=-crt-static`), are dynamic: a shared object must not carry
its own copy of `libc.a`, and static musl has no `libgcc_s`. Every other link
stays static.
`musl.rs` generates a stub `libc.so` from the default-visibility symbols of
rustup's `libc.a`, following Alpine's soname convention `libc.musl-<arch>.so.1`.
For big-endian PowerPC64, which Alpine does not ship, the `powerpc64` loader
accepts `libc.musl-ppc64.so.1` as itself like any other `libc.*` name.
The link driver searches the stub ahead of the self-contained
directory, uses `Scrt1.o` and `--dynamic-linker=/lib/ld-musl-<arch>.so.1` for
executables, and replaces `-lgcc_s` with the self-contained `libunwind.a`.
The output then needs only libc: minimal musl systems have no `libgcc_s`, and
a wheel repaired on a glibc host would bundle glibc's.

### FreeBSD, NetBSD, and OpenBSD

[`crates/cross-sysroot/src/bsd.rs`](crates/cross-sysroot/src/bsd.rs) parses
Zig's `freebsd.abilists`, `netbsd.abilists`, and `openbsd.abilists` to
generate versioned (`FBSD_1.x`) or unversioned stub libraries,
`libc_nonshared.a` (with `__atomic_*` helpers grouped into `libc.so`),
`Scrt1.o`, `crtbeginS.o`, and (on NetBSD) `crtendS.o` for `.eh_frame`
registration. C compiles receive `-fPIE` because clang defaults to non-PIC on
BSD while binaries link PIE. FreeBSD supplements Zig's lists with `libgeom`,
`libkvm`, `libmemstat`, `libprocstat`, and `libdevstat` from the FreeBSD
public APIs. The linker drops `-latomic` and the `-lgcc` rustc names on
`powerpc64le` FreeBSD because `compiler_builtins` supplies those helpers.
FreeBSD's `riscv64gc` and `powerpc64*` ports build std from source. On
`powerpc64*`, Rust implements FreeBSD's C `_start`.

NetBSD ports other than `x86_64` build std from source. Zig's RISC-V lists
start at NetBSD 11.0, so `riscv64gc` defaults to that release. Executables
on this port bind lazily because NetBSD's RISC-V ld.elf_so fails when it
eagerly binds a PLT slot to an undefined weak function.

OpenBSD has no rustup standard library, so it uses the source-built std of
tier-three Linux targets. Zig's lists end at OpenBSD 7.9, and the standard
library calls `getexecpath` from 8.0, which `bsd/openbsd.rs` adds along with
8.0's other libc changes. Rust's unwinder links the system `libc++abi.so`,
which gets a stub with LLVM libunwind's `_Unwind_*` functions, and
`compiler_builtins` links `libcompiler_rt.a`, which holds the `__atomic_*`
helpers and `__emutls_get_address` for OpenBSD's emulated TLS
([`crates/cross-sysroot/src/rt/emutls.rs`](crates/cross-sysroot/src/rt/emutls.rs)).
`crtbeginS.o` defines the stack protector's `__guard_local`, which ld.so
randomizes. Links get `-z nobtcfi`, since rustc emits no IBT or BTI landing
pads, and lose the host's `/usr/lib` that `compiler_builtins` adds. Clang
before 21 crashes on OpenBSD's stack guard on AArch64, so it compiles there
with `-fno-stack-protector`.

### illumos and Solaris

Zig has no illumos or Solaris libc data, and Solaris 11.4's own headers and
libraries are not open source. Both targets therefore use the illumos
project's sysroot archive `20210501-e0b4275f34-v0`, the one Rust's CI builds
the illumos standard library against.
[`scripts/update-illumos-stubs.py`](scripts/update-illumos-stubs.py) reads
the functions and objects its amd64 libraries export (`libc`, `libm`,
`libsocket`, `libnsl` and the others rustc and common build scripts link)
from their dynamic symbol tables into `data/illumos.symbols`, including
`SUNWprivate` symbols, which the headers use: `assert` calls
`__assert_c99`. The `illumos` header pack part holds the archive's
`usr/include`.

[`crates/cross-sysroot/src/solarish.rs`](crates/cross-sysroot/src/solarish.rs)
generates unversioned stub libraries from that list, so binaries need no
illumos-only symbol versions and also load on Solaris, plus the shared
`libgcc_s.so.1` stub and `libc_nonshared.a` with the `__atomic_*` helpers.
`crt1.o` follows illumos' `usr/src/lib/crt`: `_start` hands argc, argv and
`ld.so.1`'s exit handler to `_start_crt`, which sets `_environ` and
`___Argv`, calls `__fpstart` and runs `main`; `ld.so.1` runs the init and
fini arrays. It
also defines `_lib_version`, `__xpg4` and `__xpg6`, as the `values-Xa.o`
and `values-xpg6.o` objects that GCC and Clang link do, and the libc stub
refers to them so they land in the executable's dynamic symbol table, where
libc and libm look them up. `crtbegin.o` defines `__dso_handle`.

Solaris 11.4 runs binaries built against these libraries as it runs those
built on older Solaris releases. Its stubs add `__sysconf_xpg7` and
`__xnet7_socket`, which Rust's libc crate links on Solaris. A C function that
illumos added after the fork links for Solaris too, but fails at run time if
Solaris lacks it.

The link driver translates rustc's Solaris ld flags `-z ignore` and
`-z record` to `--as-needed` and `--no-as-needed`, uses
`/usr/lib/amd64/ld.so.1` as the interpreter, and passes `--hash-style=sysv`,
since `ld.so.1` does not read `DT_GNU_HASH`. Executables are not PIE, as with
rustc's own illumos and Solaris links. C compiles target
`x86_64-pc-solaris2.11`, and illumos adds `-D__illumos__` as its GCC does.
C++ is rejected: libc++ supports neither OS. SPARC Solaris is not supported,
as the illumos sysroot covers only x86.

### macOS

[`crates/cross-sysroot/src/lib.rs`](crates/cross-sysroot/src/lib.rs) builds
a minimal SDK from Zig's `libSystem.tbd` (with aliases for `libc`, `libm`,
`libpthread`, `libdl`, and `libresolv`) and `SDKSettings.json`.
`arm64e.x1-*` entries are stripped from `targets:` lists so `rust-lld` in
Rust 1.99 and older can parse Xcode 27 `.tbd` files.

`scripts/update-macos-stubs.py` generates link stubs from checksum-pinned Rust
bindings and small lists of common imports, without reading an Apple SDK.
Frameworks go under `System/Library/Frameworks/<name>.framework` for normal
`-framework` lookup. `libobjc` and `libiconv` go under `usr/lib`. The cache
key includes the stub contents. An explicit `SDKROOT` replaces the generated
SDK entirely.

On macOS hosts, `SDKROOT` is left unset in the Cargo environment so host
build scripts compile with Xcode's SDK; any user-set `SDKROOT` is captured
into the wrapper `config`, and `rustc`'s `xcrun`-derived `-isysroot` is
ignored during linking. On macOS, `toolchain::lld_command` prepends the
toolchain's `lib/` directory to `DYLD_FALLBACK_LIBRARY_PATH` so `rust-lld`
in Rust 1.98.0 to 1.99.0 finds `libLLVM.dylib` when invoked directly
(`rust-lang/rust#163947`).

`universal2-apple-darwin` expands to both `aarch64-apple-darwin` and
`x86_64-apple-darwin`, reads Cargo's JSON compiler-artifact messages on
`build`, and merges executables, `.dylib`, and `.a` outputs with `fat-macho`.

[`crates/cross-sysroot/src/macos_sdk.rs`](crates/cross-sysroot/src/macos_sdk.rs)
implements the opt-in `cargo portable fetch-macos-sdk` subcommand in pure
Rust. It fetches Apple's public `.sucatalog` plist from `swscan.apple.com`,
discovers `CLTools_macOS*_SDK.pkg` entries, downloads the chosen release from
`swcdn.apple.com`, extracts `MacOSX*.sdk` directly through `xar`, `pbzx`, and
`cpio` with no external tools, and stores the SDK under
`cross_sysroot::cache`.

### Windows (`windows-gnu` and `windows-gnullvm`)

Because rustup does not offer `rust-mingw` on non-Windows hosts,
[`crates/cross-sysroot/src/download.rs`](crates/cross-sysroot/src/download.rs)
downloads the matching `rust-mingw` tarball from `static.rust-lang.org` and
verifies its `.sha256` file.

- **`windows-gnu`**: compiles C with `-D__MSVCRT_VERSION__=0x600`, adds
  `__sys_nerr` / `__sys_errlist` compat shims, and synthesizes `__imp_*`
  pointer objects into `libmsvcrt.a` and `libmingwex.a` for symbols newer
  mingw-w64 headers declare `dllimport`. For `i686-pc-windows-gnu`, both
  `rust-mingw` and `crt2.o`/`dllcrt2.o` come from Rust 1.99 (the last
  release with working 32-bit `rust-mingw` and `crt2.o`), and rustup's
  `rsbegin.o` and `rsend.o` are patched so DWARF panic unwinding works under
  `rust-lld`. Links map MSYS2's `-lwinpthread` to rust-mingw's `libpthread`
  and drop `-latomic`, which rust-mingw lacks.
- **`windows-gnullvm`**: links UCRT and `libunwind` like `llvm-mingw`. When
  a link names a Windows DLL import library absent from `rust-mingw`,
  `cross_sysroot::mingw_import_lib` generates `lib<name>.a` on demand with
  `rust-lld -flavor link /lib /def:` from the preprocessed mingw-w64 `.def`
  files in the `windows` header pack part. An empty `libuuid.a` satisfies
  CMake's default `-luuid`.

For both MinGW targets, `-ldxguid` needs GUID data rather than DLL imports.
If no library is available, clang builds `libdxguid.a` on demand by defining
`INITGUID` before including the DirectX headers.

### Windows MSVC (`windows-msvc`)

[`crates/cross-sysroot/src/msvc_sdk.rs`](crates/cross-sysroot/src/msvc_sdk.rs)
implements `cargo portable fetch-msvc-sdk` the way `xwin` does, in about 600
lines and with no external tools. It reads Visual Studio's release channel
(`aka.ms/vs/18/stable/channel`) and package manifest, then downloads, per
architecture, the Visual C++ runtime headers and libraries (`Desktop` and
`Store` VSIX packages, which are zip archives) and the Windows SDK and
Universal CRT MSI installers. `msi` reads each installer's `Directory`,
`Component`, `File`, and `Media` tables to map files to cabinets, so only the
cabinets holding wanted files are fetched. Cabinets are MSZIP, and every
folder is inflated once, front to back, with `miniz_oxide` (the `cab` crate
restarts a folder for every file, which takes minutes for the SDK's 1,600
headers). Every payload is checked against the manifest's SHA-256. Debug
runtime libraries and C++/WinRT headers are skipped. Libraries are written
lowercase, with hard links for the `Kernel32.lib` and `KERNEL32.lib`
spellings objects name. The result uses `xwin splat`'s layout under
`cache/msvc-sdk/<crt>_<sdk>-<arch>`, and `cache/msvc-sdk/current` names the
versions builds use; `CARGO_PORTABLE_MSVC_SDK` replaces it.

- `CC_<t>` and `CXX_<t>` both name the `clang-cl` wrapper. It runs the
  configured clang with `--driver-mode=cl` so cc-rs, CMake and build scripts
  agree on the compiler frontend. The explicit `cargo portable cc` and
  `cargo portable c++` commands keep their GNU-style interface.
- Compiles use `--target=<arch>-pc-windows-msvc`, the SDK's five include
  directories as `-internal-isystem`, and on non-Windows hosts a cached
  case-insensitive VFS overlay over them. The wrappers default to Rust's
  `/MD` (or `/MT` under `+crt-static`). C++ uses Microsoft's
  STL, so no `libc++` is built and `CXXSTDLIB_<t>` is not set.
- `CARGO_TARGET_<T>_LINKER` is the `lld-link` wrapper. rustc passes it
  link.exe-style arguments; it runs `rust-lld -flavor link` with them plus
  `/Brepro`, `/ignore:4099`, and the SDK's `/libpath:`s. On non-Windows hosts
  a separate VFS overlay makes SDK library names case-insensitive, too.
  CMake calls the same linker directly. GNU-style link lines such as
  `cc x.c -o x.exe` go through `cc` and are translated
  to `lld-link` options, with `msvcrt` (or `libcmt`) and `oldnames` as
  default libraries. Response files use Windows quoting.
- `ar` writes COFF archives and also accepts cc-rs's `lib.exe`-style
  `-out:<lib> <objects>` form, which cc-rs uses for every MSVC archiver not
  named `llvm-ar`.
- Build commands always export `CMAKE_TOOLCHAIN_FILE_<t>` and
  `CMAKE_GENERATOR_<t>=Ninja` for MSVC targets: cmake-rs otherwise looks for
  Visual Studio, and CMake's Windows-clang support needs the toolchain file's
  `CMAKE_RC_COMPILER` and `CMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL`.

### WASI

`wasm32-wasip1`, `wasm32-wasip2`, and `wasm32-wasip1-threads` get `cc`, `c++`,
`ar`, `ranlib`, and `wasm-ld` wrappers using wasi-libc's headers from the
`wasi` header pack part. `CARGO_TARGET_WASM32_WASIP*_LINKER` points to the
`wasm-ld` wrapper in [`crates/cargo-portable/src/cc.rs`](crates/cargo-portable/src/cc.rs).

- Pure-Rust and C-only links pass straight through to `rust-lld -flavor wasm`
  (or sibling `wasm-component-ld` on `wasm32-wasip2`) without invoking clang.
- When the link line references `-lc++` or `-lc++abi`, the wrapper builds
  `libc++` and `libc++abi` once with `-fno-exceptions` (single-threaded on
  `wasm32-wasip1` and `wasm32-wasip2`, POSIX threads enabled on
  `wasm32-wasip1-threads`) and prepends `-L <libcxx_dir>`.
- Standalone `cc` and `c++` links use the same component linker for WASIp2
  commands and `rust-lld -flavor wasm` otherwise. They use rustup's
  `self-contained/crt1-command.o` and `libc.a` (plus `--import-memory`,
  `--export-memory`, `--shared-memory`, and `--max-memory=1073741824` on
  `wasm32-wasip1-threads`).

## Profile runtime

rustc links the `profiler_builtins` crate for `-C profile-generate` and
`-C instrument-coverage`, and rustup's std lacks it wherever Rust's dist
image builds without `--enable-profiler` (rust-lang/rust#79556).
[`crates/cross-sysroot/src/profiler.rs`](crates/cross-sysroot/src/profiler.rs)
compiles LLVM's profile runtime from
[`crates/cross-sysroot/src/rt/profile`](crates/cross-sysroot/src/rt/profile)
with the target's header flags and the defines of rust-src's
`library/profiler_builtins/build.rs`, archives it, and builds that crate's
`#![no_core]` `lib.rs` with the selected `rustc` (`RUSTC_BOOTSTRAP=1` for
its features), bundling the archive. The crate needs no other Rust library,
so one build serves the prebuilt and the source-built std alike. It is cached
by target spec, since the glibc headers differ by version, and by the
`rustc -vV` output.

`linker_in_rustflags` adds `-Lall=<dir>` when the target's effective
rustflags (or the global ones in a multi-target build) request either
option and the target's library directory has no `libprofiler_builtins-*`,
so a later rustup std that ships one wins. `cargo portable env` does the same
for the flags set when it runs. Only Linux, FreeBSD, NetBSD, illumos and
Solaris are ported: they bound the profile sections with `__start_` and
`__stop_` symbols, as `InstrProfilingPlatformLinux.c` expects. The raw
profile layout must match the counters rustc's LLVM emits, so a rustc whose
LLVM major differs from the vendored sources' gets an error instead of a
runtime.

## Header pack, libc++, and caching

[`scripts/build-header-pack.py`](scripts/build-header-pack.py) builds split
`.tar.xz` parts (`linux`, `darwin`, `windows`, `wasi`, `freebsd`, `netbsd`,
`openbsd`, `libcxx`, and `libcxx18`) from pinned Zig releases without executing `zig`,
verifying each upstream Zig tarball and `libcxx.zig` against
`UPSTREAM_SHA256`. The `illumos` part comes from the separately pinned illumos sysroot.
Each part is published on GitHub Releases (`data-YYYYMMDD`) and checked against
the sha256 pins in
[`crates/cross-sysroot/src/data.rs`](crates/cross-sysroot/src/data.rs).
Pull requests build and verify the pack on Ubuntu 24.04 before running workspace
tests and packaging binaries. The Release workflow stages the PR's Linux and
Darwin tarballs with `scripts/download-headers.py` and uses the local libc++
sources for the cold C++ smoke test. Tag builds still fetch published assets,
so publish the pack before merging a change to its pins. Both paths verify the
Linux and Darwin hashes before compiling with `embedded-headers`. Neither
archive is in the source crates. On first use, each embedded pack unpacks into
the same cache entry as a verified download. Explicit local data and mirror
settings take precedence. Other parts still download on demand.
For local `CARGO_PORTABLE_DATA` tarballs the cache records the extraction
directory name by file identity so warm compiles skip reading the compressed bytes.
Extraction still uses the content digest, so a matching local tarball can
warm the download cache for offline builds.
`CARGO_PORTABLE_DATA_URL` accepts one or more comma-separated mirror base
URLs. `download::fetch_any_verified` tries them in order and verifies every
download against the pinned SHA-256, rejecting a mirror on checksum mismatch
and falling back to the next URL unless `CARGO_PORTABLE_DATA_UNVERIFIED=1` is
set for custom packs. Because `liblzma` output can vary across OS versions,
the pinned hashes are built and verified in CI on `ubuntu-24.04` via
[`scripts/check-header-pack.sh`](scripts/check-header-pack.sh).
[`.github/workflows/zig-update.yml`](.github/workflows/zig-update.yml) runs
[`scripts/check-zig-update.py`](scripts/check-zig-update.py) weekly on
`ubuntu-24.04` to detect new Zig releases, refresh upstream hashes and
vendored ABI data, verify the rebuilt pack, and open an update PR.

For C++, [`crates/cross-sysroot/src/libcxx.rs`](crates/cross-sysroot/src/libcxx.rs)
compiles `libc++` and `libc++abi` in parallel with the active clang. Clang
16–19 and Apple clang 15–16 use `libcxx18` from Zig 0.13.0, built as C++20.
Newer compilers use `libcxx`, built as C++23. Both user code and the runtime
use the same pack's headers and configuration. The archive cache separates
the two variants by part name, target, pack version, and clang version.

Every cache entry in [`crates/cross-sysroot/src/cache.rs`](crates/cross-sysroot/src/cache.rs)
is built in a temporary directory under a file lock and renamed into place.
[`crates/cross-sysroot/build.rs`](crates/cross-sysroot/build.rs) hashes
`crates/cross-sysroot/src` into `CROSS_SYSROOT_SRC_HASH` so generator
changes never reuse stale cached sysroots.

## Maintaining data and upstream risks

- **Refreshing vendored data**: run `scripts/update-data.sh <zig version>`,
  which validates the Zig tarball against `UPSTREAM_SHA256` and copies
  `abilists`, BSD `abilists`, `libSystem.tbd`, and `SDKSettings.json`. The
  `abilists` files are generated upstream by
  [ziglang/libc-abi-tools](https://codeberg.org/ziglang/libc-abi-tools) from
  glibc `.abilist` and BSD symbol lists; if a new glibc release arrives
  before Zig updates, regenerate `abilists` directly with `libc-abi-tools`.
  `powerpc.abilists` stays at Zig 0.16.0 (glibc 2.43), the last release
  with `powerpc-linux-gnueabihf`.
- **Upstream Rust changes to watch**:
  - `rust-lang/rust#163942`: moving mingw CRT objects into `rust-mingw`.
  - `rust-lang/compiler-team#993`: switching `windows-gnu` from msvcrt to UCRT.
  - `rust-lang/libc#5507`: 64-bit `time_t` default on 32-bit Linux targets below glibc 2.34.
  - `rust-lang/rust#149175`: `self-contained` directory layout reorganization.

## Testing

[`scripts/ci-test.sh`](scripts/ci-test.sh) builds and runs the fixtures in
`tests/fixtures` and `tests/corpus`:

- `hello`: pure Rust built with no C toolchain on `PATH`.
- `rustlib`: `linkme` and `inventory` registries, a `cdylib` loaded via
  Python `ctypes`, and a `cargo test` binary, plus a freshness check proving
  host artifacts do not rebuild across target switches.
- `ctest`: `ring` and bundled SQLite through `cc-rs`.
- `cpptest`: C++ with `libc++`, exceptions, threads/TLS, and a host-C build
  dependency (`hostc`).
- `cdriver`: one-step `c++` compilation (including `#include <Windows.h>` on
  MinGW to exercise the case-insensitive VFS overlay) and CMake with
  `env --cmake` (including a `find_path(stdio.h)` check against host leaks).
- `bindgen`: automatic glibc flags and explicit `env --bindgen` elsewhere,
  checking that C and Rust agree on a libc-dependent type size, pointer
  width, and parsing `<Windows.h>` under `libclang` on Windows targets.
- `sysdeps`: `libz-ng-sys` (CMake) and `tikv-jemalloc-sys` (autoconf).
- `wasic`: C via `cc-rs`, one-step `cc`, and one-step `c++` (`wasicpp`) for
  `wasm32-wasip1` and `wasm32-wasip2`, run under Wasmtime in Linux CI.
- `crates/cargo-portable/tests/binary_format.rs`: host-independent
  integration tests inspecting built ELF (`PT_INTERP`, `DT_VERNEED`, SHA-1
  `NT_GNU_BUILD_ID`), PE (`TimeDateStamp == 0`, `<Windows.h>` VFS overlay),
  and Mach-O (`LC_BUILD_VERSION` or `LC_VERSION_MIN_MACOSX`) headers directly
  with `object`.
- `tests/corpus`: nightly real-world `-sys` crate suite (`aws-lc-rs`,
  `openssl-sys` vendored, `zstd-sys`, `bzip2-sys`, `libgit2-sys`, and
  glibc ABI probes), run by
  [`.github/workflows/nightly.yml`](.github/workflows/nightly.yml) across
  glibc, musl (including `i686-unknown-linux-musl`), macOS, and FreeBSD
  alongside the extended Linux C/C++ architecture matrix (`powerpc`,
  `powerpc64le`, `s390x`, `riscv64gc`, `loongarch64`, `armv5te`). The probes
  build for glibc 2.17, 2.33, and 2.34, and `ci-test.sh run` checks that each
  binary binds the symbol versions its glibc introduced: `__xstat` before 2.33
  and `stat@GLIBC_2.33` after, `pthread_create`/`dlsym`/`timer_create@GLIBC_2.34`
  with no `libpthread`/`libdl`/`librt`, and on 32-bit targets from 2.34
  `_TIME_BITS=64` (`__stat64_time64`, `__clock_gettime64`, `__fcntl_time64`).
- `ci-test.sh pgo`: the `hello` fixture built with `-C profile-generate` for
  targets whose rustup std lacks `profiler_builtins`. On Linux it runs under
  `qemu-user`, its profile goes through `llvm-profdata merge`, and the
  `-C profile-use` rebuild must not warn under `-pgo-warn-missing-function`.
  `scripts/bsd-run.sh` checks that the BSD, illumos and Solaris builds write
  a profile.
- MinGW startup objects: `ci-test.sh build` checks that the `crt2.o` and
  `dllcrt2.o` each windows-gnu(llvm) link uses, the prepared sysroot's copy
  (i686) or rust-std's `self-contained` one, are COFF objects for the
  target's machine.
- A non-blocking nightly job builds and runs a few fixtures with nightly
  Rust, as early warning for link-line and rust-std layout changes.

PR CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) cross-builds
on Linux, macOS, Windows, `linux-zig`, and `windows-zig`, and runs every
host's binaries on Linux (`qemu-user` with CentOS 7's `ld-2.17.so` for
glibc 2.17), macOS (native + Rosetta), Windows (native + 32-bit Python for
i686 `cdylib`), and FreeBSD, NetBSD, OmniOS and Solaris 11.4 QEMU VMs
(`scripts/bsd-run.sh`).
Before running a glibc binary, the Linux run job checks it with
`cargo portable audit --target <target>`, so a binary built for the wrong
architecture or needing a newer glibc than its target fails. It uses the
Linux build job's `cargo-portable`, or builds one when that job failed.
