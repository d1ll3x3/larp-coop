"""Assertions for test-chaos.sh (standard library only; run with python3 -I).

Each phase directory holds what test-chaos.sh captured at the end of that
phase (while every process still ran):

  host.json bot.json join.json carbot.json   coop-bridge --status-json snapshots
  stats.json                     chaos.py `call stats` (per direction counters)
  ipc1.json ipc2.json            `coop-bridge inspect --once --json` of the host's shared file, 1.5 s apart
  track-host.json track-join.json  `coop-bridge qa-track` of BotTest (on foot) as shown by host / by join
  track-host-car.json track-join-car.json   the same for CarBot (--vehicle-demo: walks and drives)
  outage-*.json                  (outage phases) snapshots taken during the cut

usage: chaos_check.py <phase-dir> <kind>
kinds: high_latency_130ms transatlantic bad_wifi corrupt outage_short outage_long
"""
import json
import math
import pathlib
import sys

ORBIT_R = 6.0
CENTER = (0.0, 0.0)
CAR_R = 10.0
CAR_CENTER = (50.0, 0.0)
CAR_MODEL = "0x1234"
HOST_WAYPOINT = [10, 20, 0]
JOIN_WAYPOINT = [-30, 40, 0]


class Check:
    def __init__(self, name):
        self.name = name
        self.ok = True
        self.lines = []

    def __call__(self, cond, what):
        self.lines.append(("  ok   " if cond else "  FAIL ") + what)
        self.ok &= bool(cond)
        return bool(cond)


def load(d, name):
    p = d / name
    if not p.exists() or not p.read_text().strip():
        return None
    return json.loads(p.read_text())


def remote(status, name):
    for r in (status or {}).get("remotes", []):
        if r["name"] == name:
            return r
    return None


def ipc_remote(ipc, name):
    for r in ((ipc or {}).get("bridge") or {}).get("remotes", []):
        if r["name"] == name:
            return r
    return None


def common(c, d, kind, track_limits, rtt_range, delay_range, car_limits):
    host, bot, join, stats = (load(d, n) for n in ("host.json", "bot.json", "join.json", "stats.json"))
    carbot = load(d, "carbot.json")
    c(host and bot and join and stats and carbot, "status files and relay stats captured")
    if not (host and bot and join and stats and carbot):
        return host, bot, join, stats
    c2s, s2c = stats["c2s"], stats["s2c"]
    c(c2s["forwarded"] > 0 and s2c["forwarded"] > 0,
      f"relay forwarded both ways: c2s {c2s['forwarded']}/{c2s['seen']}, s2c {s2c['forwarded']}/{s2c['seen']}")
    dropped = c2s["dropped"] + s2c["dropped"]
    reasons = {}
    for dd in (c2s, s2c):
        for k, v in dd.get("reasons", {}).items():
            reasons[k] = reasons.get(k, 0) + v
    print(f"  info dropped {dropped} (c2s {c2s['dropped']}, s2c {s2c['dropped']}) reasons {reasons}, "
          f"duplicated {c2s['duplicated'] + s2c['duplicated']}")
    for who, s in (("host", host), ("bot", bot), ("join", join), ("carbot", carbot)):
        c(s["packets_sent"] > 0 and s["packets_recv"] > 0,
          f"{who}: sent {s['packets_sent']} recv {s['packets_recv']}")
    c(host["phase"] == "hosting" and host["connected_peers"] == 3, f"host hosting with 3 peers ({host['connected_peers']})")
    c(bot["phase"] == "joined" and join["phase"] == "joined" and carbot["phase"] == "joined",
      f"bot {bot['phase']}, join {join['phase']}, carbot {carbot['phase']}")
    c(bot["role"] == "secondary" and host["role"] == "primary", f"roles: host {host['role']}, bot {bot['role']}, join {join['role']}, carbot {carbot['role']}")
    # Adaptive playback delay: on by default, within its bounds, sized to the link.
    lo_d, hi_d = delay_range
    for who, s in (("host", host), ("join", join)):
        r = remote(s, "BotTest")
        dl = r and r.get("interp_delay_ms")
        c(s.get("interp_mode") == "adaptive" and dl is not None and lo_d <= dl <= hi_d,
          f"{who}: adaptive delay for BotTest {dl} ms within [{lo_d}, {hi_d}] (lateness p90 {r and r.get('lateness_p90_ms')} ms)")
    # RTT through the relay proves the latency was really there.
    lo, hi = rtt_range
    for who, s in (("bot", bot), ("join", join)):
        rtt = s.get("rtt_ms")
        c(rtt is not None and lo <= rtt <= hi, f"{who} RTT {rtt} ms within [{lo}, {hi}]")
    # Convergence of the bot as shown by the host (and by join, relayed by the host).
    for who in ("host", "join"):
        t = load(d, f"track-{who}.json")
        if not c(t is not None, f"track of BotTest as shown by {who}"):
            continue
        med, p90, lag = t["median_err_m"], t["p90_err_m"], t["best_lag_ms"]
        mmed, mp90, lag_lo, lag_hi = track_limits[who]
        c(t["samples"] >= 20, f"{who}: {t['samples']} track samples")
        c(med is not None and med <= mmed and p90 is not None and p90 <= mp90,
          f"{who} sees the bot converge: median {med} m (<= {mmed}), p90 {p90} m (<= {mp90}), max {t['max_err_m']} m")
        c(lag_lo <= lag <= lag_hi, f"{who}: best playback lag {lag} ms within [{lag_lo}, {lag_hi}]")
        c(t["max_radial_err_m"] is not None and t["max_radial_err_m"] < 1.5,
          f"{who}: shown positions stay on the 6 m orbit (max radial error {t['max_radial_err_m']} m)")
    # The vehicle demo: CarBot walks and drives; shown converging in both, and in a vehicle when it drives.
    for who in ("host", "join"):
        t = load(d, f"track-{who}-car.json")
        if not c(t is not None, f"track of CarBot (vehicle demo) as shown by {who}"):
            continue
        med, p90, lag = t["median_err_m"], t["p90_err_m"], t["best_lag_ms"]
        mmed, mp90 = car_limits
        c(t["in_vehicle_samples"] > 0 and t["on_foot_samples"] > 0,
          f"{who}: CarBot shown driving ({t['in_vehicle_samples']} samples) and on foot ({t['on_foot_samples']})")
        c(med is not None and med <= mmed and p90 is not None and p90 <= mp90,
          f"{who} sees CarBot converge on foot and driving at 8 m/s: median {med} m (<= {mmed}), p90 {p90} m (<= {mp90}), lag {lag} ms")
        agree = t["vehicle_state_agrees"] / max(1, t["samples"])
        c(agree >= 0.9, f"{who}: shown in a vehicle exactly when CarBot drives ({agree:.0%} of samples)")
        c(t["max_radial_err_m"] is not None and t["max_radial_err_m"] < 2.0,
          f"{who}: CarBot stays on its 10 m orbit (max radial error {t['max_radial_err_m']} m)")
    # Shared map waypoints: Host's and Joiner's reach everyone (Joiner's relayed by the host); the bots have none.
    for who, s, name, want in (("join", join, "Host", HOST_WAYPOINT), ("bot", bot, "Host", HOST_WAYPOINT),
                               ("host", host, "Joiner", JOIN_WAYPOINT), ("bot", bot, "Joiner", JOIN_WAYPOINT),
                               ("host", host, "BotTest", None)):
        r = remote(s, name)
        c(r is not None and r.get("waypoint") == want, f"{who} sees {name}'s map waypoint: {r and r.get('waypoint')} (want {want})")
    # The host's shared file (what the DLL would read).
    i1, i2 = load(d, "ipc1.json"), load(d, "ipc2.json")
    wj = ipc_remote(i2, "Joiner")
    c(wj is not None and wj.get("waypoint") == JOIN_WAYPOINT, f"host file: Joiner's waypoint {wj and wj.get('waypoint')}")
    r1, r2 = ipc_remote(i1, "BotTest"), ipc_remote(i2, "BotTest")
    if c(r1 and r2, "host shared file lists BotTest in both reads"):
        c(i2["bridge"]["heartbeat"] > i1["bridge"]["heartbeat"], f"bridge heartbeat advances ({i1['bridge']['heartbeat']} -> {i2['bridge']['heartbeat']})")
        moved = r1["pos"] != r2["pos"]
        c(moved or (r1["gait"] == 0 and r2["gait"] == 0), f"BotTest position updated in the file: {r1['pos']} -> {r2['pos']}")
        rad = math.hypot(r2["pos"][0] - CENTER[0], r2["pos"][1] - CENTER[1])
        c(abs(rad - ORBIT_R) < 1.0, f"file position on the orbit (r = {rad:.3f} m)")
        c(r2["age_ms"] < 1000, f"file position fresh (age {r2['age_ms']} ms)")
        c(r2["role"] == "secondary", f"file role of BotTest: {r2['role']}")
        names = {r["name"] for r in i2["bridge"]["remotes"]}
        c(names == {"BotTest", "Joiner", "CarBot"}, f"host file remotes: {sorted(names)}")
        c(100 <= i2["bridge"]["interp_delay_ms"] <= 260, f"file playback delay {i2['bridge']['interp_delay_ms']} ms within [100, 260]")
        flags = i2["bridge"]["flags"]
        c(flags & 0b11001 == 0b11001 and flags & 0b110 == 0,
          f"host file flags {flags:#07b}: SPAWN, MAP_BLIPS, DEDUP_SECONDARY on by default; no CLOCK_SYNC/BESIDE on a host")
        cars = [r for r in (ipc_remote(i1, "CarBot"), ipc_remote(i2, "CarBot")) if r]
        if c(len(cars) == 2, "host file lists CarBot in both reads"):
            for r in cars:
                rad = math.hypot(r["pos"][0] - CAR_CENTER[0], r["pos"][1] - CAR_CENTER[1])
                c(abs(rad - CAR_R) < 1.5, f"CarBot in the file on its orbit (r = {rad:.3f} m, in vehicle {r['in_vehicle']})")
                if r["in_vehicle"]:
                    c(r["vehicle_model"] == CAR_MODEL, f"CarBot's vehicle model in the file: {r['vehicle_model']}")
    return host, bot, join, stats


def main():
    d = pathlib.Path(sys.argv[1])
    kind = sys.argv[2]
    c = Check(kind)
    # (median, p90, lag lo, lag hi) per viewer; RTT range through the relay.
    if kind == "high_latency_130ms":
        host, bot, join, stats = common(c, d, kind, {"host": (0.5, 1.5, 100, 400), "join": (0.5, 1.5, 100, 600)}, (110, 220), (120, 220), (1.0, 3.0))
        if stats:
            c(stats["c2s"]["dropped"] + stats["s2c"]["dropped"] > 0, "chaos happened: packets were dropped")
        for who, s in (("host", host), ("bot", bot), ("join", join)):
            if s:
                c(s["bad_auth"] == 0, f"{who}: bad_auth 0 (no corruption injected)")
    elif kind == "transatlantic":
        host, bot, join, stats = common(c, d, kind, {"host": (0.5, 1.5, 100, 450), "join": (0.5, 1.5, 100, 700)}, (160, 260), (100, 200), (1.0, 3.0))
        for who, s in (("host", host), ("bot", bot), ("join", join)):
            if s:
                c(s["bad_auth"] == 0, f"{who}: bad_auth 0")
        if stats:
            d_ = stats["c2s"]["dropped"] + stats["s2c"]["dropped"]
            print(f"  info transatlantic drops this phase: {d_} (0.3 % base loss; the ~180 ms RTT above is this phase's evidence)")
    elif kind == "bad_wifi":
        host, bot, join, stats = common(c, d, kind, {"host": (1.0, 3.0, 100, 500), "join": (1.0, 3.5, 100, 750)}, (40, 220), (160, 260), (2.0, 5.0))
        if stats:
            c(stats["c2s"]["dropped"] + stats["s2c"]["dropped"] > 0, "chaos happened: packets were dropped")
        for who, s in (("host", host), ("bot", bot), ("join", join)):
            if s:
                c(s["bad_auth"] == 0, f"{who}: bad_auth 0")
    elif kind == "corrupt":
        host, bot, join = load(d, "host.json"), load(d, "bot.json"), load(d, "join.json")
        before = load(d, "before-host.json")
        rejected = sum(s["bad_auth"] + s["bad_version"] + s["malformed"] for s in (host, bot, join) if s)
        c(rejected > 0, f"corrupted packets were rejected: bad_auth+bad_version+malformed = {rejected} "
          f"(host {host['bad_auth']}, bot {bot['bad_auth']}, join {join['bad_auth']})")
        c(host["packets_recv"] > before["packets_recv"], "host still receives after corruption")
        c(bot["phase"] == "joined" and join["phase"] == "joined" and host["connected_peers"] == 3, "session intact after corruption")
        alive = (d / "alive.txt").read_text().split()
        c(alive == ["alive"] * 4, f"all bridges still running: {alive}")
    elif kind == "outage_short":
        host, bot, join, stats = common(c, d, kind, {"host": (0.5, 1.5, 100, 450), "join": (0.5, 1.5, 100, 650)}, (110, 260), (110, 260), (1.0, 3.0))
        mid_host, mid_join = load(d, "outage-host.json"), load(d, "outage-join.json")
        rb, rh = remote(mid_host, "BotTest"), remote(mid_join, "Host")
        c(rb and rb["age_ms"] is not None and rb["age_ms"] > 1500, f"during the cut the host heard nothing from the bot (age {rb and rb['age_ms']} ms)")
        c(rh and rh["age_ms"] is not None and rh["age_ms"] > 1500, f"during the cut join heard nothing from the host (age {rh and rh['age_ms']} ms)")
        if stats:
            disc = sum(stats[k].get("reasons", {}).get("disconnect", 0) for k in ("c2s", "s2c"))
            c(disc > 0, f"relay dropped {disc} packets for the disconnect")
        for who, s in (("host", host), ("bot", bot), ("join", join)):
            if s:
                c(s["bad_auth"] == 0, f"{who}: bad_auth 0")
        carbot = load(d, "carbot.json")
        c(bot and carbot and bot["lost_events"] == 0 and bot["reconnects"] == 0 and carbot["reconnects"] == 0,
          "a 3 s cut is ridden out without a re-handshake (LOST_MS 8 s)")
    elif kind == "outage_long":
        host, bot, join, stats = common(c, d, kind, {"host": (0.5, 1.5, 100, 450), "join": (0.5, 1.5, 100, 650)}, (110, 260), (110, 260), (1.0, 3.0))
        mid_bot = load(d, "outage-bot.json")
        c(mid_bot and mid_bot["phase"] == "lost", f"after 8 s of silence the bot was 'lost' ({mid_bot and mid_bot['phase']})")
        for who, s in (("bot", bot), ("join", join), ("carbot", load(d, "carbot.json"))):
            if s:
                c(s["reconnects"] >= 1 and s["lost_events"] >= 1, f"{who}: re-handshake after the 9 s cut (lost {s['lost_events']}, reconnects {s['reconnects']})")
        if host:
            c(host["lost_events"] >= 1 and host["reconnects"] >= 1, f"host forgot and re-admitted clients (lost {host['lost_events']}, reconnects {host['reconnects']})")
        for who, s in (("host", host), ("bot", bot), ("join", join)):
            if s:
                c(s["bad_auth"] == 0, f"{who}: bad_auth 0")
    else:
        print(f"unknown kind {kind}")
        return 2
    print(f"[{kind}] " + ("PASS" if c.ok else "FAIL"))
    for line in c.lines:
        print(line)
    return 0 if c.ok else 1


if __name__ == "__main__":
    sys.exit(main())
