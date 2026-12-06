# Sourced by build-all.sh, package-all.sh and test-wine.sh (from the repository root).
#
# Cross-compiling to x86_64-pc-windows-msvc from Linux with lld-link + clang-cl + llvm-lib and an
# MSVC sysroot (the layout `xwin splat` produces, or a copy of VC + Windows Kits). Set MSVC_SYSROOT to
# it; ./deps/msvc is used when that directory exists and MSVC_SYSROOT is unset.
#
# It also sets the path remapping shared by every release build (Linux and Windows), so that no
# local path ends up inside the binaries: repository -> /src, $HOME -> /home/user,
# $CARGO_HOME -> /cargo, MSVC sysroot -> /msvc.
if [ -z "${MSVC_SYSROOT:-}" ] && [ -d "$PWD/deps/msvc" ]; then
  MSVC_SYSROOT="$PWD/deps/msvc"
fi
if [ -z "${MSVC_SYSROOT:-}" ] || [ ! -d "$MSVC_SYSROOT/VC" ]; then
  echo "error: no MSVC sysroot. Set MSVC_SYSROOT to your MSVC/xwin sysroot (the directory that contains VC/ and" >&2
  echo "       'Windows Kits/'), e.g.  MSVC_SYSROOT=/path/to/msvc ./build-all.sh   (or put it at ./deps/msvc)." >&2
  exit 1
fi
MSVC_SYSROOT=$(cd "$MSVC_SYSROOT" && pwd)
export MSVC_SYSROOT

# Later --remap-path-prefix entries win when several match: the general $HOME first, specific ones after.
LARP_REMAP_FLAGS="--remap-path-prefix=$HOME=/home/user --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$MSVC_SYSROOT=/msvc --remap-path-prefix=$PWD=/src"
LARP_C_REMAP="-ffile-prefix-map=$HOME=/home/user -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo -ffile-prefix-map=$PWD=/src"
export LARP_REMAP_FLAGS LARP_C_REMAP

export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link
# crt-static: no VCRUNTIME140.dll / api-ms-win-crt-* dependency on the players' PCs.
# /Brepro + no debug info: byte-identical PE files from the same sources (a PDB would carry the
# randomly named linker response file in its GUID; it is not shipped anyway).
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-Clink-arg=/winsysroot:$MSVC_SYSROOT -Ctarget-feature=+crt-static -Clink-arg=/ignore:4099 -Clink-arg=/Brepro -Clink-arg=/DEBUG:NONE -Cdebuginfo=0 $LARP_REMAP_FLAGS"
export CC_x86_64_pc_windows_msvc=clang-cl
export CXX_x86_64_pc_windows_msvc=clang-cl
export AR_x86_64_pc_windows_msvc=llvm-lib
c_remap_cl=""
for f in $LARP_C_REMAP; do c_remap_cl="$c_remap_cl /clang:$f"; done
export CFLAGS_x86_64_pc_windows_msvc="--target=x86_64-pc-windows-msvc -Wno-unused-command-line-argument -fuse-ld=lld-link -winsysroot $MSVC_SYSROOT$c_remap_cl"
export CXXFLAGS_x86_64_pc_windows_msvc="$CFLAGS_x86_64_pc_windows_msvc"
