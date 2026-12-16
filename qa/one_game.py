"""Run a peer against one already running game and two connected clients.

The peer must have a separate, unused IPC. Never launches a game or edits saves.
Checks IPC telemetry only; rendered animation and visual fidelity require live checks.
"""
import argparse
import json
import math
from pathlib import Path
import subprocess
import time

DRIVER_SEAT = -1
DECK_SEAT = 15
DUPLICATE_VEHICLE_DIST_M = 3.0
NEARBY_DIST_M = 30.0
ZONE_ROLE_MIRROR = 2
DEFAULT_MAX_SAMPLE_STEP_S = 2.0
DEFAULT_MAX_GAP_S = 2.0
DEFAULT_FOLLOW_MIN_DURATION_S = 4.0
DEFAULT_MIRROR_MIN_DURATION_S = 4.0
DEFAULT_FOLLOW_MIN_COVERAGE = 0.85
DEFAULT_EVENT_MIN_COVERAGE = 0.50
MOVEMENT_MIN_TRAVEL_M = 10.0
MOVEMENT_MIN_TURN_RAD = 0.7
MOVEMENT_POLL_INTERVAL_S = 0.06
DEFAULT_POLL_INTERVAL_S = 0.25
PFLAG_CROUCH = 1 << 0
PFLAG_SPRINT = 1 << 2
PFLAG_PAUSED = 1 << 3
PFLAG_JUMPING = 1 << 7
PFLAG_SWIMMING = 1 << 9
PFLAG_IN_VEHICLE = 1 << 10
PFLAG_CLIMBING = 1 << 14
PFLAG_SCENARIO = 1 << 15
FORBIDDEN_MATRIX_FLAGS = PFLAG_CLIMBING | PFLAG_SWIMMING
SCENARIOS = ("mirror-host", "standin-combat", "follow-owner", "movement-matrix")
OBSERVER_SCENARIOS = SCENARIOS + ("disconnect-return",)


def joaat(text):
    """Case-insensitive Jenkins one-at-a-time hash matching engine scenario hashes."""
    h = 0
    for b in text.lower().encode("ascii"):
        h = (h + b) & 0xFFFFFFFF
        h = (h + ((h << 10) & 0xFFFFFFFF)) & 0xFFFFFFFF
        h ^= h >> 6
    h = (h + ((h << 3) & 0xFFFFFFFF)) & 0xFFFFFFFF
    h ^= h >> 11
    return (h + ((h << 15) & 0xFFFFFFFF)) & 0xFFFFFFFF


SCENARIO_SMOKING_HASH = joaat("world_human_smoking")


def _parse_u32_hash(value):
    if isinstance(value, bool) or value is None:
        raise ValueError(f"invalid u32 hash: {value!r}")
    if isinstance(value, int):
        return value & 0xFFFFFFFF
    text = str(value).strip().lower()
    if text.startswith("0x"):
        return int(text, 16) & 0xFFFFFFFF
    return int(text, 10) & 0xFFFFFFFF


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def inspect(client, path):
    return json.loads(subprocess.check_output(
        [client, "inspect", "--ipc", path, "--once", "--json"], timeout=3))


def _is_known_model(model):
    if model is None:
        return False
    if isinstance(model, int):
        return model != 0
    text = str(model).strip().lower()
    return text not in ("", "0", "0x0")


def _default_follow_min_duration(expected_duration):
    if expected_duration is None:
        return DEFAULT_FOLLOW_MIN_DURATION_S
    expected = float(expected_duration)
    if expected >= 4.0:
        return max(2.0, min(expected - 2.0, expected * 0.8))
    return max(0.5, expected * 0.5)


def _default_mirror_min_duration(expected_duration):
    if expected_duration is None:
        return None
    expected = float(expected_duration)
    if expected >= 4.0:
        return max(2.0, min(expected - 2.0, expected * DEFAULT_EVENT_MIN_COVERAGE))
    return max(0.5, expected * 0.5)


class IntervalTracker:
    """Track continuous presence, active duration, coverage, and gaps for one observable."""

    def __init__(self, max_sample_step=DEFAULT_MAX_SAMPLE_STEP_S):
        self.max_sample_step = float(max_sample_step)
        self.total_frames = 0
        self.active_frames = 0
        self.inactive_frames = 0
        self.frames_after_first = 0
        self.active_frames_after_first = 0
        self.first_at = None
        self.last_at = None
        self.first_seen_at = None
        self.last_seen_at = None
        self.active_duration_s = 0.0
        self.current_streak_s = 0.0
        self.max_streak_s = 0.0
        self.closed_gaps = []
        self.sampling_gaps = []
        self._in_gap = False
        self._prev_active = None
        self.trailing_inactive_frames = 0

    def update(self, active, now):
        active = bool(active)
        if self.last_at is not None and now < self.last_at:
            raise RuntimeError(f"non-monotonic observation timestamp ({now} < {self.last_at})")
        dt = 0.0 if self.last_at is None else now - self.last_at
        if self.first_at is None:
            self.first_at = now
        self.total_frames += 1

        if active:
            self.active_frames += 1
            self.trailing_inactive_frames = 0
            if self.first_seen_at is None:
                self.first_seen_at = now
                self.frames_after_first = 1
                self.active_frames_after_first = 1
            else:
                self.frames_after_first += 1
                self.active_frames_after_first += 1
                if self._in_gap:
                    self.closed_gaps.append(now - self.last_seen_at)
                    self._in_gap = False
                    self.current_streak_s = 0.0
                elif self._prev_active:
                    if dt > self.max_sample_step:
                        self.sampling_gaps.append(dt)
                        self.current_streak_s = 0.0
                    else:
                        self.active_duration_s += dt
                        self.current_streak_s += dt
                        if self.current_streak_s > self.max_streak_s:
                            self.max_streak_s = self.current_streak_s
            self.last_seen_at = now
        else:
            self.inactive_frames += 1
            if self.first_seen_at is not None:
                self.frames_after_first += 1
                self.trailing_inactive_frames += 1
                self._in_gap = True
                self.current_streak_s = 0.0

        self._prev_active = active
        self.last_at = now

    @property
    def present_at_end(self):
        return bool(self._prev_active)

    @property
    def trailing_gap_s(self):
        if self._in_gap and self.last_seen_at is not None and self.last_at is not None:
            return self.last_at - self.last_seen_at
        return 0.0

    @property
    def startup_delay_s(self):
        if self.first_at is None or self.first_seen_at is None:
            return None
        return self.first_seen_at - self.first_at

    @property
    def all_gaps(self):
        gaps = list(self.closed_gaps) + list(self.sampling_gaps)
        if self._in_gap and self.last_seen_at is not None and self.last_at is not None:
            gaps.append(self.last_at - self.last_seen_at)
        return gaps

    @property
    def gap_count(self):
        return len(self.all_gaps)

    @property
    def max_gap_s(self):
        gaps = self.all_gaps
        return max(gaps) if gaps else 0.0

    @property
    def total_gap_s(self):
        return sum(self.all_gaps)

    @property
    def coverage_after_first(self):
        if self.frames_after_first == 0:
            return 0.0
        return self.active_frames_after_first / self.frames_after_first

    def summary(self):
        startup = self.startup_delay_s
        return {
            "active_frames": self.active_frames,
            "total_frames": self.total_frames,
            "active_duration_s": round(self.active_duration_s, 3),
            "max_streak_s": round(self.max_streak_s, 3),
            "startup_delay_s": None if startup is None else round(startup, 3),
            "gap_count": self.gap_count,
            "sampling_gap_count": len(self.sampling_gaps),
            "max_gap_s": round(self.max_gap_s, 3),
            "total_gap_s": round(self.total_gap_s, 3),
            "trailing_gap_s": round(self.trailing_gap_s, 3),
            "trailing_inactive_frames": self.trailing_inactive_frames,
            "coverage_after_first": round(self.coverage_after_first, 4),
            "present_at_end": self.present_at_end,
        }


class Observer:
    def __init__(
        self,
        scenario,
        peer_id,
        *,
        expected_duration=None,
        min_duration=None,
        max_gap=DEFAULT_MAX_GAP_S,
        max_sample_step=DEFAULT_MAX_SAMPLE_STEP_S,
        min_coverage=None,
        allow_server_disconnect=False,
    ):
        require(scenario in OBSERVER_SCENARIOS, f"unknown scenario: {scenario}")
        self.scenario = scenario
        self.peer_id = peer_id
        self.expected_duration = expected_duration
        self._explicit_min_duration = min_duration is not None
        if min_duration is not None:
            self.min_duration = float(min_duration)
        elif scenario == "follow-owner":
            self.min_duration = _default_follow_min_duration(expected_duration)
        elif scenario == "mirror-host" and expected_duration is not None:
            self.min_duration = _default_mirror_min_duration(expected_duration)
        else:
            self.min_duration = 0.0
        self.max_gap = float(max_gap)
        self.max_sample_step = float(max_sample_step)
        if min_coverage is not None:
            self.min_coverage = float(min_coverage)
        elif scenario == "follow-owner":
            self.min_coverage = DEFAULT_FOLLOW_MIN_COVERAGE
        else:
            self.min_coverage = DEFAULT_EVENT_MIN_COVERAGE
        self.allow_server_disconnect = bool(allow_server_disconnect)

        self.seen = set()
        self.samples = 0
        self.total_frames = 0
        self._first_at = None
        self._last_at = None

        self.remote_tracker = IntervalTracker(max_sample_step=self.max_sample_step)
        self.stand_in_tracker = IntervalTracker(max_sample_step=self.max_sample_step)
        self.nearby_tracker = IntervalTracker(max_sample_step=self.max_sample_step)
        self.follow_tracker = IntervalTracker(max_sample_step=self.max_sample_step)
        self.mirror_net_tracker = IntervalTracker(max_sample_step=self.max_sample_step)
        self.mirror_live_tracker = IntervalTracker(max_sample_step=self.max_sample_step)
        self.post_return_stand_in = IntervalTracker(max_sample_step=self.max_sample_step)

        self._vehicle_owners = {}
        self.owner_changes = []
        self._last_remote_seat = None
        self.remote_seat_transitions = []
        self._last_local_seat = None
        self.local_seat_transitions = []
        self.seat_conflicts = 0
        self._seat_conflict_streak = 0
        self.max_seat_conflict_streak = 0

        self.orphan_stand_in_frames = 0
        self._orphan_streak = 0
        self.max_orphan_streak = 0

        self._was_peer_present = False
        self._disconnect_phase = "init"
        self._saw_mirror_before_disconnect = False
        self.remote_disconnects = 0
        self.remote_returns = 0

        self._unstreamed_ride_frames = 0
        self._party_wanted_seen = False
        self._party_clear_seen = False
        self._last_remote_pos = None
        self.remote_travel_m = 0.0
        self._last_remote_heading = None
        self.remote_heading_turn_rad = 0.0
        self._saw_remote_paused = False
        self._saw_remote_resumed = False
        self._max_sprint_speed = 0.0
        self._saw_sprint_moving = False
        self._saw_crouch_still = False
        self._saw_crouch_walk = False
        self._saw_scenario_approach = False
        self._saw_scenario_cancel = False
        self._saw_scenario_hold = False

    def _rel_time(self, ts):
        return round(ts - self._first_at, 3)

    def _check_and_track_vehicles(self, vehicles, ts):
        seen_ids = set()
        positioned = []
        for v in vehicles:
            nid = v.get("net_id", 0)
            if nid:
                require(nid not in seen_ids, f"duplicate vehicle net_id {nid}")
                seen_ids.add(nid)
            owner_id = v.get("owner_id")
            if nid and owner_id is not None:
                prev_owner = self._vehicle_owners.get(nid)
                if prev_owner is not None and prev_owner != owner_id:
                    self.owner_changes.append({
                        "net_id": nid,
                        "from": prev_owner,
                        "to": owner_id,
                        "at_s": self._rel_time(ts),
                    })
                self._vehicle_owners[nid] = owner_id
            model = v.get("model")
            pos = v.get("pos")
            if nid and _is_known_model(model) and pos is not None and len(pos) == 3:
                positioned.append((nid, str(model).lower(), v.get("kind"), pos))

        for nid in list(self._vehicle_owners):
            if nid not in seen_ids:
                del self._vehicle_owners[nid]

        for i, (nid_a, model_a, kind_a, pos_a) in enumerate(positioned):
            for nid_b, model_b, kind_b, pos_b in positioned[i + 1:]:
                if model_a != model_b:
                    continue
                if kind_a is not None and kind_b is not None and kind_a != kind_b:
                    continue
                dist = math.dist(pos_a, pos_b)
                require(
                    dist >= DUPLICATE_VEHICLE_DIST_M,
                    f"duplicate co-located shared vehicle {model_a} "
                    f"(net_id {nid_a} and {nid_b}, {dist:.2f}m apart)",
                )

    def observe(self, frame, now=None):
        ts = time.monotonic() if now is None else float(now)
        if self._first_at is None:
            self._first_at = ts
        if self._last_at is not None and ts < self._last_at:
            raise RuntimeError(f"non-monotonic observation timestamp ({ts} < {self._last_at})")
        self._last_at = ts
        self.total_frames += 1

        connected = bool(frame["server_connected"])
        if not connected and not self.allow_server_disconnect:
            raise RuntimeError("game client disconnected")

        remotes = frame.get("remotes") or []
        remote = [r for r in remotes if r["id"] == self.peer_id]
        require(len(remote) <= 1, "duplicate peer")

        vehicles = frame.get("vehicles") or []
        if connected:
            self._check_and_track_vehicles(vehicles, ts)
        else:
            self._vehicle_owners.clear()

        local = frame.get("local")
        local_valid = bool(local and local.get("valid"))
        stand_ins = int(local.get("stand_ins", 0)) if local_valid else 0

        if local_valid and (not connected or len(remotes) == 0) and stand_ins > 0:
            self.orphan_stand_in_frames += 1
            self._orphan_streak += 1
            if self._orphan_streak > self.max_orphan_streak:
                self.max_orphan_streak = self._orphan_streak
        else:
            self._orphan_streak = 0

        if local_valid and "vehicle_net_id" in local:
            local_seat = {
                "vehicle_net_id": int(local.get("vehicle_net_id", 0)),
                "seat": local.get("seat"),
            }
            if self._last_local_seat is not None and self._last_local_seat != local_seat:
                self.local_seat_transitions.append({
                    "from": self._last_local_seat,
                    "to": local_seat,
                    "at_s": self._rel_time(ts),
                })
            self._last_local_seat = local_seat

        peer_present = connected and len(remote) == 1
        stand_in_live = peer_present and local_valid and stand_ins >= 1

        pop = frame.get("pop") or {}
        zone_role = frame.get("zone_role")
        zone_role_ok = True if zone_role is None else zone_role == ZONE_ROLE_MIRROR
        mirror_net_ok = bool(
            connected
            and pop.get("owner_id") == self.peer_id
            and not pop.get("solo", True)
            and not pop.get("is_owner", False)
            and zone_role_ok
            and (pop.get("peds") or 0) > 0
            and (pop.get("vehs") or 0) > 0
        )
        live_peds = int(frame.get("world_pop_peds_live", 0) or 0)
        live_vehs = int(frame.get("world_pop_vehs_live", 0) or 0)
        mirror_live_ok = bool(mirror_net_ok and local_valid and live_peds > 0 and live_vehs > 0)

        if self._was_peer_present and not peer_present:
            self.remote_disconnects += 1
        elif not self._was_peer_present and peer_present and self.remote_disconnects > 0:
            self.remote_returns += 1
        self._was_peer_present = peer_present

        if self._disconnect_phase == "init":
            if stand_in_live:
                self._disconnect_phase = "present"
                self.seen.add("initial-presence")
                if mirror_live_ok:
                    self._saw_mirror_before_disconnect = True
        elif self._disconnect_phase == "present":
            if mirror_live_ok:
                self._saw_mirror_before_disconnect = True
            if not peer_present:
                self._disconnect_phase = "absent"
                self.seen.add("disconnect")
                if local_valid and stand_ins == 0:
                    self.seen.add("stand-in-cleared")
                if self._saw_mirror_before_disconnect and live_peds == 0 and live_vehs == 0:
                    self.seen.add("mirror-cleared")
        elif self._disconnect_phase == "absent":
            if not peer_present:
                if local_valid and stand_ins == 0:
                    self.seen.add("stand-in-cleared")
                if self._saw_mirror_before_disconnect and live_peds == 0 and live_vehs == 0:
                    self.seen.add("mirror-cleared")
            else:
                self._disconnect_phase = "returned"
                self.seen.add("return")
                self.post_return_stand_in.update(stand_in_live, ts)
                if stand_in_live:
                    self.seen.add("stand-in-recovered")
        elif self._disconnect_phase == "returned":
            self.post_return_stand_in.update(stand_in_live, ts)
            if stand_in_live:
                self.seen.add("stand-in-recovered")

        nearby_ok = False
        follow_ok = False
        if peer_present and local_valid:
            r = remote[0]
            nearby_ok = math.dist(r["pos"], local["pos"]) < NEARBY_DIST_M
            follow_ok = stand_in_live and nearby_ok

        self.remote_tracker.update(peer_present, ts)
        self.stand_in_tracker.update(stand_in_live, ts)
        self.nearby_tracker.update(nearby_ok, ts)
        self.follow_tracker.update(follow_ok, ts)
        self.mirror_net_tracker.update(mirror_net_ok, ts)
        self.mirror_live_tracker.update(mirror_live_ok, ts)

        if not (peer_present and local_valid):
            self._seat_conflict_streak = 0
            return False

        r = remote[0]
        self.samples += 1

        remote_seat = {
            "in_vehicle": bool(r["in_vehicle"]),
            "vehicle_net_id": int(r.get("vehicle_net_id", 0)),
            "seat": r.get("seat"),
        }
        if self._last_remote_seat is not None and self._last_remote_seat != remote_seat:
            self.remote_seat_transitions.append({
                "from": self._last_remote_seat,
                "to": remote_seat,
                "at_s": self._rel_time(ts),
            })
        self._last_remote_seat = remote_seat

        if (
            r["in_vehicle"]
            and r.get("vehicle_net_id", 0)
            and local.get("vehicle_net_id") == r["vehicle_net_id"]
            and "seat" in r
            and "seat" in local
            and r["seat"] == local["seat"]
            and r["seat"] != DECK_SEAT
        ):
            self.seat_conflicts += 1
            self._seat_conflict_streak += 1
            if self._seat_conflict_streak > self.max_seat_conflict_streak:
                self.max_seat_conflict_streak = self._seat_conflict_streak
        else:
            self._seat_conflict_streak = 0

        if stand_in_live:
            self.seen.add("stand-in")

        pos = r.get("pos")
        if pos is not None and len(pos) == 3:
            if self._last_remote_pos is not None:
                self.remote_travel_m += math.dist(self._last_remote_pos, pos)
            self._last_remote_pos = list(pos)
            if self.remote_travel_m >= MOVEMENT_MIN_TRAVEL_M:
                self.seen.add("motion")

        heading = r.get("heading")
        if isinstance(heading, (int, float)) and math.isfinite(heading):
            if self._last_remote_heading is not None:
                delta = abs(((heading - self._last_remote_heading + 3.0 * math.pi) % (2.0 * math.pi)) - math.pi)
                self.remote_heading_turn_rad += delta
            self._last_remote_heading = float(heading)
            if self.remote_heading_turn_rad >= MOVEMENT_MIN_TURN_RAD:
                self.seen.add("turn")

        if "paused" in r:
            if r["paused"]:
                self._saw_remote_paused = True
                self.seen.add("pause")
            elif self._saw_remote_paused:
                self._saw_remote_resumed = True
                self.seen.add("resume")

        if self.scenario == "movement-matrix":
            required_keys = ("flags", "vel", "move_speed", "scenario_hash", "weapon_hash", "shots")
            missing_keys = [k for k in required_keys if k not in r]
            require(
                not missing_keys,
                f"missing remote movement telemetry fields ({', '.join(missing_keys)}); "
                "rebuild or pass a fresh --client binary such as target/debug/coop-client",
            )
            flags = int(r["flags"])
            vel = r["vel"]
            require(
                isinstance(vel, list) and len(vel) == 3
                and all(isinstance(v, (int, float)) and math.isfinite(v) for v in vel),
                "invalid remote velocity telemetry",
            )
            move_speed = float(r["move_speed"])
            require(math.isfinite(move_speed), "invalid remote move_speed telemetry")
            spd = max(math.hypot(float(vel[0]), float(vel[1])), move_speed)
            scenario_hash = _parse_u32_hash(r["scenario_hash"])
            weapon_hash = _parse_u32_hash(r["weapon_hash"])
            shots = int(r["shots"])

            require(weapon_hash == 0, f"movement-matrix remote peer armed (weapon_hash={weapon_hash:#x})")
            require(shots == 0, f"movement-matrix remote peer fired {shots} shot(s)")
            require(
                (flags & FORBIDDEN_MATRIX_FLAGS) == 0,
                f"movement-matrix fabricated geometry-dependent climb/swim flags ({flags:#x})",
            )

            if flags & PFLAG_SPRINT:
                if spd > self._max_sprint_speed:
                    self._max_sprint_speed = spd
                if spd >= 4.5:
                    self._saw_sprint_moving = True
                    self.seen.add("sprint")
                elif self._saw_sprint_moving and spd < 0.25:
                    self.seen.add("coast-stop")

            if flags == 0 and 0.30 <= spd <= 0.85:
                self.seen.add("slow-walk")

            if flags & PFLAG_CROUCH:
                if spd < 0.25:
                    self._saw_crouch_still = True
                    self.seen.add("crouch-still")
                elif spd >= 0.8:
                    self._saw_crouch_walk = True
                    self.seen.add("crouch-walk")
            elif self._saw_crouch_still and not self._saw_crouch_walk and not r["in_vehicle"] and flags == 0:
                self.seen.add("crouch-off")

            if flags & PFLAG_JUMPING:
                if spd < 0.35:
                    self.seen.add("jump-still")
                elif spd >= 1.5:
                    self.seen.add("jump-moving")

            scenario_smoking = bool((flags & PFLAG_SCENARIO) and scenario_hash == SCENARIO_SMOKING_HASH)
            if scenario_smoking:
                if not self._saw_scenario_approach:
                    self._saw_scenario_approach = True
                    self.seen.add("scenario-approach")
                elif self._saw_scenario_cancel:
                    self._saw_scenario_hold = True
                    self.seen.add("scenario-hold")
            elif (flags & PFLAG_SCENARIO) == 0:
                if self._saw_scenario_approach and not self._saw_scenario_cancel:
                    self._saw_scenario_cancel = True
                    self.seen.add("scenario-cancel")
                elif self._saw_scenario_hold:
                    self.seen.add("scenario-exit")

        veh_id = int(r.get("vehicle_net_id", 0))
        seat = r.get("seat", DRIVER_SEAT)
        if r["in_vehicle"] and veh_id and seat == DRIVER_SEAT:
            matching = next(
                (v for v in vehicles if v.get("net_id") == veh_id and v.get("owner_id") == self.peer_id),
                None,
            )
            if matching is not None:
                if matching.get("age_ms", 0) >= 0:
                    self.seen.add("ride")
                else:
                    self._unstreamed_ride_frames += 1
        if "ride" in self.seen and not r["in_vehicle"] and veh_id == 0:
            self.seen.add("exit")

        if mirror_live_ok:
            self.seen.add("traffic")

        party_wanted = frame.get("party_wanted", 0)
        local_wanted = local.get("wanted_level")
        if party_wanted == 2:
            self._party_wanted_seen = True
            if local_wanted is None or local_wanted == 2:
                self.seen.add("wanted")
        if "wanted" in self.seen and party_wanted == 0:
            self._party_clear_seen = True
            if local_wanted is None or local_wanted == 0:
                self.seen.add("clear")

        if nearby_ok:
            self.seen.add("nearby")
        return True

    def summary(self):
        duration_s = 0.0
        if self._first_at is not None and self._last_at is not None:
            duration_s = round(self._last_at - self._first_at, 3)
        presence = {
            "remote": self.remote_tracker.summary(),
            "stand_in": self.stand_in_tracker.summary(),
        }
        if self.scenario == "follow-owner" or self.follow_tracker.active_frames > 0:
            presence["nearby"] = self.nearby_tracker.summary()
            presence["follow"] = self.follow_tracker.summary()
        if self.scenario == "mirror-host" or self.mirror_net_tracker.active_frames > 0:
            presence["mirror_net"] = self.mirror_net_tracker.summary()
            presence["mirror_live"] = self.mirror_live_tracker.summary()
        if self.scenario == "disconnect-return" or self.remote_disconnects > 0:
            presence["post_return_stand_in"] = self.post_return_stand_in.summary()
        result = {
            "scenario": self.scenario,
            "samples": self.samples,
            "total_frames": self.total_frames,
            "duration_s": duration_s,
            "observed": sorted(self.seen),
            "presence": presence,
            "transitions": {
                "remote_disconnects": self.remote_disconnects,
                "remote_returns": self.remote_returns,
                "orphan_stand_in_frames": self.orphan_stand_in_frames,
                "max_orphan_streak": self.max_orphan_streak,
                "owner_changes": list(self.owner_changes),
                "remote_seats": list(self.remote_seat_transitions),
                "local_seats": list(self.local_seat_transitions),
                "seat_conflicts": self.seat_conflicts,
                "max_seat_conflict_streak": self.max_seat_conflict_streak,
            },
        }
        if self.scenario == "movement-matrix":
            result["movement"] = {
                "travel_m": round(self.remote_travel_m, 3),
                "heading_turn_rad": round(self.remote_heading_turn_rad, 3),
                "max_sprint_speed_mps": round(self._max_sprint_speed, 3),
                "paused_seen": self._saw_remote_paused,
                "resumed_after_pause": self._saw_remote_resumed,
                "unarmed_verified": True,
                "no_fabricated_geom_flags": True,
                "fast_crouch_tap_visual_only": True,
                "visual_verification_required": True,
                "pending_visual_checks": [
                    "smooth post-coast deceleration without 4+ m overshoot",
                    "fast <280 ms ON->OFF crouch tap responsiveness",
                    "smooth ScenarioStep::Approach cancellation and single clean smoking exit",
                    "calm unarmed vehicle exit during 450 ms door settle and 1.8 s post-exit grace",
                    "real-geometry stairs, 0.7-1.2 m railing/doorframe block, consecutive ladders, and open-water swim",
                ],
            }
        return result

    def _require_sustained_presence(self, label, tracker):
        require(tracker.active_frames >= 1, f"{label} was never observed")
        require(
            tracker.present_at_end,
            f"{label} vanished before completion "
            f"(trailing_gap={tracker.trailing_gap_s:.2f}s, "
            f"trailing_absent_frames={tracker.trailing_inactive_frames})",
        )
        require(
            tracker.max_gap_s <= self.max_gap,
            f"{label} gap {tracker.max_gap_s:.2f}s exceeded limit {self.max_gap:.2f}s "
            f"(gaps={tracker.gap_count}, total_gap={tracker.total_gap_s:.2f}s)",
        )
        if tracker.frames_after_first >= 3:
            require(
                tracker.coverage_after_first >= self.min_coverage,
                f"{label} coverage {tracker.coverage_after_first:.2%} below "
                f"{self.min_coverage:.0%} after first appearance",
            )

    def finish(self):
        require(
            self.max_orphan_streak <= 1,
            f"orphan stand-in persisted for {self.max_orphan_streak} consecutive frames with no remote peer",
        )
        require(
            self.max_seat_conflict_streak < 3,
            f"conflicting same-seat occupancy persisted for {self.max_seat_conflict_streak} consecutive frames",
        )

        if self.scenario == "follow-owner":
            ft = self.follow_tracker
            require(
                ft.active_frames >= 2,
                f"sustained follow requires continuous samples (saw {ft.active_frames} active frame(s))",
            )
            require(
                ft.active_duration_s >= self.min_duration,
                f"sustained follow duration {ft.active_duration_s:.2f}s below required "
                f"{self.min_duration:.2f}s (gaps={ft.gap_count}, max_gap={ft.max_gap_s:.2f}s)",
            )
            self._require_sustained_presence("sustained follow", ft)
            return self.summary()

        if self.scenario == "disconnect-return":
            required = {
                "initial-presence",
                "disconnect",
                "stand-in-cleared",
                "return",
                "stand-in-recovered",
            }
            if self._saw_mirror_before_disconnect:
                required.add("mirror-cleared")
            missing = sorted(required - self.seen)
            require(not missing, f"incomplete disconnect/return sequence: missing {missing}")
            pr = self.post_return_stand_in
            self._require_sustained_presence("post-return stand-in", pr)
            if self.min_duration > 0.0:
                require(
                    pr.active_frames >= 2 and pr.active_duration_s >= self.min_duration,
                    f"post-return stand-in duration {pr.active_duration_s:.2f}s below required "
                    f"{self.min_duration:.2f}s",
                )
            return self.summary()

        if self.scenario == "mirror-host":
            if "traffic" not in self.seen and self.mirror_net_tracker.active_frames > 0:
                raise RuntimeError(
                    "mirrored traffic received by client but not live in game "
                    "(world_pop_peds_live / world_pop_vehs_live stayed 0)"
                )
            if "wanted" not in self.seen and self._party_wanted_seen:
                raise RuntimeError("party wanted reached 2 on client but local game wanted_level never matched")
            if "wanted" in self.seen and "clear" not in self.seen and self._party_clear_seen:
                raise RuntimeError("party wanted cleared on client but local game wanted_level stayed elevated")

        if self.scenario in ("standin-combat", "movement-matrix"):
            if "ride" not in self.seen and self._unstreamed_ride_frames > 0:
                raise RuntimeError("shared vehicle registered but never streamed VehicleState (age_ms < 0)")

        required = {"stand-in"} | {
            "mirror-host": {"traffic", "wanted", "clear"},
            "standin-combat": {"ride", "exit"},
            "movement-matrix": {
                "motion",
                "turn",
                "sprint",
                "coast-stop",
                "pause",
                "resume",
                "slow-walk",
                "crouch-still",
                "crouch-off",
                "crouch-walk",
                "jump-still",
                "jump-moving",
                "scenario-approach",
                "scenario-cancel",
                "scenario-hold",
                "scenario-exit",
                "ride",
                "exit",
            },
        }[self.scenario]
        require(not required - self.seen, f"missing game observations: {sorted(required - self.seen)}")
        self._require_sustained_presence("remote peer", self.remote_tracker)
        self._require_sustained_presence("stand-in", self.stand_in_tracker)
        if self.scenario == "mirror-host":
            ml = self.mirror_live_tracker
            self._require_sustained_presence("mirrored live traffic", ml)
            require(
                ml.active_frames >= 2 and ml.active_duration_s > 0.0,
                f"mirrored live traffic requires continuous samples "
                f"(saw {ml.active_frames} active frame(s), active_duration={ml.active_duration_s:.2f}s)",
            )
            observed_span = (
                0.0
                if self._first_at is None or self._last_at is None
                else self._last_at - self._first_at
            )
            if self._explicit_min_duration or self.min_duration > 0.0:
                required_duration = self.min_duration
            elif observed_span > 0.0:
                required_duration = min(
                    DEFAULT_MIRROR_MIN_DURATION_S,
                    observed_span * DEFAULT_EVENT_MIN_COVERAGE,
                )
            else:
                required_duration = 0.0
            if required_duration > 0.0:
                require(
                    ml.active_duration_s >= required_duration,
                    f"mirrored live traffic duration {ml.active_duration_s:.2f}s below required "
                    f"{required_duration:.2f}s (gaps={ml.gap_count}, max_gap={ml.max_gap_s:.2f}s)",
                )
        return self.summary()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--game", type=Path, required=True)
    parser.add_argument("--peer", type=Path, required=True)
    parser.add_argument("--scenario", choices=SCENARIOS, required=True)
    parser.add_argument("--duration", type=int, default=36)
    parser.add_argument("--client", type=Path, default=Path(__file__).resolve().parents[1] / "dist/linux/coop-client")
    args = parser.parse_args()
    require(not args.game.samefile(args.peer), "peer needs a separate IPC")
    game = inspect(args.client, args.game)
    peer = inspect(args.client, args.peer)
    require(game["attach_state"] == "Attached" and game["local"]["valid"], "game not ready")
    require(peer["attach_state"] in ("None", "Stopped"), "peer already occupied")
    require(game["server_connected"] and peer["server_connected"], "both clients must be connected")
    require(game["local_player_id"] != peer["local_player_id"], "duplicate client ID")
    role = "primary" if args.scenario == "mirror-host" else "secondary"
    require(peer["assigned_role"] == role and game["assigned_role"] != role, "wrong scenario roles")
    require(not game["local"]["in_mission"] and not game["local"]["in_cutscene"], "start in free roam")
    story = game.get("story")
    if isinstance(story, dict) and story.get("valid"):
        require(
            story.get("phase") in (None, "Idle"),
            f"start in free roam (story phase is {story.get('phase')!r})",
        )
    observer = Observer(args.scenario, peer["local_player_id"], expected_duration=args.duration)
    origin = ",".join(map(str, game["local"]["pos"]))
    cmd = [args.client, "bridge", "--ipc", args.peer, "qa-peer", "--scenario", args.scenario,
           "--origin", origin, "--duration", str(args.duration), "--follow-ipc", args.game]
    start = last_game = last_peer = time.monotonic()
    beat = game["game_heartbeat"]
    client_beat = game.get("client_heartbeat")
    with subprocess.Popen(cmd) as child:
        # Let the bridge finish its cleanup even when an observation fails.
        failure = None
        while child.poll() is None:
            try:
                current = inspect(args.client, args.game)
                now = time.monotonic()
                game_advanced = current["game_heartbeat"] != beat
                cur_client_beat = current.get("client_heartbeat")
                client_ok = client_beat is None or cur_client_beat != client_beat
                if game_advanced:
                    beat = current["game_heartbeat"]
                    if client_ok:
                        client_beat = cur_client_beat
                        last_game = now
                    if observer.observe(current, now=now):
                        last_peer = now
                require(now - last_game < 5, "game or client stopped updating")
                require(now - last_peer < 5, "peer stopped updating")
                for key in ("g2c_dropped", "c2g_dropped"):
                    require(current["queues"][key] == game["queues"][key], "game IPC events lost")
            except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as err:
                failure = failure or err
            if time.monotonic() - start > args.duration + 8:
                child.terminate()
                child.wait(timeout=3)
                raise RuntimeError("bridge exceeded timeout")
            poll_interval = MOVEMENT_POLL_INTERVAL_S if args.scenario == "movement-matrix" else DEFAULT_POLL_INTERVAL_S
            time.sleep(poll_interval)
        require(child.returncode == 0, "peer scenario failed")
        if failure:
            raise failure
    print(json.dumps(observer.finish()))


if __name__ == "__main__":
    main()
