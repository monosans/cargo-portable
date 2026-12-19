#!/usr/bin/env bash
# Cross build the test fixtures for every target, and run the results.
#
# usage: scripts/ci-test.sh build <out dir>        build every fixture for every target and
#                                                   copy the results to <out dir>
#        scripts/ci-test.sh build-c <out dir>      the same for the C and C++ fixtures only
#        scripts/ci-test.sh build-msvc <out dir>   build Windows fixtures with the MSVC SDK
#        scripts/ci-test.sh build-corpus <out dir> build the real-world -sys crate corpus
#        scripts/ci-test.sh run <dir>...            run each binary this host can run
#
# Any host (Linux, macOS, Windows) builds every target. FreeBSD, NetBSD,
# illumos and Solaris binaries run on those OSes with scripts/bsd-run.sh. Running depends on the
# host: Linux runs the Linux binaries (under qemu-user for other architectures;
# glibc 2.17 ones with CentOS 7's own ld-2.17.so as their interpreter where
# CentOS 7 had that architecture, the rest against Debian's cross glibc) and the Windows ones
# under wine when it is installed; macOS runs the Darwin binaries (x86_64 under
# Rosetta); Windows runs the Windows binaries.
#
# env: CARGO_PORTABLE_BIN  the cargo-portable executable (default target/release/cargo-portable);
#                          `run` on Linux audits glibc binaries with it
#      CARGO_PORTABLE_DATA the header pack, for the C/C++ fixtures
#      CLANG               the clang to build them with (libc++ needs clang 16 or newer)
#      ZIGLANG_PYTHON      a python with the `ziglang` package: on Linux and macOS the C
#                          fixtures then build with no clang on PATH, so cargo-portable
#                          must find zig through this python
#      CI_HELLO_TARGETS    space-separated targets that replace HELLO_TARGETS
#      CI_C_TARGETS        the same for C_TARGETS (and skips bindgen and WASI)
#      CORPUS_TARGETS      the same for the corpus targets
#      CI_JOBS             how many C targets `build` builds at once (default: the CPU count)
#      CI_SHARD            k/n: `build` builds every nth target of each list, from the kth,
#                          so n hosts split one host's builds
#      ALPINE_ROOT         Alpine minirootfs extracted into one directory per Alpine arch
#                          (x86_64, x86, aarch64, armv7, ppc64le), for running the
#                          dynamically linked musl binaries on Linux with its loader
#      CENTOS7_ROOT        CentOS 7 glibc + libgcc RPMs extracted into one directory per
#                          RPM arch (x86_64, i686, aarch64, armv7hl, ppc64le), for running on
#                          Linux; patchelf points the binaries at it
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
fixtures=$root/tests/fixtures
failures=0

case $(uname -s) in
Linux) host=linux ;;
Darwin) host=macos ;;
MINGW* | MSYS* | CYGWIN*) host=windows ;;
*) echo "unknown host $(uname -s)" >&2; exit 2 ;;
esac

HELLO_TARGETS=(
    x86_64-unknown-linux-gnu.2.17 aarch64-unknown-linux-gnu.2.17 armv7-unknown-linux-gnueabihf.2.17
    x86_64-unknown-linux-gnu.2.34 aarch64-unknown-linux-gnu.2.34 armv7-unknown-linux-gnueabihf.2.34
    i686-unknown-linux-gnu.2.17 powerpc64le-unknown-linux-gnu.2.17 s390x-unknown-linux-gnu.2.17
    riscv64gc-unknown-linux-gnu.2.29 loongarch64-unknown-linux-gnu.2.36 armv5te-unknown-linux-gnueabi.2.17
    powerpc-unknown-linux-gnu.2.17
    x86_64-unknown-linux-musl aarch64-unknown-linux-musl i686-unknown-linux-musl
    armv7-unknown-linux-musleabihf powerpc64le-unknown-linux-musl
    x86_64-pc-windows-gnu i686-pc-windows-gnu x86_64-pc-windows-gnullvm aarch64-pc-windows-gnullvm
    aarch64-apple-darwin x86_64-apple-darwin universal2-apple-darwin
    x86_64-unknown-freebsd aarch64-unknown-freebsd i686-unknown-freebsd x86_64-unknown-netbsd
    x86_64-unknown-illumos x86_64-pc-solaris
)
C_TARGETS=(
    aarch64-unknown-linux-gnu.2.17 x86_64-unknown-linux-gnu.2.17 armv7-unknown-linux-gnueabihf.2.17
    i686-unknown-linux-gnu.2.17 aarch64-unknown-linux-musl x86_64-unknown-linux-musl
    armv7-unknown-linux-musleabihf x86_64-pc-windows-gnu i686-pc-windows-gnu
    x86_64-pc-windows-gnullvm aarch64-pc-windows-gnullvm aarch64-apple-darwin x86_64-apple-darwin
    x86_64-unknown-freebsd aarch64-unknown-freebsd i686-unknown-freebsd x86_64-unknown-netbsd
    x86_64-unknown-illumos x86_64-pc-solaris
)
WASI_TARGETS=(wasm32-wasip1 wasm32-wasip2)
BINDGEN_TARGETS=(
    x86_64-unknown-linux-gnu.2.17 aarch64-unknown-linux-gnu.2.17
    aarch64-unknown-linux-musl x86_64-pc-windows-gnu aarch64-apple-darwin
)

expected() {
    case $1 in
    hello) echo "hello args=1 map=3 unwind_ok=true t=true" ;;
    ctest) echo "sha256(abc)=[ba, 78, 16, bf] sqlite=3" ;;
    cpptest) echo "from C++: map=2 caught=1 thread_tls=3 rt=1" ;;
    onestep | cmake) echo "cdriver add=5" ;;
    rustlib | rustlibdyn) echo "rustlib linkme=3 inventory=2 add=5" ;;
    rustlibtest) echo "test result: ok. 1 passed" ;;
    cdylib) echo "cdylib add=5" ;;
    sysdeps) echo "sysdeps jemalloc=true zng=true zlib=2" ;;
    wasic | wasionestep) echo "wasic add=5" ;;
    wasicpp) echo "wasicpp add=5" ;;
    bindgen) echo "bindgen sum=5" ;;
    corpus) echo "corpus aws_lc=true openssl=true zstd=true bzip2=true git2=true probe=true" ;;
    esac
}

pass() { echo "ok   $1"; }
fail() {
    echo "FAIL $1: $2"
    failures=$((failures + 1))
}

# A PATH with cargo, rustc and cargo-portable, plus clang as clang and cc when
# asked, so pure-Rust builds prove they need no C toolchain. Windows keeps its
# PATH: it has no cc to hide, and MSVC (which links build scripts) needs it.
make_path() {
    if [[ $host == windows ]]; then
        echo "$(dirname "$bin"):$PATH"
        return
    fi
    local dir
    dir=$(mktemp -d)
    ln -s "$(command -v cargo)" "$(command -v rustc)" "$dir/"
    ln -s "$bin" "$dir/cargo-portable"
    if (($# > 0)); then
        # Build dependencies compiling host C need the host archiver and assembler.
        for host_tool in ar as; do
            if p=$(command -v "$host_tool" 2>/dev/null); then
                ln -s "$p" "$dir/$host_tool"
            fi
        done
    fi
    if [[ -n ${ZIGLANG_PYTHON:-} && $# -gt 0 ]]; then
        # Build scripts still link for the host with cc.
        ln -s "$(command -v cc)" "$dir/cc"
        echo "$dir:$(dirname "$ZIGLANG_PYTHON")"
        return
    fi
    for tool in "$@"; do
        ln -s "${CLANG:-$(command -v clang)}" "$dir/$tool"
    done
    echo "$dir"
}

# build_one <fixture> <target> <PATH> <out dir>
build_one() {
    local name="$1 $2" triple=${2%%.*} ext=""
    [[ $2 == *windows* ]] && ext=.exe
    [[ $2 == wasm32-* ]] && ext=.wasm
    if (cd "$fixtures/$1" && PATH=$3 cargo portable build -q --release --target "$2"); then
        cp "${CARGO_TARGET_DIR:-$fixtures/$1/target}/$triple/release/$1$ext" "$4/$1--$2$ext"
        pass "build $name"
    else
        fail "build $name" "build failed"
    fi
}

# build_wasi <target> <PATH> <out dir>: C via cc-rs, a one-step cc link, and
# a one-step C++ link (building libc++ for WASI).
build_wasi() {
    build_one wasic "$1" "$2" "$3"
    local work cc cxx
    work=$(mktemp -d)
    eval "$(cd "$fixtures/wasic" && PATH=$2 cargo portable env --target "$1")"
    cc=CC_${1//-/_}
    cxx=CXX_${1//-/_}
    printf '#include <stdio.h>\nint main(void) { puts("wasic add=5"); return 0; }\n' >"$work/main.c"
    if (cd "$work" && "${!cc}" main.c -o wasionestep.wasm); then
        cp "$work/wasionestep.wasm" "$3/wasionestep--$1.wasm"
        pass "build wasionestep $1"
    else
        fail "build wasionestep $1" "build failed"
    fi
    cat <<'EOF' >"$work/main.cpp"
#include <cstdio>
#include <string>
int main() {
    std::string s = "wasicpp";
    std::printf("%s add=%d\n", s.c_str(), 2 + 3);
    return 0;
}
EOF
    if (cd "$work" && "${!cxx}" main.cpp -o wasicpp.wasm); then
        cp "$work/wasicpp.wasm" "$3/wasicpp--$1.wasm"
        pass "build wasicpp $1"
    else
        fail "build wasicpp $1" "build failed"
    fi
    rm -rf "$work"
}

# True when libclang is installed on the host for the bindgen fixture.
has_libclang() {
    [[ -z ${ZIGLANG_PYTHON:-} ]] || return 1
    case ${CLANG:-} in
    *zig | *zig.exe) return 1 ;;
    esac
    if [[ -n ${LIBCLANG_PATH:-} ]]; then
        return 0
    fi
    case $host in
    linux)
        compgen -G "/usr/lib/llvm-*/lib/libclang*.so*" >/dev/null ||
            compgen -G "/usr/lib/*/libclang*.so*" >/dev/null ||
            compgen -G "/usr/lib/libclang*.so*" >/dev/null
        ;;
    macos)
        local dev
        dev=$(xcode-select -p 2>/dev/null || true)
        [[ -f /Library/Developer/CommandLineTools/usr/lib/libclang.dylib ]] ||
            [[ -n $dev && (-f "$dev/Toolchains/XcodeDefault.xctoolchain/usr/lib/libclang.dylib" || -f "$dev/usr/lib/libclang.dylib") ]]
        ;;
    windows)
        [[ -f "/c/Program Files/LLVM/bin/libclang.dll" ]] || command -v libclang.dll >/dev/null
        ;;
    esac
}

# Exercise automatic header selection on glibc and explicit exports elsewhere.
build_bindgen() {
    local triple=${1%%.*} ext=""
    [[ $1 == *windows* ]] && ext=.exe
    if (
        cd "$fixtures/bindgen"
        if [[ $1 == *-linux-gnu* ]]; then
            PATH=$2 cargo portable build -q --release --target "$1"
        else
            eval "$(PATH=$2 cargo portable env --bindgen --target "$1")"
            PATH=$2 cargo build -q --release --target "$triple"
        fi
    ); then
        cp "${CARGO_TARGET_DIR:-$fixtures/bindgen/target}/$triple/release/bindgen$ext" "$3/bindgen--$1$ext"
        pass "build bindgen $1"
    else
        fail "build bindgen $1" "build failed"
    fi
}

# build_driver <target> <PATH> <out dir>: the cdriver fixture with the wrappers
# as plain compilers, the way build systems use them: one `c++ main.cpp util.c`
# (autoconf's pattern), and CMake, whose checks link test programs, with the
# toolchain file `env --cmake` names and the -w the cmake crate passes.
build_driver() {
    local triple=${1%%.*} ext="" work cxx toolchain
    [[ $1 == *windows* ]] && ext=.exe
    work=$(mktemp -d)
    # The wrappers' variables. Not `source <(...)`: macOS's bash 3.2 reads
    # nothing from a process substitution there.
    eval "$(cd "$fixtures/hello" && PATH=$2 cargo portable env --cmake --target "$1")"
    cxx=CXX_${triple//-/_} toolchain=CMAKE_TOOLCHAIN_FILE_${triple//-/_}
    if (cd "$work" && "${!cxx}" "$fixtures/cdriver/main.cpp" "$fixtures/cdriver/util.c" -o "onestep$ext"); then
        cp "$work/onestep$ext" "$3/onestep--$1$ext"
        pass "build onestep $1"
    else
        fail "build onestep $1" "build failed"
    fi
    if cmake -S "$fixtures/cdriver" -B "$work/cmake" -G "Unix Makefiles" \
        -DCMAKE_TOOLCHAIN_FILE="${!toolchain}" -DCMAKE_C_FLAGS=-w -DCMAKE_CXX_FLAGS=-w >"$work/log" 2>&1 &&
        cmake --build "$work/cmake" >>"$work/log" 2>&1; then
        cp "$work/cmake/cdriver$ext" "$3/cmake--$1$ext"
        pass "build cmake $1"
    else
        cat "$work/log"
        fail "build cmake $1" "build failed"
    fi
    rm -rf "$work"
}

# build_rustlib <target> <PATH> <out dir>: the rustlib fixture's binary, its
# cdylib (rustc builds none for static musl), and its unit tests as built by
# `cargo test`. Its proc macros link for the host, so PATH needs a cc.
build_rustlib() {
    local triple=${1%%.*} ext="" dir lib exe
    [[ $1 == *windows* ]] && ext=.exe
    dir=$fixtures/rustlib/target/$triple/release
    if (cd "$fixtures/rustlib" && PATH=$2 cargo portable build -q --release --target "$1"); then
        cp "$dir/rustlib$ext" "$3/rustlib--$1$ext"
        for lib in librustlib.so librustlib.dylib rustlib.dll; do
            if [[ -f $dir/$lib ]]; then cp "$dir/$lib" "$3/cdylib--$1.${lib##*.}"; fi
        done
        pass "build rustlib $1"
    else
        fail "build rustlib $1" "build failed"
    fi
    # Without crt-static, musl links dynamically and rustc builds the cdylib.
    if [[ $1 == *-linux-musl* ]]; then
        local dyn=$fixtures/rustlib/target/dynamic
        if (cd "$fixtures/rustlib" && PATH=$2 CARGO_TARGET_DIR=$dyn RUSTFLAGS="-Ctarget-feature=-crt-static" \
            cargo portable build -q --release --target "$1"); then
            cp "$dyn/$triple/release/rustlib" "$3/rustlibdyn--$1"
            cp "$dyn/$triple/release/librustlib.so" "$3/cdylib--$1.so"
            pass "build rustlibdyn $1"
        else
            fail "build rustlibdyn $1" "build failed"
        fi
    fi
    if exe=$(cd "$fixtures/rustlib" && PATH=$2 cargo portable test -q --release --lib --no-run \
        --target "$1" --message-format=json | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1) &&
        [[ -n $exe ]] && cp "${exe//\\\\/\\}" "$3/rustlibtest--$1$ext"; then
        pass "build rustlibtest $1"
    else
        fail "build rustlibtest $1" "build failed"
    fi
}

# check_host_fresh <PATH>: after rustlib has been built for every target,
# building it again for the host's own triple must compile nothing. Cargo
# applies a host triple's linker to proc macros and build scripts too, so a
# build that set it there would rebuild them after every other target.
check_host_fresh() {
    local triple t log
    triple=$(rustc -vV | sed -n 's/^host: //p')
    for t in "${HELLO_TARGETS[@]}"; do
        [[ ${t%%.*} == "$triple" ]] || continue
        if log=$(cd "$fixtures/rustlib" && PATH=$1 cargo portable build --release --target "$t" 2>&1) &&
            ! grep -q Compiling <<<"$log"; then
            pass "fresh rustlib $t"
        else
            echo "$log"
            fail "fresh rustlib $t" "rebuilt after the other targets"
        fi
        return
    done
}

# check_install <target> <PATH>: `cargo portable install` from a directory
# outside any Cargo project, as users run it from a plain shell. The
# installed binary must exist and nothing may be written to that directory.
check_install() {
    local work ext=""
    [[ $1 == *windows* ]] && ext=.exe
    work=$(mktemp -d)
    mkdir "$work/cwd"
    if (cd "$work/cwd" && PATH=$2 cargo portable install -q --locked --path "$fixtures/hello" \
        --target "$1" --root "$work/root" --target-dir "$work/target") &&
        [[ -f $work/root/bin/hello$ext && -z $(ls -A "$work/cwd") ]]; then
        pass "install hello $1"
    else
        fail "install hello $1" "install outside a project failed"
    fi
    rm -rf "$work"
}

# check_mingw_crt <target>...: the crt2.o (executables) and dllcrt2.o (DLLs)
# each windows-gnu(llvm) link starts with, picked as link.rs's mingw() does:
# the prepared sysroot's copy, which replaces rust-std's where it is unusable
# (i686-pc-windows-gnu's are x86_64 objects), else rust-std's self-contained
# one. Each must exist and be a COFF object for the target's machine.
check_mingw_crt() {
    local t sr sc crt f machine want from
    for t in "$@"; do
        case $t in
        x86_64-pc-windows-*) want=8664 ;;
        i686-pc-windows-*) want=014c ;;
        aarch64-pc-windows-*) want=aa64 ;;
        *) continue ;;
        esac
        sr=$(PATH=$(dirname "$bin"):$PATH cargo portable sysroot --target "$t" 2>/dev/null | tail -n 1) || sr=""
        sc=$(rustc --print target-libdir --target "$t")
        if [[ $host == windows ]]; then
            sc=$(cygpath -u "$sc")
            [[ -z $sr ]] || sr=$(cygpath -u "$sr")
        fi
        sc=$sc/self-contained
        for crt in crt2.o dllcrt2.o; do
            if [[ -n $sr && -f $sr/$crt ]]; then
                f=$sr/$crt from=sysroot
            else
                f=$sc/$crt from=rust-std
            fi
            # IMAGE_FILE_HEADER.Machine, little-endian, at offset 0.
            machine=$(od -An -tx1 -N2 "$f" 2>/dev/null | awk '{print $2 $1}')
            if [[ $machine == "$want" ]]; then
                pass "crt $crt $t ($from)"
            else
                fail "crt $crt $t ($from)" "$f has machine ${machine:-none}, want $want"
            fi
        done
    done
}

# build_c <target> <PATH> <out dir>: the C and C++ fixtures for one target.
build_c() {
    # ring 0.17 (used by ctest) does not support these architectures.
    case $1 in
    powerpc64le-* | s390x-* | armv5te-* | riscv64gc-* | loongarch64-*) ;;
    *) build_one ctest "$1" "$2" "$3" ;;
    esac
    # libc++ supports neither illumos nor Solaris, and cdriver is C++.
    local cxx=1
    case $1 in
    *-illumos | *-solaris) cxx= ;;
    *) build_one cpptest "$1" "$2" "$3" ;;
    esac
    # Windows hosts have no make for CMake's Makefile generator or for
    # configure scripts.
    if [[ $host != windows ]]; then
        if [[ -n $cxx ]]; then
            build_driver "$1" "$2" "$3"
        fi
        # configure and CMake need the host's sh, make and cmake. CLANG
        # keeps any other clang on PATH from being picked.
        # Not for Windows on Arm: cross compiling, zlib-ng ignores the
        # compiler and reads CMAKE_SYSTEM_PROCESSOR, whose ARM64 (what
        # the cmake crate passes) it takes for x86.
        if [[ -z ${ZIGLANG_PYTHON:-} && $1 != aarch64-pc-windows-* ]]; then
            CLANG=$(PATH=$2 command -v clang) build_one sysdeps "$1" "$2:$PATH" "$3"
        fi
    fi
}

# build_c_all <PATH> <out dir> <target>...: build_c for every target, in
# CI_JOBS lanes at once. Most of the time goes to single-threaded C compiles
# (sqlite's amalgamation, configure, CMake's checks), so serial builds leave
# the runner's other cores idle. Each lane has its own target directory, as
# cargo locks one for the whole build. Lanes take every CI_JOBS-th target
# (bash 3.2 on macOS has no `wait -n`); the logs print in target order.
build_c_all() {
    local path=$1 out=$2 jobs work i j n
    shift 2
    local targets=("$@") pids=()
    jobs=${CI_JOBS:-$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2)}
    work=$(mktemp -d)
    for ((i = 0; i < jobs && i < ${#targets[@]}; i++)); do
        (
            export CARGO_TARGET_DIR=$work/target$i
            for ((j = i; j < ${#targets[@]}; j += jobs)); do
                build_c "${targets[j]}" "$path" "$out" >"$work/log-$j" 2>&1
            done
        ) &
        pids+=($!)
    done
    for i in "${!pids[@]}"; do
        wait "${pids[i]}" || fail "build lane $i" "exited early"
    done
    for ((j = 0; j < ${#targets[@]}; j++)); do
        cat "$work/log-$j" 2>/dev/null || true
        # A lane that died early leaves no log; grep -c then prints nothing.
        n=$(grep -c '^FAIL ' "$work/log-$j" 2>/dev/null) || true
        failures=$((failures + ${n:-0}))
    done
    rm -rf "$work"
}

# shard <target>...: the targets CI_SHARD (k/n) builds: every nth, from the kth.
shard() {
    local k=${CI_SHARD%/*} n=${CI_SHARD#*/} i=0 t
    for t in "$@"; do
        if ((i % n == k - 1)); then printf '%s ' "$t"; fi
        i=$((i + 1))
    done
}

# build <out dir> [c]: with c, only the C and C++ fixtures.
build() {
    local out=${1:?usage: $0 build <out dir>} t
    bin=$(cd "$root" && realpath "${CARGO_PORTABLE_BIN:-target/release/cargo-portable}")
    mkdir -p "$out"
    local nocc clang_path
    nocc=$(make_path)
    clang_path=$(make_path clang cc)
    local c_targets=("${C_TARGETS[@]}")
    if [[ -n ${CI_C_TARGETS:-} ]]; then
        read -r -a c_targets <<<"$CI_C_TARGETS"
    fi
    if [[ -n ${CI_HELLO_TARGETS:-} ]]; then
        read -r -a HELLO_TARGETS <<<"$CI_HELLO_TARGETS"
    fi
    if [[ -n ${CI_SHARD:-} ]]; then
        read -r -a HELLO_TARGETS <<<"$(shard "${HELLO_TARGETS[@]}")"
        read -r -a c_targets <<<"$(shard "${c_targets[@]}")"
        read -r -a BINDGEN_TARGETS <<<"$(shard "${BINDGEN_TARGETS[@]}")"
        read -r -a WASI_TARGETS <<<"$(shard "${WASI_TARGETS[@]}")"
    fi
    if [[ ${2:-} == c ]]; then
        check_mingw_crt "${c_targets[@]}"
    else
        check_mingw_crt "${HELLO_TARGETS[@]}"
        for t in "${HELLO_TARGETS[@]}"; do
            build_one hello "$t" "$nocc" "$out"
            # linkme, which rustlib uses, has no NetBSD or Solaris support.
            [[ $t == universal2-* || $t == *-netbsd* || $t == *-solaris ]] || build_rustlib "$t" "$clang_path" "$out"
        done
        check_host_fresh "$clang_path"
        for t in "${HELLO_TARGETS[@]}"; do
            [[ $t == universal2-* ]] && continue
            check_install "$t" "$nocc"
            break
        done
    fi
    build_c_all "$clang_path" "$out" "${c_targets[@]}"
    if [[ -z ${CI_C_TARGETS:-} ]]; then
        if has_libclang; then
            for t in "${BINDGEN_TARGETS[@]}"; do
                if [[ $host == windows ]]; then
                    build_bindgen "$t" "$clang_path" "$out"
                else
                    CLANG=$(PATH=$clang_path command -v clang) build_bindgen "$t" "$clang_path:$PATH" "$out"
                fi
            done
        fi
        # Older Apple clang (such as Xcode 16 on macos-15) omits the wasm32 backend.
        if [[ $host != macos || -n ${ZIGLANG_PYTHON:-} ]] || PATH=$clang_path "${CLANG:-clang}" --target=wasm32-wasip1 -c -x c /dev/null -o /dev/null 2>/dev/null; then
            for t in "${WASI_TARGETS[@]}"; do
                build_wasi "$t" "$clang_path" "$out"
            done
        fi
    fi
}

# Only the MSVC job has an SDK. Keep bindgen mandatory on both architectures.
build_msvc() {
    local out=${1:?usage: $0 build-msvc <out dir>} t
    local tools="$(dirname "${CARGO_PORTABLE_BIN:-$root/target/release/cargo-portable}"):$PATH"
    mkdir -p "$out"
    for t in x86_64-pc-windows-msvc i686-pc-windows-msvc; do
        build_one hello "$t" "$tools" "$out"
        build_one ctest "$t" "$tools" "$out"
        build_one cpptest "$t" "$tools" "$out"
        build_bindgen "$t" "$tools" "$out"
    done
}

# build_corpus <out dir>: build tests/corpus across CORPUS_TARGETS (uses full
# host PATH since openssl-src needs perl/make and aws-lc-sys needs cmake).
build_corpus() {
    local out=${1:?usage: $0 build-corpus <out dir>} t triple ext
    bin=$(cd "$root" && realpath "${CARGO_PORTABLE_BIN:-target/release/cargo-portable}")
    mkdir -p "$out"
    # glibc targets on both sides of the ABI changes the probes check (see
    # check_probe_abi): stat in 2.33, libpthread and 32-bit time64 in 2.34.
    local targets=(
        x86_64-unknown-linux-gnu.2.17
        aarch64-unknown-linux-gnu.2.17
        armv7-unknown-linux-gnueabihf.2.17
        i686-unknown-linux-gnu.2.17
        x86_64-unknown-linux-gnu.2.33
        x86_64-unknown-linux-gnu.2.34
        aarch64-unknown-linux-gnu.2.34
        armv7-unknown-linux-gnueabihf.2.34
        i686-unknown-linux-gnu.2.34
        x86_64-unknown-linux-musl
        aarch64-unknown-linux-musl
        i686-unknown-linux-musl
        aarch64-apple-darwin
        x86_64-apple-darwin
        x86_64-unknown-freebsd
    )
    if [[ -n ${CORPUS_TARGETS:-} ]]; then
        read -r -a targets <<<"$CORPUS_TARGETS"
    fi
    for t in "${targets[@]}"; do
        triple=${t%%.*} ext=""
        [[ $t == *windows* ]] && ext=.exe
        if (cd "$root/tests/corpus" && PATH="$(dirname "$bin"):$PATH" cargo portable build -q --release --target "$t"); then
            cp "$root/tests/corpus/target/$triple/release/corpus$ext" "$out/corpus--$t$ext"
            pass "build corpus $t"
        else
            fail "build corpus $t" "build failed"
        fi
    done
}

# For a Linux target: its qemu-user ("-" when native), Debian cross libc
# triple, and CentOS 7 RPM arch and library dir ("-" when CentOS 7 lacks it).
linux_arch() {
    case $1 in
    x86_64-*) echo "- x86_64-linux-gnu x86_64 lib64" ;;
    i686-*) echo "qemu-i386 i686-linux-gnu i686 lib" ;;
    aarch64-*) echo "qemu-aarch64 aarch64-linux-gnu aarch64 lib64" ;;
    armv7-*) echo "qemu-arm arm-linux-gnueabihf armv7hl lib" ;;
    armv5te-*) echo "qemu-arm arm-linux-gnueabi - -" ;;
    powerpc-*) echo "qemu-ppc powerpc-linux-gnu - -" ;;
    powerpc64le-*) echo "qemu-ppc64le powerpc64le-linux-gnu ppc64le lib64" ;;
    s390x-*) echo "qemu-s390x s390x-linux-gnu - -" ;;
    riscv64gc-*) echo "qemu-riscv64 riscv64-linux-gnu - -" ;;
    loongarch64-*) echo "qemu-loongarch64 loongarch64-linux-gnu - -" ;;
    esac
}

# How to run <target>'s binaries on this host; empty when it cannot.
runner() {
    case $host:$1 in
    # No CI host runs Windows on Arm.
    *:aarch64-pc-windows-*) ;;
    linux:*-linux-*)
        local qemu deb c7 libdir
        read -r qemu deb c7 libdir <<<"$(linux_arch "$1")"
        [[ -n $qemu ]] || return 0
        [[ $qemu == - ]] && qemu=""
        if [[ $1 == *-musl* ]]; then
            echo "${qemu:-env}"
        elif [[ $1 == *.2.17 && $c7 != - ]]; then
            : "${CENTOS7_ROOT:?set CENTOS7_ROOT to the extracted CentOS 7 glibc RPMs}"
            echo "centos7 $CENTOS7_ROOT/$c7/$libdir ${qemu:-env}"
        elif [[ -z $qemu ]]; then
            echo "env"
        else
            echo "$qemu -L /usr/$deb"
        fi
        ;;
    linux:*windows*) if command -v wine >/dev/null; then echo "env WINEDEBUG=-all timeout 300 wine"; fi ;;
    macos:aarch64-apple-darwin) echo "env" ;;
    macos:x86_64-apple-darwin) echo "arch -x86_64" ;;
    # The arm64 slice is the aarch64 build; run the fat file's x86_64 one.
    macos:universal2-apple-darwin) echo "arch -x86_64" ;;
    windows:*windows*) echo "env" ;;
    *:wasm32-wasip*) if command -v wasmtime >/dev/null; then echo "wasmtime"; fi ;;
    esac
}


# The binary must be for the target's architecture and not need a glibc
# version newer than the target's; `audit` lists the symbols that do.
check_glibc() {
    [[ $2 == *-linux-gnu*.* ]] || return 0
    "$bin" audit --target "$2" "$1" 2>&1
}

# check_probe_abi <binary> <target>: the corpus's glibc probes must bind to
# the symbol form their glibc version introduced, which a binary built with
# the wrong headers or stubs would miss while still running on a newer glibc.
check_probe_abi() {
    local minor syms want=() missing=() s
    [[ $2 == *-linux-gnu*.* ]] || return 0
    minor=${2#*-linux-gnu*.2.} minor=${minor%%.*}
    syms=$(readelf --dyn-syms -W "$1" | awk '{print $8}')
    if ((minor < 33)); then
        # The headers inline stat and mknod to libc_nonshared's wrappers.
        want+=(__xstat __xstat64 __fxstatat64 __xmknodat)
    else
        want+=(mknod@GLIBC_2.33 mknodat@GLIBC_2.33)
    fi
    if ((minor >= 34)); then
        # libpthread, libdl and librt merged into libc.
        want+=(pthread_create@GLIBC_2.34 pthread_key_create@GLIBC_2.34 dlsym@GLIBC_2.34 timer_create@GLIBC_2.34)
        if readelf -d "$1" | grep -Eq 'NEEDED.*\[lib(pthread|dl|rt)\.so'; then
            echo "still needs libpthread, libdl or librt"
            return 1
        fi
    fi
    if [[ $2 == i686-* || $2 == armv7-* ]] && ((minor >= 34)); then
        # 64-bit time_t (the probes set _TIME_BITS=64 from 2.34).
        want+=(__stat64_time64@GLIBC_2.34 __clock_gettime64@GLIBC_2.34 __fcntl_time64@GLIBC_2.34)
    elif ((minor >= 33)); then
        want+=(stat@GLIBC_2.33 fstatat@GLIBC_2.33)
    fi
    for s in "${want[@]}"; do
        # A bare name matches any version of it.
        grep -Eq "^${s}(@|$)" <<<"$syms" || missing+=("$s")
    done
    if ((${#missing[@]})); then
        echo "missing ${missing[*]}"
        return 1
    fi
}

# Load a cdylib and call its export where this host can (with ctypes), else
# check that it exports the function.
cdylib_run() {
    local py
    py=$(command -v python3 || command -v python || true)
    [[ $2 == i686-pc-windows-* ]] && py=${PYTHON32:-}
    case $host:$2 in
    linux:x86_64-unknown-linux-gnu* | macos:aarch64-apple-darwin | windows:*windows*)
        [[ -n $py ]] || return 0
        "$py" -c 'import ctypes, sys; print("cdylib add=%d" % ctypes.CDLL(sys.argv[1]).rustlib_add(2, 3))' \
            "$(if [[ $host == windows ]]; then cygpath -w "$1"; else echo "$1"; fi)"
        ;;
    linux:*-linux-gnu*) if readelf --dyn-syms -W "$1" | grep -qw rustlib_add; then echo "cdylib add=5"; fi ;;
    # Only Alpine's libc soname, which auditwheel's musllinux policy allows.
    linux:*-linux-musl*)
        if [[ $(readelf -d "$1" | grep -c NEEDED) == 1 ]] &&
            readelf -d "$1" | grep -Eq 'NEEDED.*\[libc\.musl-[a-z0-9_]+\.so\.1\]' &&
            readelf --dyn-syms -W "$1" | grep -qw rustlib_add; then
            echo "cdylib add=5"
        fi
        ;;
    esac
}

# How to run <target>'s dynamically linked musl binaries: under Alpine's musl
# loader from ALPINE_ROOT. Empty when this host cannot.
musl_runner() {
    local qemu a
    [[ $host == linux && -n ${ALPINE_ROOT:-} ]] || return 0
    case $1 in
    x86_64-*) a=x86_64 ;;
    i686-*) a=x86 ;;
    aarch64-*) a=aarch64 ;;
    armv7-*) a=armv7 ;;
    powerpc64le-*) a=ppc64le ;;
    *) return 0 ;;
    esac
    read -r qemu _ <<<"$(linux_arch "$1")"
    [[ $qemu != - ]] || qemu='env'
    echo "$qemu $(echo "$ALPINE_ROOT/$a"/lib/ld-musl-*.so.1)"
}

run() {
    local dir path file fixture target how out err name ran=0
    (($# > 0)) || { echo "usage: $0 run <dir>..." >&2; exit 2; }
    [[ $host != linux ]] || bin=$(cd "$root" && realpath "${CARGO_PORTABLE_BIN:-target/release/cargo-portable}")
    for dir in "$@"; do
        for path in "$dir"/*--*; do
            file=$(basename "$path" .exe)
            file=${file%.wasm}
            fixture=${file%%--*} target=${file#*--}
            how=$(runner "$target")
            if [[ $fixture == cdylib ]]; then
                target=${target%.so} target=${target%.dylib} target=${target%.dll}
                case $host:$target in
                # i686 DLLs load only in the 32-bit Python at PYTHON32.
                *:aarch64-pc-windows-*) continue ;;
                windows:i686-pc-windows-*) [[ -n ${PYTHON32:-} ]] || continue; how=cdylib_run ;;
                linux:*-linux-gnu* | linux:*-linux-musl* | macos:aarch64-apple-darwin | windows:*windows*) how=cdylib_run ;;
                *) continue ;;
                esac
            fi
            [[ $fixture != rustlibdyn ]] || how=$(musl_runner "$target")
            [[ -n $how ]] || continue
            name="run $fixture $target ($(basename "$dir"))"
            if [[ $host == linux ]] && ! err=$(check_glibc "$path" "$target"); then
                fail "$name" "$err"
                continue
            fi
            if [[ $host == linux && $fixture == corpus ]] && ! err=$(check_probe_abi "$path" "$target"); then
                fail "$name" "$err"
                continue
            fi
            ran=$((ran + 1))
            chmod +x "$path"
            if [[ $how == centos7\ * && $fixture != cdylib ]]; then
                # Run with CentOS 7's ld.so as the interpreter, as on CentOS 7.
                # `ld-2.17.so <binary>` would run the binary's constructors
                # twice, which breaks registries such as inventory's.
                local libdir
                read -r _ libdir how <<<"$how"
                cp "$path" "$path.c7"
                patchelf --set-interpreter "$libdir/ld-2.17.so" --set-rpath "$libdir" "$path.c7"
                path=$path.c7
            fi
            if [[ $how == cdylib_run ]]; then
                out=$(cdylib_run "$path" "$target" 2>/dev/null) || true
            else
                # shellcheck disable=SC2086 # $how is a command prefix
                out=$($how "$path" 2>/dev/null) || true
            fi
            [[ $path != *.c7 ]] || rm -f "$path"
            if [[ $out == *"$(expected "$fixture")"* ]]; then
                pass "$name"
            else
                fail "$name" "unexpected output: $out"
            fi
        done
    done
    ((ran > 0)) || fail "run $*" "found nothing this host can run"
}

cmd=${1:-}
shift || true
case $cmd in
build) build "$@" ;;
build-c) build "${1:-}" c ;;
build-msvc) build_msvc "$@" ;;
build-corpus) build_corpus "$@" ;;
run) run "$@" ;;
*) echo "usage: $0 build|build-c|build-msvc|build-corpus <out dir> | run <dir>..." >&2; exit 2 ;;
esac

if ((failures > 0)); then
    echo "$failures failed"
    exit 1
fi
echo "all passed"
