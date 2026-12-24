#!/usr/bin/env bash
# Build self-contained binaries for every NUMParser platform on a Linux x86_64 host.
# Usage: ./build-all.sh [PLATFORM...], for example ./build-all.sh linux-arm64 windows-amd64.exe
#        ./build-all.sh --list    print every platform, its Rust target and toolchain
#        ./build-all.sh --pack    pack binaries that are already in target/platforms/bin
set -euo pipefail
cd "$(dirname "$0")"

# Output suffix, Rust target, toolchain. "std" also compiles the standard
# library, because Rust does not distribute it for MIPS. "std64" also builds musl.
PLATFORMS=(
    'linux-amd64 x86_64-unknown-linux-musl zig'
    'linux-386 i686-unknown-linux-musl zig'
    'linux-arm64 aarch64-unknown-linux-musl zig'
    'linux-arm7 armv7-unknown-linux-musleabihf zig'
    'linux-arm5 armv5te-unknown-linux-musleabi zig'
    'linux-mips mips-unknown-linux-musl std'
    'linux-mipsle mipsel-unknown-linux-musl std'
    'linux-mips64 mips64-unknown-linux-muslabi64 std64'
    'linux-mips64le mips64el-unknown-linux-muslabi64 std64'
    'darwin-amd64 x86_64-apple-darwin zig'
    'darwin-arm64 aarch64-apple-darwin zig'
    'freebsd-amd64 x86_64-unknown-freebsd zig'
    'windows-amd64.exe x86_64-pc-windows-gnu zig'
    'windows-386.exe i686-pc-windows-gnu zig'
    'windows-amd64-nogui.exe x86_64-pc-windows-gnu zig'
    'android-arm64 aarch64-linux-android ndk'
    'android-arm7 armv7-linux-androideabi ndk'
    'android-386 i686-linux-android ndk'
    'android-amd64 x86_64-linux-android ndk'
)
OUT=target/platforms
export ZIG="${ZIG:-$(command -v zig || echo "$HOME/.local/opt/zig-0.17.1/zig")}"
export CARGO_ZIGBUILD_ZIG_PATH="$ZIG"
export MACOSX_DEPLOYMENT_TARGET=11.0
NDK="${ANDROID_NDK_HOME:-$HOME/android-ndk-r29}"
LLVM="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"

build() {
    local name=$1 target=$2 kind=$3
    local var=${target//-/_} flags='' args=()
    export CARGO_TARGET_DIR="$OUT/build/$target" CARGO_BUILD_JOBS="${JOBS:-4}"
    if [[ $name == *nogui* ]]; then
        CARGO_TARGET_DIR+=-nogui
        flags='-C link-arg=-Wl,--subsystem,windows'
    fi
    args=(--release --locked --bin numruster --target "$target")
    case $kind in
        zig)
            RUSTFLAGS="$flags" cargo zigbuild "${args[@]}"
            ;;
        std)
            # Routers with these processors usually have no FPU.
            flags='-C target-feature=+crt-static,+soft-float -C link-self-contained=no'
            export "CFLAGS_$var=-msoft-float"
            RUSTC_BOOTSTRAP=1 RUSTFLAGS="$flags" cargo zigbuild "${args[@]}" -Z build-std=std,panic_unwind
            ;;
        std64)
            local root="$PWD/$OUT/sysroot/${target%%-*}" lld
            scripts/mips64-sysroot.sh "${target%%-*}" "$root" "$(dirname "$ZIG")" "$LLVM"
            lld="$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld"
            flags="-C target-feature=+crt-static,+soft-float -C link-self-contained=no"
            flags+=" -C linker=$lld -C linker-flavor=ld.lld -L native=$root/lib"
            for object in crt1 crti crtn; do
                flags+=" -C link-arg=$root/lib/$object.o"
            done
            # LLVM (18 and 22) miscompiles SQLite for MIPS64. When its default register
            # allocator spills the result of a sign extension, it stores the value from
            # before the extension, and closing the database corrupts the heap. The fast
            # allocator has no such code. -O1 follows Cargo's own option and wins.
            export "CC_$var=$root/cc" "AR_$var=$LLVM/llvm-ar" "CFLAGS_$var=-O1 -mllvm -regalloc=fast"
            RUSTC_BOOTSTRAP=1 RUSTFLAGS="$flags" cargo build "${args[@]}" -Z build-std=std,panic_unwind
            ;;
        ndk)
            local triple=$target
            [[ $target != armv7-* ]] || triple=armv7a-linux-androideabi
            export "CC_$var=$LLVM/${triple}21-clang" "AR_$var=$LLVM/llvm-ar"
            export "CARGO_TARGET_${var^^}_LINKER=$LLVM/${triple}21-clang"
            cargo build "${args[@]}"
            ;;
    esac
    local suffix=''
    [[ $name != *.exe ]] || suffix=.exe
    install -m 755 "$CARGO_TARGET_DIR/$target/release/numruster$suffix" "$OUT/bin/numruster-$name"
}

pack() {
    local platform version archive
    for platform in "${PLATFORMS[@]}"; do
        [[ -s $OUT/bin/numruster-${platform%% *} ]] || { echo "missing binary: ${platform%% *}" >&2; return 1; }
    done
    chmod 755 "$OUT"/bin/numruster-*
    version=$(awk -F'"' '/^version = / {print $2; exit}' Cargo.toml)
    archive="NUMRuster-$version-all-platforms.zip"
    install -m 644 LICENSE README.md config.example.yml numruster.service "$OUT/bin/"
    python3 scripts/notices.py > "$OUT/bin/THIRD-PARTY-NOTICES.txt"
    mkdir -p dist
    rm -f "$OUT/$archive"
    (
        cd "$OUT/bin"
        sha256sum numruster-* > SHA256SUMS
        zip -q "../$archive" numruster-* LICENSE README.md config.example.yml numruster.service THIRD-PARTY-NOTICES.txt SHA256SUMS
    )
    mv "$OUT/$archive" dist/
    (
        cd dist
        sha256sum "$archive" > "$archive.sha256"
    )
    echo "dist/$archive"
}

if [[ ${1:-} == --list ]]; then
    printf '%s\n' "${PLATFORMS[@]}"
    exit
fi
mkdir -p "$OUT/bin" "$OUT/log"
if [[ ${1:-} == --pack ]]; then
    cargo fetch --locked
    pack
    exit
fi
if [[ ${1:-} == --one ]]; then
    shift
    if build "$@" > "$OUT/log/$1.log" 2>&1; then
        echo "ok      $1"
    else
        echo "FAILED  $1, see $OUT/log/$1.log"
        exit 1
    fi
    exit
fi

selected=()
for platform in "${PLATFORMS[@]}"; do
    name=${platform%% *}
    if [[ $# == 0 || " $* " == *" $name "* ]]; then
        selected+=("$platform")
        rm -f "$OUT/bin/numruster-$name"
    fi
done
[[ ${#selected[@]} -gt 0 ]] || { echo "unknown platform: $*" >&2; exit 2; }
cargo fetch --locked
printf '%s\n' "${selected[@]}" | xargs -P "${PARALLEL:-3}" -L 1 "$PWD/build-all.sh" --one

# Pack only a complete set.
[[ ${#selected[@]} -eq ${#PLATFORMS[@]} ]] || exit 0
pack
