# Supported targets

Run `cargo portable targets` to list every supported Rust-to-clang mapping and check which Rust standard libraries are installed for your active toolchain.

## Target matrix

| Targets | Default baseline | Notes |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu[.<glibc>]`, `aarch64-unknown-linux-gnu[.<glibc>]`, `{armv7,arm,thumbv7neon}-unknown-linux-gnueabihf[.<glibc>]`, `{armv7,arm,armv5te}-unknown-linux-gnueabi[.<glibc>]`, `{i686,i586}-unknown-linux-gnu[.<glibc>]`, `powerpc64le-unknown-linux-gnu[.<glibc>]`, `s390x-unknown-linux-gnu[.<glibc>]` | glibc 2.17 | Supports glibc 2.17 to 2.44. Links glibc dynamically. |
| `powerpc-unknown-linux-gnu[.<glibc>]` | glibc 2.17 | Supports glibc 2.17 to 2.43. C code uses the secure PLT, as Rust does. |
| `x86_64-unknown-linux-gnux32` | glibc 2.17 | x86-64 instructions with 32-bit pointers. Requires an x32-enabled kernel and runtime. |
| `{aarch64_be,mips,mipsel}-unknown-linux-gnu`, `{mips64,mips64el}-unknown-linux-gnuabi64` | glibc 2.17 | [Source-built std](#linux-targets-without-prebuilt-std). MIPS uses hard float, O32 or N64. |
| `{mipsisa32r6,mipsisa32r6el}-unknown-linux-gnu`, `{mipsisa64r6,mipsisa64r6el}-unknown-linux-gnuabi64` | glibc 2.23 | Source-built std. Use a Release 6 CPU and NaN-2008 runtime. |
| `riscv32gc-unknown-linux-gnu` | glibc 2.33 | Source-built std, RV32GC with ILP32D. |
| `riscv64gc-unknown-linux-gnu[.<glibc>]` | glibc 2.29 | Supports glibc 2.29 to 2.44. |
| `riscv64a23-unknown-linux-gnu[.<glibc>]` | glibc 2.39 | Supports glibc 2.39 to 2.44. Requires an [RVA23-capable CPU](https://doc.rust-lang.org/rustc/platform-support/riscv64a23-unknown-linux-gnu.html). For QEMU, use `QEMU_CPU=rva23u64` with a version that supports this profile. |
| `loongarch64-unknown-linux-gnu[.<glibc>]` | glibc 2.36 | Supports glibc 2.36 to 2.44. |
| `{x86_64,aarch64,i586,i686,powerpc64le}-unknown-linux-musl`, `{arm,armv5te,armv7}-unknown-linux-musleabi`, `{arm,armv7}-unknown-linux-musleabihf` | Static musl | Static linking via rustup's self-contained musl; `cdylib` and `-C target-feature=-crt-static` binaries link dynamically. |
| `{aarch64_be,mips,mipsel,riscv32gc,s390x}-unknown-linux-musl`, `{mips64,mips64el}-unknown-linux-muslabi64`, `mips64-openwrt-linux-musl` | Dynamic musl | [Source-built std](#linux-targets-without-prebuilt-std). MIPS32 and OpenWrt use soft float. The other MIPS64 targets use hard float. |
| `{riscv64gc,loongarch64,powerpc64}-unknown-linux-musl` | Dynamic musl | Rust executables and `cdylib` link dynamically by default. Use `-C target-feature=+crt-static` for static executables. |
| `x86_64-apple-darwin[.<version>]` | macOS 10.12 | Built-in `libSystem` and framework stubs; set `SDKROOT` for a full SDK. See [macOS](../guides/macos.md). |
| `aarch64-apple-darwin[.<version>]` | macOS 11.0 | Built-in `libSystem` and framework stubs; set `SDKROOT` for a full SDK. See [macOS](../guides/macos.md). |
| `{aarch64,x86_64,i686}-linux-android.<minSdk>`, `armv7-linux-androideabi.<minSdk>` | Explicit API required | [Rust and C JNI libraries](#android-jni-libraries) with NDK r28+ or the experimental portable backend. |
| `universal2-apple-darwin[.<version>]` | macOS 11.0 | Builds both macOS targets and merges binaries, dylibs, and `.a` archives into `target/universal2-apple-darwin/`. |
| `aarch64-apple-ios[.<version>]` | iOS 10.0 | ARM64 device, [Rust static libraries only](#ios-static-libraries). |
| `aarch64-apple-ios-sim[.<version>]` | iOS 14.0 | ARM64 simulator, [Rust static libraries only](#ios-static-libraries). |
| `{x86_64,i686}-pc-windows-gnu`, `{x86_64,aarch64}-pc-windows-gnullvm` | MinGW | Import libraries downloaded once from `static.rust-lang.org`. `windows-gnu` raw-dylib imports (`windows-sys` 0.60+) use a built-in `dlltool`. For ARM64 Windows with GNU/LLVM, use `aarch64-pc-windows-gnullvm`. |
| `{x86_64,aarch64,i686}-pc-windows-msvc` | MSVC SDK | Requires Microsoft's Visual C++ runtime and Windows SDK via `cargo portable fetch-msvc-sdk` or `CARGO_PORTABLE_MSVC_SDK`. See [Windows MSVC](../guides/windows-msvc.md). |
| `{x86_64,aarch64,i686}-unknown-freebsd[.<release>]` | FreeBSD 14 | Supports FreeBSD 14 or later. |
| `x86_64-unknown-netbsd[.<release>]` | NetBSD 10.1 | Supports NetBSD 10.1 or later. |
| `x86_64-unknown-illumos` | illumos sysroot 20210501 | Links against the libraries of the illumos sysroot Rust's own illumos builds use. C only: libc++ does not support illumos. |
| `x86_64-pc-solaris` | Solaris 11.4 | Links against the same illumos libraries and headers, which Solaris 11.4 runs binaries for. C functions illumos added after the fork link but may be missing at run time. C only. `sparcv9-sun-solaris` is not supported. |
| `wasm32-wasip1`, `wasm32-wasip2`, `wasm32-wasip1-threads` | WASI | C and C++ (`-fno-exceptions`; single-threaded for `wasip1`/`wasip2`, threaded for `wasip1-threads`). Older Apple Clang lacks the `wasm32` target; use Homebrew LLVM or `zig` on macOS. |

## Linux targets without prebuilt std

If rustup distributes the target for your toolchain, install it with `rustup target add <triple>`. A missing prebuilt component never triggers a source build. For a supported Linux target that rustc recognizes but rustup doesn't distribute, use nightly with its matching `rust-src`:

```sh
rustup toolchain install nightly --component rust-src
cargo +nightly portable doctor --target mips64-openwrt-linux-musl
cargo +nightly portable build --target mips64-openwrt-linux-musl
```

`doctor` checks prerequisites without building. On first use, cargo-portable runs Cargo's `-Zbuild-std` in a private workspace and caches the Rust libraries by compiler and target. It leaves rustup's installation unchanged. The initial build needs access to Cargo dependencies.

For these musl targets, install Clang, a POSIX shell, GNU Make, `ar` and `ranlib` even for pure Rust projects. cargo-portable downloads and verifies musl 1.2.5, builds its startup files and generates link stubs. Deploy with the matching musl loader and `libgcc_s.so.1`. These targets lack rustup's static unwinder, so use dynamic linking. For MIPS Release 6 under QEMU, set `QEMU_CPU=mips32r6-generic` or `QEMU_CPU=I6400` for 32 or 64 bits respectively.

## Dynamic musl targets

Rust and native C dependencies use ILP32D on RV32GC, LP64D on RV64GC and LoongArch, and big-endian ELFv2 on `powerpc64`. Use matching native libraries. Neither little-endian `powerpc64le` nor big-endian ELFv1 objects are compatible with `powerpc64-unknown-linux-musl`.

For [QEMU runs](../guides/building.md), pass `--runtime` a real musl root. Alpine's `riscv64` and `loongarch64` roots supply the corresponding loaders. Alpine only ships little-endian PowerPC64. For `qemu-ppc64`, use a big-endian musl root containing `/lib/ld-musl-powerpc64.so.1`. Upstream musl resolves the `libc.musl-ppc64.so.1` dependency to the loader itself, so no separate file with that name is needed.

For a target with rustup's self-contained musl, skip the runtime by linking statically:

```sh
RUSTFLAGS='-C target-feature=+crt-static' cargo portable run --target powerpc64-unknown-linux-musl --runner qemu
```

Rust skips `cdylib` output with `+crt-static`. Leave the default in place when building shared libraries.

## Version suffixes

These targets accept version suffixes:

- Android: `<triple>.<minSdk>` (required, for example `aarch64-linux-android.24`).
- Linux glibc: `<triple>.<major>.<minor>` (for example `aarch64-unknown-linux-gnu.2.17`).
- macOS and iOS: `<triple>.<major>.<minor>` or `<triple>.<major>.<minor>.<patch>` (for example `aarch64-apple-darwin.13.0`).
- FreeBSD and NetBSD: `<triple>.<major>` or `<triple>.<major>.<minor>` (for example `x86_64-unknown-freebsd.15`, `x86_64-unknown-netbsd.10.1`).

Always pass the plain Rust triple without a version suffix to `rustup target add`.

## Android JNI libraries

Install the [Android NDK](https://developer.android.com/ndk/downloads) r28 or newer and point `ANDROID_NDK_HOME` at its root. Set `crate-type = ["cdylib"]` under `[lib]` in `Cargo.toml`. For example, to build an ARM64 library for an app with `minSdk = 24`:

```sh
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
rustup target add aarch64-linux-android
cargo portable doctor --target aarch64-linux-android.24
cargo portable build --release --target aarch64-linux-android.24
```

The library lands in `target/aarch64-linux-android/release/`. Use `--isolated` to retain builds for different API levels. The suffix selects the minimum API for both native C compilation through `cc-rs` and linking. Use your app's `minSdk`, not its `targetSdk`. It must be at least 21 and within the installed NDK's platform range. Direct imports of newer symbols fail at link time.

`cargo-portable` uses the NDK's Clang, archiver, headers and runtime in place. It does not download or redistribute the NDK. The [JNI fixture](https://github.com/messense/cargo-portable/tree/main/tests/fixtures/android) shows how to call C from Rust and link `liblog`. Android support covers Rust and C shared libraries only. C++ runtime selection, CMake integration and app packaging are outside this scope.

NDK r28 and newer align 64-bit ELF load segments for [16 KB pages](https://developer.android.com/guide/practices/page-sizes) by default. Check the other native libraries, APK alignment and runtime page-size assumptions separately.

### Experimental Android builds without an NDK

On Linux, select the portable backend to build without an installed NDK. The first build downloads a single SHA-256-verified sysroot for all four ABIs and API levels. `doctor` reports whether the pack is available without downloading it. Use `prepare` to populate the cache ahead of time.

```sh
rustup target add aarch64-linux-android
export CARGO_PORTABLE_ANDROID_BACKEND=portable
cargo portable doctor --target aarch64-linux-android.21
cargo portable prepare --target aarch64-linux-android.21
cargo portable build --release --target aarch64-linux-android.21
```

The default backend (`ndk`) still uses `ANDROID_NDK_HOME`. Neither backend falls back to the other. For C dependencies, use bundled Clang or set `CLANG` to a system Clang.

For [offline builds](../guides/offline-and-cache.md), put [cross-sysroot-android-20261218.tar.xz](https://github.com/messense/cargo-portable/releases/download/android-20261218/cross-sysroot-android-20261218.tar.xz) in `CARGO_PORTABLE_DATA` and run `prepare --offline`. To use your own unpacked sysroot instead, set `CARGO_PORTABLE_ANDROID_SYSROOT` to its absolute path. From the repository root you can build one with `rustup component add llvm-tools` and `CLANG=clang-20 bash scripts/build-android-sysroot.sh /path/to/new-directory`. Use a new directory when rebuilding so Cargo notices the change.

The portable backend links Rust and C JNI shared libraries for all four ABIs at each API from 21 through 37. This range describes symbol map coverage, not device testing. It includes Bionic headers, JNI, Android logging, startup objects, static LLVM libunwind and link stubs for `libc`, `libm`, `libdl` and `liblog`. **Never package the stubs.** Android supplies those libraries at runtime. Package only your own output and any required third-party dependencies. C++, executables, CMake and other Android platform libraries are outside this first version.

## iOS static libraries

You can build a Rust library on Linux without Xcode or an Apple SDK. Set the crate type in `Cargo.toml`:

```toml
[lib]
crate-type = ["staticlib"]
```

Build one platform at a time. Both use ARM64, but they have different Mach-O platform IDs and cannot share a `lipo` archive.

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
cargo portable build --lib --release --target aarch64-apple-ios.15.0
cargo portable build --lib --release --target aarch64-apple-ios-sim.15.0
```

Use `target/aarch64-apple-ios/release/lib<name>.a` for a device and `target/aarch64-apple-ios-sim/release/lib<name>.a` for the simulator. The version suffix overrides `IPHONEOS_DEPLOYMENT_TARGET`; otherwise the defaults in the table apply. Set the consuming app's minimum version at least as high as the library's. Cargo-portable checks the archive members' architecture, platform, and deployment versions. Use `--isolated` to keep outputs for multiple versions. If passing `--message-format`, use JSON so cargo-portable can find the archives.

Only `build` (`b`) supports iOS. Native dependencies that use Apple headers or `xcrun` may need the matching Xcode SDK even for a static library. Link binaries, dynamic libraries, and required frameworks such as CoreFoundation in Xcode. The macOS stubs and `fetch-macos-sdk` do not provide iOS SDKs. Cargo-portable does not package XCFrameworks; see [Apple's XCFramework instructions](https://developer.apple.com/documentation/xcode/creating-a-multi-platform-binary-framework-bundle) to package the archives with your C headers.
