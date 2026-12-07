#!/usr/bin/env bash
# Builds (./build-all.sh) and packs the two player packages, then verifies them.
#   dist/larp-coop-windows-x86_64.zip     flat: mods/larp_coop.dll, coop-bridge.exe, *.bat, README.txt (CRLF), ...
#   dist/larp-coop-linux-x86_64.tar.gz    in larp-coop-linux-x86_64/: mods/larp_coop.dll, coop-bridge, *.sh, README-LINUX.md, ...
# Both carry the very same larp_coop.dll (checked by SHA-256 against dist/shared/larp_coop.dll).
# Reproducible: fixed file dates (SOURCE_DATE_EPOCH), sorted entries, no owner names.
# Verification: exact file lists (unzip -l / tar -tzf), SHA-256 of every binary inside both archives,
# CRLF in the Windows text files, executable bits and `bash -n` of the Linux scripts, and a smoke run of the
# extracted Linux scripts (test-bot.sh + check-status.sh --once --json on a private IPC file).
# Prints PACKAGE: OK or PACKAGE: FAIL (exit != 0).
set -euo pipefail
cd "$(dirname "$(readlink -f "$0")")"
ROOT=$PWD
EPOCH=${SOURCE_DATE_EPOCH:-$(date -u -d "2026-12-06 00:00:00" +%s)}
WIN_ZIP=dist/larp-coop-windows-x86_64.zip
LIN_TGZ=dist/larp-coop-linux-x86_64.tar.gz
LIN_DIR=larp-coop-linux-x86_64
STAGE=target/package
fail=0
bad() { echo "  !! $*"; fail=1; }
ok() { echo "  ok $*"; }

echo "== build"
if [ "${SKIP_BUILD:-0}" = 1 ]; then
  echo "  SKIP_BUILD=1: using the existing dist/ binaries"
else
  ./build-all.sh >target/package-build.log 2>&1 || { tail -20 target/package-build.log; echo "PACKAGE: FAIL (build)"; exit 1; }
  tail -1 target/package-build.log
fi
for f in dist/shared/larp_coop.dll dist/windows/coop-bridge.exe dist/windows/coop-launcher.exe dist/linux/coop-bridge dist/linux/coop-launcher; do
  [ -f "$f" ] || { echo "missing $f"; exit 1; }
done
DLL_SHA=$(sha256sum dist/shared/larp_coop.dll | cut -d' ' -f1)
EXE_SHA=$(sha256sum dist/windows/coop-bridge.exe | cut -d' ' -f1)
WGUI_SHA=$(sha256sum dist/windows/coop-launcher.exe | cut -d' ' -f1)
ELF_SHA=$(sha256sum dist/linux/coop-bridge | cut -d' ' -f1)
LGUI_SHA=$(sha256sum dist/linux/coop-launcher | cut -d' ' -f1)

crlf() { python3 -I -c 'import sys,pathlib
for f in sys.argv[1:]:
    p=pathlib.Path(f); t=p.read_bytes().replace(b"\r\n", b"\n").replace(b"\n", b"\r\n"); p.write_bytes(t)' "$@"; }

echo "== stage"
rm -rf "$STAGE"
W=$STAGE/windows; L=$STAGE/$LIN_DIR
mkdir -p "$W/mods" "$L/mods"
cp dist/shared/larp_coop.dll "$W/mods/larp_coop.dll"
cp dist/windows/coop-bridge.exe "$W/coop-bridge.exe"
cp dist/windows/coop-launcher.exe "$W/coop-launcher.exe"
cp packaging/windows/*.bat packaging/windows/README.txt "$W/"
cp packaging/larp-coop-tune.example.txt "$W/"
crlf "$W"/*.bat "$W/README.txt" "$W/larp-coop-tune.example.txt"
( cd "$W" && sha256sum mods/larp_coop.dll coop-bridge.exe coop-launcher.exe ) >"$W/SHA256SUMS.txt"
crlf "$W/SHA256SUMS.txt"

cp dist/shared/larp_coop.dll "$L/mods/larp_coop.dll"
cp dist/linux/coop-bridge "$L/coop-bridge"
cp dist/linux/coop-launcher "$L/coop-launcher"
cp packaging/linux/*.sh packaging/linux/README-LINUX.md packaging/larp-coop-tune.example.txt "$L/"
chmod 0755 "$L/coop-bridge" "$L/coop-launcher" "$L"/*.sh
chmod 0644 "$L/mods/larp_coop.dll" "$L/README-LINUX.md" "$L/larp-coop-tune.example.txt"
( cd "$L" && sha256sum mods/larp_coop.dll coop-bridge coop-launcher ) >"$L/SHA256SUMS.txt"
chmod 0644 "$L/SHA256SUMS.txt"
find "$STAGE" -exec touch -h -d "@$EPOCH" {} +

echo "== pack"
rm -f "$WIN_ZIP" "$LIN_TGZ"
( cd "$W" && python3 -I -m zipfile -c "$ROOT/$WIN_ZIP" mods coop-bridge.exe coop-launcher.exe join-secondary.bat host-primary.bat test-bot.bat \
    check-status.bat larp-coop-tune.example.txt SHA256SUMS.txt README.txt )
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$EPOCH" -C "$STAGE" -cf - "$LIN_DIR" | gzip -n -9 >"$LIN_TGZ"
ls -l "$WIN_ZIP" "$LIN_TGZ"

echo "== verify: Windows zip"
if command -v unzip >/dev/null 2>&1; then unzip -l "$WIN_ZIP"; else python3 -I -m zipfile -l "$WIN_ZIP"; fi
python3 -I - "$WIN_ZIP" "$DLL_SHA" "$EXE_SHA" "$WGUI_SHA" <<'PY' || fail=1
import hashlib, sys, zipfile
z = zipfile.ZipFile(sys.argv[1])
want = {"mods/larp_coop.dll", "coop-bridge.exe", "coop-launcher.exe", "join-secondary.bat", "host-primary.bat", "test-bot.bat",
        "check-status.bat", "larp-coop-tune.example.txt", "SHA256SUMS.txt", "README.txt"}
names = {n for n in z.namelist() if not n.endswith("/")}
ok = True
def check(c, what):
    global ok
    print(("  ok " if c else "  !! ") + what); ok &= bool(c)
check(names == want, f"exact contents ({sorted(names - want)} extra, {sorted(want - names)} missing)")
check(z.testzip() is None, "every member's CRC is right")
sha = lambda n: hashlib.sha256(z.read(n)).hexdigest()
check(sha("mods/larp_coop.dll") == sys.argv[2], f"mods/larp_coop.dll SHA-256 == dist/shared/larp_coop.dll ({sys.argv[2][:16]}...)")
check(sha("coop-bridge.exe") == sys.argv[3], "coop-bridge.exe SHA-256 == dist/windows/coop-bridge.exe")
check(sha("coop-launcher.exe") == sys.argv[4], "coop-launcher.exe SHA-256 == dist/windows/coop-launcher.exe")
for n in sorted(want):
    if n.endswith((".bat", ".txt")):
        b = z.read(n)
        check(b.count(b"\n") > 0 and b.count(b"\n") == b.count(b"\r\n"), f"{n}: CRLF line ends")
sums = z.read("SHA256SUMS.txt").decode()
check(sys.argv[2] in sums and sys.argv[3] in sums and sys.argv[4] in sums, "SHA256SUMS.txt lists all three hashes")
readme = z.read("README.txt").decode()
for must in ("1.0.2.1", "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93", "LARP_NO_MODS", "Tailscale", "27060", "Firewall", "Uninstall", "mods\\larp_coop.dll", "coop-launcher.exe", "Not affiliated"):
    check(must.lower() in readme.lower(), f"README.txt mentions {must!r}")
for bat, needle in (("join-secondary.bat", "join"), ("host-primary.bat", "host --port 27060"), ("test-bot.bat", "bot --target 127.0.0.1:27060"), ("check-status.bat", "inspect")):
    t = z.read(bat).decode()
    check(needle in t and "pause" in t, f"{bat}: runs coop-bridge.exe {needle.split()[0]} and pauses")
sys.exit(0 if ok else 1)
PY

echo "== verify: Linux tar.gz"
tar -tvzf "$LIN_TGZ"
python3 -I - "$LIN_TGZ" "$LIN_DIR" "$DLL_SHA" "$ELF_SHA" "$LGUI_SHA" <<'PY' || fail=1
import hashlib, sys, tarfile
t = tarfile.open(sys.argv[1]); top = sys.argv[2]
want = {f"{top}/{n}" for n in ("mods/larp_coop.dll", "coop-bridge", "coop-launcher", "host-primary.sh", "join-secondary.sh", "test-bot.sh",
        "check-status.sh", "common.sh", "larp-coop-tune.example.txt", "SHA256SUMS.txt", "README-LINUX.md")}
files = {m.name: m for m in t.getmembers() if m.isfile()}
ok = True
def check(c, what):
    global ok
    print(("  ok " if c else "  !! ") + what); ok &= bool(c)
check(set(files) == want, f"exact contents ({sorted(set(files) - want)} extra, {sorted(want - set(files))} missing)")
check(all(m.name == top or m.name.startswith(top + "/") for m in t.getmembers()), f"everything inside {top}/")
check(all(m.uid == 0 and m.gid == 0 and m.uname in ("", "root") for m in t.getmembers()), "no owner names or ids leak")
sha = lambda n: hashlib.sha256(t.extractfile(files[f"{top}/{n}"]).read()).hexdigest()
check(sha("mods/larp_coop.dll") == sys.argv[3], "mods/larp_coop.dll SHA-256 == dist/shared/larp_coop.dll (== the Windows zip's)")
check(sha("coop-bridge") == sys.argv[4], "coop-bridge SHA-256 == dist/linux/coop-bridge")
check(sha("coop-launcher") == sys.argv[5], "coop-launcher SHA-256 == dist/linux/coop-launcher")
for n in ("coop-bridge", "coop-launcher", "host-primary.sh", "join-secondary.sh", "test-bot.sh", "check-status.sh", "common.sh"):
    check(files[f"{top}/{n}"].mode & 0o111 == 0o111, f"{n} is executable")
sys.exit(0 if ok else 1)
PY

echo "== verify: extracted Linux package works"
X=target/package-check; rm -rf "$X"; mkdir -p "$X"
tar -xzf "$LIN_TGZ" -C "$X"
P=$X/$LIN_DIR
for s in "$P"/*.sh; do bash -n "$s" || bad "bash -n $s"; done
( cd "$P" && sha256sum -c SHA256SUMS.txt ) >/dev/null && ok "sha256sum -c SHA256SUMS.txt inside the package" || bad "SHA256SUMS.txt"
"$P/coop-bridge" --version >/dev/null && ok "coop-bridge runs ($("$P/coop-bridge" --version))" || bad "coop-bridge does not run"
SMOKE_IPC=$ROOT/$X/smoke-ipc.bin
PORT=$(python3 -I -c 'import socket; s=socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
LARP_COOP_IPC=$SMOKE_IPC LARP_COOP_PORT=$PORT "$P/test-bot.sh" --center 0,0,0 >"$X/test-bot.out" 2>&1 &
SMOKE=$!
found=""
for _ in $(seq 1 40); do
  sleep 0.25
  if out=$(LARP_COOP_IPC=$SMOKE_IPC "$P/check-status.sh" --once --json 2>/dev/null) && echo "$out" | grep -q '"name":"CoopBot"'; then found=$out; break; fi
done
kill -TERM "$SMOKE" 2>/dev/null; wait "$SMOKE" 2>/dev/null || true
sleep 0.3
if [ -n "$found" ]; then ok "test-bot.sh: host + bot up, check-status.sh --json shows CoopBot in the shared file"; else bad "test-bot.sh smoke run (see $X/test-bot.out)"; fi
if pgrep -f "$P/coop-bridge" >/dev/null; then bad "processes left behind after Ctrl+C/TERM"; pkill -f "$P/coop-bridge" || true; else ok "trap cleaned up both coop-bridge processes"; fi

echo "== hashes"
sha256sum "$WIN_ZIP" "$LIN_TGZ" dist/shared/larp_coop.dll dist/windows/coop-bridge.exe dist/windows/coop-launcher.exe dist/linux/coop-bridge dist/linux/coop-launcher | tee dist/PACKAGES-SHA256SUMS.txt
if [ "$fail" != 0 ]; then echo "PACKAGE: FAIL"; exit 1; fi
echo "PACKAGE: OK"
