#!/usr/bin/env bash
# Builds the seven v2 release artefacts:
#   dist/linux/coop-server          (ELF x86-64 dedicated server)
#   dist/linux/coop-client          (ELF x86-64 symmetric client)
#   dist/linux/coop-launcher        (ELF x86-64 desktop GUI)
#   dist/windows/coop-server.exe    (PE32+ x86-64 console)
#   dist/windows/coop-client.exe    (PE32+ x86-64 console)
#   dist/windows/coop-launcher.exe  (PE32+ x86-64 GUI)
#   dist/shared/larp_coop.dll       (PE32+ DLL x86-64; identical for Proton and Windows)
# Toolchain pinned by rust-toolchain.toml; 100% offline (--offline --locked).
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
source ./env-msvc.sh

echo "== toolchain"
rustc --version
cargo --version

echo "== coop-server + coop-client + coop-launcher (x86_64-unknown-linux-gnu, release)"
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-Cdebuginfo=0 -Cstrip=symbols $LARP_REMAP_FLAGS" \
CFLAGS_x86_64_unknown_linux_gnu="$LARP_C_REMAP" \
  cargo build --offline --locked --release --target x86_64-unknown-linux-gnu -p coop-server -p coop-client -p coop-launcher

echo "== coop-server.exe + coop-client.exe + coop-launcher.exe + larp_coop.dll (x86_64-pc-windows-msvc, release)"
cargo build --offline --locked --release --target x86_64-pc-windows-msvc -p coop-server -p coop-client -p coop-launcher -p larp-coop-dll

mkdir -p dist/linux dist/windows dist/shared
rm -f dist/linux/coop-bridge dist/windows/coop-bridge.exe
cp -f target/x86_64-unknown-linux-gnu/release/coop-server dist/linux/coop-server
cp -f target/x86_64-unknown-linux-gnu/release/coop-client dist/linux/coop-client
cp -f target/x86_64-unknown-linux-gnu/release/coop-launcher dist/linux/coop-launcher
cp -f target/x86_64-pc-windows-msvc/release/coop-server.exe dist/windows/coop-server.exe
cp -f target/x86_64-pc-windows-msvc/release/coop-client.exe dist/windows/coop-client.exe
cp -f target/x86_64-pc-windows-msvc/release/coop-launcher.exe dist/windows/coop-launcher.exe
cp -f target/x86_64-pc-windows-msvc/release/larp_coop.dll dist/shared/larp_coop.dll

BINS=(
  dist/linux/coop-server
  dist/linux/coop-client
  dist/linux/coop-launcher
  dist/windows/coop-server.exe
  dist/windows/coop-client.exe
  dist/windows/coop-launcher.exe
  dist/shared/larp_coop.dll
)

echo "== artefacts"
fail=0
check() {
  local out; out=$(file -b "$1")
  printf '%-32s %9d bytes  %s\n' "$1" "$(stat -c %s "$1")" "$out"
  if [[ "$out" != *"$2"* ]]; then echo "   !! expected: $2"; fail=1; fi
}
check dist/linux/coop-server "ELF 64-bit LSB"
check dist/linux/coop-client "ELF 64-bit LSB"
check dist/linux/coop-launcher "ELF 64-bit LSB"
check dist/windows/coop-server.exe "PE32+ executable for MS Windows 6.00 (console)"
check dist/windows/coop-client.exe "PE32+ executable for MS Windows 6.00 (console)"
check dist/windows/coop-launcher.exe "PE32+ executable for MS Windows 6.00 (GUI)"
check dist/shared/larp_coop.dll "PE32+ executable for MS Windows 6.00 (DLL)"
for f in "${BINS[@]}"; do
  file -b "$f" | grep -q "x86-64" || fail=1
done

echo "== sha256"
sha256sum "${BINS[@]}" | tee dist/SHA256SUMS.txt

if command -v llvm-objdump >/dev/null 2>&1; then
  echo "== larp_coop.dll imports (no network, no GPU, static CRT)"
  imports=$(llvm-objdump -p dist/shared/larp_coop.dll | awk '/DLL Name:/{print $3}' | sort -u | tr '\n' ' ')
  echo "   $imports"
  if echo "$imports" | grep -qiE 'ws2_32|wsock32|mswsock|d3d|dxgi|vulkan|nvapi|opengl'; then
    echo "   !! larp_coop.dll imports a network or GPU library"; fail=1
  fi
  if echo "$imports" | grep -qiE 'vcruntime|api-ms-win-crt|msvcp'; then
    echo "   !! larp_coop.dll needs the VC++ runtime (crt-static expected)"; fail=1
  fi
  if llvm-objdump -p dist/shared/larp_coop.dll | grep -q "DllMain"; then echo "   exports DllMain"; fi

  for exe in dist/windows/coop-server.exe dist/windows/coop-client.exe dist/windows/coop-launcher.exe; do
    echo "== $exe CRT check (static CRT expected)"
    eimports=$(llvm-objdump -p "$exe" | awk '/DLL Name:/{print $3}' | sort -u | tr '\n' ' ')
    echo "   $eimports"
    if echo "$eimports" | grep -qiE 'vcruntime|api-ms-win-crt|msvcp'; then
      echo "   !! $exe needs the VC++ runtime (crt-static expected)"; fail=1
    fi
  done
fi

echo "== no local paths inside the binaries"
leaks=$(strings -a "${BINS[@]}" \
  | grep -iE "$HOME|[/\\\\]${USER:-nobody-here}[/\\\\]|${MSVC_SYSROOT}" | sort -u | head -5 || true)
if [ -n "$leaks" ]; then echo "   !! local paths in the binaries:"; echo "$leaks" | sed 's/^/      /'; fail=1; else echo "   ok: none"; fi

if [ "$fail" != 0 ]; then echo "BUILD: FAIL"; exit 1; fi
echo "BUILD: OK"
