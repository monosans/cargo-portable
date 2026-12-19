#!/bin/sh
# Run the FreeBSD, NetBSD, illumos or Solaris binaries ci-test.sh built, on
# that OS (CI runs it in a vmactions VM). POSIX sh, as the BSDs have no bash
# by default.
#
# usage: scripts/bsd-run.sh <x86_64-unknown-freebsd|x86_64-unknown-illumos|...> <dir>...
set -u
target=$1
shift
failures=0 ran=0
for dir in "$@"; do
    for path in "$dir"/*--"$target"*; do
        [ -f "$path" ] || continue
        file=$(basename "$path")
        fixture=${file%%--*}
        case $fixture in
        hello) want="hello args=1 map=3 unwind_ok=true t=true" ;;
        ctest) want="sha256(abc)=[ba, 78, 16, bf] sqlite=3" ;;
        cpptest) want="from C++: map=2 caught=1 thread_tls=3 rt=1" ;;
        onestep | cmake) want="cdriver add=5" ;;
        rustlib) want="rustlib linkme=3 inventory=2 add=5" ;;
        rustlibtest) want="test result: ok. 1 passed" ;;
        sysdeps) want="sysdeps jemalloc=true zng=true zlib=2" ;;
        *) continue ;;
        esac
        ran=$((ran + 1))
        chmod +x "$path"
        out=$("$path" 2>/dev/null)
        case $out in
        *"$want"*) echo "ok   run $fixture $target ($(basename "$dir"))" ;;
        *)
            echo "FAIL run $fixture $target ($(basename "$dir")): unexpected output: $out"
            failures=$((failures + 1))
            ;;
        esac
    done
done
[ "$ran" -gt 0 ] || { echo "FAIL found no $target binaries"; exit 1; }
[ "$failures" -eq 0 ] || { echo "$failures failed"; exit 1; }
echo "all passed"
