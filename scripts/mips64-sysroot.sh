#!/usr/bin/env bash
# Build musl and libunwind for MIPS64 without an FPU. Zig 0.17 cannot link this
# ABI, because its own runtime libraries for MIPS64 always use the FPU.
# Usage: mips64-sysroot.sh mips64|mips64el OUTPUT ZIG_DIRECTORY LLVM_BIN_DIRECTORY
set -euo pipefail
arch=$1 out=$(realpath -m "$2") unwind=$3/lib/libunwind llvm=$4
musl=musl_1.2.5.orig.tar.gz
sum=a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4
[[ ! -e $out/complete ]] || exit 0

rm -rf "$out"
mkdir -p "$out/build/musl"
cd "$out/build"
curl -sSfLO "https://deb.debian.org/debian/pool/main/m/musl/$musl"
echo "$sum  $musl" | sha256sum --check --quiet
tar xzf "$musl"
target="clang --target=$arch-linux-muslabi64 -march=mips64r2 -msoft-float"
# The default register allocator has a bug on MIPS64, see build-all.sh.
allocator="-mllvm -regalloc=fast"
(
    cd musl
    # LIBCC is empty: Rust's compiler_builtins supplies the arithmetic helpers.
    ../musl-1.2.5/configure --target="$arch" --prefix="$out" --disable-shared \
        CC="$target $allocator" AR="$llvm/llvm-ar" RANLIB="$llvm/llvm-ranlib" LIBCC=' '
    make -j4 install-libs install-headers
)

cat > "$out/cc" <<EOF
#!/bin/sh
exec $target -nostdinc -isystem $out/include -isystem $(clang -print-resource-dir)/include "\$@"
EOF
chmod +x "$out/cc"
for source in libunwind.cpp UnwindLevel1.c UnwindLevel1-gcc-ext.c UnwindRegistersRestore.S UnwindRegistersSave.S; do
    options=()
    [[ $source != *.cpp ]] || options=(-std=c++17 -nostdinc++ -fno-exceptions -fno-rtti)
    "$out/cc" -O1 $allocator -fPIC -funwind-tables -DNDEBUG -D_LIBUNWIND_IS_NATIVE_ONLY \
        -I"$unwind/include" "${options[@]}" -c "$unwind/src/$source" -o "unwind-$source.o"
done
"$llvm/llvm-ar" rcs "$out/lib/libunwind.a" unwind-*.o
touch "$out/complete"
