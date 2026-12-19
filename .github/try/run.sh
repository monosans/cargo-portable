#!/bin/sh
set -x
adb shell getprop ro.build.version.sdk
adb shell getprop ro.product.cpu.abilist
adb push bins /data/local/tmp/bins
adb shell 'cd /data/local/tmp/bins && chmod 755 * && for f in *; do echo "== $f"; ./$f; echo "exit $?"; done'
