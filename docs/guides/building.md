# Building and running

Run Cargo commands through `cargo portable` with `--target` to cross-compile, pin OS baselines, isolate build outputs, select faster linkers, or run tests under emulators.

## Cargo subcommands

Pass `--target` to any Cargo build command:

```sh
cargo portable build --release --target x86_64-unknown-linux-gnu.2.17
cargo portable check --target aarch64-unknown-linux-musl
cargo portable test --no-run --target aarch64-apple-darwin
cargo portable build --release --target universal2-apple-darwin
```

Built-in Cargo subcommands are `build`, `check`, `clippy`, `test`, `run`, `rustc`, `doc`, `install`, and `bench`.

Other Cargo subcommands, including installed ones such as `cargo nextest`, receive the same cross-compilation environment. Place `--target` after the third-party subcommand words:

```sh
cargo portable nextest run --target x86_64-unknown-linux-gnu.2.17
```

Without an explicit `--target`, Cargo subcommands pass through to Cargo without preparing wrappers or a sysroot. Cargo's own target configuration still applies. For `cargo portable metadata --filter-platform`, `cargo-portable` strips supported glibc and BSD version suffixes before Cargo queries `rustc`. Arguments after `--` pass through unchanged.

### Selecting a toolchain

Put the rustup toolchain selector before `portable`:

```sh
cargo +nightly portable build --target aarch64-unknown-linux-gnu.2.17
```

### Installing crates

`cargo portable install` works from any directory, matching `cargo install`:

```sh
cargo portable install --target x86_64-unknown-linux-musl ripgrep
```

## Pinning glibc, BSD, and macOS versions

Append a version suffix to `--target` to set the minimum OS runtime version:

- **Linux glibc**: `--target aarch64-unknown-linux-gnu.2.17` pins glibc 2.17 (`manylinux2014`). Without a suffix, glibc targets default to the oldest version Rust supports on that architecture (2.17 on most targets, 2.29 on `riscv64gc`, 2.36 on `loongarch64`, and 2.39 on `riscv64a23`).
- **FreeBSD, NetBSD and OpenBSD**: `--target x86_64-unknown-freebsd.15`, `--target x86_64-unknown-netbsd.10.1` or `--target x86_64-unknown-openbsd.7.8` pins the minimum OS release.
- **macOS**: `--target aarch64-apple-darwin.13.0` or `--target universal2-apple-darwin.12.0` sets the deployment target. See the [macOS guide](macos.md) for defaults and rules.

## Keeping versioned builds isolated

By default, Cargo places every version of a target under `target/<triple>/`, so building `.2.17` after `.2.28` overwrites previous artifacts. Pass `--isolated` to separate outputs by target spec, and pass `--audit` to check the produced binaries right after Cargo succeeds. The flags work independently:

```sh
cargo portable build --isolated --audit --target x86_64-unknown-linux-gnu.2.17
cargo portable build --isolated --audit --target x86_64-unknown-linux-gnu.2.34
```

`--isolated` puts the first build under `target/cargo-portable/isolated/x86_64-unknown-linux-gnu.2.17/x86_64-unknown-linux-gnu/debug/`. `--target-dir` or Cargo's configured target directory replaces the leading `target/`. When you pass multiple targets in one command, they share a directory keyed by the sorted set of deployment targets. Run separate commands for different version pins of the same triple.

## Auditing during builds

When you pass `--audit` to a build command, `cargo-portable` checks every executable and shared library that Cargo reported after the build succeeds, including cached outputs and merged `universal2` images. It skips host build scripts, proc macros, and static archives.

The checks match `cargo portable audit --target`: architecture, interpreter path and glibc requirements on Linux GNU, architecture and interpreter path on musl, the BSDs, illumos and Solaris (with warnings for FreeBSD symbol versions newer than the release), slices and explicit deployment pins on macOS, and format and architecture on Windows. Android and WASI targets, missing linked outputs, or failed checks return a nonzero exit status. Diagnostics go to stderr. With `--message-format=json`, stdout remains Cargo's JSON stream, so check the command exit status in CI even when Cargo reports `build-finished` success.

See [Auditing binaries](auditing.md) for standalone and recursive auditing.

## Embedding Rust dependencies with cargo-auditable

Use [cargo-auditable](https://crates.io/crates/cargo-auditable) to embed the Rust dependency tree in a cross-compiled binary:

```sh
cargo install cargo-auditable
cargo portable auditable build --release --target aarch64-unknown-linux-gnu.2.17
```

To also check the binary's architecture and glibc requirements, run `cargo portable audit` separately. Adding `--audit` to `auditable build` forwards it to `cargo build`, which rejects it. For a binary named `hello`, run:

```sh
cargo portable audit --target aarch64-unknown-linux-gnu.2.17 target/aarch64-unknown-linux-gnu/release/hello
```

## Faster linking with mold or wild

Links use `rust-lld` by default. For Linux targets, pass `-fuse-ld=mold` or `-fuse-ld=wild` to link with [mold](https://github.com/rui314/mold) or [wild](https://github.com/davidlattimore/wild) while keeping the same sysroot and glibc pin:

```toml
# .cargo/config.toml
[target.x86_64-unknown-linux-gnu]
rustflags = ["-C", "link-arg=-fuse-ld=mold"]
```

The linker must be on `PATH`, or given as an explicit path (`-fuse-ld=/path/to/mold`). Clang's `--ld-path=/path/to/mold` also works and takes precedence over `-fuse-ld=`.

`mold` works on every Linux target. `wild` works on `x86_64`, `aarch64`, `riscv64gc`, and `loongarch64`. Other targets fall back to `rust-lld` and print a note. Neither `mold` nor `wild` links LLVM bitcode, so cross-language LTO (`-Clinker-plugin-lto`) requires `rust-lld`.

## Profile-guided optimization

`-C profile-generate` and `-C instrument-coverage` link LLVM's profile runtime, the `profiler_builtins` crate. rustup's standard library lacks it on many targets, among them `i686-unknown-linux-musl`, `armv5te-unknown-linux-gnueabi`, `thumbv7neon-unknown-linux-gnueabihf`, the soft-float ARM and `armv7-unknown-linux-musleabihf` targets, `i686-unknown-freebsd`, `x86_64-unknown-netbsd`, illumos and Solaris, so rustc fails with `can't find crate for profiler_builtins`. When the target's rustflags ask for either option and its standard library has no runtime, `cargo-portable` builds one with Clang and the selected `rustc`, caches it, and points rustc at it with `-L all=`. rustup's installation stays unchanged.

```sh
RUSTFLAGS="-C profile-generate=/tmp/pgo" cargo portable build --release --target armv7-unknown-linux-musleabihf
qemu-arm target/armv7-unknown-linux-musleabihf/release/app
llvm-profdata merge -o /tmp/pgo.profdata /tmp/pgo
RUSTFLAGS="-C profile-use=/tmp/pgo.profdata" cargo portable build --release --target armv7-unknown-linux-musleabihf
```

Use the `llvm-profdata` of the same toolchain (`rustup component add llvm-tools`). The runtime supports Linux, FreeBSD, NetBSD, illumos and Solaris targets with a Rust toolchain on LLVM 23, as `rustc -vV` reports. For plain Cargo or maturin, set the rustflags before running `cargo portable env`, which then adds the runtime to `RUSTFLAGS` or to the target's `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`, whichever carries them.

## Running cross-compiled programs and tests

`run` and `test` use Cargo's normal execution behavior by default. To execute a single target through an emulator, install the emulator on `PATH` and pass `--runner` before `--`. Cargo forwards everything after `--` to the program or test harness:

```sh
cargo portable run --target aarch64-unknown-linux-gnu.2.17 \
  --runner qemu --runtime /usr/aarch64-linux-gnu -- 'two words'
cargo portable test --target armv7-unknown-linux-musleabihf --runner qemu -- --nocapture
cargo portable run --target x86_64-pc-windows-gnu --runner wine
cargo portable test --target wasm32-wasip1 --runner wasmtime
```

### Emulator behavior

- **Linux (`qemu`)**: selects the QEMU user-mode executable for the target, such as `qemu-aarch64`. Static musl binaries need no runtime. For glibc or dynamic musl binaries, pass `--runtime <root>` pointing to a root directory containing the target loader and real shared libraries. For example, on Debian, install `qemu-user`, `libc6-arm64-cross`, and `libgcc-s1-arm64-cross` for the AArch64 command above. `--runtime` sets `QEMU_LD_PREFIX` (the equivalent of `qemu -L`). The glibc version suffix controls linking only. **The generated sysroot contains link stubs and cannot run programs.**
- **Windows (`wine`)**: runs Windows targets supported by your Wine installation.
- **WASI (`wasmtime`)**: runs WASI targets with Wasmtime.

An existing Cargo runner in `.cargo/config.toml`, `CARGO_TARGET_<TRIPLE>_RUNNER`, or `--config` takes precedence over `--runner` and `--runtime`. Use Cargo's runner setting when you need custom commands or flags.
